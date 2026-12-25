//! Windows side of the Orb: the memory shared by the sessions, layered windows and text.

use std::ffi::c_void;
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::thread;

use crate::dpi_win32::{
    VirtualScreen, init_dpi_awareness, primary_monitor_bounds, virtual_screen_bounds,
};
use crate::orb_loop::{self, Canvas, Desk, Label, Line, TextCanvas, label_size};
use crate::orb_state::{Board, Slot, private_slot};
use crate::overlay_sdf::ORB_DIM;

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
    fn GetCursorPos(at: *mut Point) -> i32;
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
    fn GetCurrentProcess() -> *mut c_void;
    fn SetProcessWorkingSetSize(process: *mut c_void, least: usize, most: usize) -> i32;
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

/// They begin with the name of this product and end with the version of the shared block.
const SHM_NAME: &str = "Local\\TCA_Orb_v2";
const WAKE_NAME: &str = "Local\\TCA_OrbWake_v2";
const HOST_NAME: &str = "Local\\TCA_OrbHost_v2";

/// Name of a shared object. `TOTALCONTROLLER_ORB_BOARD` gives a set of its own to whoever wants to be
/// apart from the sessions of the user, such as a test.
fn shared_name(base: &str) -> Vec<u16> {
    match std::env::var("TOTALCONTROLLER_ORB_BOARD") {
        Ok(apart) if !apart.is_empty() => wide(&format!("{base}.{apart}")),
        _ => wide(base),
    }
}

/// The memory of every session, the signal that wakes the one that draws and the epoch in which
/// this process joined.
struct Shared {
    board: &'static Board,
    wake: usize,
    joined: u64,
}

/// Date of the binary of this process: the newest one draws.
fn build_date() -> u64 {
    std::env::current_exe()
        .and_then(|exe| exe.metadata()?.modified())
        .ok()
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(1, |age| age.as_millis() as u64)
}

/// Shared by the sessions of this user on this desktop. `None` if the system refuses.
fn shared() -> Option<&'static Shared> {
    static SHARED: OnceLock<Option<Shared>> = OnceLock::new();
    SHARED
        .get_or_init(|| unsafe {
            let bytes = std::mem::size_of::<Board>();
            let mapping = CreateFileMappingW(
                usize::MAX as *mut c_void,
                ptr::null(),
                PAGE_READWRITE,
                0,
                bytes as u32,
                shared_name(SHM_NAME).as_ptr(),
            );
            if mapping.is_null() {
                return None;
            }
            let view = MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, bytes);
            let wake = CreateEventW(ptr::null(), 0, 0, shared_name(WAKE_NAME).as_ptr());
            if view.is_null() || wake.is_null() {
                return None;
            }
            // The view lives as long as the process, and every field is an atomic for which any
            // value is valid.
            let board = &*(view as *const Board);
            let before = board.epoch();
            let joined = board.join(build_date())?;
            if joined != before {
                // Whoever draws may be asleep, and has to leave now.
                SetEvent(wake);
            }
            Some(Shared {
                board,
                wake: wake as usize,
                joined,
            })
        })
        .as_ref()
}

/// Takes a free slot, or that of a process that no longer exists.
pub fn claim_slot() -> &'static Slot {
    shared()
        .and_then(|s| s.board.claim(std::process::id(), process_alive))
        .unwrap_or_else(private_slot)
}

pub fn wake() {
    if let Some(shared) = shared() {
        unsafe {
            SetEvent(shared.wake as *mut c_void);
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
}

impl Canvas for Surface {
    fn size(&self) -> (i32, i32) {
        (self.width, self.height)
    }

    fn is_visible(&self) -> bool {
        self.visible
    }

    fn pixels(&mut self) -> &mut [u8] {
        let len = self.width as usize * self.height as usize * 4;
        unsafe { std::slice::from_raw_parts_mut(self.bits, len) }
    }

    fn present(&mut self, x: i32, y: i32, alpha: f32) {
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

    fn hide(&mut self) {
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
// Label and loop
// ---------------------------------------------------------------------------------------------

/// Text drawn by Windows on a surface.
struct Text {
    surface: Surface,
    title_font: *mut c_void,
    detail_font: *mut c_void,
}

impl Text {
    fn new() -> Option<Label<Self>> {
        // Until the process says that it knows about densities, Windows answers 100 %.
        init_dpi_awareness();
        unsafe {
            let scale = GetDpiForSystem().max(96) as f32 / 96.0;
            let (width, height) = label_size(scale);
            let surface = Surface::new(
                "TCA_OrbLabelWnd",
                "TotalControllerAI Orb label",
                width,
                height,
            )?;
            let face = wide("Segoe UI");
            let font = |line: Line, weight: i32| {
                // 4 = greyscale antialiasing: the text is used as a coverage mask.
                CreateFontW(
                    -(line.size() * scale).round() as i32,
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
            let text = Self {
                title_font: font(Line::Title, 600),
                detail_font: font(Line::Detail, 400),
                surface,
            };
            Some(Label::new(text, scale))
        }
    }

    fn select(&self, line: Line) {
        let font = match line {
            Line::Title => self.title_font,
            Line::Detail => self.detail_font,
        };
        unsafe {
            SelectObject(self.surface.dc, font);
        }
    }
}

impl TextCanvas for Text {
    type Canvas = Surface;

    fn canvas(&mut self) -> &mut Surface {
        &mut self.surface
    }

    fn measure(&mut self, line: Line, text: &str) -> f32 {
        self.select(line);
        let units: Vec<u16> = text.encode_utf16().collect();
        let mut size = Size { cx: 0, cy: 0 };
        unsafe {
            GetTextExtentPoint32W(
                self.surface.dc,
                units.as_ptr(),
                units.len() as i32,
                &mut size,
            );
        }
        size.cx as f32
    }

    fn write(&mut self, line: Line, x: i32, y: i32, text: &str) {
        self.select(line);
        let units: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            SetBkMode(self.surface.dc, 1);
            SetTextColor(self.surface.dc, 0x00FF_FFFF);
            TextOutW(self.surface.dc, x, y, units.as_ptr(), units.len() as i32);
            GdiFlush();
        }
    }
}

impl Drop for Text {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.title_font);
            DeleteObject(self.detail_font);
        }
    }
}

struct WindowsDesk(&'static Shared);

impl Desk for WindowsDesk {
    fn board(&self) -> &'static Board {
        self.0.board
    }

    fn drop_dead_sessions(&self) {
        self.0.board.drop_dead_sessions(process_alive);
    }

    fn pointer(&self) -> Option<(i32, i32)> {
        let mut at = Point { x: 0, y: 0 };
        (unsafe { GetCursorPos(&raw mut at) } != 0).then_some((at.x, at.y))
    }

    fn give_back_memory(&mut self) {
        unsafe {
            // What drawing needed goes back to the system; what is still used returns by itself,
            // without touching the disk.
            SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
        }
    }

    fn screen(&self) -> VirtualScreen {
        virtual_screen_bounds()
    }

    fn primary(&self) -> VirtualScreen {
        primary_monitor_bounds()
    }

    fn wants_calm(&self) -> bool {
        let mut animations: i32 = 1;
        let known = unsafe {
            SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                (&raw mut animations).cast(),
                0,
            )
        };
        known != 0 && animations == 0
    }

    fn begin_frame(&mut self) -> bool {
        pump_messages();
        true
    }

    fn sleep(&mut self) {
        let wake = [self.0.wake as *mut c_void];
        unsafe {
            MsgWaitForMultipleObjects(1, wake.as_ptr(), 0, INFINITE, QS_ALLINPUT);
        }
    }

    fn wait(&mut self, ms: u32, for_news: bool) {
        let wake = [self.0.wake as *mut c_void];
        unsafe {
            MsgWaitForMultipleObjects(u32::from(for_news), wake.as_ptr(), 0, ms, 0);
        }
    }
}

/// Starts the thread that draws, or waits to do so when the session that draws now ends.
pub fn start(shutdown: &'static AtomicBool) {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let _ = thread::Builder::new()
            .name("tca-orb".to_string())
            .spawn(move || unsafe {
                let Some(shared) = shared() else {
                    return;
                };
                let host = CreateMutexW(ptr::null(), 0, shared_name(HOST_NAME).as_ptr());
                if host.is_null() {
                    return;
                }
                WaitForSingleObject(host, INFINITE);
                // One that waited while a newer binary came does not get to draw.
                let is_ours = shared.board.epoch() == shared.joined;
                if is_ours && !shutdown.load(std::sync::atomic::Ordering::Acquire) {
                    let dim = ORB_DIM as i32;
                    if let Some(orb) = Surface::new("TCA_OrbWnd", "TotalControllerAI Orb", dim, dim)
                    {
                        let mut desk = WindowsDesk(shared);
                        orb_loop::run(&mut desk, orb, Text::new(), shared.joined, shutdown);
                    }
                }
                ReleaseMutex(host);
            });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orb_state::SHM_ABI_VERSION;

    #[test]
    fn shared_names_say_the_product_and_the_version() {
        for name in [SHM_NAME, WAKE_NAME, HOST_NAME] {
            assert!(name.starts_with("Local\\TCA_"), "{name}");
            assert!(name.ends_with(&format!("_v{SHM_ABI_VERSION}")), "{name}");
        }
    }

    #[test]
    fn a_slot_of_a_dead_process_is_reused() {
        assert!(process_alive(std::process::id()));
        assert!(!process_alive(u32::MAX - 3));
    }
}
