//! Real servers on the real desktop: what they put on the screen is looked at from outside, as the
//! user would. They share a board of their own, apart from the sessions that the user may have
//! open, and keep their state in a temporary folder.
#![cfg(windows)]

use std::ffi::c_void;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
#[derive(Default)]
struct MemoryCounters {
    size: u32,
    page_faults: u32,
    peak_working_set: usize,
    working_set: usize,
    others: [usize; 6],
}

type EnumProc = unsafe extern "system" fn(*mut c_void, isize) -> i32;

#[link(name = "user32")]
unsafe extern "system" {
    fn EnumWindows(each: EnumProc, param: isize) -> i32;
    fn GetWindowThreadProcessId(hwnd: *mut c_void, pid: *mut u32) -> u32;
    fn GetClassNameW(hwnd: *mut c_void, name: *mut u16, most: i32) -> i32;
    fn GetWindowRect(hwnd: *mut c_void, rect: *mut Rect) -> i32;
    fn IsWindowVisible(hwnd: *mut c_void) -> i32;
    fn SetProcessDpiAwarenessContext(context: isize) -> i32;
    fn GetWindowDisplayAffinity(hwnd: *mut c_void, affinity: *mut u32) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
    fn GetProcessTimes(
        process: *mut c_void,
        created: *mut u64,
        ended: *mut u64,
        kernel: *mut u64,
        user: *mut u64,
    ) -> i32;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn K32GetProcessMemoryInfo(process: *mut c_void, info: *mut MemoryCounters, size: u32) -> i32;
}

#[derive(Debug, Clone)]
struct Window {
    pid: u32,
    class: String,
    rect: Rect,
    /// What the window lets others see of it in a capture.
    affinity: u32,
}

unsafe extern "system" fn note(hwnd: *mut c_void, param: isize) -> i32 {
    unsafe {
        if IsWindowVisible(hwnd) != 0 {
            let mut name = [0u16; 64];
            let len = GetClassNameW(hwnd, name.as_mut_ptr(), 64).max(0) as usize;
            let class = String::from_utf16_lossy(&name[..len]);
            if class.starts_with("TCA_") {
                let (mut pid, mut rect, mut affinity) = (0, Rect::default(), 0);
                GetWindowThreadProcessId(hwnd, &mut pid);
                GetWindowRect(hwnd, &mut rect);
                GetWindowDisplayAffinity(hwnd, &mut affinity);
                (*(param as *mut Vec<Window>)).push(Window {
                    pid,
                    class,
                    rect,
                    affinity,
                });
            }
        }
    }
    1
}

/// Windows of these processes that can be seen now.
fn windows_of(pids: &[u32]) -> Vec<Window> {
    let mut found: Vec<Window> = Vec::new();
    unsafe {
        EnumWindows(note, &raw mut found as isize);
    }
    found.retain(|w| pids.contains(&w.pid));
    found
}

/// Physical memory in use, in MB.
fn resident_mb(pid: u32) -> f64 {
    let mut info = MemoryCounters {
        size: size_of::<MemoryCounters>() as u32,
        ..MemoryCounters::default()
    };
    unsafe {
        let process = OpenProcess(0x1000, 0, pid);
        assert!(!process.is_null());
        assert_ne!(K32GetProcessMemoryInfo(process, &mut info, info.size), 0);
        CloseHandle(process);
    }
    info.working_set as f64 / 1_048_576.0
}

/// Processor time used since it began, in ms.
fn cpu_ms(pid: u32) -> f64 {
    let (mut created, mut ended, mut kernel, mut user) = (0, 0, 0, 0);
    unsafe {
        let process = OpenProcess(0x1000, 0, pid);
        assert!(!process.is_null());
        let done = GetProcessTimes(process, &mut created, &mut ended, &mut kernel, &mut user);
        assert_ne!(done, 0);
        CloseHandle(process);
    }
    (kernel + user) as f64 / 10_000.0
}

struct Server {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<std::process::ChildStdout>,
    next_id: u64,
}

impl Server {
    fn start(client: &str, board: &str, state: &Path) -> Self {
        let mut server = Self::launch(
            Path::new(env!("CARGO_BIN_EXE_totalcontrollerai")),
            board,
            state,
        );
        server.greet(client);
        server
    }

    fn launch(exe: &Path, board: &str, state: &Path) -> Self {
        let mut child = Command::new(exe)
            .arg("mcp")
            .env("TOTALCONTROLLER_ORB_BOARD", board)
            .env("TOTALCONTROLLER_STATE_DIR", state)
            // What the user has copied is not of the tests.
            .env("TOTALCONTROLLER_CLIPBOARD", "off")
            .env_remove("TOTALCONTROLLER_AGENT_NAME")
            .env_remove("TOTALCONTROLLER_ORB")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("the server starts");
        let input = child.stdin.take();
        let output = BufReader::new(child.stdout.take().expect("stdout"));
        Self {
            child,
            input,
            output,
            next_id: 1,
        }
    }

    fn greet(&mut self, client: &str) {
        let hello = json!({ "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": { "name": client, "version": "1.0" } });
        let reply = self.ask("initialize", &hello);
        assert!(reply["result"]["serverInfo"]["name"].is_string(), "{reply}");
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn ask(&mut self, method: &str, params: &Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let input = self.input.as_mut().expect("open");
        writeln!(input, "{message}").expect("write");
        input.flush().expect("flush");
        loop {
            let mut line = String::new();
            assert_ne!(
                self.output.read_line(&mut line).expect("read"),
                0,
                "it closed"
            );
            let reply: Value = serde_json::from_str(&line).expect("json");
            if reply["id"] == id {
                return reply;
            }
        }
    }

    /// Reads a file, and says how the AI is in the same call when there is something to say.
    fn read_file(&mut self, ws: &Path, file: &str, orb: Option<&str>) {
        let mut args = json!({ "ws": ws, "target": file, "mode": "read" });
        if let Some(orb) = orb {
            args["orb"] = json!(orb);
        }
        let reply = self.ask(
            "tools/call",
            &json!({ "name": "tca_code_map", "arguments": args }),
        );
        assert_eq!(reply["result"]["isError"], false, "{reply}");
    }

    /// Closes it as its client would.
    fn close(mut self) {
        drop(self.input.take());
        let _ = self.child.wait();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn eventually<T>(what: &str, check: impl FnMut() -> Option<T>) -> T {
    within(Duration::from_secs(8), what, check)
}

fn within<T>(limit: Duration, what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let started = Instant::now();
    loop {
        if let Some(found) = check() {
            return found;
        }
        assert!(started.elapsed() < limit, "{what}");
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn of(windows: &[Window], class: &str) -> Vec<Rect> {
    windows
        .iter()
        .filter(|w| w.class == class)
        .map(|w| w.rect)
        .collect()
}

fn workspace(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("{name}_{}", std::process::id()));
    std::fs::create_dir_all(root.join("repo")).expect("folder");
    std::fs::write(root.join("repo/auth.rs"), "pub fn login() {}\n").expect("file");
    std::fs::write(root.join("repo/session.rs"), "pub fn open() {}\n").expect("file");
    root
}

#[test]
fn two_sessions_share_one_orb_that_no_capture_sees_and_that_rests_for_free() {
    unsafe {
        // Real pixels, as the servers use.
        SetProcessDpiAwarenessContext(-4);
    }
    let root = workspace("shared_orb");
    let (ws, state) = (root.join("repo"), root.join("state"));
    let board = format!("test{}", std::process::id());
    let mut one = Server::start("claude-ai", &board, &state);
    let mut other = Server::start("codex-mcp-client", &board, &state);
    let pids = [one.pid(), other.pid()];
    assert!(
        windows_of(&pids).is_empty(),
        "nothing before the first call"
    );

    // Both work for a while, as in a real session: one short call after another.
    let started = Instant::now();
    let (mut looks, mut labels, mut heaviest) = (0, 0, 0.0_f64);
    let mut last = Vec::new();
    one.read_file(&ws, "auth.rs", Some("eureka:orbit:Lo tengo"));
    while started.elapsed() < Duration::from_secs(5) {
        one.read_file(&ws, "auth.rs", None);
        other.read_file(&ws, "session.rs", None);
        std::thread::sleep(Duration::from_millis(60));
        let seen = windows_of(&pids);
        if of(&seen, "TCA_OrbWnd").is_empty() {
            assert!(started.elapsed() < Duration::from_secs(3), "{seen:?}");
            continue;
        }
        looks += 1;
        assert_eq!(of(&seen, "TCA_OrbWnd").len(), 1, "one figure: {seen:?}");
        assert!(seen.iter().all(|w| w.pid == seen[0].pid), "one draws");
        assert!(seen.iter().all(|w| w.affinity == 0x11), "{seen:?}");
        labels += usize::from(seen.len() == 2);
        heaviest = heaviest.max(resident_mb(seen[0].pid));
        last = seen;
    }
    println!("{looks} looks, {labels} with its label, {heaviest:.1} MB at most while it draws");
    assert!(looks > 20 && labels > 10, "{looks} {labels}");
    assert!(heaviest > 0.5 && heaviest < 24.0, "{heaviest:.1} MB");

    // It rests for some seconds, and then there is nothing at all: no window, no frames.
    let host = last[0].pid;
    within(
        Duration::from_secs(20),
        "nothing is left on the screen",
        || windows_of(&pids).is_empty().then_some(()),
    );
    std::thread::sleep(Duration::from_millis(1_500));
    let before = cpu_ms(host);
    std::thread::sleep(Duration::from_secs(5));
    let used = cpu_ms(host) - before;
    let resident = resident_mb(host);
    println!("hidden: {used:.1} ms of processor in 5 s, {resident:.2} MB");
    assert!(used < 16.0, "{used} ms in 5 s with nothing to do");
    assert!(resident < 6.0, "{resident:.1} MB with nothing to do");

    // The one that draws leaves: the other goes on with the Orb.
    let (gone, mut stays) = if host == one.pid() {
        (one, other)
    } else {
        (other, one)
    };
    gone.close();
    stays.read_file(&ws, "auth.rs", None);
    eventually("the other one draws", || {
        (of(&windows_of(&[stays.pid()]), "TCA_OrbWnd").len() == 1).then_some(())
    });
    stays.close();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_newer_binary_takes_over_the_drawing_and_the_old_server_still_answers() {
    let root = workspace("newer_binary");
    let (ws, state) = (root.join("repo"), root.join("state"));
    let board = format!("newer{}", std::process::id());
    let newer = root.join("totalcontrollerai.exe");
    std::fs::copy(env!("CARGO_BIN_EXE_totalcontrollerai"), &newer).expect("copy");
    let file = std::fs::File::options()
        .write(true)
        .open(&newer)
        .expect("open");
    file.set_modified(std::time::SystemTime::now())
        .expect("date");
    drop(file);

    let mut old = Server::start("claude-ai", &board, &state);
    old.read_file(&ws, "auth.rs", None);
    eventually("the old one draws", || {
        (!windows_of(&[old.pid()]).is_empty()).then_some(())
    });
    std::thread::sleep(Duration::from_millis(500));

    let mut new = Server::launch(&newer, &board, &state);
    // Awake and waiting, so that what is measured is only the relief.
    std::thread::sleep(Duration::from_millis(700));
    assert!(
        !windows_of(&[old.pid()]).is_empty(),
        "until the new one greets"
    );
    let started = Instant::now();
    new.greet("codex-mcp-client");
    eventually("the old one leaves the screen", || {
        windows_of(&[old.pid()]).is_empty().then_some(())
    });
    let took = started.elapsed();
    println!("the old binary left the screen in {} ms", took.as_millis());
    assert!(took < Duration::from_millis(250), "{took:?}");

    // Who uses the old server keeps its tools, and its Orb is drawn by the new one.
    old.read_file(&ws, "session.rs", None);
    new.read_file(&ws, "auth.rs", None);
    eventually("the new one draws", || {
        let orbs = of(&windows_of(&[new.pid()]), "TCA_OrbWnd").len();
        (orbs == 1).then_some(())
    });
    assert!(windows_of(&[old.pid()]).is_empty());
    new.close();
    old.close();
    let _ = std::fs::remove_dir_all(root);
}
