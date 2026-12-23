use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};

#[cfg(windows)]
use std::sync::OnceLock;
#[cfg(windows)]
use std::thread;

#[cfg(windows)]
use windows::Win32::Foundation::{LPARAM, LRESULT, POINT, WPARAM};
#[cfg(windows)]
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetCursorPos, GetMessageW, HHOOK, KBDLLHOOKSTRUCT, MSG,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_KEYDOWN,
    WM_SYSKEYDOWN,
};

#[cfg(any(windows, target_os = "linux"))]
const DOUBLE_ESC_WINDOW_MS: u64 = 800;
const MOUSE_OPPOSITION_THRESHOLD_PX: i32 = 45;

use crate::actions::DesktopMode;

static CURRENT_GEN: AtomicU64 = AtomicU64::new(0);
static ABORTED_GEN: AtomicU64 = AtomicU64::new(0);
static LAST_ESC_MS: AtomicU64 = AtomicU64::new(0);
#[cfg(windows)]
static WATCHDOG_STARTED: OnceLock<()> = OnceLock::new();

/// Pure, unit-testable state machine for detecting two Escape presses within 800 ms.
#[derive(Debug, Default)]
pub struct DoubleEscDetector {
    last_press_ms: Option<u64>,
    window_ms: u64,
}

impl DoubleEscDetector {
    pub fn new(window_ms: u64) -> Self {
        Self {
            last_press_ms: None,
            window_ms,
        }
    }

    pub fn on_escape_ms(&mut self, now_ms: u64) -> bool {
        if let Some(prev) = self.last_press_ms
            && now_ms.saturating_sub(prev) <= self.window_ms
        {
            self.last_press_ms = None;
            return true;
        }
        self.last_press_ms = Some(now_ms);
        false
    }
}

/// Pure, unit-testable cursor opposition detector (Freefall human mouse override).
pub fn cursor_opposed(
    anchor_x: i32,
    anchor_y: i32,
    cur_x: i32,
    cur_y: i32,
    threshold_px: i32,
) -> bool {
    let dx = (cur_x - anchor_x).abs();
    let dy = (cur_y - anchor_y).abs();
    dx > threshold_px || dy > threshold_px
}

#[cfg(windows)]
fn read_physical_cursor() -> Option<(i32, i32)> {
    let mut pt = POINT::default();
    if unsafe { GetCursorPos(&mut pt) }.is_ok() {
        Some((pt.x, pt.y))
    } else {
        None
    }
}

#[cfg(not(windows))]
fn read_physical_cursor() -> Option<(i32, i32)> {
    let xdo = exo_core::config::find_tool_binary(&[], &["xdotool"])?;
    let out = std::process::Command::new(xdo)
        .args(["getmouselocation", "--shell"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut x = None;
    let mut y = None;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("X=") {
            x = v.trim().parse::<i32>().ok();
        } else if let Some(v) = line.strip_prefix("Y=") {
            y = v.trim().parse::<i32>().ok();
        }
    }
    Some((x?, y?))
}

/// Escape was pressed: the second time in a row stops the action in progress.
#[cfg(any(windows, target_os = "linux"))]
fn on_escape() {
    let now = crate::orb_state::now_ms();
    let prev = LAST_ESC_MS.swap(now, Ordering::SeqCst);
    if prev > 0 && now.saturating_sub(prev) <= DOUBLE_ESC_WINDOW_MS {
        let active_gen = CURRENT_GEN.load(Ordering::SeqCst);
        if active_gen > 0 {
            ABORTED_GEN.store(active_gen, Ordering::SeqCst);
            crate::overlay::orb_set_state(crate::overlay::OrbState::Alert, None);
        }
    }
}

/// What the user should know when `Esc×2` cannot stop everything on this computer.
pub fn stop_key_problem() -> Option<&'static str> {
    #[cfg(target_os = "linux")]
    {
        crate::esc_linux::problem()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg(windows)]
unsafe extern "system" fn low_level_keyboard_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if code >= 0 && (wparam.0 as u32 == WM_KEYDOWN || wparam.0 as u32 == WM_SYSKEYDOWN) {
            let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            if kb.vkCode == u32::from(VK_ESCAPE.0) {
                on_escape();
            }
        }
        CallNextHookEx(Some(HHOOK::default()), code, wparam, lparam)
    }
}

#[cfg(windows)]
fn ensure_persistent_esc_watchdog() {
    WATCHDOG_STARTED.get_or_init(|| {
        let _ = thread::Builder::new()
            .name("exo-esc-watchdog".to_string())
            .spawn(|| unsafe {
                let Ok(hook) =
                    SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), None, 0)
                else {
                    return;
                };
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                let _ = UnhookWindowsHookEx(hook);
            });
    });
}

#[cfg(target_os = "linux")]
fn ensure_persistent_esc_watchdog() {
    crate::esc_linux::start(on_escape);
}

#[cfg(not(any(windows, target_os = "linux")))]
fn ensure_persistent_esc_watchdog() {}

/// Race-free persistent Desktop Safety Watchdog combining:
/// 1. Global `Esc×2` (`< 800 ms`) hardware interrupt (keyboard hook on Windows, XInput2 or evdev on Linux).
/// 2. Physical Mouse-Opposition Tripwire (`> 45 px` human cursor movement aborts active `Drive` stream).
pub struct KillSwitch {
    generation: u64,
    local_aborted: Arc<AtomicBool>,
    track_mouse: bool,
    anchor_x: AtomicI32,
    anchor_y: AtomicI32,
    has_anchor: AtomicBool,
}

impl KillSwitch {
    /// The switch each mode needs. Every mode that touches the desktop can be aborted.
    pub fn for_mode(mode: DesktopMode) -> Self {
        match mode {
            DesktopMode::Drive => Self::spawn_esc_listener(),
            DesktopMode::Background => Self::spawn_background_listener(),
            DesktopMode::DryRun | DesktopMode::Guide => Self::new_inactive(),
        }
    }

    pub fn new_inactive() -> Self {
        Self {
            generation: 0,
            local_aborted: Arc::new(AtomicBool::new(false)),
            track_mouse: false,
            anchor_x: AtomicI32::new(0),
            anchor_y: AtomicI32::new(0),
            has_anchor: AtomicBool::new(false),
        }
    }

    /// Watches the mouse too: for actions that take over the cursor or the keyboard.
    pub fn spawn_esc_listener() -> Self {
        Self::listen(true)
    }

    /// Only `Esc×2`: the user keeps working with the mouse while a background action runs.
    pub fn spawn_background_listener() -> Self {
        Self::listen(false)
    }

    fn listen(track_mouse: bool) -> Self {
        ensure_persistent_esc_watchdog();
        LAST_ESC_MS.store(0, Ordering::SeqCst);
        let generation = CURRENT_GEN.fetch_add(1, Ordering::SeqCst) + 1;
        let ks = Self {
            generation,
            local_aborted: Arc::new(AtomicBool::new(false)),
            track_mouse,
            anchor_x: AtomicI32::new(0),
            anchor_y: AtomicI32::new(0),
            has_anchor: AtomicBool::new(false),
        };
        if track_mouse && let Some((cx, cy)) = read_physical_cursor() {
            ks.update_cursor_anchor(cx, cy);
        }
        ks
    }

    pub fn update_cursor_anchor(&self, x: i32, y: i32) {
        self.anchor_x.store(x, Ordering::SeqCst);
        self.anchor_y.store(y, Ordering::SeqCst);
        self.has_anchor.store(true, Ordering::SeqCst);
    }

    pub fn is_aborted(&self) -> bool {
        if self.local_aborted.load(Ordering::SeqCst) || exo_core::task::is_cancelled() {
            return true;
        }
        if self.generation > 0 && ABORTED_GEN.load(Ordering::SeqCst) >= self.generation {
            return true;
        }
        if self.track_mouse
            && self.has_anchor.load(Ordering::SeqCst)
            && let Some((cx, cy)) = read_physical_cursor()
        {
            let ax = self.anchor_x.load(Ordering::SeqCst);
            let ay = self.anchor_y.load(Ordering::SeqCst);
            if cursor_opposed(ax, ay, cx, cy, MOUSE_OPPOSITION_THRESHOLD_PX) {
                self.local_aborted.store(true, Ordering::SeqCst);
                crate::overlay::orb_set_state(crate::overlay::OrbState::Alert, None);
                return true;
            }
        }
        false
    }

    pub fn trigger_abort(&self) {
        self.local_aborted.store(true, Ordering::SeqCst);
        if self.generation > 0 {
            ABORTED_GEN.store(self.generation, Ordering::SeqCst);
        }
        crate::overlay::orb_set_state(crate::overlay::OrbState::Alert, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_actions_abort_on_double_esc_but_not_on_mouse_movement() {
        let ks = KillSwitch::for_mode(DesktopMode::Background);
        assert!(ks.generation > 0, "Esc x2 must reach background actions");
        assert!(!ks.track_mouse && !ks.is_aborted());
        // What the keyboard hook does on the second Esc.
        ABORTED_GEN.store(ks.generation, Ordering::SeqCst);
        assert!(ks.is_aborted());
        assert_eq!(KillSwitch::for_mode(DesktopMode::DryRun).generation, 0);
    }
}
