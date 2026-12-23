//! Keeping what the user had copied while a text is pasted through the clipboard.

use std::time::Duration;

#[cfg(not(windows))]
pub struct Saved(String);

#[cfg(not(windows))]
impl Saved {
    pub fn take() -> Option<Self> {
        crate::actions::clipboard_read_text().ok().map(Self)
    }

    pub fn restore_after(self, wait: Duration) -> bool {
        std::thread::sleep(wait);
        crate::actions::clipboard_write_text(&self.0).is_ok()
    }
}

#[cfg(windows)]
pub use win::Saved;

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::ptr;

    use super::*;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(owner: *mut c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn EnumClipboardFormats(format: u32) -> u32;
        fn GetClipboardData(format: u32) -> *mut c_void;
        fn SetClipboardData(format: u32, data: *mut c_void) -> *mut c_void;
        fn GetClipboardSequenceNumber() -> u32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalAlloc(flags: u32, bytes: usize) -> *mut c_void;
        fn GlobalLock(mem: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(mem: *mut c_void) -> i32;
        fn GlobalSize(mem: *mut c_void) -> usize;
        fn GlobalFree(mem: *mut c_void) -> *mut c_void;
    }

    const MOVEABLE: u32 = 2;
    const MOST_BYTES: usize = 64 * 1024 * 1024;

    pub struct Saved(Vec<(u32, Vec<u8>)>);

    struct Open;

    impl Open {
        fn new() -> Option<Self> {
            (0..10).find_map(|_| {
                if unsafe { OpenClipboard(ptr::null_mut()) } != 0 {
                    return Some(Self);
                }
                std::thread::sleep(Duration::from_millis(15));
                None
            })
        }
    }

    impl Drop for Open {
        fn drop(&mut self) {
            unsafe { CloseClipboard() };
        }
    }

    /// These are not blocks of memory. Windows makes a bitmap again from its DIB.
    fn is_memory(format: u32) -> bool {
        !matches!(format, 2 | 3 | 9 | 14 | 0x80..=0x8e | 0x200..=0x3ff)
    }

    impl Saved {
        /// Every format, so pictures, files and rich text survive too.
        pub fn take() -> Option<Self> {
            let _open = Open::new()?;
            let mut formats = Vec::new();
            let (mut format, mut total) = (0, 0);
            loop {
                format = unsafe { EnumClipboardFormats(format) };
                if format == 0 {
                    return Some(Self(formats));
                }
                if !is_memory(format) {
                    continue;
                }
                unsafe {
                    let mem = GetClipboardData(format);
                    if mem.is_null() {
                        continue;
                    }
                    let (data, size) = (GlobalLock(mem), GlobalSize(mem));
                    if data.is_null() {
                        continue;
                    }
                    total += size;
                    if total <= MOST_BYTES {
                        let bytes = std::slice::from_raw_parts(data.cast::<u8>(), size).to_vec();
                        formats.push((format, bytes));
                    }
                    GlobalUnlock(mem);
                }
                if total > MOST_BYTES {
                    return None;
                }
            }
        }

        /// Puts it back, unless someone copied something else in the meantime.
        pub fn restore_after(self, wait: Duration) -> bool {
            let written = unsafe { GetClipboardSequenceNumber() };
            std::thread::sleep(wait);
            if unsafe { GetClipboardSequenceNumber() } != written {
                return false;
            }
            let Some(_open) = Open::new() else {
                return false;
            };
            unsafe { EmptyClipboard() };
            for (format, bytes) in &self.0 {
                unsafe {
                    let mem = GlobalAlloc(MOVEABLE, bytes.len().max(1));
                    if mem.is_null() {
                        return false;
                    }
                    let to = GlobalLock(mem);
                    if to.is_null() {
                        GlobalFree(mem);
                        return false;
                    }
                    ptr::copy_nonoverlapping(bytes.as_ptr(), to.cast::<u8>(), bytes.len());
                    GlobalUnlock(mem);
                    // From here on the memory belongs to the system.
                    if SetClipboardData(*format, mem).is_null() {
                        GlobalFree(mem);
                    }
                }
            }
            true
        }
    }
}
