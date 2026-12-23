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

/// Detects the Windows `xcap::Window::capture_image()` DPI artifact where a physical `W×H` buffer
/// has its actual window content rendered in the top-left `(W/scale)×(H/scale)` quadrant while the
/// right and bottom strips remain solid black/transparent. Returns `Some((content_w, content_h))`
/// only when `scale_factor > 1.02`, both strips are `>= 98%` empty, and the inner quadrant has
/// visible pixels (never altering full-bleed native captures or solid-black windows).
pub fn detect_dpi_shrunk_window_content(
    img: &xcap::image::RgbaImage,
    scale_factor: f32,
) -> Option<(u32, u32)> {
    if !scale_factor.is_finite() || scale_factor <= 1.02 {
        return None;
    }
    let (w, h) = img.dimensions();
    if w < 32 || h < 32 {
        return None;
    }
    let content_w = ((w as f64) / (scale_factor as f64)).round() as u32;
    let content_h = ((h as f64) / (scale_factor as f64)).round() as u32;
    if content_w < 16 || content_h < 16 || content_w + 8 >= w || content_h + 8 >= h {
        return None;
    }

    let is_empty_px = |px: &xcap::image::Rgba<u8>| -> bool {
        px.0[3] == 0 || (px.0[0] <= 2 && px.0[1] <= 2 && px.0[2] <= 2)
    };

    let sample_strip_empty_ratio = |x0: u32, x1: u32, y0: u32, y1: u32| -> f64 {
        let cols = 12u32;
        let rows = 12u32;
        let mut total = 0u32;
        let mut empty = 0u32;
        let span_x = x1.saturating_sub(x0).max(1);
        let span_y = y1.saturating_sub(y0).max(1);
        for ry in 0..rows {
            let py = (y0 + (ry * span_y) / rows).min(h - 1);
            for rx in 0..cols {
                let px = (x0 + (rx * span_x) / cols).min(w - 1);
                total += 1;
                if is_empty_px(img.get_pixel(px, py)) {
                    empty += 1;
                }
            }
        }
        empty as f64 / total.max(1) as f64
    };

    // Skip past potential 8-16 px maximized DWM window borders right outside `(content_w, content_h)`
    let right_gap = w.saturating_sub(content_w);
    let bottom_gap = h.saturating_sub(content_h);
    let margin_x = (right_gap / 6)
        .clamp(4, 36)
        .min(right_gap.saturating_sub(2));
    let margin_y = (bottom_gap / 6)
        .clamp(4, 36)
        .min(bottom_gap.saturating_sub(2));

    let right_empty = sample_strip_empty_ratio(content_w + margin_x, w - 1, 0, h - 1);
    if right_empty < 0.98 {
        return None;
    }
    let bottom_empty = sample_strip_empty_ratio(0, w - 1, content_h + margin_y, h - 1);
    if bottom_empty < 0.98 {
        return None;
    }

    // Confirm the inner quadrant actually contains non-black pixels (avoid false positives on blank frames)
    let inner_empty = sample_strip_empty_ratio(0, content_w - 1, 0, content_h - 1);
    if inner_empty >= 0.995 {
        return None;
    }

    Some((content_w, content_h))
}

/// Computes inverse X/Y scale multipliers mapping OCR bitmap coordinates back to physical screen pixels.
pub fn compute_ocr_inv_scales(orig_w: u32, orig_h: u32, ocr_w: u32, ocr_h: u32) -> (f64, f64) {
    (
        orig_w.max(1) as f64 / ocr_w.max(1) as f64,
        orig_h.max(1) as f64 / ocr_h.max(1) as f64,
    )
}

pub(crate) fn capture_surface_for_ocr_with_scale(
    window_title: Option<&str>,
) -> Result<(String, i32, i32, xcap::image::RgbaImage, f32)> {
    init_dpi_awareness();
    let _unseen = crate::overlay::orb_unseen(3_000);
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
                let scale_factor = w
                    .current_monitor()
                    .and_then(|m| m.scale_factor())
                    .unwrap_or(1.0);
                let img = w
                    .capture_image()
                    .map_err(|e| ExoError::InvalidInput(format!("Window capture failed: {e}")))?;
                return Ok((format!("window:{title}"), wx, wy, img, scale_factor));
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
    let scale_factor = primary.scale_factor().unwrap_or(1.0);
    let img = primary
        .capture_image()
        .map_err(|e| ExoError::InvalidInput(format!("Monitor capture failed: {e}")))?;
    Ok(("primary-monitor".to_string(), mx, my, img, scale_factor))
}

#[cfg(not(windows))]
pub(crate) fn capture_surface_for_ocr(
    window_title: Option<&str>,
) -> Result<(String, i32, i32, xcap::image::RgbaImage)> {
    let (source, ox, oy, img, _scale) = capture_surface_for_ocr_with_scale(window_title)?;
    Ok((source, ox, oy, img))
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
    let (source, origin_x, origin_y, mut img, scale_factor) =
        capture_surface_for_ocr_with_scale(window_title)?;

    let engine = OcrEngine::TryCreateFromUserProfileLanguages().map_err(|e| {
        ExoError::InvalidInput(format!("Windows.Media.Ocr engine unavailable: {e}"))
    })?;
    let max_dim = OcrEngine::MaxImageDimension().unwrap_or(2600).max(512);
    let orig_w = img.width().max(1);
    let orig_h = img.height().max(1);

    // Strip black DPI padding on Windows `PrintWindow` captures so OCR runs faster on the real
    // content sub-rect and `compute_ocr_inv_scales` maps coordinates 1:1 back to physical pixels.
    if source.starts_with("window:")
        && let Some((cw, ch)) = detect_dpi_shrunk_window_content(&img, scale_factor)
    {
        img = imageops::crop_imm(&img, 0, 0, cw, ch).to_image();
    }

    let cur_w = img.width().max(1);
    let cur_h = img.height().max(1);
    if cur_w > max_dim || cur_h > max_dim {
        let ratio = (max_dim as f64 / cur_w as f64).min(max_dim as f64 / cur_h as f64);
        let new_w = ((cur_w as f64 * ratio).floor() as u32).max(1);
        let new_h = ((cur_h as f64 * ratio).floor() as u32).max(1);
        img = imageops::resize(&img, new_w, new_h, imageops::FilterType::Triangle);
    }

    let (w, h) = img.dimensions();
    let (inv_scale_x, inv_scale_y) = compute_ocr_inv_scales(orig_w, orig_h, w, h);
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
    let mut read: Option<(u64, Instant)> = None;
    loop {
        if is_aborted() {
            return Err(ExoError::InvalidInput(
                "wait-text aborted by Escx2 / Mouse-Opposition kill switch".to_string(),
            ));
        }
        // Reading a whole window is slow, so it is done when the screen changes; also now and
        // then, because a small text may change too little to be noticed.
        let now = crate::capture::fast_screen_dhash_probe();
        let same = matches!((read, now), (Some((hash, at)), Some(now))
            if hash == now && at.elapsed() < Duration::from_millis(1_200));
        if !same {
            if let Some(hit) = find_ocr_text_target(query, window_title, true)? {
                return Ok(hit);
            }
            read = now.map(|hash| (hash, Instant::now()));
        }
        if (started.elapsed().as_millis() as u64) >= cap {
            return Err(ExoError::NotFound(format!(
                "Text '{query}' did not appear on screen within {cap} ms"
            )));
        }
        thread::sleep(Duration::from_millis(if same { 60 } else { 150 }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xcap::image::{Rgba, RgbaImage};

    #[test]
    fn detects_dpi_shrunk_window_capture_and_restores_physical_ocr_coords() {
        // Simulate a 1250x1000 physical window at 1.25x DPI where PrintWindow painted content
        // into the top-left 1000x800 sub-rect plus an 8px DWM border, leaving outer strips transparent.
        let mut shrunk = RgbaImage::from_pixel(1250, 1000, Rgba([0, 0, 0, 0]));
        for y in 0..808 {
            for x in 0..1008 {
                let px = if x < 1000 && y < 800 {
                    Rgba([245, 245, 245, 255])
                } else {
                    Rgba([38, 29, 30, 255])
                };
                shrunk.put_pixel(x, y, px);
            }
        }

        let detected = detect_dpi_shrunk_window_content(&shrunk, 1.25);
        assert_eq!(detected, Some((1000, 800)));

        let (sx, sy) = compute_ocr_inv_scales(1250, 1000, 1000, 800);
        assert!((sx - 1.25).abs() < 1e-6);
        assert!((sy - 1.25).abs() < 1e-6);
        assert_eq!((458.0 * sx).round() as i32, 573);
        assert_eq!((138.0 * sy).round() as i32, 173);

        // At 1.0x DPI, no scaling should trigger
        assert_eq!(detect_dpi_shrunk_window_content(&shrunk, 1.0), None);

        // Full-bleed native capture (no black padding strips) must NOT be scaled
        let full = RgbaImage::from_pixel(1250, 1000, Rgba([240, 240, 240, 255]));
        assert_eq!(detect_dpi_shrunk_window_content(&full, 1.25), None);

        // Completely black window must NOT trigger false positive
        let blank = RgbaImage::from_pixel(1250, 1000, Rgba([0, 0, 0, 255]));
        assert_eq!(detect_dpi_shrunk_window_content(&blank, 1.25), None);
    }
}
