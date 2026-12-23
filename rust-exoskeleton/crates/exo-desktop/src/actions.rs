#[cfg(windows)]
use std::ffi::c_void;
#[cfg(not(windows))]
use std::io::Write;
use std::process::Command;
#[cfg(not(windows))]
use std::process::Stdio;
#[cfg(windows)]
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

use exo_core::governance::verify_intent_digest;
use exo_core::{ExoError, Result};
use serde::{Deserialize, Serialize};
#[cfg(windows)]
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT, SendInput,
    VIRTUAL_KEY, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_F2, VK_F3,
    VK_F4, VK_F5, VK_F6, VK_F7, VK_F8, VK_F9, VK_F10, VK_F11, VK_F12, VK_HOME, VK_LEFT, VK_LWIN,
    VK_MENU, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};

use crate::capture::{
    capture_raw_frame, fast_screen_dhash_probe, stitch_2x2_contact_grid_jpeg,
    trim_working_set_if_windows, wait_for_visual_settle,
};
#[cfg(windows)]
use crate::dpi_win32::virtual_screen_bounds;
use crate::dpi_win32::{
    VirtualScreen, active_normalized_bounds, find_window, focus_window_by_hwnd, init_dpi_awareness,
    manage_window, normalize_coord,
};
use crate::killswitch::KillSwitch;
use crate::ocr::{find_ocr_text_target, lookup_cached_ocr_target, wait_for_ocr_text};
use crate::overlay::{OrbState, flash_guide_halo, orb_pulse_impact, orb_pulse_work};
use crate::platform::current_backend;
use crate::uia::{execute_uia_pattern_on_ref, lookup_cached_uia_target};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DesktopMode {
    DryRun,
    Background,
    Drive,
    Guide,
}

impl DesktopMode {
    pub fn parse(raw: Option<&str>) -> Result<Self> {
        match raw
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            None | Some("dry-run" | "dry_run") => Ok(Self::DryRun),
            Some("background" | "bg") => Ok(Self::Background),
            Some("drive" | "live") => Ok(Self::Drive),
            Some("guide") => Ok(Self::Guide),
            Some(other) => Err(ExoError::InvalidInput(format!(
                "Invalid desktop mode '{other}'. Use: dry-run, background, drive, guide"
            ))),
        }
    }
}

/// Platform-independent hotkey token parsed from strings like `"ctrl+shift+k"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyKey {
    Ctrl,
    Alt,
    Shift,
    Super,
    Enter,
    Tab,
    Escape,
    Space,
    Backspace,
    Delete,
    Home,
    End,
    PageUp,
    PageDown,
    Up,
    Down,
    Left,
    Right,
    F(u8),
    AlphaNum(u8),
}

impl HotkeyKey {
    #[cfg(windows)]
    fn to_virtual_key(self) -> VIRTUAL_KEY {
        match self {
            Self::Ctrl => VK_CONTROL,
            Self::Alt => VK_MENU,
            Self::Shift => VK_SHIFT,
            Self::Super => VK_LWIN,
            Self::Enter => VK_RETURN,
            Self::Tab => VK_TAB,
            Self::Escape => VK_ESCAPE,
            Self::Space => VK_SPACE,
            Self::Backspace => VK_BACK,
            Self::Delete => VK_DELETE,
            Self::Home => VK_HOME,
            Self::End => VK_END,
            Self::PageUp => VK_PRIOR,
            Self::PageDown => VK_NEXT,
            Self::Up => VK_UP,
            Self::Down => VK_DOWN,
            Self::Left => VK_LEFT,
            Self::Right => VK_RIGHT,
            Self::F(1) => VK_F1,
            Self::F(2) => VK_F2,
            Self::F(3) => VK_F3,
            Self::F(4) => VK_F4,
            Self::F(5) => VK_F5,
            Self::F(6) => VK_F6,
            Self::F(7) => VK_F7,
            Self::F(8) => VK_F8,
            Self::F(9) => VK_F9,
            Self::F(10) => VK_F10,
            Self::F(11) => VK_F11,
            Self::F(_) => VK_F12,
            Self::AlphaNum(b) => VIRTUAL_KEY(u16::from(b)),
        }
    }

    pub fn to_xdotool_name(self) -> String {
        match self {
            Self::Ctrl => "ctrl".to_string(),
            Self::Alt => "alt".to_string(),
            Self::Shift => "shift".to_string(),
            Self::Super => "super".to_string(),
            Self::Enter => "Return".to_string(),
            Self::Tab => "Tab".to_string(),
            Self::Escape => "Escape".to_string(),
            Self::Space => "space".to_string(),
            Self::Backspace => "BackSpace".to_string(),
            Self::Delete => "Delete".to_string(),
            Self::Home => "Home".to_string(),
            Self::End => "End".to_string(),
            Self::PageUp => "Page_Up".to_string(),
            Self::PageDown => "Page_Down".to_string(),
            Self::Up => "Up".to_string(),
            Self::Down => "Down".to_string(),
            Self::Left => "Left".to_string(),
            Self::Right => "Right".to_string(),
            Self::F(n) => format!("F{n}"),
            Self::AlphaNum(b) => (b.to_ascii_lowercase() as char).to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
pub enum DesktopAction {
    Focus {
        title: String,
    },
    Open {
        target: String,
    },
    Click {
        x: i32,
        y: i32,
        #[serde(default = "default_left_button")]
        button: String,
        #[serde(default)]
        normalized: bool,
    },
    DoubleClick {
        x: i32,
        y: i32,
        #[serde(default = "default_left_button")]
        button: String,
        #[serde(default)]
        normalized: bool,
    },
    Scroll {
        #[serde(default)]
        x: Option<i32>,
        #[serde(default)]
        y: Option<i32>,
        #[serde(default)]
        dx: i32,
        #[serde(default)]
        dy: i32,
        #[serde(default)]
        normalized: bool,
    },
    Drag {
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
        #[serde(default = "default_left_button")]
        button: String,
        #[serde(default)]
        normalized: bool,
        #[serde(default = "default_drag_ms")]
        duration_ms: u64,
    },
    Wait {
        ms: u64,
    },
    /// Freefall Event-Driven DXGI/xcap `dHash` settle wait (avoids blind sleeps & premature clicks)
    WaitChange {
        #[serde(default = "default_wait_change_ms")]
        max_wait_ms: u64,
        #[serde(default = "default_settle_ms")]
        settle_ms: u64,
    },
    /// Freefall Macro-Batching: executes up to 25 desktop steps in 1 MCP turn with live kill-switch checks
    Sequence {
        steps: Vec<DesktopAction>,
    },
    /// `microsoft/UFO²` + Freefall Background COM UIA / AT-SPI2 Pattern invocation on `#e1..#eN`
    UiaPattern {
        target_ref: String,
        op: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<String>,
    },
    /// Triple-Layer Grounding: click exact visible text via Native OCR (`#o1..#oN`)
    ClickText {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_title: Option<String>,
        #[serde(default = "default_left_button")]
        button: String,
        #[serde(default)]
        double_click: bool,
    },
    /// Polls Native OCR until visible text appears (with live kill-switch abort)
    WaitText {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_title: Option<String>,
        #[serde(default = "default_wait_text_ms")]
        max_wait_ms: u64,
    },
    /// Clicks cached `#e1..#eN` (UIA/AT-SPI2) OR `#o1..#oN` (OCR) reference center directly
    ClickRef {
        target_ref: String,
        #[serde(default = "default_left_button")]
        button: String,
        #[serde(default)]
        double_click: bool,
    },
    /// Draws a non-blocking click-through visual halo without injecting mouse/keyboard events
    Highlight {
        x: i32,
        y: i32,
        #[serde(default = "default_highlight_dim")]
        w: i32,
        #[serde(default = "default_highlight_dim")]
        h: i32,
        #[serde(default = "default_highlight_ms")]
        duration_ms: u64,
        #[serde(default)]
        normalized: bool,
    },
    TypeText {
        text: String,
    },
    Hotkey {
        keys: String,
    },
    /// Native OS clipboard read (background-safe, zero-dependency Win32/Wayland/X11).
    ClipboardRead,
    /// Native OS clipboard write (background-safe, <1 ms instant UTF-16 write).
    ClipboardWrite {
        text: String,
    },
    /// Writes `text` directly to OS clipboard and triggers `ctrl+v` in one atomic <15 ms step
    /// (orders of magnitude faster than char-by-char `TypeText` for scripts/paragraphs).
    PasteText {
        text: String,
    },
    /// Native window geometry & state control (`move`, `resize`, `bounds`, `maximize`, `minimize`,
    /// `restore`, `snap-left`, `snap-right`, `snap-top`, `snap-bottom`, `center`).
    WindowManage {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        op: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        x: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        y: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        w: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        h: Option<i32>,
        #[serde(default)]
        normalized: bool,
    },
    /// Multi-angle live viewport orbit/pan sweep + 2×2 studio contact sheet JPEG in 1 single MCP turn.
    SweepCapture {
        #[serde(default)]
        x: Option<i32>,
        #[serde(default)]
        y: Option<i32>,
        #[serde(default = "default_middle_button")]
        button: String,
        #[serde(default = "default_sweep_dx")]
        sweep_dx: i32,
        #[serde(default)]
        sweep_dy: i32,
        #[serde(default = "default_sweep_views")]
        views: usize,
        #[serde(default = "default_sweep_settle_ms")]
        settle_ms: u64,
        #[serde(default)]
        normalized: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_title: Option<String>,
        #[serde(default = "default_sweep_max_width")]
        max_width: u32,
    },
}

fn default_left_button() -> String {
    "left".to_string()
}

fn default_middle_button() -> String {
    "middle".to_string()
}

fn default_sweep_dx() -> i32 {
    160
}

fn default_sweep_views() -> usize {
    4
}

fn default_sweep_settle_ms() -> u64 {
    110
}

fn default_sweep_max_width() -> u32 {
    768
}

fn default_drag_ms() -> u64 {
    240
}

fn default_wait_change_ms() -> u64 {
    2_500
}

fn default_settle_ms() -> u64 {
    120
}

fn default_wait_text_ms() -> u64 {
    4_000
}

fn default_highlight_dim() -> i32 {
    64
}

fn default_highlight_ms() -> u64 {
    900
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GuideOverlayHint {
    pub target_label: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub norm_x: i32,
    pub norm_y: i32,
    pub instruction: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionReport {
    pub ok: bool,
    pub executed: bool,
    pub mode: DesktopMode,
    pub action: DesktopAction,
    pub intent_digest: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guide_hint: Option<GuideOverlayHint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub dispatch_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_response_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inline_mime_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inline_bytes: Option<usize>,
    #[serde(skip)]
    pub inline_base64: Option<String>,
}

/// Converts ByteDance UI-TARS `0..1000` normalized coordinates back into physical virtual-screen pixels.
pub fn denormalize_coord(norm: i32, origin: i32, span: i32) -> i32 {
    let clamped = norm.clamp(0, 1000) as f64;
    origin + ((clamped / 1000.0) * (span.max(1) as f64)).round() as i32
}

pub fn parse_hotkey_tokens(combo: &str) -> Result<Vec<HotkeyKey>> {
    let mut keys = Vec::new();
    for raw in combo.split('+') {
        let tok = raw.trim().to_ascii_lowercase();
        if tok.is_empty() {
            continue;
        }
        let key = match tok.as_str() {
            "ctrl" | "control" => HotkeyKey::Ctrl,
            "alt" | "menu" => HotkeyKey::Alt,
            "shift" => HotkeyKey::Shift,
            "win" | "meta" | "super" => HotkeyKey::Super,
            "enter" | "return" => HotkeyKey::Enter,
            "tab" => HotkeyKey::Tab,
            "esc" | "escape" => HotkeyKey::Escape,
            "space" => HotkeyKey::Space,
            "backspace" | "back" => HotkeyKey::Backspace,
            "delete" | "del" => HotkeyKey::Delete,
            "home" => HotkeyKey::Home,
            "end" => HotkeyKey::End,
            "pageup" | "pgup" => HotkeyKey::PageUp,
            "pagedown" | "pgdn" => HotkeyKey::PageDown,
            "up" => HotkeyKey::Up,
            "down" => HotkeyKey::Down,
            "left" => HotkeyKey::Left,
            "right" => HotkeyKey::Right,
            "f1" => HotkeyKey::F(1),
            "f2" => HotkeyKey::F(2),
            "f3" => HotkeyKey::F(3),
            "f4" => HotkeyKey::F(4),
            "f5" => HotkeyKey::F(5),
            "f6" => HotkeyKey::F(6),
            "f7" => HotkeyKey::F(7),
            "f8" => HotkeyKey::F(8),
            "f9" => HotkeyKey::F(9),
            "f10" => HotkeyKey::F(10),
            "f11" => HotkeyKey::F(11),
            "f12" => HotkeyKey::F(12),
            s if s.len() == 1 => {
                let b = s.as_bytes()[0].to_ascii_uppercase();
                if b.is_ascii_alphanumeric() {
                    HotkeyKey::AlphaNum(b)
                } else {
                    return Err(ExoError::InvalidInput(format!(
                        "Unsupported hotkey token: {raw}"
                    )));
                }
            }
            _ => {
                return Err(ExoError::InvalidInput(format!(
                    "Unsupported hotkey token: {raw}"
                )));
            }
        };
        keys.push(key);
    }
    if keys.is_empty() {
        return Err(ExoError::InvalidInput(
            "Hotkey sequence cannot be empty".to_string(),
        ));
    }
    Ok(keys)
}

#[cfg(windows)]
fn send_inputs(inputs: &[INPUT]) -> Result<()> {
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        return Err(ExoError::InvalidInput(format!(
            "SendInput dispatched {sent}/{} events (blocked by UIPI or desktop lock)",
            inputs.len()
        )));
    }
    Ok(())
}

#[cfg(windows)]
fn abs_virtual_xy(x: i32, y: i32) -> (i32, i32) {
    let vs = virtual_screen_bounds();
    let dx = (((x - vs.x) as f64) * 65535.0 / ((vs.w - 1).max(1) as f64)).round() as i32;
    let dy = (((y - vs.y) as f64) * 65535.0 / ((vs.h - 1).max(1) as f64)).round() as i32;
    (dx, dy)
}

/// Resolves either raw physical pixels or UI-TARS `0..1000` normalized coordinates against `bounds`.
pub fn resolve_xy_in_bounds(x: i32, y: i32, normalized: bool, bounds: VirtualScreen) -> (i32, i32) {
    if normalized {
        (
            denormalize_coord(x, bounds.x, bounds.w),
            denormalize_coord(y, bounds.y, bounds.h),
        )
    } else {
        (x, y)
    }
}

fn resolve_xy(x: i32, y: i32, normalized: bool) -> (i32, i32) {
    resolve_xy_in_bounds(x, y, normalized, active_normalized_bounds())
}

/// Reads plain UTF-8 text from the native OS clipboard (Win32 `CF_UNICODETEXT` or Linux `wl-paste`/`xclip`/`xsel`).
pub fn clipboard_read_text() -> Result<String> {
    #[cfg(windows)]
    {
        const CF_UNICODETEXT: u32 = 13;
        #[link(name = "user32")]
        unsafe extern "system" {
            fn OpenClipboard(hwnd_new_owner: *mut c_void) -> i32;
            fn CloseClipboard() -> i32;
            fn GetClipboardData(uformat: u32) -> *mut c_void;
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GlobalLock(hmem: *mut c_void) -> *mut c_void;
            fn GlobalUnlock(hmem: *mut c_void) -> i32;
        }

        let mut opened = false;
        for _ in 0..5 {
            if unsafe { OpenClipboard(ptr::null_mut()) } != 0 {
                opened = true;
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        if !opened {
            return Err(ExoError::InvalidInput(
                "Could not open Windows clipboard (locked by another application)".to_string(),
            ));
        }

        let result = unsafe {
            let handle = GetClipboardData(CF_UNICODETEXT);
            if handle.is_null() {
                Ok(String::new())
            } else {
                let locked = GlobalLock(handle) as *const u16;
                if locked.is_null() {
                    Err(ExoError::InvalidInput(
                        "Failed to lock clipboard global memory handle".to_string(),
                    ))
                } else {
                    const MAX_UNITS: usize = 256 * 1024;
                    let mut len = 0usize;
                    while len < MAX_UNITS && *locked.add(len) != 0 {
                        len += 1;
                    }
                    let slice = std::slice::from_raw_parts(locked, len);
                    let text = String::from_utf16_lossy(slice);
                    let _ = GlobalUnlock(handle);
                    Ok(text)
                }
            }
        };
        unsafe {
            let _ = CloseClipboard();
        }
        result
    }
    #[cfg(not(windows))]
    {
        let candidates: &[(&str, &[&str])] = &[
            ("wl-paste", &["--no-newline"]),
            ("xclip", &["-selection", "clipboard", "-o"]),
            ("xsel", &["--clipboard", "--output"]),
        ];
        for (bin, args) in candidates {
            if let Some(exe) = exo_core::config::find_tool_binary(&[], &[bin]) {
                let out = Command::new(exe).args(*args).output()?;
                if out.status.success() {
                    return Ok(String::from_utf8_lossy(&out.stdout).to_string());
                }
            }
        }
        Err(ExoError::NotFound(
            "Linux clipboard read requires `wl-paste`, `xclip`, or `xsel`".to_string(),
        ))
    }
}

/// Writes UTF-8 text natively to the OS clipboard (`< 1 ms` on Windows via `CF_UNICODETEXT`).
pub fn clipboard_write_text(text: &str) -> Result<usize> {
    #[cfg(windows)]
    {
        const CF_UNICODETEXT: u32 = 13;
        const GMEM_MOVEABLE: u32 = 0x0002;
        #[link(name = "user32")]
        unsafe extern "system" {
            fn OpenClipboard(hwnd_new_owner: *mut c_void) -> i32;
            fn CloseClipboard() -> i32;
            fn EmptyClipboard() -> i32;
            fn SetClipboardData(uformat: u32, hmem: *mut c_void) -> *mut c_void;
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GlobalAlloc(uflags: u32, dwbytes: usize) -> *mut c_void;
            fn GlobalLock(hmem: *mut c_void) -> *mut c_void;
            fn GlobalUnlock(hmem: *mut c_void) -> i32;
            fn GlobalFree(hmem: *mut c_void) -> *mut c_void;
        }

        let mut wide: Vec<u16> = text.encode_utf16().collect();
        wide.push(0);
        let byte_len = wide.len() * std::mem::size_of::<u16>();

        let mut opened = false;
        for _ in 0..5 {
            if unsafe { OpenClipboard(ptr::null_mut()) } != 0 {
                opened = true;
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        if !opened {
            return Err(ExoError::InvalidInput(
                "Could not open Windows clipboard for writing (locked by another application)"
                    .to_string(),
            ));
        }

        let res = unsafe {
            let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len);
            if hmem.is_null() {
                Err(ExoError::ResourceExhausted(
                    "GlobalAlloc failed for Windows clipboard".to_string(),
                ))
            } else {
                let dst = GlobalLock(hmem) as *mut u16;
                if dst.is_null() {
                    let _ = GlobalFree(hmem);
                    Err(ExoError::InvalidInput(
                        "GlobalLock failed for Windows clipboard".to_string(),
                    ))
                } else {
                    ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
                    let _ = GlobalUnlock(hmem);
                    let _ = EmptyClipboard();
                    let set_ptr = SetClipboardData(CF_UNICODETEXT, hmem);
                    if set_ptr.is_null() {
                        let _ = GlobalFree(hmem);
                        Err(ExoError::InvalidInput(
                            "SetClipboardData failed on Windows".to_string(),
                        ))
                    } else {
                        Ok(text.len())
                    }
                }
            }
        };
        unsafe {
            let _ = CloseClipboard();
        }
        res
    }
    #[cfg(not(windows))]
    {
        let candidates: &[(&str, &[&str])] = &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard", "-i"]),
            ("xsel", &["--clipboard", "--input"]),
        ];
        for (bin, args) in candidates {
            if let Some(exe) = exo_core::config::find_tool_binary(&[], &[bin]) {
                let mut child = Command::new(exe)
                    .args(*args)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()?;
                if let Some(mut stdin) = child.stdin.take() {
                    stdin.write_all(text.as_bytes())?;
                }
                let st = child.wait()?;
                if st.success() {
                    return Ok(text.len());
                }
            }
        }
        Err(ExoError::NotFound(
            "Linux clipboard write requires `wl-copy`, `xclip`, or `xsel`".to_string(),
        ))
    }
}

#[cfg(windows)]
pub(crate) fn click_physical_win32(
    x: i32,
    y: i32,
    button: &str,
    kill_switch: &KillSwitch,
) -> Result<String> {
    let (dx, dy) = abs_virtual_xy(x, y);
    let (down_flag, up_flag) = if button.eq_ignore_ascii_case("right") {
        (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP)
    } else if button.eq_ignore_ascii_case("middle")
        || button.eq_ignore_ascii_case("mid")
        || button.eq_ignore_ascii_case("mmb")
    {
        (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP)
    } else {
        (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP)
    };

    let move_in = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let down_in = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: 0,
                dwFlags: down_flag | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let up_in = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: 0,
                dwFlags: up_flag | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    send_inputs(&[move_in, down_in, up_in])?;
    kill_switch.update_cursor_anchor(x, y);
    Ok(format!("clicked:{x},{y}:{button}"))
}

fn click_physical(x: i32, y: i32, button: &str, kill_switch: &KillSwitch) -> Result<String> {
    current_backend().inject_click(x, y, button, kill_switch)
}

fn double_click_physical(x: i32, y: i32, button: &str, kill_switch: &KillSwitch) -> Result<String> {
    let _ = click_physical(x, y, button, kill_switch)?;
    thread::sleep(Duration::from_millis(45));
    if current_backend().poll_killswitch(kill_switch) {
        return Err(ExoError::InvalidInput(
            "Aborted by Escx2 / Mouse-Opposition kill switch during double-click".to_string(),
        ));
    }
    let _ = click_physical(x, y, button, kill_switch)?;
    Ok(format!("double_clicked:{x},{y}:{button}"))
}

#[cfg(windows)]
fn scroll_physical(
    x: Option<i32>,
    y: Option<i32>,
    dx_notches: i32,
    dy_notches: i32,
    normalized: bool,
    kill_switch: &KillSwitch,
) -> Result<String> {
    let mut inputs = Vec::new();
    if let (Some(rx), Some(ry)) = (x, y) {
        let (px, py) = resolve_xy(rx, ry, normalized);
        let (ax, ay) = abs_virtual_xy(px, py);
        inputs.push(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: ax,
                    dy: ay,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
        kill_switch.update_cursor_anchor(px, py);
    }
    if dy_notches != 0 {
        let wheel_delta = (dy_notches.clamp(-30, 30) * 120) as u32;
        inputs.push(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: wheel_delta,
                    dwFlags: MOUSEEVENTF_WHEEL,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }
    if dx_notches != 0 {
        let hwheel_delta = (dx_notches.clamp(-30, 30) * 120) as u32;
        inputs.push(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: hwheel_delta,
                    dwFlags: MOUSEEVENTF_HWHEEL,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }
    if !inputs.is_empty() {
        send_inputs(&inputs)?;
    }
    Ok(format!("scrolled:dx={dx_notches},dy={dy_notches}"))
}

#[cfg(not(windows))]
fn scroll_physical(
    x: Option<i32>,
    y: Option<i32>,
    dx_notches: i32,
    dy_notches: i32,
    normalized: bool,
    kill_switch: &KillSwitch,
) -> Result<String> {
    let xdo = exo_core::config::find_tool_binary(&[], &["xdotool"]).ok_or_else(|| {
        ExoError::NotFound("Linux scroll requires `xdotool` installed in PATH".to_string())
    })?;
    if let (Some(rx), Some(ry)) = (x, y) {
        let (px, py) = resolve_xy(rx, ry, normalized);
        let _ = Command::new(&xdo)
            .args(["mousemove", "--sync", &px.to_string(), &py.to_string()])
            .status()?;
        kill_switch.update_cursor_anchor(px, py);
    }
    if dy_notches != 0 {
        let btn = if dy_notches > 0 { "4" } else { "5" };
        let count = dy_notches.unsigned_abs().clamp(1, 30).to_string();
        let _ = Command::new(&xdo)
            .args(["click", "--repeat", &count, btn])
            .status()?;
    }
    if dx_notches != 0 {
        let btn = if dx_notches > 0 { "7" } else { "6" };
        let count = dx_notches.unsigned_abs().clamp(1, 30).to_string();
        let _ = Command::new(&xdo)
            .args(["click", "--repeat", &count, btn])
            .status()?;
    }
    Ok(format!("scrolled:dx={dx_notches},dy={dy_notches}:xdotool"))
}

#[cfg(windows)]
fn drag_physical(
    from_x: i32,
    from_y: i32,
    to_x: i32,
    to_y: i32,
    button: &str,
    duration_ms: u64,
    kill_switch: &KillSwitch,
) -> Result<String> {
    let (down_flag, up_flag) = if button.eq_ignore_ascii_case("right") {
        (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP)
    } else if button.eq_ignore_ascii_case("middle")
        || button.eq_ignore_ascii_case("mid")
        || button.eq_ignore_ascii_case("mmb")
    {
        (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP)
    } else {
        (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP)
    };
    let (fx, fy) = abs_virtual_xy(from_x, from_y);
    send_inputs(&[
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: fx,
                    dy: fy,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        },
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: fx,
                    dy: fy,
                    mouseData: 0,
                    dwFlags: down_flag | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        },
    ])?;
    kill_switch.update_cursor_anchor(from_x, from_y);

    let dur = duration_ms.clamp(60, 2_000);
    let steps = (dur / 12).clamp(4, 80);
    let step_sleep = Duration::from_millis((dur / steps).max(8));
    let mut aborted = false;
    let mut last_px = from_x;
    let mut last_py = from_y;

    for i in 1..=steps {
        thread::sleep(step_sleep);
        if kill_switch.is_aborted() {
            aborted = true;
            break;
        }
        let t = (i as f64) / (steps as f64);
        let cur_x = from_x + (((to_x - from_x) as f64) * t).round() as i32;
        let cur_y = from_y + (((to_y - from_y) as f64) * t).round() as i32;
        let (ax, ay) = abs_virtual_xy(cur_x, cur_y);
        let _ = send_inputs(&[INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: ax,
                    dy: ay,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }]);
        kill_switch.update_cursor_anchor(cur_x, cur_y);
        if i % 4 == 0 {
            orb_pulse_work(OrbState::DesktopAct, Some((cur_x, cur_y)));
        }
        last_px = cur_x;
        last_py = cur_y;
    }

    let (ex, ey) = abs_virtual_xy(last_px, last_py);
    let _ = send_inputs(&[INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: ex,
                dy: ey,
                mouseData: 0,
                dwFlags: up_flag | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }]);

    if aborted {
        return Err(ExoError::InvalidInput(
            "Drag aborted safely by Escx2 / Mouse-Opposition kill switch".to_string(),
        ));
    }
    Ok(format!("dragged:{from_x},{from_y}->{to_x},{to_y}:{button}"))
}

#[cfg(not(windows))]
fn drag_physical(
    from_x: i32,
    from_y: i32,
    to_x: i32,
    to_y: i32,
    button: &str,
    _duration_ms: u64,
    kill_switch: &KillSwitch,
) -> Result<String> {
    let xdo = exo_core::config::find_tool_binary(&[], &["xdotool"]).ok_or_else(|| {
        ExoError::NotFound("Linux drag requires `xdotool` installed in PATH".to_string())
    })?;
    let btn = if button.eq_ignore_ascii_case("right") {
        "3"
    } else if button.eq_ignore_ascii_case("middle")
        || button.eq_ignore_ascii_case("mid")
        || button.eq_ignore_ascii_case("mmb")
    {
        "2"
    } else {
        "1"
    };
    let status = Command::new(&xdo)
        .args([
            "mousemove",
            "--sync",
            &from_x.to_string(),
            &from_y.to_string(),
            "mousedown",
            btn,
            "mousemove",
            "--sync",
            &to_x.to_string(),
            &to_y.to_string(),
            "mouseup",
            btn,
        ])
        .status()?;
    kill_switch.update_cursor_anchor(to_x, to_y);
    if !status.success() {
        return Err(ExoError::InvalidInput("xdotool drag failed".to_string()));
    }
    Ok(format!(
        "dragged:{from_x},{from_y}->{to_x},{to_y}:{button}:xdotool"
    ))
}

fn wait_interruptible(ms: u64, kill_switch: &KillSwitch) -> Result<String> {
    let cap = ms.min(10_000);
    let started = Instant::now();
    while (started.elapsed().as_millis() as u64) < cap {
        if current_backend().poll_killswitch(kill_switch) {
            return Err(ExoError::InvalidInput(
                "Wait aborted by Escx2 / Mouse-Opposition kill switch".to_string(),
            ));
        }
        let rem = cap.saturating_sub(started.elapsed().as_millis() as u64);
        thread::sleep(Duration::from_millis(rem.min(25)));
    }
    Ok(format!("waited:{cap}ms"))
}

fn validate_action_tree(action: &DesktopAction) -> Result<()> {
    match action {
        DesktopAction::Hotkey { keys } => {
            let _ = parse_hotkey_tokens(keys)?;
            Ok(())
        }
        DesktopAction::Sequence { steps } => {
            if steps.is_empty() {
                return Err(ExoError::InvalidInput(
                    "Sequence action requires at least 1 step".to_string(),
                ));
            }
            if steps.len() > 25 {
                return Err(ExoError::InvalidInput(
                    "Sequence action accepts at most 25 steps per turn for safety".to_string(),
                ));
            }
            for step in steps {
                if matches!(step, DesktopAction::Sequence { .. }) {
                    return Err(ExoError::InvalidInput(
                        "Nested Sequence steps are not allowed".to_string(),
                    ));
                }
                validate_action_tree(step)?;
            }
            Ok(())
        }
        DesktopAction::WindowManage { op, .. } => {
            let norm = op.trim().to_ascii_lowercase();
            let valid = matches!(
                norm.as_str(),
                "move"
                    | "resize"
                    | "bounds"
                    | "set-bounds"
                    | "place"
                    | "maximize"
                    | "max"
                    | "minimize"
                    | "min"
                    | "restore"
                    | "snap-left"
                    | "left"
                    | "snap-right"
                    | "right"
                    | "snap-top"
                    | "top"
                    | "snap-bottom"
                    | "bottom"
                    | "center"
            );
            if !valid {
                return Err(ExoError::InvalidInput(format!(
                    "Unsupported windowOp '{op}'. Use: move, resize, bounds, maximize, minimize, restore, snap-left, snap-right, snap-top, snap-bottom, center"
                )));
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn is_background_safe(action: &DesktopAction) -> bool {
    match action {
        // Focusing a control brings its window to the front.
        DesktopAction::UiaPattern { op, .. } => !op.trim().eq_ignore_ascii_case("focus"),
        DesktopAction::Wait { .. }
        | DesktopAction::WaitChange { .. }
        | DesktopAction::WaitText { .. }
        | DesktopAction::Highlight { .. }
        | DesktopAction::ClipboardRead
        | DesktopAction::ClipboardWrite { .. }
        | DesktopAction::WindowManage { .. } => true,
        DesktopAction::Sequence { steps } => steps.iter().all(is_background_safe),
        _ => false,
    }
}

fn open_os_target(clean: &str) -> Result<()> {
    #[cfg(windows)]
    {
        Command::new("cmd")
            .args(["/C", "start", "", clean])
            .spawn()?;
    }
    #[cfg(not(windows))]
    {
        Command::new("xdg-open").arg(clean).spawn()?;
    }
    Ok(())
}

fn execute_single_action(action: &DesktopAction, kill_switch: &KillSwitch) -> Result<String> {
    if current_backend().poll_killswitch(kill_switch) {
        return Err(ExoError::InvalidInput(
            "Desktop action aborted by Escx2 / Mouse-Opposition kill switch".to_string(),
        ));
    }
    match action {
        DesktopAction::Focus { title } => {
            let win = find_window(Some(title))
                .ok_or_else(|| ExoError::NotFound(format!("Window not found: {title}")))?;
            if win.requires_elevation {
                return Err(ExoError::PrivacyBlocked(format!(
                    "Target window '{}' requires elevated privileges (UIPI)",
                    win.title
                )));
            }
            focus_window_by_hwnd(win.hwnd)?;
            let cx = win.bounds.x + win.bounds.w / 2;
            let cy = win.bounds.y + win.bounds.h / 2;
            orb_pulse_impact(OrbState::DesktopAct, Some((cx, cy)));
            Ok(format!("focused:{}", win.title))
        }
        DesktopAction::Open { target } => {
            let clean = target.trim();
            if clean.is_empty() {
                return Err(ExoError::InvalidInput(
                    "open requires a non-empty app, file, or URL".to_string(),
                ));
            }
            orb_pulse_impact(OrbState::DesktopAct, None);
            open_os_target(clean)?;
            Ok(format!("opened:{clean}"))
        }
        DesktopAction::Click {
            x,
            y,
            button,
            normalized,
        } => {
            let (px, py) = resolve_xy(*x, *y, *normalized);
            orb_pulse_impact(OrbState::DesktopAct, Some((px, py)));
            click_physical(px, py, button, kill_switch)
        }
        DesktopAction::DoubleClick {
            x,
            y,
            button,
            normalized,
        } => {
            let (px, py) = resolve_xy(*x, *y, *normalized);
            orb_pulse_impact(OrbState::DesktopAct, Some((px, py)));
            double_click_physical(px, py, button, kill_switch)
        }
        DesktopAction::Scroll {
            x,
            y,
            dx,
            dy,
            normalized,
        } => {
            if let (Some(rx), Some(ry)) = (*x, *y) {
                let (px, py) = resolve_xy(rx, ry, *normalized);
                orb_pulse_work(OrbState::DesktopAct, Some((px, py)));
            } else {
                orb_pulse_work(OrbState::DesktopAct, None);
            }
            scroll_physical(*x, *y, *dx, *dy, *normalized, kill_switch)
        }
        DesktopAction::Drag {
            from_x,
            from_y,
            to_x,
            to_y,
            button,
            normalized,
            duration_ms,
        } => {
            let (fx, fy) = resolve_xy(*from_x, *from_y, *normalized);
            let (tx, ty) = resolve_xy(*to_x, *to_y, *normalized);
            orb_pulse_work(OrbState::DesktopAct, Some((fx, fy)));
            let res = drag_physical(fx, fy, tx, ty, button, *duration_ms, kill_switch)?;
            orb_pulse_impact(OrbState::DesktopAct, Some((tx, ty)));
            Ok(res)
        }
        DesktopAction::Wait { ms } => wait_interruptible(*ms, kill_switch),
        DesktopAction::WaitChange {
            max_wait_ms,
            settle_ms,
        } => {
            let rep = wait_for_visual_settle(*max_wait_ms, *settle_ms);
            Ok(format!(
                "wait_change:changed={},settled={},ms={},dhash={}",
                rep.changed, rep.settled, rep.elapsed_ms, rep.final_dhash_hex
            ))
        }
        DesktopAction::Sequence { steps } => {
            let mut results = Vec::with_capacity(steps.len());
            for (idx, step) in steps.iter().enumerate() {
                let step_out = execute_single_action(step, kill_switch)?;
                results.push(format!("#{}:{step_out}", idx + 1));
            }
            Ok(results.join(" -> "))
        }
        DesktopAction::UiaPattern {
            target_ref,
            op,
            value,
        } => {
            if let Some(uia) = lookup_cached_uia_target(target_ref) {
                flash_guide_halo(uia.x - uia.w / 2, uia.y - uia.h / 2, uia.w, uia.h, 420);
                orb_pulse_impact(OrbState::DesktopAct, Some((uia.x, uia.y)));
            } else {
                orb_pulse_work(OrbState::DesktopAct, None);
            }
            execute_uia_pattern_on_ref(target_ref, op, value.as_deref())
        }
        DesktopAction::ClickText {
            text,
            window_title,
            button,
            double_click,
        } => {
            let hit =
                find_ocr_text_target(text, window_title.as_deref(), false)?.ok_or_else(|| {
                    ExoError::NotFound(format!("Visible OCR text not found: '{text}'"))
                })?;
            flash_guide_halo(hit.x, hit.y, hit.w, hit.h, 450);
            orb_pulse_impact(OrbState::DesktopAct, Some((hit.center_x, hit.center_y)));
            let res = if *double_click {
                double_click_physical(hit.center_x, hit.center_y, button, kill_switch)?
            } else {
                click_physical(hit.center_x, hit.center_y, button, kill_switch)?
            };
            Ok(format!(
                "click_text(#{} '{}') -> {res}",
                hit.ref_id, hit.text
            ))
        }
        DesktopAction::WaitText {
            text,
            window_title,
            max_wait_ms,
        } => {
            let hit = wait_for_ocr_text(text, window_title.as_deref(), *max_wait_ms, || {
                current_backend().poll_killswitch(kill_switch)
            })?;
            orb_pulse_impact(OrbState::DesktopAct, Some((hit.center_x, hit.center_y)));
            Ok(format!(
                "wait_text:found(#{} '{}' at {},{})",
                hit.ref_id, hit.text, hit.center_x, hit.center_y
            ))
        }
        DesktopAction::ClickRef {
            target_ref,
            button,
            double_click,
        } => {
            let (cx, cy, bx, by, bw, bh, label) = if let Some(ocr) =
                lookup_cached_ocr_target(target_ref)
            {
                (
                    ocr.center_x,
                    ocr.center_y,
                    ocr.x,
                    ocr.y,
                    ocr.w,
                    ocr.h,
                    format!("#{} '{}'", ocr.ref_id, ocr.text),
                )
            } else if let Some(uia) = lookup_cached_uia_target(target_ref) {
                // The window may have moved since it was observed: click where the control is now.
                #[cfg(windows)]
                let (x, y, w, h) = crate::uia::live_target_rect(&uia)?;
                #[cfg(not(windows))]
                let (x, y, w, h) = (uia.x, uia.y, uia.w, uia.h);
                (
                    x,
                    y,
                    x - w / 2,
                    y - h / 2,
                    w,
                    h,
                    format!("#{} '{}'", uia.ref_id, uia.name),
                )
            } else {
                return Err(ExoError::NotFound(format!(
                    "Ref '{target_ref}' not found in UIA or OCR cache; run tca_screen_observe first"
                )));
            };
            flash_guide_halo(bx, by, bw, bh, 450);
            orb_pulse_impact(OrbState::DesktopAct, Some((cx, cy)));
            let res = if *double_click {
                double_click_physical(cx, cy, button, kill_switch)?
            } else {
                click_physical(cx, cy, button, kill_switch)?
            };
            Ok(format!("click_ref({label}) -> {res}"))
        }
        DesktopAction::Highlight {
            x,
            y,
            w,
            h,
            duration_ms,
            normalized,
        } => {
            let (px, py) = resolve_xy(*x, *y, *normalized);
            flash_guide_halo(px, py, *w, *h, *duration_ms);
            Ok(format!(
                "highlighted:({px},{py},{w}x{h}) for {duration_ms}ms"
            ))
        }
        DesktopAction::TypeText { text } => {
            orb_pulse_work(OrbState::DesktopAct, None);
            let res = current_backend().inject_type(text, kill_switch)?;
            orb_pulse_impact(OrbState::DesktopAct, None);
            Ok(res)
        }
        DesktopAction::Hotkey { keys } => {
            orb_pulse_impact(OrbState::DesktopAct, None);
            current_backend().inject_hotkey(keys)
        }
        DesktopAction::ClipboardRead => {
            orb_pulse_work(OrbState::DesktopAct, None);
            let text = clipboard_read_text()?;
            let preview: String = text.chars().take(12_000).collect();
            Ok(format!("clipboard:{preview}"))
        }
        DesktopAction::ClipboardWrite { text } => {
            let bytes = clipboard_write_text(text)?;
            orb_pulse_impact(OrbState::DesktopAct, None);
            Ok(format!("clipboard_written:{bytes}_bytes"))
        }
        DesktopAction::PasteText { text } => {
            orb_pulse_work(OrbState::DesktopAct, None);
            let saved = crate::clipboard::Saved::take();
            let bytes = clipboard_write_text(text)?;
            thread::sleep(Duration::from_millis(15));
            let hk = current_backend().inject_hotkey("ctrl+v");
            // The program reads the clipboard when it gets to the keys, not before.
            let restored = saved.is_some_and(|s| s.restore_after(Duration::from_millis(350)));
            let hk = hk?;
            orb_pulse_impact(OrbState::DesktopAct, None);
            let kept = if restored { ":clipboard_restored" } else { "" };
            Ok(format!("pasted:{bytes}_bytes:{hk}{kept}"))
        }
        DesktopAction::WindowManage {
            title,
            op,
            x,
            y,
            w,
            h,
            normalized,
        } => {
            let target_title = title.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let win = find_window(target_title).ok_or_else(|| {
                ExoError::NotFound(format!(
                    "Window not found: {}",
                    target_title.unwrap_or("<active>")
                ))
            })?;
            if win.requires_elevation {
                return Err(ExoError::PrivacyBlocked(format!(
                    "Target window '{}' requires elevated privileges (UIPI)",
                    win.title
                )));
            }
            let cx = win.bounds.x + win.bounds.w / 2;
            let cy = win.bounds.y + win.bounds.h / 2;
            orb_pulse_work(OrbState::DesktopAct, Some((cx, cy)));
            let res = manage_window(&win, op, *x, *y, *w, *h, *normalized)?;
            if let Some(updated) = find_window(target_title) {
                orb_pulse_impact(
                    OrbState::DesktopAct,
                    Some((
                        updated.bounds.x + updated.bounds.w / 2,
                        updated.bounds.y + updated.bounds.h / 2,
                    )),
                );
            } else {
                orb_pulse_impact(OrbState::DesktopAct, None);
            }
            Ok(res)
        }
        DesktopAction::SweepCapture { .. } => Err(ExoError::InvalidInput(
            "sweep-capture must be invoked as a top-level action (not nested inside sequence)"
                .to_string(),
        )),
    }
}

type InlineImagePayload = (String, usize, &'static str);

#[allow(clippy::too_many_arguments)]
fn execute_sweep_capture(
    x: Option<i32>,
    y: Option<i32>,
    button: &str,
    sweep_dx: i32,
    sweep_dy: i32,
    views: usize,
    settle_ms: u64,
    normalized: bool,
    window_title: Option<&str>,
    max_width: u32,
    kill_switch: &KillSwitch,
) -> Result<(String, Option<InlineImagePayload>)> {
    let view_count = views.clamp(2, 4);
    let clean_title = window_title.map(str::trim).filter(|s| !s.is_empty());

    // Auto-focus target window before orbiting so drags never land on an overlapping window
    let mut target_win = clean_title.and_then(|t| find_window(Some(t)));
    if let Some(ref win) = target_win {
        if win.requires_elevation {
            return Err(ExoError::PrivacyBlocked(format!(
                "Target window '{}' requires elevated privileges (UIPI)",
                win.title
            )));
        }
        if !win.active || win.minimized {
            let _ = focus_window_by_hwnd(win.hwnd);
            thread::sleep(Duration::from_millis(85));
            if let Some(refreshed) = clean_title.and_then(|t| find_window(Some(t))) {
                target_win = Some(refreshed);
            }
        }
    }

    let (ax, ay) = match (x, y) {
        (Some(rx), Some(ry)) => {
            if normalized
                && let Some(ref win) = target_win
                && win.bounds.w > 0
                && win.bounds.h > 0
            {
                resolve_xy_in_bounds(
                    rx,
                    ry,
                    true,
                    VirtualScreen {
                        x: win.bounds.x,
                        y: win.bounds.y,
                        w: win.bounds.w,
                        h: win.bounds.h,
                    },
                )
            } else {
                resolve_xy(rx, ry, normalized)
            }
        }
        _ => {
            if let Some(ref win) = target_win {
                (
                    win.bounds.x + win.bounds.w / 2,
                    win.bounds.y + win.bounds.h / 2,
                )
            } else if let Some(win) = find_window(clean_title) {
                (
                    win.bounds.x + win.bounds.w / 2,
                    win.bounds.y + win.bounds.h / 2,
                )
            } else {
                let area = active_normalized_bounds();
                (area.x + area.w / 2, area.y + area.h / 2)
            }
        }
    };

    let mut frames = Vec::with_capacity(view_count);
    orb_pulse_work(OrbState::DesktopAct, Some((ax, ay)));
    frames.push(capture_raw_frame(window_title)?);

    let dx = if sweep_dx == 0 && sweep_dy == 0 {
        160
    } else {
        sweep_dx.clamp(-800, 800)
    };
    let dy = sweep_dy.clamp(-600, 600);
    let settle_cap = settle_ms.clamp(60, 1_500);

    for step_idx in 1..view_count {
        if current_backend().poll_killswitch(kill_switch) {
            return Err(ExoError::InvalidInput(
                "sweep-capture aborted safely by Escx2 / Mouse-Opposition kill switch".to_string(),
            ));
        }
        // On view 4 of a 4-view horizontal orbit, tilt slightly downward for a 3/4 top-angle look
        let (step_dx, step_dy) = if view_count == 4 && step_idx == 3 && dy == 0 {
            (dx / 2, 110)
        } else {
            (dx, dy)
        };
        let tx = ax + step_dx;
        let ty = ay + step_dy;
        orb_pulse_work(OrbState::DesktopAct, Some((tx, ty)));
        let _ = drag_physical(ax, ay, tx, ty, button, 120, kill_switch)?;
        let _ = wait_for_visual_settle(settle_cap, 65);
        frames.push(capture_raw_frame(window_title)?);
    }

    let cell_w = (max_width / 2).clamp(256, 512);
    let stitched = stitch_2x2_contact_grid_jpeg(&frames, cell_w);
    drop(frames);
    trim_working_set_if_windows();

    match stitched {
        Some((b64, bytes, gw, gh)) => Ok((
            format!("sweep_capture:{view_count}_views:grid={gw}x{gh}:jpeg_bytes={bytes}"),
            Some((b64, bytes, "image/jpeg")),
        )),
        None => Err(ExoError::InvalidInput(
            "sweep-capture failed to stitch 2x2 contact sheet".to_string(),
        )),
    }
}

#[cfg(windows)]
pub(crate) fn type_unicode_text_win32(text: &str, kill_switch: &KillSwitch) -> Result<String> {
    let mut count = 0usize;
    for unit in text.encode_utf16() {
        if kill_switch.is_aborted() {
            return Err(ExoError::InvalidInput(
                "Aborted by Escx2 / Mouse-Opposition kill switch during typing".to_string(),
            ));
        }
        let down = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: unit,
                    dwFlags: KEYEVENTF_UNICODE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        let up = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: unit,
                    dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        send_inputs(&[down, up])?;
        count += 1;
    }
    Ok(format!("typed:{count}_utf16_units"))
}

#[cfg(windows)]
pub(crate) fn send_hotkey_win32(combo: &str) -> Result<String> {
    let parsed = parse_hotkey_tokens(combo)?;
    let vks: Vec<VIRTUAL_KEY> = parsed.into_iter().map(HotkeyKey::to_virtual_key).collect();
    let mut inputs = Vec::with_capacity(vks.len() * 2);
    for &vk in &vks {
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: Default::default(),
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }
    for &vk in vks.iter().rev() {
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }
    send_inputs(&inputs)?;
    Ok(format!("hotkey:{combo}"))
}

/// Texts of what the action would press, and commands that it would write in a terminal or launch.
#[derive(Debug, Default)]
pub struct Touches {
    pub labels: Vec<String>,
    pub commands: Vec<String>,
}

pub fn touches(action: &DesktopAction) -> Touches {
    let mut out = Touches::default();
    let of_ref = |target: &str| {
        lookup_cached_ocr_target(target)
            .map(|t| t.text)
            .or_else(|| lookup_cached_uia_target(target).map(|t| t.name))
    };
    match action {
        DesktopAction::Sequence { steps } => {
            for step in steps {
                let inner = touches(step);
                out.labels.extend(inner.labels);
                out.commands.extend(inner.commands);
            }
        }
        DesktopAction::UiaPattern { target_ref, op, .. } => {
            if !matches!(
                op.as_str(),
                "set-value" | "value" | "type" | "expand" | "collapse"
            ) {
                out.labels.extend(of_ref(target_ref));
            }
        }
        DesktopAction::ClickRef { target_ref, .. } => out.labels.extend(of_ref(target_ref)),
        DesktopAction::ClickText { text, .. } => out.labels.push(text.clone()),
        DesktopAction::Click {
            x, y, normalized, ..
        }
        | DesktopAction::DoubleClick {
            x, y, normalized, ..
        } => {
            let (x, y) = resolve_xy(*x, *y, *normalized);
            out.labels.extend(crate::uia::label_at(x, y));
        }
        DesktopAction::Open { target } => out.commands.push(target.clone()),
        DesktopAction::TypeText { text } | DesktopAction::PasteText { text } => {
            const TERMINALS: &[&str] = &[
                "windowsterminal",
                "cmd",
                "powershell",
                "pwsh",
                "conhost",
                "openconsole",
                "mintty",
                "wezterm-gui",
                "alacritty",
                "gnome-terminal",
                "konsole",
                "xterm",
            ];
            let program = find_window(None).map(|w| w.process.to_ascii_lowercase());
            if program.is_some_and(|p| TERMINALS.contains(&p.trim_end_matches(".exe"))) {
                out.commands.push(text.clone());
            }
        }
        _ => {}
    }
    out
}

fn build_guide_hint(action: &DesktopAction) -> Option<GuideOverlayHint> {
    let bounds = active_normalized_bounds();
    match action {
        DesktopAction::UiaPattern {
            target_ref,
            op,
            value,
        } => {
            let t = lookup_cached_uia_target(target_ref)?;
            let instruction = match value {
                Some(v) => format!("Perform '{op}' with '{v}' on #{} ({})", t.ref_id, t.name),
                None => format!("Click / '{op}' on #{} ({})", t.ref_id, t.name),
            };
            Some(GuideOverlayHint {
                target_label: format!("#{} {}", t.ref_id, t.name),
                x: t.x,
                y: t.y,
                w: t.w,
                h: t.h,
                norm_x: t.norm_x,
                norm_y: t.norm_y,
                instruction,
            })
        }
        DesktopAction::Click {
            x,
            y,
            button,
            normalized,
        } => {
            let (px, py) = resolve_xy_in_bounds(*x, *y, *normalized, bounds);
            Some(GuideOverlayHint {
                target_label: format!("screen({px},{py})"),
                x: px,
                y: py,
                w: 24,
                h: 24,
                norm_x: normalize_coord(px, bounds.x, bounds.w),
                norm_y: normalize_coord(py, bounds.y, bounds.h),
                instruction: format!("Click {button} mouse button at ({px}, {py})"),
            })
        }
        _ => None,
    }
}

pub fn dispatch_action_with_governance(
    mode: DesktopMode,
    action: DesktopAction,
    kill_switch: &KillSwitch,
    expected_intent_digest: Option<&str>,
    measure_app_response: bool,
) -> Result<ActionReport> {
    let started = Instant::now();
    init_dpi_awareness();

    if !matches!(mode, DesktopMode::DryRun | DesktopMode::Guide) && crate::confirm::is_asking() {
        return Err(ExoError::ConstitutionalBlocked(
            "a question to the user is open on the screen; nothing is touched until they answer"
                .to_string(),
        ));
    }
    if current_backend().poll_killswitch(kill_switch) {
        return Err(ExoError::InvalidInput(
            "Desktop action aborted by Escx2 / Mouse-Opposition kill switch".to_string(),
        ));
    }

    validate_action_tree(&action)?;

    let canonical = serde_json::to_string(&action)?;
    let enforce_expected = matches!(mode, DesktopMode::Drive | DesktopMode::Background);
    let intent_digest = verify_intent_digest(
        if enforce_expected {
            expected_intent_digest
        } else {
            None
        },
        "screen.act",
        &canonical,
    )?;

    match mode {
        DesktopMode::DryRun => {
            return Ok(ActionReport {
                ok: true,
                executed: false,
                mode,
                action,
                intent_digest,
                guide_hint: None,
                output: None,
                note: Some(
                    "Simulated only. Pass --mode background (for UIA #ref) or --mode drive (with optional --intent-digest) to execute."
                        .to_string(),
                ),
                dispatch_ms: started.elapsed().as_millis() as u64,
                app_response_ms: None,
                inline_mime_type: None,
                inline_bytes: None,
                inline_base64: None,
            });
        }
        DesktopMode::Guide => {
            let hint = build_guide_hint(&action);
            if let Some(ref h) = hint {
                flash_guide_halo(h.x, h.y, h.w, h.h, 900);
            }
            return Ok(ActionReport {
                ok: true,
                executed: false,
                mode,
                action,
                intent_digest,
                guide_hint: hint,
                output: None,
                note: Some(
                    "Guide mode: zero OS input injected; visual click-through halo displayed."
                        .to_string(),
                ),
                dispatch_ms: started.elapsed().as_millis() as u64,
                app_response_ms: None,
                inline_mime_type: None,
                inline_bytes: None,
                inline_base64: None,
            });
        }
        DesktopMode::Background => {
            if !is_background_safe(&action) {
                return Err(ExoError::PrivacyBlocked(
                    "Background mode forbids taking the cursor, the keyboard or the focus (focus and open included); use UiaPattern (#e1..#eN) or --mode drive"
                        .to_string(),
                ));
            }
        }
        DesktopMode::Drive => {}
    }

    let pre_dhash = if measure_app_response {
        fast_screen_dhash_probe()
    } else {
        None
    };

    let (output, inline_payload) = match &action {
        DesktopAction::SweepCapture {
            x,
            y,
            button,
            sweep_dx,
            sweep_dy,
            views,
            settle_ms,
            normalized,
            window_title,
            max_width,
        } => execute_sweep_capture(
            *x,
            *y,
            button,
            *sweep_dx,
            *sweep_dy,
            *views,
            *settle_ms,
            *normalized,
            window_title.as_deref(),
            *max_width,
            kill_switch,
        )?,
        _ => (execute_single_action(&action, kill_switch)?, None),
    };

    let dispatch_ms = started.elapsed().as_millis() as u64;

    let app_response_ms = if let Some(before) = pre_dhash {
        let t_resp = Instant::now();
        let mut detected = None;
        for _ in 0..4 {
            thread::sleep(Duration::from_millis(25));
            if let Some(after) = fast_screen_dhash_probe()
                && (before ^ after).count_ones() > 1
            {
                detected = Some(t_resp.elapsed().as_millis() as u64);
                break;
            }
        }
        Some(detected.unwrap_or_else(|| t_resp.elapsed().as_millis() as u64))
    } else {
        None
    };

    let (inline_base64, inline_bytes, inline_mime_type) = match inline_payload {
        Some((b64, bytes, mime)) => (Some(b64), Some(bytes), Some(mime)),
        None => (None, None, None),
    };

    Ok(ActionReport {
        ok: true,
        executed: true,
        mode,
        action,
        intent_digest,
        guide_hint: None,
        output: Some(output),
        note: None,
        dispatch_ms,
        app_response_ms,
        inline_mime_type,
        inline_bytes,
        inline_base64,
    })
}

pub fn dispatch_action(
    mode: DesktopMode,
    action: DesktopAction,
    kill_switch: &KillSwitch,
) -> Result<ActionReport> {
    dispatch_action_with_governance(mode, action, kill_switch, None, false)
}
