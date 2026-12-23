//! Tests that need an X server and nothing else on it:
//! `xvfb-run -a -s "-screen 0 1280x800x24" cargo test -p exo-desktop -- --ignored --test-threads=1`

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use exo_core::task::{Phase, TaskEvent};
use x11rb::connection::Connection;
use x11rb::protocol::shape::{ConnectionExt as _, SK};
use x11rb::protocol::xproto::{
    ConnectionExt as _, ImageFormat, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, MapState,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

use crate::actions::DesktopMode;
use crate::killswitch::{KillSwitch, stop_key_problem};
use crate::orb_state::Session;
use crate::orb_window;
use crate::overlay_sdf::OrbState;

const WIDTH: usize = 1280;
const HEIGHT: usize = 800;

fn screen() -> (RustConnection, u32) {
    let (conn, number) = x11rb::connect(None).expect("an X server");
    let root = conn.setup().roots[number].root;
    (conn, root)
}

/// Pixels that are not black, and the picture itself in BGRX.
fn lit(conn: &RustConnection, root: u32) -> (usize, Vec<u8>) {
    let picture = conn
        .get_image(
            ImageFormat::Z_PIXMAP,
            root,
            0,
            0,
            WIDTH as u16,
            HEIGHT as u16,
            u32::MAX,
        )
        .expect("get_image")
        .reply()
        .expect("image")
        .data;
    let count = picture
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[..3].iter().any(|c| *c > 40))
        .count();
    (count, picture)
}

fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let started = Instant::now();
    while !check() {
        assert!(started.elapsed() < Duration::from_secs(5), "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn save(picture: &[u8]) {
    let Some(path) = std::env::var_os("ORB_PICTURE") else {
        return;
    };
    let image = xcap::image::RgbImage::from_fn(560, 260, |x, y| {
        let (x, y) = (WIDTH - 560 + x as usize, HEIGHT - 260 + y as usize);
        let p = &picture[(y * WIDTH + x) * 4..][..3];
        xcap::image::Rgb([p[2], p[1], p[0]])
    });
    image.save(path).expect("save");
}

#[test]
#[ignore = "needs an X server"]
fn the_orb_is_seen_lets_the_mouse_through_and_leaves_the_screenshots() {
    static SHUTDOWN: AtomicBool = AtomicBool::new(false);
    let (conn, root) = screen();
    let (before, _) = lit(&conn, root);
    let session = Session::new(orb_window::claim_slot());
    orb_window::start(&SHUTDOWN);

    let id = session.begin(OrbState::Compiling, None);
    session.report(&TaskEvent {
        phase: Phase::Test,
        label: "Tests 18/41".to_string(),
        progress: Some((18, 41)),
    });
    orb_window::wake();
    let started = Instant::now();
    eventually("the Orb appears", || lit(&conn, root).0 > before + 1_500);
    println!("visible after {} ms", started.elapsed().as_millis());
    std::thread::sleep(Duration::from_millis(900));
    let (seen, picture) = lit(&conn, root);
    save(&picture);
    // The label is to the left of the sphere, which is at the lower right corner.
    let label = (WIDTH - 400..WIDTH - 180)
        .flat_map(|x| (600..HEIGHT).map(move |y| (x, y)))
        .filter(|(x, y)| picture[(y * WIDTH + x) * 4] > 200)
        .count();
    assert!(seen > 2_500 && label > 60, "lit {seen}, letters {label}");

    let windows = conn.query_tree(root).expect("tree").reply().expect("tree");
    let mapped: Vec<u32> = windows
        .children
        .into_iter()
        .filter(|w| {
            conn.get_window_attributes(*w)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|a| a.map_state == MapState::VIEWABLE)
        })
        .collect();
    assert_eq!(mapped.len(), 2, "sphere and label");
    for window in mapped {
        let input = conn
            .shape_get_rectangles(window, SK::INPUT)
            .expect("shape")
            .reply()
            .expect("shape");
        assert!(input.rectangles.is_empty(), "the mouse goes through");
    }

    let unseen = orb_window::hide_for(3_000).expect("board");
    assert!(lit(&conn, root).0 <= before, "out of the screenshot");
    drop(unseen);
    eventually("the Orb comes back", || lit(&conn, root).0 > before + 1_500);

    session.finish(id, OrbState::Done, "Listo", 100);
    orb_window::wake();
    SHUTDOWN.store(true, Ordering::Release);
    session.close();
    orb_window::wake();
    eventually("the Orb leaves", || lit(&conn, root).0 <= before);
}

#[test]
#[ignore = "needs an X server"]
fn two_quick_escapes_stop_a_background_action_and_one_does_not() {
    let (conn, root) = screen();
    let setup = conn.setup();
    let map = conn
        .get_keyboard_mapping(setup.min_keycode, setup.max_keycode - setup.min_keycode + 1)
        .expect("map")
        .reply()
        .expect("map");
    let place = map
        .keysyms
        .chunks(map.keysyms_per_keycode.into())
        .position(|k| k[0] == 0xFF1B)
        .expect("Escape");
    let escape = setup.min_keycode + place as u8;
    let press = || {
        for kind in [KEY_PRESS_EVENT, KEY_RELEASE_EVENT] {
            conn.xtest_fake_input(kind, escape, 0, root, 0, 0, 0)
                .expect("key")
                .check()
                .expect("key");
        }
    };

    let action = KillSwitch::for_mode(DesktopMode::Background);
    assert_eq!(stop_key_problem(), None);
    press();
    std::thread::sleep(Duration::from_millis(900));
    press();
    std::thread::sleep(Duration::from_millis(200));
    assert!(!action.is_aborted(), "too far apart");
    press();
    eventually("the action stops", || action.is_aborted());
    let next = KillSwitch::for_mode(DesktopMode::Background);
    assert!(!next.is_aborted(), "the next action starts clean");
}

/// A keyboard made with `uinput`, as real for the system as one that is plugged in.
struct Keyboard(std::fs::File);

impl Keyboard {
    fn plug_in() -> Self {
        use std::os::fd::AsRawFd;
        const SET_EVENT: u32 = 0x4004_5564;
        const SET_KEY: u32 = 0x4004_5565;
        const SETUP: u32 = 0x405C_5503;
        const CREATE: u32 = 0x5501;
        let device = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/uinput")
            .expect("uinput");
        let fd = device.as_raw_fd();
        let mut setup = [0u8; 92];
        setup[8..12].copy_from_slice(b"test");
        unsafe {
            assert_eq!(libc::ioctl(fd, SET_EVENT as _, 1), 0);
            assert_eq!(libc::ioctl(fd, SET_KEY as _, 1), 0);
            assert_eq!(libc::ioctl(fd, SETUP as _, setup.as_ptr()), 0);
            assert_eq!(libc::ioctl(fd, CREATE as _), 0);
        }
        std::thread::sleep(Duration::from_millis(500));
        Self(device)
    }

    fn escape(&self) {
        use std::io::Write;
        for (kind, code, value) in [(1u16, 1u16, 1i32), (0, 0, 0), (1, 1, 0), (0, 0, 0)] {
            let mut event = [0u8; size_of::<libc::input_event>()];
            let at = event.len() - 8;
            event[at..at + 2].copy_from_slice(&kind.to_ne_bytes());
            event[at + 2..at + 4].copy_from_slice(&code.to_ne_bytes());
            event[at + 4..].copy_from_slice(&value.to_ne_bytes());
            (&self.0).write_all(&event).expect("key");
        }
    }
}

#[test]
#[ignore = "needs WAYLAND_DISPLAY, /dev/uinput and /dev/input, in a process of its own"]
fn on_wayland_two_quick_escapes_are_read_from_the_keyboard() {
    assert!(std::env::var_os("WAYLAND_DISPLAY").is_some());
    let keyboard = Keyboard::plug_in();
    let action = KillSwitch::for_mode(DesktopMode::Background);
    assert_eq!(stop_key_problem(), None);
    keyboard.escape();
    std::thread::sleep(Duration::from_millis(900));
    keyboard.escape();
    std::thread::sleep(Duration::from_millis(200));
    assert!(!action.is_aborted(), "too far apart");
    keyboard.escape();
    eventually("the action stops", || action.is_aborted());
}

#[test]
#[ignore = "needs WAYLAND_DISPLAY and no permission to read the keyboard, in a process of its own"]
fn on_wayland_without_permission_it_says_so() {
    let _action = KillSwitch::for_mode(DesktopMode::Background);
    assert!(stop_key_problem().is_some());
}
