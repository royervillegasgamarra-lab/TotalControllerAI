//! Cross-Platform Native OCR:
//! - **Windows**: Pure in-process WinRT `Windows.Media.Ocr` directly from in-memory RGBA->BGRA
//!   `SoftwareBitmap` (zero PowerShell subprocess, zero temp PNG disk I/O — ~40-90 ms).
//! - **Linux**: `tesseract stdin stdout --psm 6 tsv` piping in-memory PNG bytes.
//! + Cached `#o1..#oN` Visual Text Grounding.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(windows)]
use exo_core::privacy::redact_secrets;
use exo_core::{ExoError, Result};
use serde::{Deserialize, Serialize};
#[cfg(windows)]
use xcap::image::imageops;
use xcap::{Monitor, Window};

use crate::dpi_win32::init_dpi_awareness;
#[cfg(windows)]
use crate::dpi_win32::{VirtualScreen, normalize_coord, record_capture_surface};

pub const OCR_SNAPSHOT_TTL_MS: u64 = 60_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OcrTarget {
    pub ref_id: String,
    pub index: usize,
    pub text: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub center_x: i32,
    pub center_y: i32,
    pub norm_x: i32,
    pub norm_y: i32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OcrObserveReport {
    pub source: String,
    pub language: String,
    pub total_lines: usize,
    pub returned: usize,
    pub observe_ms: u64,
    pub targets: Vec<OcrTarget>,
}

#[derive(Debug, Default)]
struct OcrCache {
    updated_ms: u64,
    source: String,
    targets: Vec<OcrTarget>,
    by_ref: HashMap<String, OcrTarget>,
}

static OCR_CACHE: OnceLock<Mutex<OcrCache>> = OnceLock::new();

fn cache_lock() -> &'static Mutex<OcrCache> {
    OCR_CACHE.get_or_init(|| Mutex::new(OcrCache::default()))
}

fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) fn store_ocr_targets(source: &str, targets: Vec<OcrTarget>) {
    let mut by_ref = HashMap::with_capacity(targets.len());
    for t in &targets {
        by_ref.insert(t.ref_id.clone(), t.clone());
    }
    if let Ok(mut guard) = cache_lock().lock() {
        guard.updated_ms = unix_ms_now();
        guard.source = source.to_string();
        guard.targets = targets;
        guard.by_ref = by_ref;
    }
}

pub(crate) fn capture_surface_for_ocr(
    window_title: Option<&str>,
) -> Result<(String, i32, i32, xcap::image::RgbaImage)> {
    init_dpi_awareness();
    if let Some(needle) = window_title.map(str::trim).filter(|s| !s.is_empty()) {
        let lower = needle.to_ascii_lowercase();
        let windows = Window::all().map_err(|e| ExoError::InvalidInput(e.to_string()))?;
        for w in windows {
            if w.is_minimized().unwrap_or(true) {
                continue;
            }
            let title = w.title().unwrap_or_default();
            if title.to_ascii_lowercase().contains(&lower) {
                let wx = w.x().unwrap_or(0);
                let wy = w.y().unwrap_or(0);
                let img = w
                    .capture_image()
                    .map_err(|e| ExoError::InvalidInput(format!("Window capture failed: {e}")))?;
                return Ok((format!("window:{title}"), wx, wy, img));
            }
        }
        return Err(ExoError::NotFound(format!(
            "No visible window matched '{needle}' for OCR"
        )));
    }

    let monitors = Monitor::all().map_err(|e| ExoError::InvalidInput(e.to_string()))?;
    let primary = monitors
        .into_iter()
        .find(|m| m.is_primary().unwrap_or(false))
        .ok_or_else(|| ExoError::NotFound("No primary monitor found for OCR".to_string()))?;
    let mx = primary.x().unwrap_or(0);
    let my = primary.y().unwrap_or(0);
    let img = primary
        .capture_image()
        .map_err(|e| ExoError::InvalidInput(format!("Monitor capture failed: {e}")))?;
    Ok(("primary-monitor".to_string(), mx, my, img))
}

#[cfg(windows)]
pub(crate) fn observe_screen_ocr_win32(
    window_title: Option<&str>,
    limit: usize,
) -> Result<OcrObserveReport> {
    use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap};
    use windows::Media::Ocr::OcrEngine;
    use windows::Security::Cryptography::CryptographicBuffer;

    let started = Instant::now();
    let (source, origin_x, origin_y, mut img) = capture_surface_for_ocr(window_title)?;

    let engine = OcrEngine::TryCreateFromUserProfileLanguages().map_err(|e| {
        ExoError::InvalidInput(format!("Windows.Media.Ocr engine unavailable: {e}"))
    })?;
    let max_dim = OcrEngine::MaxImageDimension().unwrap_or(2600).max(512);
    let orig_w = img.width().max(1);
    let orig_h = img.height().max(1);
    let mut inv_scale_x = 1.0_f64;
    let mut inv_scale_y = 1.0_f64;

    if orig_w > max_dim || orig_h > max_dim {
        let ratio = (max_dim as f64 / orig_w as f64).min(max_dim as f64 / orig_h as f64);
        let new_w = ((orig_w as f64 * ratio).floor() as u32).max(1);
        let new_h = ((orig_h as f64 * ratio).floor() as u32).max(1);
        img = imageops::resize(&img, new_w, new_h, imageops::FilterType::Triangle);
        inv_scale_x = orig_w as f64 / new_w as f64;
        inv_scale_y = orig_h as f64 / new_h as f64;
    }

    let (w, h) = img.dimensions();
    // Convert RGBA8 -> BGRA8 in-place (zero extra multi-MB allocation, zero disk PNG I/O!)
    let mut bgra = img.into_raw();
    for px in bgra.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
        px[3] = 255;
    }

    let ibuf = CryptographicBuffer::CreateFromByteArray(&bgra)
        .map_err(|e| ExoError::InvalidInput(format!("WinRT IBuffer creation failed: {e}")))?;
    let bitmap = SoftwareBitmap::CreateCopyWithAlphaFromBuffer(
        &ibuf,
        BitmapPixelFormat::Bgra8,
        w as i32,
        h as i32,
        BitmapAlphaMode::Premultiplied,
    )
    .map_err(|e| ExoError::InvalidInput(format!("WinRT SoftwareBitmap creation failed: {e}")))?;
    drop(bgra);
    drop(ibuf);

    let res = engine
        .RecognizeAsync(&bitmap)
        .and_then(|op| op.join())
        .map_err(|e| {
            ExoError::InvalidInput(format!("Windows.Media.Ocr RecognizeAsync failed: {e}"))
        })?;
    drop(bitmap);

    let language = engine
        .RecognizerLanguage()
        .and_then(|lang| lang.LanguageTag())
        .map(|s| s.to_string_lossy())
        .unwrap_or_else(|_| "user-profile".to_string());

    let lines = res
        .Lines()
        .map_err(|e| ExoError::InvalidInput(format!("WinRT OcrResult.Lines failed: {e}")))?;
    let surface = VirtualScreen {
        x: origin_x,
        y: origin_y,
        w: orig_w as i32,
        h: orig_h as i32,
    };
    record_capture_surface(surface);
    let mut all_targets = Vec::with_capacity(lines.Size().unwrap_or(0) as usize);

    for line in lines {
        let Ok(words) = line.Words() else {
            continue;
        };
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for word in words {
            if let Ok(r) = word.BoundingRect() {
                let rx = r.X as f64;
                let ry = r.Y as f64;
                let rw = r.Width as f64;
                let rh = r.Height as f64;
                if rx < min_x {
                    min_x = rx;
                }
                if ry < min_y {
                    min_y = ry;
                }
                if (rx + rw) > max_x {
                    max_x = rx + rw;
                }
                if (ry + rh) > max_y {
                    max_y = ry + rh;
                }
            }
        }
        if !(max_x > min_x && max_y > min_y) {
            continue;
        }
        let raw_text = line.Text().map(|t| t.to_string_lossy()).unwrap_or_default();
        let sanitized: String = raw_text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let clean_text = redact_secrets(sanitized.trim());
        if clean_text.is_empty() {
            continue;
        }

        let x = origin_x + (min_x * inv_scale_x).round() as i32;
        let y = origin_y + (min_y * inv_scale_y).round() as i32;
        let bw = (((max_x - min_x) * inv_scale_x).round() as i32).max(4);
        let bh = (((max_y - min_y) * inv_scale_y).round() as i32).max(4);
        let cx = x + bw / 2;
        let cy = y + bh / 2;
        let idx = all_targets.len() + 1;
        all_targets.push(OcrTarget {
            ref_id: format!("o{idx}"),
            index: idx,
            text: clean_text,
            x,
            y,
            w: bw,
            h: bh,
            center_x: cx,
            center_y: cy,
            norm_x: normalize_coord(cx, surface.x, surface.w),
            norm_y: normalize_coord(cy, surface.y, surface.h),
        });
    }

    store_ocr_targets(&source, all_targets.clone());

    let cap = limit.clamp(1, 200);
    let total_lines = all_targets.len();
    let targets: Vec<OcrTarget> = all_targets.into_iter().take(cap).collect();
    crate::capture::trim_working_set_if_windows();

    Ok(OcrObserveReport {
        source,
        language,
        total_lines,
        returned: targets.len(),
        observe_ms: started.elapsed().as_millis() as u64,
        targets,
    })
}

/// Captures a window or primary monitor and runs native OCR (`Windows.Media.Ocr` or Linux `tesseract`),
/// caching `#o1..#oN`.
pub fn observe_screen_ocr(window_title: Option<&str>, limit: usize) -> Result<OcrObserveReport> {
    crate::platform::current_backend().run_ocr(window_title, limit)
}

pub fn lookup_cached_ocr_target(ref_id: &str) -> Option<OcrTarget> {
    let key = ref_id.trim().trim_start_matches('#').to_ascii_lowercase();
    let now = unix_ms_now();
    let guard = cache_lock().lock().ok()?;
    if now.saturating_sub(guard.updated_ms) > OCR_SNAPSHOT_TTL_MS {
        return None;
    }
    guard.by_ref.get(&key).cloned()
}

pub fn match_text_in_targets(targets: &[OcrTarget], needle: &str) -> Option<OcrTarget> {
    let q = needle.trim().to_ascii_lowercase();
    if q.is_empty() {
        return None;
    }
    if let Some(exact) = targets
        .iter()
        .find(|t| t.text.trim().to_ascii_lowercase() == q)
    {
        return Some(exact.clone());
    }
    targets
        .iter()
        .filter(|t| t.text.to_ascii_lowercase().contains(&q))
        .min_by_key(|t| t.text.len())
        .cloned()
}

/// Finds a visible text target on screen via native OCR (reusing very fresh <2s cache unless forced).
pub fn find_ocr_text_target(
    query: &str,
    window_title: Option<&str>,
    force_refresh: bool,
) -> Result<Option<OcrTarget>> {
    let q = query.trim();
    if q.is_empty() {
        return Err(ExoError::InvalidInput(
            "OCR text query cannot be empty".to_string(),
        ));
    }
    if !force_refresh
        && let Ok(guard) = cache_lock().lock()
        && unix_ms_now().saturating_sub(guard.updated_ms) <= 2_000
        && let Some(hit) = match_text_in_targets(&guard.targets, q)
    {
        return Ok(Some(hit));
    }
    let rep = observe_screen_ocr(window_title, 200)?;
    Ok(match_text_in_targets(&rep.targets, q))
}

/// Polls native OCR until `query` appears on screen or timeout/kill-switch triggers.
pub fn wait_for_ocr_text<F>(
    query: &str,
    window_title: Option<&str>,
    max_wait_ms: u64,
    is_aborted: F,
) -> Result<OcrTarget>
where
    F: Fn() -> bool,
{
    let cap = max_wait_ms.clamp(250, 15_000);
    let started = Instant::now();
    loop {
        if is_aborted() {
            return Err(ExoError::InvalidInput(
                "wait-text aborted by Escx2 / Mouse-Opposition kill switch".to_string(),
            ));
        }
        if let Some(hit) = find_ocr_text_target(query, window_title, true)? {
            return Ok(hit);
        }
        if (started.elapsed().as_millis() as u64) >= cap {
            return Err(ExoError::NotFound(format!(
                "Text '{query}' did not appear on screen within {cap} ms"
            )));
        }
        thread::sleep(Duration::from_millis(220));
    }
}
