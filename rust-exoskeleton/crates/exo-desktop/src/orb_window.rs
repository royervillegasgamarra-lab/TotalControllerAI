//! Windows side of the Orb: the memory shared by the sessions, layered windows and the loop of
//! the process that draws.

use std::ffi::c_void;
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::dpi_win32::{primary_monitor_bounds, virtual_screen_bounds};
use crate::orb_state::{MAX_SESSIONS, Slot, Snapshot, choose, now_ms, private_slot, subtitle};
use crate::overlay::{compute_impact_envelope, compute_standoff_goal, compute_target_reach};
use crate::overlay_sdf::{
    ORB_BUF_BYTES, ORB_DIM, OrbRenderParams, OrbState, PixelOrder, accent_rgb, render_orb_frame,
};

#[repr(C)]
#[derive(Clone, Copy)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Size {
    cx: i32,
    cy: i32,
}

#[repr(C)]
struct Msg {
    hwnd: *mut c_void,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    pt: Point,
}

#[repr(C)]
struct WndClassW {
    style: u32,
    wnd_proc: Option<unsafe extern "system" fn(*mut c_void, u32, usize, isize) -> isize>,
    cls_extra: i32,
    wnd_extra: i32,
    instance: *mut c_void,
    icon: *mut c_void,
    cursor: *mut c_void,
    background: *mut c_void,
    menu_name: *const u16,
    class_name: *const u16,
}

#[repr(C)]
struct BitmapInfo {
    size: u32,
    width: i32,
    height: i32,
    planes: u16,
    bit_count: u16,
    compression: u32,
    size_image: u32,
    x_pels: i32,
    y_pels: i32,
    clr_used: u32,
    clr_important: u32,
    colors: [u32; 1],
}

#[repr(C)]
struct BlendFunction {
    op: u8,
    flags: u8,
    constant_alpha: u8,
    alpha_format: u8,
}

const WS_POPUP: u32 = 0x8000_0000;
/// Topmost, click-through, out of the task bar, per-pixel alpha, never takes the focus.
const EX_STYLE: u32 = 0x0000_0008 | 0x0000_0020 | 0x0000_0080 | 0x0008_0000 | 0x0800_0000;
const ULW_ALPHA: u32 = 2;
const AC_SRC_ALPHA: u8 = 1;
const SW_HIDE: i32 = 0;
const SW_SHOWNOACTIVATE: i32 = 4;
const WDA_EXCLUDEFROMCAPTURE: u32 = 0x11;
const PM_REMOVE: u32 = 1;
const QS_ALLINPUT: u32 = 0x04FF;
const INFINITE: u32 = u32::MAX;
const PAGE_READWRITE: u32 = 4;
const FILE_MAP_ALL_ACCESS: u32 = 0x000F_001F;
const SYNCHRONIZE: u32 = 0x0010_0000;
const WAIT_TIMEOUT: u32 = 0x102;
const ERROR_ACCESS_DENIED: u32 = 5;
const SPI_GETCLIENTAREAANIMATION: u32 = 0x1042;

#[link(name = "user32")]
unsafe extern "system" {
    fn RegisterClassW(wc: *const WndClassW) -> u16;
    #[allow(clippy::too_many_arguments)]
    fn CreateWindowExW(
        ex_style: u32,
        class_name: *const u16,
        window_name: *const u16,
        style: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        parent: *mut c_void,
        menu: *mut c_void,
        instance: *mut c_void,
        param: *mut c_void,
    ) -> *mut c_void;
    fn UpdateLayeredWindow(
        hwnd: *mut c_void,
        hdc_dst: *mut c_void,
        dst: *const Point,
        size: *const Size,
        hdc_src: *mut c_void,
        src: *const Point,
        key: u32,
        blend: *const BlendFunction,
        flags: u32,
    ) -> i32;
    fn ShowWindow(hwnd: *mut c_void, cmd: i32) -> i32;
    fn SetWindowDisplayAffinity(hwnd: *mut c_void, affinity: u32) -> i32;
    fn DestroyWindow(hwnd: *mut c_void) -> i32;
    fn PeekMessageW(msg: *mut Msg, hwnd: *mut c_void, min: u32, max: u32, remove: u32) -> i32;
    fn TranslateMessage(msg: *const Msg) -> i32;
    fn DispatchMessageW(msg: *const Msg) -> isize;
    fn DefWindowProcW(hwnd: *mut c_void, msg: u32, wp: usize, lp: isize) -> isize;
    fn GetDC(hwnd: *mut c_void) -> *mut c_void;
    fn ReleaseDC(hwnd: *mut c_void, hdc: *mut c_void) -> i32;
    fn GetDpiForSystem() -> u32;
    fn SystemParametersInfoW(action: u32, param: u32, value: *mut c_void, ini: u32) -> i32;
    fn MsgWaitForMultipleObjects(
        count: u32,
        handles: *const *mut c_void,
        all: i32,
        timeout_ms: u32,
        wake_mask: u32,
    ) -> u32;
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateCompatibleDC(hdc: *mut c_void) -> *mut c_void;
    fn DeleteDC(hdc: *mut c_void) -> i32;
    fn CreateDIBSection(
        hdc: *mut c_void,
        info: *const BitmapInfo,
        usage: u32,
        bits: *mut *mut c_void,
        section: *mut c_void,
        offset: u32,
    ) -> *mut c_void;
    fn SelectObject(hdc: *mut c_void, obj: *mut c_void) -> *mut c_void;
    fn DeleteObject(obj: *mut c_void) -> i32;
    #[allow(clippy::too_many_arguments)]
    fn CreateFontW(
        height: i32,
        width: i32,
        escapement: i32,
        orientation: i32,
        weight: i32,
        italic: u32,
        underline: u32,
        strike_out: u32,
        charset: u32,
        out_precision: u32,
        clip_precision: u32,
        quality: u32,
        pitch: u32,
        face: *const u16,
    ) -> *mut c_void;
    fn SetTextColor(hdc: *mut c_void, color: u32) -> u32;
    fn SetBkMode(hdc: *mut c_void, mode: i32) -> i32;
    fn TextOutW(hdc: *mut c_void, x: i32, y: i32, text: *const u16, len: i32) -> i32;
    fn GetTextExtentPoint32W(hdc: *mut c_void, text: *const u16, len: i32, size: *mut Size) -> i32;
    fn GdiFlush() -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateFileMappingW(
        file: *mut c_void,
        security: *const c_void,
        protect: u32,
        size_high: u32,
        size_low: u32,
        name: *const u16,
    ) -> *mut c_void;
    fn MapViewOfFile(
        mapping: *mut c_void,
        access: u32,
        offset_high: u32,
        offset_low: u32,
        bytes: usize,
    ) -> *mut c_void;
    fn CreateMutexW(security: *const c_void, initial_owner: i32, name: *const u16) -> *mut c_void;
    fn ReleaseMutex(mutex: *mut c_void) -> i32;
    fn CreateEventW(
        security: *const c_void,
        manual: i32,
        initial: i32,
        name: *const u16,
    ) -> *mut c_void;
    fn SetEvent(event: *mut c_void) -> i32;
    fn WaitForSingleObject(handle: *mut c_void, timeout_ms: u32) -> u32;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn GetLastError() -> u32;
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn process_alive(pid: u32) -> bool {
    if pid == std::process::id() {
        return true;
    }
    unsafe {
        let handle = OpenProcess(SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            return GetLastError() == ERROR_ACCESS_DENIED;
        }
        let alive = WaitForSingleObject(handle, 0) == WAIT_TIMEOUT;
        CloseHandle(handle);
        alive
    }
}

// ---------------------------------------------------------------------------------------------
// Shared memory
// ---------------------------------------------------------------------------------------------

/// The slots of every session and the signal that wakes the one that draws.
struct Board {
    slots: &'static [Slot; MAX_SESSIONS],
    wake: usize,
}

/// Shared by the sessions of this user on this desktop. `None` if the system refuses.
fn board() -> Option<&'static Board> {
    static BOARD: OnceLock<Option<Board>> = OnceLock::new();
    BOARD
        .get_or_init(|| unsafe {
            let bytes = std::mem::size_of::<[Slot; MAX_SESSIONS]>();
            let mapping = CreateFileMappingW(
                usize::MAX as *mut c_void,
                ptr::null(),
                PAGE_READWRITE,
                0,
                bytes as u32,
                wide("Local\\TotalControllerAI_Orb_1").as_ptr(),
            );
            if mapping.is_null() {
                return None;
            }
            let view = MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, bytes);
            let wake = CreateEventW(
                ptr::null(),
                0,
                0,
                wide("Local\\TotalControllerAI_OrbWake").as_ptr(),
            );
            if view.is_null() || wake.is_null() {
                return None;
            }
            Some(Board {
                // The view lives as long as the process, and every field is an atomic for which
                // any value is valid.
                slots: &*(view as *const [Slot; MAX_SESSIONS]),
                wake: wake as usize,
            })
        })
        .as_ref()
}

/// Takes a free slot, or that of a process that no longer exists.
pub fn claim_slot() -> &'static Slot {
    let Some(board) = board() else {
        return private_slot();
    };
    let me = std::process::id();
    for slot in board.slots {
        let owner = slot.pid.load(Ordering::Acquire);
        if (owner == 0 || !process_alive(owner))
            && slot
                .pid
                .compare_exchange(owner, me, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            slot.clear();
            return slot;
        }
    }
    private_slot()
}

pub fn wake() {
    if let Some(board) = board() {
        unsafe {
            SetEvent(board.wake as *mut c_void);
        }
    }
}

fn drop_dead_sessions(board: &Board) {
    for slot in board.slots {
        let pid = slot.pid.load(Ordering::Acquire);
        if pid != 0 && !process_alive(pid) {
            slot.clear();
            let _ = slot
                .pid
                .compare_exchange(pid, 0, Ordering::AcqRel, Ordering::Acquire);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Layered windows
// ---------------------------------------------------------------------------------------------

unsafe extern "system" fn window_proc(hwnd: *mut c_void, msg: u32, wp: usize, lp: isize) -> isize {
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

/// A click-through window with its own 32-bit bitmap, hidden from screen captures.
pub struct Surface {
    hwnd: *mut c_void,
    screen_dc: *mut c_void,
    dc: *mut c_void,
    bitmap: *mut c_void,
    previous: *mut c_void,
    bits: *mut u8,
    width: i32,
    height: i32,
    visible: bool,
}

impl Surface {
    pub fn new(class: &str, title: &str, width: i32, height: i32) -> Option<Self> {
        unsafe {
            let (class, title) = (wide(class), wide(title));
            let wc = WndClassW {
                style: 0,
                wnd_proc: Some(window_proc),
                cls_extra: 0,
                wnd_extra: 0,
                instance: ptr::null_mut(),
                icon: ptr::null_mut(),
                cursor: ptr::null_mut(),
                background: ptr::null_mut(),
                menu_name: ptr::null(),
                class_name: class.as_ptr(),
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                EX_STYLE,
                class.as_ptr(),
                title.as_ptr(),
                WS_POPUP,
                0,
                0,
                width,
                height,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            );
            if hwnd.is_null() {
                return None;
            }
            // Only for recording or checking the Orb itself; screenshots taken for the model
            // must not contain it.
            if std::env::var("TOTALCONTROLLER_ORB_CAPTURE").as_deref() != Ok("1") {
                SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            }
            let screen_dc = GetDC(ptr::null_mut());
            let dc = CreateCompatibleDC(screen_dc);
            let info = BitmapInfo {
                size: 40,
                width,
                height: -height,
                planes: 1,
                bit_count: 32,
                compression: 0,
                size_image: 0,
                x_pels: 0,
                y_pels: 0,
                clr_used: 0,
                clr_important: 0,
                colors: [0],
            };
            let mut bits: *mut c_void = ptr::null_mut();
            let bitmap = CreateDIBSection(dc, &info, 0, &mut bits, ptr::null_mut(), 0);
            let previous = if bitmap.is_null() {
                ptr::null_mut()
            } else {
                SelectObject(dc, bitmap)
            };
            let surface = Self {
                hwnd,
                screen_dc,
                dc,
                bitmap,
                previous,
                bits: bits.cast(),
                width,
                height,
                visible: false,
            };
            // Dropping it frees whatever could be created.
            (!surface.bits.is_null()).then_some(surface)
        }
    }

    pub fn pixels(&mut self) -> &mut [u8] {
        let len = self.width as usize * self.height as usize * 4;
        unsafe { std::slice::from_raw_parts_mut(self.bits, len) }
    }

    pub fn present(&mut self, x: i32, y: i32, alpha: f32) {
        let blend = BlendFunction {
            op: 0,
            flags: 0,
            constant_alpha: (alpha.clamp(0.0, 1.0) * 255.0).round() as u8,
            alpha_format: AC_SRC_ALPHA,
        };
        let size = Size {
            cx: self.width,
            cy: self.height,
        };
        unsafe {
            UpdateLayeredWindow(
                self.hwnd,
                self.screen_dc,
                &Point { x, y },
                &size,
                self.dc,
                &Point { x: 0, y: 0 },
                0,
                &blend,
                ULW_ALPHA,
            );
            if !self.visible {
                self.visible = true;
                ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
        }
    }

    pub fn hide(&mut self) {
        if self.visible {
            self.visible = false;
            unsafe {
                ShowWindow(self.hwnd, SW_HIDE);
            }
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            if !self.bitmap.is_null() {
                SelectObject(self.dc, self.previous);
                DeleteObject(self.bitmap);
            }
            DeleteDC(self.dc);
            ReleaseDC(ptr::null_mut(), self.screen_dc);
            DestroyWindow(self.hwnd);
        }
    }
}

/// Dispatches what is queued. Without this the desktop would consider the windows hung.
pub fn pump_messages() {
    unsafe {
        let mut msg: Msg = std::mem::zeroed();
        while PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Label
// ---------------------------------------------------------------------------------------------

/// Geometry and colours of the label, apart from the text.
pub struct Pill {
    pub scale: f32,
    pub width: f32,
    /// The Orb is at the left of the label.
    pub orb_at_left: bool,
    pub accent: [f32; 3],
    pub progress: Option<f32>,
    /// First row of the second line of text.
    pub second_line: i32,
}

/// Turns text drawn in white on black into the finished label, in premultiplied BGRA.
pub fn compose_pill(pixels: &mut [u8], width: i32, height: i32, pill: &Pill) {
    let s = pill.scale;
    let x0 = if pill.orb_at_left {
        0.0
    } else {
        width as f32 - pill.width
    };
    let (w, h) = (pill.width, height as f32);
    let radius = 13.0 * s;
    let bar_top = h - 4.0 * s;
    let (rows, _) = pixels.as_chunks_mut::<4>();
    for (i, px) in rows.iter_mut().enumerate() {
        let (col, row) = ((i as i32 % width) as f32, i as i32 / width);
        let text = f32::from(px[0].max(px[1]).max(px[2])) / 255.0;
        let (x, y) = (col + 0.5 - x0, row as f32 + 0.5);
        // Signed distance to the rounded rectangle: negative inside.
        let qx = (x - w * 0.5).abs() - (w * 0.5 - radius);
        let qy = (y - h * 0.5).abs() - (h * 0.5 - radius);
        let d = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - radius;
        let inside = (0.5 - d).clamp(0.0, 1.0);
        if inside <= 0.0 {
            *px = [0; 4];
            continue;
        }
        let mut rgb = [0.045, 0.055, 0.085];
        let mix = |rgb: &mut [f32; 3], to: [f32; 3], t: f32| {
            for (c, target) in rgb.iter_mut().zip(to) {
                *c += (target - *c) * t;
            }
        };
        let edge = (1.0 - (d + 0.8 * s).abs() / (1.0 * s)).clamp(0.0, 1.0);
        mix(&mut rgb, pill.accent, edge * 0.55);
        if let Some(done) = pill.progress
            && y > bar_top
        {
            let reached = x <= w * done.clamp(0.0, 1.0);
            mix(&mut rgb, pill.accent, if reached { 0.95 } else { 0.18 });
        }
        let ink = if row < pill.second_line {
            [1.0, 1.0, 1.0]
        } else {
            let a = pill.accent;
            [0.35 + a[0] * 0.6, 0.35 + a[1] * 0.6, 0.35 + a[2] * 0.6]
        };
        mix(&mut rgb, ink, text);
        let alpha = inside * (0.86 + 0.14 * text.max(edge * 0.5));
        let byte = |c: f32| (c.clamp(0.0, 1.0) * alpha * 255.0) as u8;
        *px = [
            byte(rgb[2]),
            byte(rgb[1]),
            byte(rgb[0]),
            (alpha * 255.0).round() as u8,
        ];
    }
}

/// Everything that changes how the label looks. While it is equal nothing is drawn again.
#[derive(Clone, PartialEq)]
struct LabelContent {
    title: String,
    detail: String,
    state: OrbState,
    /// In thousandths.
    progress: Option<u32>,
    orb_at_left: bool,
}

struct Label {
    surface: Surface,
    title_font: *mut c_void,
    detail_font: *mut c_void,
    scale: f32,
    drawn: Option<LabelContent>,
}

impl Label {
    fn new() -> Option<Self> {
        unsafe {
            let scale = GetDpiForSystem().max(96) as f32 / 96.0;
            let surface = Surface::new(
                "TCA_OrbLabelWnd",
                "TotalControllerAI Orb label",
                (400.0 * scale) as i32,
                (50.0 * scale) as i32,
            )?;
            let face = wide("Segoe UI");
            let font = |px: f32, weight: i32| {
                // 4 = greyscale antialiasing: the text is used as a coverage mask.
                CreateFontW(
                    -(px * scale).round() as i32,
                    0,
                    0,
                    0,
                    weight,
                    0,
                    0,
                    0,
                    1,
                    0,
                    0,
                    4,
                    0,
                    face.as_ptr(),
                )
            };
            Some(Self {
                title_font: font(16.0, 600),
                detail_font: font(12.0, 400),
                surface,
                scale,
                drawn: None,
            })
        }
    }

    fn draw(&mut self, content: &LabelContent) {
        if self.drawn.as_ref() == Some(content) {
            return;
        }
        let (width, height, s) = (self.surface.width, self.surface.height, self.scale);
        self.surface.pixels().fill(0);
        let dc = self.surface.dc;
        let pad = 14.0 * s;
        unsafe {
            SetBkMode(dc, 1);
            SetTextColor(dc, 0x00FF_FFFF);
            let measure = |font: *mut c_void, text: &str| {
                SelectObject(dc, font);
                let units: Vec<u16> = text.encode_utf16().collect();
                let mut size = Size { cx: 0, cy: 0 };
                GetTextExtentPoint32W(dc, units.as_ptr(), units.len() as i32, &mut size);
                (units, size.cx as f32)
            };
            let room = width as f32 - 2.0 * pad;
            let mut title = content.title.clone();
            while measure(self.title_font, &title).1 > room && title.chars().count() > 2 {
                title.truncate(title.trim_end_matches('…').trim_end().len());
                title.pop();
                title.push('…');
            }
            let lines = [
                (self.title_font, title.as_str(), 5.0 * s),
                (self.detail_font, content.detail.as_str(), 26.0 * s),
            ];
            let text_width = lines
                .iter()
                .map(|(font, text, _)| measure(*font, text).1)
                .fold(0.0, f32::max);
            let pill_width = (text_width + 2.0 * pad).min(width as f32);
            let x0 = if content.orb_at_left {
                0.0
            } else {
                width as f32 - pill_width
            };
            for (font, text, y) in lines {
                let (units, _) = measure(font, text);
                TextOutW(
                    dc,
                    (x0 + pad) as i32,
                    y as i32,
                    units.as_ptr(),
                    units.len() as i32,
                );
            }
            GdiFlush();
            let pill = Pill {
                scale: s,
                width: pill_width,
                orb_at_left: content.orb_at_left,
                accent: accent_rgb(content.state),
                progress: content.progress.map(|p| p as f32 / 1_000.0),
                second_line: (27.0 * s) as i32,
            };
            compose_pill(self.surface.pixels(), width, height, &pill);
        }
        self.drawn = Some(content.clone());
    }

    /// Next to the Orb, on the side where there is room.
    fn show(&mut self, shown: &Snapshot, detail: String, orb: (f32, f32), alpha: f32) {
        let screen = virtual_screen_bounds();
        let (width, height) = (self.surface.width as f32, self.surface.height as f32);
        let dim = ORB_DIM as f32;
        // The sphere is smaller than its window; the hands may touch the label.
        let overlap = 14.0;
        let orb_at_left = orb.0 - width + overlap < screen.x as f32;
        let content = LabelContent {
            title: if shown.label.is_empty() {
                "TotalControllerAI".to_string()
            } else {
                shown.label.clone()
            },
            detail,
            state: shown.orb(),
            progress: shown
                .progress
                .map(|(done, total)| done * 1_000 / total.max(1)),
            orb_at_left,
        };
        self.draw(&content);
        let x = if orb_at_left {
            orb.0 + dim - overlap
        } else {
            orb.0 - width + overlap
        };
        let y = orb.1 + (dim - height) * 0.5;
        self.surface.present(x as i32, y as i32, alpha);
    }
}

impl Drop for Label {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.title_font);
            DeleteObject(self.detail_font);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The loop
// ---------------------------------------------------------------------------------------------

/// The user asked Windows, or us, for less movement.
fn reduced_motion() -> bool {
    match std::env::var("TOTALCONTROLLER_ORB_MOTION").as_deref() {
        Ok("reduced") => true,
        Ok("full") => false,
        _ => unsafe {
            let mut animations: i32 = 1;
            SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                (&raw mut animations).cast(),
                0,
            ) != 0
                && animations == 0
        },
    }
}

/// Starts the thread that draws, or waits to do so when the session that draws now ends.
pub fn start(shutdown: &'static AtomicBool) {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let _ = thread::Builder::new()
            .name("tca-orb".to_string())
            .spawn(move || unsafe {
                let Some(board) = board() else {
                    return;
                };
                let host = CreateMutexW(
                    ptr::null(),
                    0,
                    wide("Local\\TotalControllerAI_OrbHost").as_ptr(),
                );
                if host.is_null() {
                    return;
                }
                WaitForSingleObject(host, INFINITE);
                if !shutdown.load(Ordering::Acquire) {
                    run(board, shutdown);
                }
                ReleaseMutex(host);
            });
    });
}

fn run(board: &Board, shutdown: &AtomicBool) {
    let dim = ORB_DIM as i32;
    let (Some(mut orb), mut label) = (
        Surface::new("TCA_OrbWnd", "TotalControllerAI Orb", dim, dim),
        Label::new(),
    ) else {
        return;
    };
    let calm = reduced_motion();
    let half = dim as f32 * 0.5;
    let wake = [board.wake as *mut c_void];
    let (mut x, mut y, mut vx, mut vy) = (0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32);
    let (mut phase, mut visibility, mut work) = (0.0_f32, 0.0_f32, 0.0_f32);
    let mut current: Option<usize> = None;
    let mut since = 0u64;
    let mut last_shown = Snapshot::default();
    let mut last_frame = Instant::now();
    let mut last_census = Instant::now();

    while !shutdown.load(Ordering::Acquire) {
        pump_messages();
        let now = now_ms();
        let sessions: Vec<Snapshot> = board.slots.iter().map(Slot::snapshot).collect();
        let chosen = choose(&sessions, now, current, since);
        if chosen != current {
            current = chosen;
            since = now;
        }
        if let Some(i) = chosen {
            last_shown = sessions[i].clone();
        }
        let shown = &last_shown;
        let active = chosen.is_some() && shown.is_active(now);
        if last_census.elapsed() > Duration::from_secs(2) {
            drop_dead_sessions(board);
            last_census = Instant::now();
        }

        if chosen.is_none() && visibility <= 0.01 {
            // Nothing to show: no windows and no processor until someone calls.
            orb.hide();
            if let Some(label) = &mut label {
                label.surface.hide();
            }
            unsafe {
                MsgWaitForMultipleObjects(1, wake.as_ptr(), 0, INFINITE, QS_ALLINPUT);
            }
            last_frame = Instant::now();
            continue;
        }

        let screen = virtual_screen_bounds();
        let primary = primary_monitor_bounds();
        let home = (
            (primary.x + primary.w - dim - 24) as f32,
            (primary.y + primary.h - dim - 68) as f32,
        );
        let target = shown.target.filter(|_| active);
        let goal = match target {
            Some((tx, ty)) => {
                let from = if orb.visible { (x, y) } else { home };
                compute_standoff_goal(tx, ty, from.0 + half, from.1 + half, screen, dim)
            }
            None if calm => home,
            None => (home.0, home.1 + (phase * 0.9).sin() * 3.5),
        };
        let dt = last_frame.elapsed().as_secs_f32().clamp(0.008, 0.06);
        last_frame = Instant::now();
        let ticks = dt * 60.0;

        if !orb.visible {
            // Appears a little before its goal and glides in.
            let (dx, dy) = (home.0 - goal.0, home.1 - goal.1);
            let len = dx.hypot(dy).max(1.0);
            let lead = if calm { 0.0 } else { len.min(92.0) / len };
            (x, y) = (goal.0 + dx * lead, goal.1 + dy * lead);
            (vx, vy) = (0.0, 0.0);
        }
        if calm {
            (x, y, vx, vy) = (goal.0, goal.1, 0.0, 0.0);
        } else {
            let stiffness = if target.is_some() { 0.22 } else { 0.13 };
            let damping = 0.76_f32.powf(ticks);
            vx = ((vx + (goal.0 - x) * stiffness * ticks) * damping).clamp(-42.0, 42.0);
            vy = ((vy + (goal.1 - y) * stiffness * ticks) * damping).clamp(-42.0, 42.0);
            x += vx * ticks;
            y += vy * ticks;
        }
        phase += dt * if calm { 0.4 } else { 1.75 };

        let presence = match (chosen, active) {
            (None, _) => 0.0,
            (_, true) => 1.0,
            (_, false) => 0.55,
        };
        visibility = if presence > visibility {
            (visibility + dt * 7.0).min(presence)
        } else {
            (visibility - dt * 2.5).max(presence)
        };
        let since_pulse = now.saturating_sub(shown.pulse);
        let effort = if !active || calm || shown.orb() == OrbState::Waiting {
            0.0
        } else if since_pulse < 550 {
            1.0
        } else {
            0.72 + 0.18 * (phase * 3.0).sin().abs()
        };
        work += (effort - work) * (dt * 10.0).min(1.0);

        let reach = target.map_or((0.0, 0.0), |(tx, ty)| {
            compute_target_reach(x, y, tx, ty, dim)
        });
        if let Ok(frame) = <&mut [u8; ORB_BUF_BYTES]>::try_from(orb.pixels()) {
            render_orb_frame(
                frame,
                &OrbRenderParams {
                    state: if active { shown.orb() } else { OrbState::Idle },
                    phase,
                    vel_x: vx,
                    vel_y: vy,
                    visibility,
                    work_energy: work,
                    reach_x: reach.0,
                    reach_y: reach.1,
                    impact_pulse: compute_impact_envelope(now, shown.impact),
                    progress: shown
                        .progress
                        .filter(|_| active)
                        .map(|(done, total)| done as f32 / total.max(1) as f32),
                    order: PixelOrder::BgraPremul,
                    ..OrbRenderParams::default()
                },
            );
        }
        orb.present(x.round() as i32, y.round() as i32, 1.0);
        if let Some(label) = &mut label {
            // Resting, the Orb is enough. Quick calls do not deserve a flash of text either.
            let settled = !shown.label.is_empty()
                && (shown.in_flight == 0 || now.saturating_sub(shown.started) > 120);
            if active && settled {
                label.show(shown, subtitle(shown, &sessions, now), (x, y), visibility);
            } else if !active {
                label.surface.hide();
            }
        }

        // Smooth while it works, slow while it rests. Any news wakes it at once.
        let frame = Duration::from_millis(if active && !calm { 16 } else { 50 });
        let left = frame.saturating_sub(last_frame.elapsed());
        unsafe {
            MsgWaitForMultipleObjects(
                u32::from(!active),
                wake.as_ptr(),
                0,
                (left.as_millis() as u32).max(1),
                0,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_is_valid_premultiplied_and_shows_text_and_progress() {
        let (w, h) = (200, 50);
        let mut px = vec![0u8; (w * h * 4) as usize];
        let at = |x: i32, y: i32| ((y * w + x) * 4) as usize;
        px[at(120, 15)..at(120, 15) + 3].fill(255);
        let pill = Pill {
            scale: 1.0,
            width: 150.0,
            orb_at_left: false,
            accent: [0.0, 1.0, 0.0],
            progress: Some(0.5),
            second_line: 27,
        };
        compose_pill(&mut px, w, h, &pill);
        for p in px.as_chunks::<4>().0 {
            assert!(p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]);
        }
        assert_eq!(px[at(10, 25) + 3], 0, "outside the pill");
        assert_eq!(px[at(50, 0) + 3], 0, "rounded corner");
        assert!(px[at(120, 15)] > 240, "text is white");
        assert!(
            px[at(80, 47) + 1] > 150 && px[at(180, 47) + 1] < 110,
            "half the bar"
        );
    }

    #[test]
    fn a_slot_of_a_dead_process_is_reused() {
        assert!(process_alive(std::process::id()));
        assert!(!process_alive(u32::MAX - 3));
    }
}
