//! `Esc×2` on Linux. X11 tells every key to whoever asks. Wayland tells none, so there the keyboards
//! are read directly, which the system only allows to the members of the group `input`.

use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::thread;
use std::time::Duration;

use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xinput::{ConnectionExt as _, Device, EventMask, XIEventMask};
use x11rb::protocol::xproto::ConnectionExt as _;

const XK_ESCAPE: u32 = 0xFF1B;
const KEY_ESC: u16 = 1;
const EV_KEY: u16 = 1;

const NOTHING: u8 = 0;
/// Only while a program that uses X11 has the keyboard.
const SOME_PROGRAMS: u8 = 1;
const EVERYWHERE: u8 = 2;

static REACH: AtomicU8 = AtomicU8::new(NOTHING);

/// What the user should know when `Esc×2` cannot stop everything.
pub fn problem() -> Option<&'static str> {
    match REACH.load(Ordering::SeqCst) {
        EVERYWHERE => None,
        SOME_PROGRAMS => Some(
            "Esc twice only stops this while an X11 program is in front: Wayland keeps the keyboard private. Tell the user; docs/INSTALL.md explains how to allow it.",
        ),
        _ => Some("Esc twice cannot stop this here: the keyboard cannot be read. Tell the user."),
    }
}

/// Listens from now on. Returns when it already does, or cannot.
pub fn start(on_escape: fn()) {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let (ready, is_ready) = sync_channel(1);
        let spawned = thread::Builder::new()
            .name("exo-esc-watchdog".to_string())
            .spawn(move || watch(on_escape, &ready));
        if spawned.is_ok() {
            let _ = is_ready.recv_timeout(Duration::from_secs(2));
        }
    });
}

/// Only one source at a time: a press seen by both would count as two.
fn watch(on_escape: fn(), ready: &SyncSender<()>) {
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    if wayland {
        read_keyboards(on_escape, ready);
    }
    let reach = if wayland { SOME_PROGRAMS } else { EVERYWHERE };
    let _ = listen_to_x11(on_escape, ready, reach);
    REACH.store(NOTHING, Ordering::SeqCst);
    read_keyboards(on_escape, ready);
    let _ = ready.try_send(());
}

fn listen_to_x11(
    on_escape: fn(),
    ready: &SyncSender<()>,
    reach: u8,
) -> Result<(), Box<dyn std::error::Error>> {
    let (conn, screen) = x11rb::connect(None)?;
    let root = conn.setup().roots[screen].root;
    // From this version on the keys arrive even while another program has taken the keyboard.
    conn.xinput_xi_query_version(2, 2)?.reply()?;
    let keys = EventMask {
        deviceid: Device::ALL_MASTER.into(),
        mask: vec![XIEventMask::RAW_KEY_PRESS],
    };
    conn.xinput_xi_select_events(root, &[keys])?.check()?;
    let escape_keys = || -> Result<Vec<u32>, Box<dyn std::error::Error>> {
        let first = conn.setup().min_keycode;
        let count = conn.setup().max_keycode - first + 1;
        let map = conn.get_keyboard_mapping(first, count)?.reply()?;
        let per_key = usize::from(map.keysyms_per_keycode).max(1);
        Ok(map
            .keysyms
            .chunks(per_key)
            .zip(u32::from(first)..)
            .filter(|(symbols, _)| symbols.first() == Some(&XK_ESCAPE))
            .map(|(_, code)| code)
            .collect())
    };
    let mut escape = escape_keys()?;
    if escape.is_empty() {
        return Err("no Escape key".into());
    }
    REACH.store(reach, Ordering::SeqCst);
    let _ = ready.try_send(());
    loop {
        match conn.wait_for_event()? {
            Event::XinputRawKeyPress(key) if escape.contains(&key.detail) => on_escape(),
            Event::MappingNotify(_) => escape = escape_keys()?,
            _ => {}
        }
    }
}

/// `EVIOCGBIT(EV_KEY, 96)`: which keys a device has.
const GET_KEYS: u32 = (2 << 30) | (96 << 16) | (0x45 << 8) | 0x21;

fn open_keyboards(known: &mut Vec<(PathBuf, File)>) {
    known.retain(|(path, _)| path.exists());
    let Ok(devices) = fs::read_dir("/dev/input") else {
        return;
    };
    for path in devices.flatten().map(|d| d.path()) {
        let is_event = path
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("event"));
        if !is_event || known.iter().any(|(p, _)| *p == path) {
            continue;
        }
        let Ok(device) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
        else {
            continue;
        };
        let mut keys = [0u8; 96];
        let got = unsafe { libc::ioctl(device.as_raw_fd(), GET_KEYS as _, keys.as_mut_ptr()) };
        if got > 0 && keys[0] & (1 << KEY_ESC) != 0 {
            known.push((path, device));
        }
    }
}

/// Returns only when there is no keyboard that may be read.
fn read_keyboards(on_escape: fn(), ready: &SyncSender<()>) {
    let mut keyboards = Vec::new();
    loop {
        // Also those plugged in later.
        open_keyboards(&mut keyboards);
        if keyboards.is_empty() {
            return;
        }
        REACH.store(EVERYWHERE, Ordering::SeqCst);
        let _ = ready.try_send(());
        let mut waiting: Vec<libc::pollfd> = keyboards
            .iter()
            .map(|(_, device)| libc::pollfd {
                fd: device.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        unsafe {
            libc::poll(waiting.as_mut_ptr(), waiting.len() as libc::nfds_t, 3_000);
        }
        let mut gone = Vec::new();
        for (i, slot) in waiting.iter().enumerate() {
            if slot.revents & libc::POLLIN != 0 {
                for _ in 0..escapes_in(&keyboards[i].1) {
                    on_escape();
                }
            } else if slot.revents != 0 {
                gone.push(i);
            }
        }
        for i in gone.into_iter().rev() {
            keyboards.remove(i);
        }
    }
}

/// How many times Escape was pressed, or repeated while held.
fn escapes_in(device: &File) -> usize {
    let mut found = 0;
    loop {
        let mut events: [libc::input_event; 32] = unsafe { std::mem::zeroed() };
        let got = unsafe {
            libc::read(
                device.as_raw_fd(),
                events.as_mut_ptr().cast(),
                size_of_val(&events),
            )
        };
        let Ok(got) = usize::try_from(got) else {
            return found;
        };
        let count = got / size_of::<libc::input_event>();
        if count == 0 {
            return found;
        }
        found += events[..count]
            .iter()
            .filter(|e| e.type_ == EV_KEY && e.code == KEY_ESC && e.value != 0)
            .count();
    }
}
