#[cfg(windows)]
use std::ffi::c_void;
#[cfg(windows)]
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use exo_core::{ExoError, Result};
use serde::Serialize;

#[cfg(windows)]
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, RECT, WPARAM};
#[cfg(windows)]
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
#[cfg(windows)]
use windows::Win32::System::Threading::{
    OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
#[cfg(windows)]
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetSystemMetrics, GetWindowRect, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, OBJID_CLIENT,
    SET_WINDOW_POS_FLAGS, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SMTO_ABORTIFHUNG, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SendMessageTimeoutW, SetForegroundWindow,
    SetWindowPos, ShowWindow, WM_GETOBJECT,
};
#[cfg(windows)]
use windows::core::{BOOL, PWSTR};

#[cfg(windows)]
static DPI_INITIALIZED: OnceLock<bool> = OnceLock::new();

pub const CAPTURE_SURFACE_TTL_MS: u64 = 60_000;

static LAST_CAPTURE_SURFACE: OnceLock<Mutex<Option<(u64, VirtualScreen)>>> = OnceLock::new();

fn capture_surface_store() -> &'static Mutex<Option<(u64, VirtualScreen)>> {
    LAST_CAPTURE_SURFACE.get_or_init(|| Mutex::new(None))
}

fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowBounds {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowInfo {
    pub hwnd: isize,
    pub pid: u32,
    pub process: String,
    pub title: String,
    pub active: bool,
    pub minimized: bool,
    pub requires_elevation: bool,
    pub bounds: WindowBounds,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VirtualScreen {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorInfo {
    pub index: usize,
    pub name: String,
    pub primary: bool,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub scale_factor: f32,
}

/// Records the exact physical desktop region `(x, y, w, h)` of the most recent screenshot/OCR capture
/// so UI-TARS `0..1000` normalized coordinates in subsequent `tca_screen_act` calls map 1:1 onto
/// the captured monitor, secondary monitor, ROI, or window without multi-monitor drift.
pub fn record_capture_surface(bounds: VirtualScreen) {
    if bounds.w <= 0 || bounds.h <= 0 {
        return;
    }
    if let Ok(mut guard) = capture_surface_store().lock() {
        *guard = Some((unix_ms_now(), bounds));
    }
}

/// Returns the most recent captured surface bounds if still within `CAPTURE_SURFACE_TTL_MS` (60 s).
pub fn last_capture_surface() -> Option<VirtualScreen> {
    let guard = capture_surface_store().lock().ok()?;
    let (ts, bounds) = (*guard)?;
    if unix_ms_now().saturating_sub(ts) <= CAPTURE_SURFACE_TTL_MS {
        Some(bounds)
    } else {
        None
    }
}

/// Clears the cached capture surface (used in tests or when resetting coordinate context).
pub fn clear_capture_surface() {
    if let Ok(mut guard) = capture_surface_store().lock() {
        *guard = None;
    }
}

/// Returns the physical bounds of the primary monitor (matches default `capture`/`ocr` when no
/// window or monitor index is specified).
pub fn primary_monitor_bounds() -> VirtualScreen {
    #[cfg(windows)]
    {
        init_dpi_awareness();
        unsafe {
            let w = GetSystemMetrics(SM_CXSCREEN);
            let h = GetSystemMetrics(SM_CYSCREEN);
            if w > 0 && h > 0 {
                return VirtualScreen { x: 0, y: 0, w, h };
            }
        }
        virtual_screen_bounds()
    }
    #[cfg(not(windows))]
    {
        if let Ok(monitors) = xcap::Monitor::all() {
            let primary = monitors
                .iter()
                .find(|m| m.is_primary().unwrap_or(false))
                .or_else(|| monitors.first());
            if let Some(m) = primary {
                return VirtualScreen {
                    x: m.x().unwrap_or(0),
                    y: m.y().unwrap_or(0),
                    w: (m.width().unwrap_or(1920) as i32).max(1),
                    h: (m.height().unwrap_or(1080) as i32).max(1),
                };
            }
        }
        virtual_screen_bounds()
    }
}

/// Returns the active coordinate space for UI-TARS `0..1000` normalized coordinates:
/// uses the last captured surface (monitor / window / ROI) if fresh (<60s), otherwise primary monitor.
pub fn active_normalized_bounds() -> VirtualScreen {
    last_capture_surface().unwrap_or_else(primary_monitor_bounds)
}

/// Enumerates all attached physical displays with their exact virtual-desktop offsets and DPI scale.
pub fn list_monitors() -> Vec<MonitorInfo> {
    init_dpi_awareness();
    let Ok(monitors) = xcap::Monitor::all() else {
        let pm = primary_monitor_bounds();
        return vec![MonitorInfo {
            index: 0,
            name: "primary".to_string(),
            primary: true,
            x: pm.x,
            y: pm.y,
            w: pm.w,
            h: pm.h,
            scale_factor: 1.0,
        }];
    };
    monitors
        .into_iter()
        .enumerate()
        .map(|(index, m)| MonitorInfo {
            index,
            name: m.name().unwrap_or_else(|_| format!("monitor-{index}")),
            primary: m.is_primary().unwrap_or(index == 0),
            x: m.x().unwrap_or(0),
            y: m.y().unwrap_or(0),
            w: (m.width().unwrap_or(1920) as i32).max(1),
            h: (m.height().unwrap_or(1080) as i32).max(1),
            scale_factor: m.scale_factor().unwrap_or(1.0),
        })
        .collect()
}

/// Activates Per-Monitor DPI Awareness V2 once per process on Windows (no-op returning true on Linux).
pub fn init_dpi_awareness() -> bool {
    #[cfg(windows)]
    {
        *DPI_INITIALIZED.get_or_init(|| unsafe {
            SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_ok()
        })
    }
    #[cfg(not(windows))]
    {
        true
    }
}

pub fn virtual_screen_bounds() -> VirtualScreen {
    #[cfg(windows)]
    {
        init_dpi_awareness();
        unsafe {
            VirtualScreen {
                x: GetSystemMetrics(SM_XVIRTUALSCREEN),
                y: GetSystemMetrics(SM_YVIRTUALSCREEN),
                w: GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
                h: GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
            }
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(monitors) = xcap::Monitor::all()
            && !monitors.is_empty()
        {
            let mut min_x = i32::MAX;
            let mut min_y = i32::MAX;
            let mut max_x = i32::MIN;
            let mut max_y = i32::MIN;
            for m in monitors {
                let mx = m.x().unwrap_or(0);
                let my = m.y().unwrap_or(0);
                let mw = m.width().unwrap_or(1920) as i32;
                let mh = m.height().unwrap_or(1080) as i32;
                min_x = min_x.min(mx);
                min_y = min_y.min(my);
                max_x = max_x.max(mx + mw);
                max_y = max_y.max(my + mh);
            }
            if min_x < max_x && min_y < max_y {
                return VirtualScreen {
                    x: min_x,
                    y: min_y,
                    w: (max_x - min_x).max(1),
                    h: (max_y - min_y).max(1),
                };
            }
        }
        VirtualScreen {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        }
    }
}

/// Normalizes a physical coordinate into ByteDance UI-TARS `0..1000` range.
pub fn normalize_coord(value: i32, origin: i32, span: i32) -> i32 {
    if span <= 0 {
        return 0;
    }
    let ratio = ((value - origin) as f64 / (span as f64)) * 1000.0;
    ratio.round().clamp(0.0, 1000.0) as i32
}

#[cfg(windows)]
fn query_process_meta(pid: u32) -> (String, bool) {
    unsafe {
        let Ok(proc_handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return ("protected".to_string(), true);
        };

        let mut buf = vec![0u16; 512];
        let mut size = buf.len() as u32;
        let process_name = if QueryFullProcessImageNameW(
            proc_handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut size,
        )
        .is_ok()
        {
            let full = String::from_utf16_lossy(&buf[..size as usize]);
            Path::new(&full)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or(full)
        } else {
            "unknown".to_string()
        };

        let mut token = HANDLE::default();
        let elevated = if OpenProcessToken(proc_handle, TOKEN_QUERY, &mut token).is_ok() {
            let mut elev = TOKEN_ELEVATION::default();
            let mut out_len = 0u32;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                Some((&mut elev as *mut TOKEN_ELEVATION).cast::<c_void>()),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut out_len,
            )
            .is_ok();
            let _ = CloseHandle(token);
            ok && elev.TokenIsElevated != 0
        } else {
            true
        };

        let _ = CloseHandle(proc_handle);
        (process_name, elevated)
    }
}

#[cfg(windows)]
struct EnumCtx {
    foreground: HWND,
    windows: Vec<WindowInfo>,
}

#[cfg(windows)]
unsafe extern "system" fn enum_window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return BOOL(1);
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        let copied = GetWindowTextW(hwnd, &mut buf);
        if copied <= 0 {
            return BOOL(1);
        }
        let title = String::from_utf16_lossy(&buf[..copied as usize])
            .trim()
            .to_string();
        if title.is_empty() {
            return BOOL(1);
        }

        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let mut rect = RECT::default();
        let _ = GetWindowRect(hwnd, &mut rect);
        let minimized = IsIconic(hwnd).as_bool() || rect.left <= -25_000 || rect.top <= -25_000;
        let (process, requires_elevation) = query_process_meta(pid);

        let ctx = &mut *(lparam.0 as *mut EnumCtx);
        ctx.windows.push(WindowInfo {
            hwnd: hwnd.0 as isize,
            pid,
            process,
            title,
            active: hwnd == ctx.foreground,
            minimized,
            requires_elevation,
            bounds: WindowBounds {
                x: rect.left,
                y: rect.top,
                w: (rect.right - rect.left).max(0),
                h: (rect.bottom - rect.top).max(0),
            },
        });
        BOOL(1)
    }
}

#[cfg(windows)]
pub(crate) fn list_windows_win32() -> Vec<WindowInfo> {
    init_dpi_awareness();
    let mut ctx = EnumCtx {
        foreground: unsafe { GetForegroundWindow() },
        windows: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(
            Some(enum_window_proc),
            LPARAM((&mut ctx as *mut EnumCtx) as isize),
        );
    }
    ctx.windows
}

pub fn list_windows() -> Vec<WindowInfo> {
    crate::platform::current_backend().list_windows()
}

pub fn find_window(title_query: Option<&str>) -> Option<WindowInfo> {
    let windows = list_windows();
    let q = title_query.map(str::trim).filter(|s| !s.is_empty());
    match q {
        Some(needle) => {
            let lower = needle.to_ascii_lowercase();
            windows
                .into_iter()
                .find(|w| w.title.to_ascii_lowercase().contains(&lower))
        }
        None => windows
            .iter()
            .find(|w| w.active)
            .cloned()
            .or_else(|| windows.into_iter().next()),
    }
}

/// Restores minimized windows and brings the target window to the foreground.
pub fn focus_window_by_hwnd(hwnd_raw: isize) -> Result<bool> {
    #[cfg(windows)]
    {
        init_dpi_awareness();
        let hwnd = HWND(hwnd_raw as *mut c_void);
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            let ok = SetForegroundWindow(hwnd).as_bool();
            if !ok {
                return Err(ExoError::InvalidInput(
                    "Windows refused SetForegroundWindow (focus stealing guard or elevated target)"
                        .to_string(),
                ));
            }
            Ok(true)
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(xdo) = exo_core::config::find_tool_binary(&[], &["xdotool"]) {
            let st = std::process::Command::new(xdo)
                .args(["windowactivate", &hwnd_raw.to_string()])
                .status()?;
            if st.success() {
                return Ok(true);
            }
        }
        if let Some(wmctrl) = exo_core::config::find_tool_binary(&[], &["wmctrl"]) {
            let hex_id = format!("0x{hwnd_raw:x}");
            let st = std::process::Command::new(wmctrl)
                .args(["-i", "-a", &hex_id])
                .status()?;
            if st.success() {
                return Ok(true);
            }
        }
        Err(ExoError::NotFound(
            "Unable to focus window on Linux; install `xdotool` or `wmctrl`.".to_string(),
        ))
    }
}

/// Computes a deterministic target `(x, y, w, h)` rectangle for window snapping / centering ops.
pub fn compute_snap_rect(
    op: &str,
    area: VirtualScreen,
    cur_w: i32,
    cur_h: i32,
) -> Option<(i32, i32, i32, i32)> {
    let half_w = (area.w / 2).max(200);
    let half_h = (area.h / 2).max(200);
    match op.trim().to_ascii_lowercase().as_str() {
        "snap-left" | "left" => Some((area.x, area.y, half_w, area.h)),
        "snap-right" | "right" => Some((area.x + half_w, area.y, area.w - half_w, area.h)),
        "snap-top" | "top" => Some((area.x, area.y, area.w, half_h)),
        "snap-bottom" | "bottom" => Some((area.x, area.y + half_h, area.w, area.h - half_h)),
        "center" => {
            let w = cur_w.clamp(320, area.w);
            let h = cur_h.clamp(240, area.h);
            let x = area.x + (area.w - w) / 2;
            let y = area.y + (area.h - h) / 2;
            Some((x, y, w, h))
        }
        _ => None,
    }
}

/// Finds the monitor bounds containing the center of `win`, falling back to `primary_monitor_bounds()`.
fn monitor_bounds_for_window(win: &WindowInfo) -> VirtualScreen {
    let cx = win.bounds.x + win.bounds.w / 2;
    let cy = win.bounds.y + win.bounds.h / 2;
    for m in list_monitors() {
        if cx >= m.x && cx < m.x + m.w && cy >= m.y && cy < m.y + m.h {
            return VirtualScreen {
                x: m.x,
                y: m.y,
                w: m.w,
                h: m.h,
            };
        }
    }
    primary_monitor_bounds()
}

/// Native window management (maximize, minimize, restore, move, resize, bounds, snap-left/right/top/bottom, center).
#[allow(clippy::too_many_arguments)]
pub fn manage_window(
    win: &WindowInfo,
    op: &str,
    x: Option<i32>,
    y: Option<i32>,
    w: Option<i32>,
    h: Option<i32>,
    normalized: bool,
) -> Result<String> {
    let norm_op = op.trim().to_ascii_lowercase();
    let area = monitor_bounds_for_window(win);
    let norm_space = active_normalized_bounds();

    let resolve_pos = |rx: i32, ry: i32| -> (i32, i32) {
        if normalized {
            let px = norm_space.x
                + ((rx.clamp(0, 1000) as f64 / 1000.0) * (norm_space.w.max(1) as f64)).round()
                    as i32;
            let py = norm_space.y
                + ((ry.clamp(0, 1000) as f64 / 1000.0) * (norm_space.h.max(1) as f64)).round()
                    as i32;
            (px, py)
        } else {
            (rx, ry)
        }
    };
    let resolve_size = |rw: i32, rh: i32| -> (i32, i32) {
        if normalized {
            let pw =
                ((rw.clamp(1, 1000) as f64 / 1000.0) * (norm_space.w.max(1) as f64)).round() as i32;
            let ph =
                ((rh.clamp(1, 1000) as f64 / 1000.0) * (norm_space.h.max(1) as f64)).round() as i32;
            (pw.max(120), ph.max(80))
        } else {
            (rw.max(120), rh.max(80))
        }
    };

    #[cfg(windows)]
    {
        init_dpi_awareness();
        let hwnd = HWND(win.hwnd as *mut c_void);
        unsafe {
            match norm_op.as_str() {
                "maximize" | "max" => {
                    let _ = ShowWindow(hwnd, SW_MAXIMIZE);
                    return Ok(format!("window:maximized:{}", win.title));
                }
                "minimize" | "min" => {
                    let _ = ShowWindow(hwnd, SW_MINIMIZE);
                    return Ok(format!("window:minimized:{}", win.title));
                }
                "restore" => {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    return Ok(format!("window:restored:{}", win.title));
                }
                _ => {}
            }

            if let Some((sx, sy, sw, sh)) =
                compute_snap_rect(&norm_op, area, win.bounds.w, win.bounds.h)
            {
                let _ = ShowWindow(hwnd, SW_RESTORE);
                SetWindowPos(hwnd, None, sx, sy, sw, sh, SWP_NOZORDER | SWP_NOACTIVATE).map_err(
                    |e| ExoError::InvalidInput(format!("SetWindowPos snap failed: {e}")),
                )?;
                return Ok(format!(
                    "window:{norm_op}:{}@({sx},{sy},{sw}x{sh})",
                    win.title
                ));
            }

            match norm_op.as_str() {
                "move" => {
                    let (rx, ry) = match (x, y) {
                        (Some(a), Some(b)) => (a, b),
                        _ => {
                            return Err(ExoError::InvalidInput(
                                "window-manage op='move' requires x and y".to_string(),
                            ));
                        }
                    };
                    let (px, py) = resolve_pos(rx, ry);
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    SetWindowPos(
                        hwnd,
                        None,
                        px,
                        py,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    )
                    .map_err(|e| {
                        ExoError::InvalidInput(format!("SetWindowPos move failed: {e}"))
                    })?;
                    Ok(format!("window:moved:{}@({px},{py})", win.title))
                }
                "resize" => {
                    let (rw, rh) = match (w, h) {
                        (Some(a), Some(b)) => (a, b),
                        _ => {
                            return Err(ExoError::InvalidInput(
                                "window-manage op='resize' requires w and h".to_string(),
                            ));
                        }
                    };
                    let (pw, ph) = resolve_size(rw, rh);
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    SetWindowPos(
                        hwnd,
                        None,
                        0,
                        0,
                        pw,
                        ph,
                        SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                    )
                    .map_err(|e| {
                        ExoError::InvalidInput(format!("SetWindowPos resize failed: {e}"))
                    })?;
                    Ok(format!("window:resized:{}@({pw}x{ph})", win.title))
                }
                "bounds" | "set-bounds" | "place" => {
                    let mut flags: SET_WINDOW_POS_FLAGS = SWP_NOZORDER | SWP_NOACTIVATE;
                    let (px, py) = match (x, y) {
                        (Some(a), Some(b)) => resolve_pos(a, b),
                        _ => {
                            flags |= SWP_NOMOVE;
                            (win.bounds.x, win.bounds.y)
                        }
                    };
                    let (pw, ph) = match (w, h) {
                        (Some(a), Some(b)) => resolve_size(a, b),
                        _ => {
                            flags |= SWP_NOSIZE;
                            (win.bounds.w, win.bounds.h)
                        }
                    };
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    SetWindowPos(hwnd, None, px, py, pw, ph, flags).map_err(|e| {
                        ExoError::InvalidInput(format!("SetWindowPos bounds failed: {e}"))
                    })?;
                    Ok(format!("window:bounds:{}@({px},{py},{pw}x{ph})", win.title))
                }
                other => Err(ExoError::InvalidInput(format!(
                    "Unsupported window-manage op '{other}'"
                ))),
            }
        }
    }

    #[cfg(not(windows))]
    {
        let wid = win.hwnd.to_string();
        let hex_id = format!("0x{:x}", win.hwnd);
        match norm_op.as_str() {
            "maximize" | "max" => {
                if let Some(wmctrl) = exo_core::config::find_tool_binary(&[], &["wmctrl"]) {
                    let st = std::process::Command::new(wmctrl)
                        .args([
                            "-i",
                            "-r",
                            &hex_id,
                            "-b",
                            "add,maximized_vert,maximized_horz",
                        ])
                        .status()?;
                    if st.success() {
                        return Ok(format!("window:maximized:{}", win.title));
                    }
                }
                Err(ExoError::NotFound(
                    "Linux window maximize requires `wmctrl`".to_string(),
                ))
            }
            "minimize" | "min" => {
                if let Some(xdo) = exo_core::config::find_tool_binary(&[], &["xdotool"]) {
                    let st = std::process::Command::new(xdo)
                        .args(["windowminimize", &wid])
                        .status()?;
                    if st.success() {
                        return Ok(format!("window:minimized:{}", win.title));
                    }
                }
                Err(ExoError::NotFound(
                    "Linux window minimize requires `xdotool`".to_string(),
                ))
            }
            "restore" => {
                if let Some(wmctrl) = exo_core::config::find_tool_binary(&[], &["wmctrl"]) {
                    let _ = std::process::Command::new(wmctrl)
                        .args([
                            "-i",
                            "-r",
                            &hex_id,
                            "-b",
                            "remove,maximized_vert,maximized_horz",
                        ])
                        .status();
                }
                let _ = focus_window_by_hwnd(win.hwnd);
                Ok(format!("window:restored:{}", win.title))
            }
            _ => {
                let target_rect = if let Some(rect) =
                    compute_snap_rect(&norm_op, area, win.bounds.w, win.bounds.h)
                {
                    rect
                } else {
                    let (px, py) = match (x, y) {
                        (Some(a), Some(b)) => resolve_pos(a, b),
                        _ => (win.bounds.x, win.bounds.y),
                    };
                    let (pw, ph) = match (w, h) {
                        (Some(a), Some(b)) => resolve_size(a, b),
                        _ => (win.bounds.w.max(320), win.bounds.h.max(240)),
                    };
                    (px, py, pw, ph)
                };
                if let Some(xdo) = exo_core::config::find_tool_binary(&[], &["xdotool"]) {
                    let _ = std::process::Command::new(&xdo)
                        .args([
                            "windowmove",
                            &wid,
                            &target_rect.0.to_string(),
                            &target_rect.1.to_string(),
                        ])
                        .status()?;
                    let _ = std::process::Command::new(&xdo)
                        .args([
                            "windowsize",
                            &wid,
                            &target_rect.2.to_string(),
                            &target_rect.3.to_string(),
                        ])
                        .status()?;
                    return Ok(format!(
                        "window:{norm_op}:{}@({},{},{}x{})",
                        win.title, target_rect.0, target_rect.1, target_rect.2, target_rect.3
                    ));
                }
                Err(ExoError::NotFound(
                    "Linux window move/resize/snap requires `xdotool`".to_string(),
                ))
            }
        }
    }
}

/// Sends a non-blocking `WM_GETOBJECT` probe to wake dormant Chromium/Electron UIA trees on Windows.
pub fn wake_chromium_uia(hwnd_raw: isize) {
    #[cfg(windows)]
    {
        let hwnd = HWND(hwnd_raw as *mut c_void);
        let mut result = 0usize;
        unsafe {
            let _ = SendMessageTimeoutW(
                hwnd,
                WM_GETOBJECT,
                WPARAM(0),
                LPARAM(OBJID_CLIENT.0 as isize),
                SMTO_ABORTIFHUNG,
                150,
                Some(&mut result),
            );
        }
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd_raw;
    }
}
