//! Cross-platform desktop abstraction (`PlatformBackend`) unifying Windows (Win32/UIA/WinRT OCR/winmm)
//! and Linux (AT-SPI2 D-Bus/xcap X11+Wayland/ydotool+xdotool/tesseract/pw-play+aplay).

use std::collections::BTreeMap;

use exo_core::Result;
use exo_core::config::ControlPaths;
use exo_core::privacy::redact_secrets;
use serde::Deserialize;

use crate::capture::{CaptureOptions, CaptureReport};
use crate::dpi_win32::{VirtualScreen, WindowInfo, normalize_coord};
use crate::killswitch::KillSwitch;
use crate::ocr::{OcrObserveReport, OcrTarget};
use crate::uia::{CachedUiaTarget, UiaElementNode, UiaObserveReport};

#[cfg(not(windows))]
pub mod linux;
#[cfg(windows)]
pub mod windows;

/// Canonical cross-platform desktop backend implemented natively for Windows and Linux.
pub trait PlatformBackend: Send + Sync {
    fn list_windows(&self) -> Vec<WindowInfo>;
    fn inspect_accessibility_tree(
        &self,
        title_query: Option<&str>,
        max_nodes: usize,
    ) -> Result<UiaObserveReport>;
    fn execute_accessibility_pattern(
        &self,
        ref_id: &str,
        op: &str,
        value: Option<&str>,
    ) -> Result<String>;
    fn inject_click(
        &self,
        x: i32,
        y: i32,
        button: &str,
        kill_switch: &KillSwitch,
    ) -> Result<String>;
    fn inject_type(&self, text: &str, kill_switch: &KillSwitch) -> Result<String>;
    fn inject_hotkey(&self, combo: &str) -> Result<String>;
    fn capture_screen(
        &self,
        paths: &ControlPaths,
        opts: &CaptureOptions<'_>,
    ) -> Result<CaptureReport>;
    /// `lang`: `es`, `en`, `es,en`...; without it, the backend chooses.
    fn run_ocr(
        &self,
        window_title: Option<&str>,
        lang: Option<&str>,
        limit: usize,
    ) -> Result<OcrObserveReport>;
    fn poll_killswitch(&self, kill_switch: &KillSwitch) -> bool;
    fn play_wav_bytes(&self, wav_bytes: &'static [u8]);
}

#[cfg(windows)]
pub fn current_backend() -> &'static dyn PlatformBackend {
    &windows::WINDOWS_BACKEND
}

#[cfg(not(windows))]
pub fn current_backend() -> &'static dyn PlatformBackend {
    &linux::LINUX_BACKEND
}

/// Parses `tesseract stdin stdout --psm 6 tsv` output into normalized `#o1..#oN` OCR line targets.
/// Compiled on all targets so Linux OCR parsing is verified in cross-platform unit tests.
pub fn parse_tesseract_tsv(
    tsv: &str,
    origin_x: i32,
    origin_y: i32,
    vs: VirtualScreen,
) -> Vec<OcrTarget> {
    #[derive(Default)]
    struct LineAcc {
        words: Vec<String>,
        min_x: i32,
        min_y: i32,
        max_x: i32,
        max_y: i32,
        initialized: bool,
    }

    let mut lines: BTreeMap<(i32, i32, i32, i32), LineAcc> = BTreeMap::new();
    for raw in tsv.lines().skip(1) {
        let cols: Vec<&str> = raw.split('\t').collect();
        if cols.len() < 12 {
            continue;
        }
        let level: i32 = cols[0].trim().parse().unwrap_or(0);
        if level != 5 {
            continue; // Level 5 = word
        }
        let conf: f32 = cols[10].trim().parse().unwrap_or(-1.0);
        if conf < 0.0 {
            continue;
        }
        let text = cols[11].trim();
        if text.is_empty() {
            continue;
        }
        let page: i32 = cols[1].trim().parse().unwrap_or(0);
        let block: i32 = cols[2].trim().parse().unwrap_or(0);
        let par: i32 = cols[3].trim().parse().unwrap_or(0);
        let line_num: i32 = cols[4].trim().parse().unwrap_or(0);
        let left: i32 = cols[6].trim().parse().unwrap_or(0);
        let top: i32 = cols[7].trim().parse().unwrap_or(0);
        let width: i32 = cols[8].trim().parse().unwrap_or(0);
        let height: i32 = cols[9].trim().parse().unwrap_or(0);
        if width <= 0 || height <= 0 {
            continue;
        }
        let acc = lines.entry((page, block, par, line_num)).or_default();
        acc.words.push(text.to_string());
        if !acc.initialized {
            acc.min_x = left;
            acc.min_y = top;
            acc.max_x = left + width;
            acc.max_y = top + height;
            acc.initialized = true;
        } else {
            acc.min_x = acc.min_x.min(left);
            acc.min_y = acc.min_y.min(top);
            acc.max_x = acc.max_x.max(left + width);
            acc.max_y = acc.max_y.max(top + height);
        }
    }

    let mut targets = Vec::new();
    for acc in lines.into_values() {
        if !acc.initialized || acc.words.is_empty() {
            continue;
        }
        let clean_text = redact_secrets(&acc.words.join(" "));
        if clean_text.trim().is_empty() {
            continue;
        }
        let x = origin_x + acc.min_x;
        let y = origin_y + acc.min_y;
        let w = (acc.max_x - acc.min_x).max(4);
        let h = (acc.max_y - acc.min_y).max(4);
        let cx = x + w / 2;
        let cy = y + h / 2;
        let index = targets.len() + 1;
        targets.push(OcrTarget {
            ref_id: format!("o{index}"),
            index,
            text: clean_text,
            x,
            y,
            w,
            h,
            center_x: cx,
            center_y: cy,
            norm_x: normalize_coord(cx, vs.x, vs.w),
            norm_y: normalize_coord(cy, vs.y, vs.h),
        });
    }
    targets
}

#[derive(Debug, Deserialize)]
struct RawAtspiNode {
    #[serde(default)]
    role: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    automation_id: Option<String>,
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    patterns: Vec<String>,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    x: i32,
    #[serde(default)]
    y: i32,
    #[serde(default)]
    w: i32,
    #[serde(default)]
    h: i32,
    #[serde(default)]
    path_indices: Vec<i32>,
}

fn default_true() -> bool {
    true
}

/// Maps AT-SPI2 JSON widget payloads into the exact `#e1..#eN` `UiaElementNode` / `CachedUiaTarget` schema.
pub fn parse_atspi_nodes_json(
    raw_json: &str,
    win: &WindowInfo,
    vs: VirtualScreen,
    cap: usize,
) -> Vec<(UiaElementNode, CachedUiaTarget)> {
    let Ok(raw_nodes) = serde_json::from_str::<Vec<RawAtspiNode>>(raw_json.trim()) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(raw_nodes.len().min(cap));
    for item in raw_nodes {
        if out.len() >= cap {
            break;
        }
        if item.w <= 0 || item.h <= 0 {
            continue;
        }
        let cx = item.x + item.w / 2;
        let cy = item.y + item.h / 2;
        let norm_x = normalize_coord(cx, vs.x, vs.w);
        let norm_y = normalize_coord(cy, vs.y, vs.h);
        let index = out.len() + 1;
        let ref_id = format!("e{index}");
        let control_type = if item.role.trim().is_empty() {
            "Unknown".to_string()
        } else {
            item.role.trim().to_string()
        };
        let clean_name: String = if item.name.trim().is_empty() {
            item.automation_id
                .clone()
                .unwrap_or_else(|| format!("<unnamed:{control_type}>"))
        } else {
            redact_secrets(item.name.trim()).chars().take(100).collect()
        };
        let value_preview = item
            .value
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|v| redact_secrets(v).chars().take(60).collect());

        let node = UiaElementNode {
            ref_id: ref_id.clone(),
            index,
            control_type: control_type.clone(),
            name: clean_name.clone(),
            automation_id: item.automation_id.clone(),
            value_preview,
            patterns: item.patterns.clone(),
            enabled: item.enabled,
            x: cx,
            y: cy,
            w: item.w,
            h: item.h,
            norm_x,
            norm_y,
        };
        let cached = CachedUiaTarget {
            ref_id,
            index,
            hwnd: win.hwnd,
            runtime_id: item.path_indices,
            control_type,
            name: clean_name,
            automation_id: item.automation_id,
            patterns: item.patterns,
            x: cx,
            y: cy,
            w: item.w,
            h: item.h,
            norm_x,
            norm_y,
        };
        out.push((node, cached));
    }
    out
}
