//! Windows native implementation of `PlatformBackend`:
//! Win32 + COM UIA + Windows.Media.Ocr + SendInput + winmm.dll.

use std::ptr;

use exo_core::Result;
use exo_core::config::ControlPaths;

use crate::actions::{click_physical_win32, send_hotkey_win32, type_unicode_text_win32};
use crate::capture::{CaptureOptions, CaptureReport, capture_screen_with_options};
use crate::dpi_win32::{WindowInfo, list_windows_win32};
use crate::killswitch::KillSwitch;
use crate::ocr::{OcrObserveReport, observe_screen_ocr_win32};
use crate::platform::PlatformBackend;
use crate::uia::{UiaObserveReport, execute_uia_pattern_win32, inspect_window_uia_win32};

#[link(name = "winmm")]
unsafe extern "system" {
    fn PlaySoundA(psz_sound: *const u8, hmod: *mut std::ffi::c_void, fdw_sound: u32) -> i32;
}

const SND_ASYNC: u32 = 0x0001;
const SND_NODEFAULT: u32 = 0x0002;
const SND_MEMORY: u32 = 0x0004;

pub struct WindowsBackend;

pub static WINDOWS_BACKEND: WindowsBackend = WindowsBackend;

impl PlatformBackend for WindowsBackend {
    fn list_windows(&self) -> Vec<WindowInfo> {
        list_windows_win32()
    }

    fn inspect_accessibility_tree(
        &self,
        title_query: Option<&str>,
        max_nodes: usize,
    ) -> Result<UiaObserveReport> {
        inspect_window_uia_win32(title_query, max_nodes)
    }

    fn execute_accessibility_pattern(
        &self,
        ref_id: &str,
        op: &str,
        value: Option<&str>,
    ) -> Result<String> {
        execute_uia_pattern_win32(ref_id, op, value)
    }

    fn inject_click(
        &self,
        x: i32,
        y: i32,
        button: &str,
        kill_switch: &KillSwitch,
    ) -> Result<String> {
        click_physical_win32(x, y, button, kill_switch)
    }

    fn inject_type(&self, text: &str, kill_switch: &KillSwitch) -> Result<String> {
        type_unicode_text_win32(text, kill_switch)
    }

    fn inject_hotkey(&self, combo: &str) -> Result<String> {
        send_hotkey_win32(combo)
    }

    fn capture_screen(
        &self,
        paths: &ControlPaths,
        opts: &CaptureOptions<'_>,
    ) -> Result<CaptureReport> {
        capture_screen_with_options(paths, opts)
    }

    fn run_ocr(
        &self,
        window_title: Option<&str>,
        lang: Option<&str>,
        limit: usize,
    ) -> Result<OcrObserveReport> {
        observe_screen_ocr_win32(window_title, lang, limit)
    }

    fn poll_killswitch(&self, kill_switch: &KillSwitch) -> bool {
        kill_switch.is_aborted()
    }

    fn play_wav_bytes(&self, wav_bytes: &'static [u8]) {
        unsafe {
            let _ = PlaySoundA(
                wav_bytes.as_ptr(),
                ptr::null_mut(),
                SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
            );
        }
    }
}
