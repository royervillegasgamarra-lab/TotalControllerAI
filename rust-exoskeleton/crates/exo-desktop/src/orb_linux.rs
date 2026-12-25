//! Linux side of the Orb: the memory shared by the sessions of a user, who draws and who waits.
//! The windows are in `orb_x11.rs`.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::PathBuf;
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::dpi_win32::VirtualScreen;
use crate::orb_loop::{self, Desk};
use crate::orb_state::{Board, SHM_ABI_VERSION, Slot, now_ms, private_slot};
pub use crate::orb_x11::Surface;
use crate::orb_x11::{Display, Text, display};
use crate::overlay_sdf::ORB_DIM;

/// All zeroes is a valid block with nobody on it.
#[repr(C)]
struct Shared {
    board: Board,
    /// Goes up with every piece of news; the one that draws sleeps on it.
    news: AtomicU32,
    /// Whether the Orb may be on the screen.
    shown: AtomicU32,
    /// A screenshot is being taken until this moment at most.
    hide_until: AtomicU64,
}

fn process_alive(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    let answered = unsafe { libc::kill(pid, 0) } == 0;
    answered || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// A folder that only this user can enter.
fn private_dir() -> Option<PathBuf> {
    let me = unsafe { libc::getuid() };
    let is_ours = |dir: &PathBuf| {
        fs::symlink_metadata(dir)
            .is_ok_and(|m| m.is_dir() && m.uid() == me && m.mode() & 0o077 == 0)
    };
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)
        && is_ours(&dir)
    {
        return Some(dir);
    }
    let dir = std::env::temp_dir().join(format!("totalcontrollerai-{me}"));
    let _ = DirBuilder::new().mode(0o700).create(&dir);
    is_ours(&dir).then_some(dir)
}

/// One set of files for each screen.
fn shared_file(kind: &str) -> Option<File> {
    let screen: String = std::env::var("DISPLAY")
        .ok()?
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    // A set of its own for whoever wants to be apart from the sessions of the user.
    let apart = std::env::var("TOTALCONTROLLER_ORB_BOARD").unwrap_or_default();
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(private_dir()?.join(format!("tca-orb-v{SHM_ABI_VERSION}{screen}{apart}.{kind}")))
        .ok()
}

/// Date of the binary of this process: the newest one draws.
fn build_date() -> u64 {
    std::env::current_exe()
        .and_then(|exe| exe.metadata()?.modified())
        .ok()
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(1, |age| age.as_millis() as u64)
}

/// The shared memory and the epoch in which this process joined.
fn shared() -> Option<(&'static Shared, u64)> {
    static SHARED: OnceLock<Option<(&'static Shared, u64)>> = OnceLock::new();
    *SHARED.get_or_init(|| {
        let file = shared_file("board")?;
        let bytes = size_of::<Shared>();
        if file.metadata().ok()?.len() < bytes as u64 {
            file.set_len(bytes as u64).ok()?;
        }
        let shared: &'static Shared = unsafe {
            let view = libc::mmap(
                ptr::null_mut(),
                bytes,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            );
            if view == libc::MAP_FAILED {
                return None;
            }
            // The view lives as long as the process, and every field is an atomic for which any
            // value is valid.
            &*view.cast::<Shared>()
        };
        let before = shared.board.epoch();
        let joined = shared.board.join(build_date())?;
        if joined != before {
            // Whoever draws may be asleep, and has to leave now.
            shared.tell();
        }
        Some((shared, joined))
    })
}

impl Shared {
    fn tell(&self) {
        self.news.fetch_add(1, Ordering::SeqCst);
        unsafe {
            libc::syscall(
                libc::SYS_futex,
                self.news.as_ptr(),
                libc::FUTEX_WAKE,
                i32::MAX,
            );
        }
    }

    /// Returns at once if there was news after `seen`.
    fn listen(&self, seen: u32, at_most: Option<Duration>) {
        let limit = at_most.map(|d| libc::timespec {
            tv_sec: d.as_secs() as libc::time_t,
            tv_nsec: d.subsec_nanos() as _,
        });
        unsafe {
            libc::syscall(
                libc::SYS_futex,
                self.news.as_ptr(),
                libc::FUTEX_WAIT,
                seen,
                limit.as_ref().map_or(ptr::null(), ptr::from_ref),
            );
        }
    }
}

/// Takes a free slot, or that of a process that no longer exists.
pub fn claim_slot() -> &'static Slot {
    shared()
        .and_then(|(s, _)| s.board.claim(std::process::id(), process_alive))
        .unwrap_or_else(private_slot)
}

pub fn wake() {
    if let Some((shared, _)) = shared() {
        shared.tell();
    }
}

/// The Orb is out of sight until it is dropped.
pub struct Unseen(&'static Shared, u64);

/// An X server cannot leave a window out of a screenshot, so the Orb hides and says when it did.
pub fn hide_for(at_most_ms: u64) -> Option<Unseen> {
    let (board, _) = shared()?;
    let now = now_ms();
    let before = board.hide_until.load(Ordering::SeqCst);
    // Somebody else, or our caller, already has it hidden for long enough.
    let mine = (before < now + 500).then_some(now + at_most_ms);
    if let Some(until) = mine {
        board.hide_until.store(until, Ordering::SeqCst);
    }
    if board.shown.load(Ordering::SeqCst) != 0 {
        board.tell();
        let started = Instant::now();
        while board.shown.load(Ordering::SeqCst) != 0
            && started.elapsed() < Duration::from_millis(150)
        {
            thread::sleep(Duration::from_millis(3));
        }
        // The desktop needs a moment to draw what was behind.
        thread::sleep(Duration::from_millis(35));
    }
    mine.map(|until| Unseen(board, until))
}

impl Drop for Unseen {
    fn drop(&mut self) {
        let _ = self
            .0
            .hide_until
            .compare_exchange(self.1, 0, Ordering::SeqCst, Ordering::SeqCst);
        self.0.tell();
    }
}

struct LinuxDesk {
    shared: &'static Shared,
    display: &'static Display,
    seen: u32,
    monitors: (VirtualScreen, VirtualScreen),
    measured: Instant,
}

impl LinuxDesk {
    fn new(shared: &'static Shared, display: &'static Display) -> Option<Self> {
        Some(Self {
            shared,
            display,
            seen: 0,
            monitors: display.monitors()?,
            measured: Instant::now(),
        })
    }
}

impl Desk for LinuxDesk {
    fn board(&self) -> &'static Board {
        &self.shared.board
    }

    fn drop_dead_sessions(&self) {
        self.shared.board.drop_dead_sessions(process_alive);
    }

    fn screen(&self) -> VirtualScreen {
        self.monitors.0
    }

    fn primary(&self) -> VirtualScreen {
        self.monitors.1
    }

    fn wants_calm(&self) -> bool {
        std::process::Command::new("gsettings")
            .args(["get", "org.gnome.desktop.interface", "enable-animations"])
            .output()
            .is_ok_and(|o| o.stdout.starts_with(b"false"))
    }

    fn begin_frame(&mut self) -> bool {
        // Read before the sessions, so that later news ends the wait at once.
        self.seen = self.shared.news.load(Ordering::SeqCst);
        if self.measured.elapsed() > Duration::from_secs(3) {
            self.measured = Instant::now();
            match self.display.monitors() {
                Some(found) => self.monitors = found,
                None => return false,
            }
        }
        self.display.drain()
    }

    fn sleep(&mut self) {
        self.shared.listen(self.seen, None);
    }

    fn wait(&mut self, ms: u32, for_news: bool) {
        let time = Duration::from_millis(ms.into());
        if for_news {
            self.shared.listen(self.seen, Some(time));
        } else {
            thread::sleep(time);
        }
    }

    fn is_being_captured(&self) -> bool {
        self.shared.hide_until.load(Ordering::SeqCst) > now_ms()
    }

    fn set_shown(&mut self, shown: bool) {
        if !shown {
            // Hidden means that the server has done it, not that it was asked to.
            self.display.sync();
        }
        self.shared.shown.store(shown.into(), Ordering::SeqCst);
    }
}

/// Starts the thread that draws, or waits to do so when the session that draws now ends.
pub fn start(shutdown: &'static AtomicBool) {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let _ = thread::Builder::new()
            .name("tca-orb".to_string())
            .spawn(move || draw(shutdown));
    });
}

fn draw(shutdown: &AtomicBool) -> Option<()> {
    let (shared, joined) = shared()?;
    let display = display()?;
    // The system frees it when the process ends, however that happens.
    let host = shared_file("host")?;
    while unsafe { libc::flock(host.as_raw_fd(), libc::LOCK_EX) } != 0 {
        if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return None;
        }
    }
    // One that waited while a newer binary came does not get to draw.
    let is_ours = shared.board.epoch() == joined;
    if is_ours && !shutdown.load(Ordering::Acquire) {
        let dim = ORB_DIM as i32;
        let orb = Surface::new("tca-orb", "TotalControllerAI Orb", dim, dim)?;
        let mut desk = LinuxDesk::new(shared, display)?;
        orb_loop::run(&mut desk, orb, Text::label(), joined, shutdown);
        display.sync();
        shared.shown.store(0, Ordering::SeqCst);
    }
    Some(())
}

/// The windows of the Orb do not listen to anything.
pub fn pump_messages() {}
