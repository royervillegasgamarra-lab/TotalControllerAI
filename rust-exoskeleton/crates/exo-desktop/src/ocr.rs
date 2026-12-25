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
/// More than any screen holds.
pub const MAX_OCR_LINES: usize = 1_000;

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
    /// What it was read with: `es-MX`, `es-MX+en-US`...
    pub language: String,
    /// Languages that were wanted and are not installed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<String>,
    pub total_lines: usize,
    pub returned: usize,
    pub observe_ms: u64,
    pub targets: Vec<OcrTarget>,
}

impl OcrTarget {
    /// One line: `#o1 "text" @x,y`, where the point is the one to click.
    pub fn line(&self) -> String {
        let text = self.text.replace('"', "'");
        format!(
            "#{} \"{text}\" @{},{}",
            self.ref_id, self.center_x, self.center_y
        )
    }
}

/// Lines from `offset`, whole, while they fit in `max_bytes`, and where to go on from if they do
/// not. The first one is always given, so that reading always advances.
pub fn compact_lines(
    targets: &[OcrTarget],
    offset: usize,
    max_lines: usize,
    max_bytes: usize,
) -> (String, usize, Option<usize>) {
    let mut text = String::new();
    let mut given = 0;
    for target in targets.iter().skip(offset).take(max_lines.max(1)) {
        let line = target.line();
        if given > 0 && text.len() + 1 + line.len() > max_bytes {
            break;
        }
        if given > 0 {
            text.push('\n');
        }
        text.push_str(&line);
        given += 1;
    }
    let next = offset + given;
    (text, given, (next < targets.len()).then_some(next))
}

#[derive(Debug, Default)]
struct OcrCache {
    updated_ms: u64,
    source: String,
    language: String,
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

pub(crate) fn store_ocr_targets(source: &str, language: &str, targets: Vec<OcrTarget>) {
    let mut by_ref = HashMap::with_capacity(targets.len());
    for t in &targets {
        by_ref.insert(t.ref_id.clone(), t.clone());
    }
    if let Ok(mut guard) = cache_lock().lock() {
        guard.updated_ms = unix_ms_now();
        guard.source = source.to_string();
        guard.language = language.to_string();
        guard.targets = targets;
        guard.by_ref = by_ref;
    }
}

/// The last reading of the same place, to go on with it: its references are still the same.
pub fn last_ocr(window_title: Option<&str>) -> Option<OcrObserveReport> {
    let guard = cache_lock().lock().ok()?;
    if unix_ms_now().saturating_sub(guard.updated_ms) > OCR_SNAPSHOT_TTL_MS {
        return None;
    }
    let same = match window_title.map(str::trim).filter(|t| !t.is_empty()) {
        Some(title) => {
            let title = title.to_ascii_lowercase();
            let source = guard.source.strip_prefix("window:")?;
            source.to_ascii_lowercase().contains(&title)
        }
        None => !guard.source.starts_with("window:"),
    };
    same.then(|| OcrObserveReport {
        source: guard.source.clone(),
        language: guard.language.clone(),
        missing: Vec::new(),
        total_lines: guard.targets.len(),
        returned: guard.targets.len(),
        observe_ms: 0,
        targets: guard.targets.clone(),
    })
}

/// Read when nobody says otherwise, in this order.
const DEFAULT_LANGS: [&str; 2] = ["es", "en"];

/// `es` of `es-MX`.
pub(crate) fn primary_lang(tag: &str) -> String {
    let main = tag.trim().split(['-', '_']).next().unwrap_or_default();
    main.to_ascii_lowercase()
}

/// Which of the installed languages to read with, and which of the wanted ones are missing.
/// `asked` is `es`, `en`, `es,en`...; without it, Spanish and English, and before them the
/// language of the user when it is another. One of each, because `es-ES` and `es-MX` read the same.
#[cfg_attr(not(windows), allow(dead_code))]
fn choose_languages(
    installed: &[String],
    user: Option<&str>,
    asked: Option<&str>,
) -> (Vec<String>, Vec<String>) {
    let asked: Vec<&str> = asked
        .unwrap_or_default()
        .split([',', '+', ' '])
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.eq_ignore_ascii_case("auto"))
        .collect();
    let mut wanted: Vec<&str> = asked.clone();
    if asked.is_empty() {
        let other = user.filter(|u| !DEFAULT_LANGS.contains(&primary_lang(u).as_str()));
        wanted.extend(other);
        wanted.extend(DEFAULT_LANGS);
    }
    let (mut chosen, mut missing): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    for lang in wanted {
        let main = primary_lang(lang);
        // The exact one, else that of the user, else any of that language.
        let same = |tag: &&String| primary_lang(tag) == main;
        let found = installed
            .iter()
            .find(|tag| tag.eq_ignore_ascii_case(lang))
            .or_else(|| {
                let own = |tag: &&String| user.is_some_and(|u| tag.eq_ignore_ascii_case(u));
                installed.iter().filter(same).find(own)
            })
            .or_else(|| installed.iter().find(same));
        match found {
            Some(tag) if !chosen.iter().any(|c| primary_lang(c) == main) => {
                chosen.push(tag.clone());
            }
            Some(_) => {}
            None if !missing.contains(&main) => missing.push(main),
            None => {}
        }
    }
    if chosen.is_empty() && asked.is_empty() {
        chosen.extend(installed.first().cloned());
    }
    (chosen, missing)
}

/// How to add a language, for whoever can decide it: it asks for administrator rights.
#[cfg_attr(not(windows), allow(dead_code))]
fn install_hint(lang: &str) -> String {
    let tag = match lang {
        "es" => "es-MX",
        "en" => "en-US",
        other => other,
    };
    format!(
        "Add-WindowsCapability -Online -Name \"Language.OCR~~~{tag}~0.0.1.0\" (PowerShell as administrator)"
    )
}

/// A line of text in the picture that was read, in its pixels.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(not(windows), allow(dead_code))]
struct ReadLine {
    text: String,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl ReadLine {
    fn shared_area(&self, other: &Self) -> f64 {
        let w = self.x1.min(other.x1) - self.x0.max(other.x0);
        let h = self.y1.min(other.y1) - self.y0.max(other.y0);
        w.max(0.0) * h.max(0.0)
    }

    fn area(&self) -> f64 {
        ((self.x1 - self.x0) * (self.y1 - self.y0)).max(1.0)
    }
}

/// Adds what only the other language could read. Where both read something, the first one stays.
#[cfg_attr(not(windows), allow(dead_code))]
fn merge_lines(mut first: Vec<ReadLine>, second: Vec<ReadLine>) -> Vec<ReadLine> {
    let new: Vec<ReadLine> = second
        .into_iter()
        .filter(|line| {
            let known: f64 = first.iter().map(|f| f.shared_area(line)).sum();
            known < line.area() * 0.3
        })
        .collect();
    if new.is_empty() {
        return first;
    }
    first.extend(new);
    first.sort_by(|a, b| {
        (a.y0, a.x0)
            .partial_cmp(&(b.y0, b.x0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    first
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
    lang: Option<&str>,
    limit: usize,
) -> Result<OcrObserveReport> {
    use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap};
    use windows::Media::Ocr::OcrEngine;
    use windows::Security::Cryptography::CryptographicBuffer;

    let started = Instant::now();
    // Before the picture: a language that is not there is known at once.
    let (engines, missing) = ocr_engines(lang)?;
    let (source, origin_x, origin_y, mut img, scale_factor) =
        capture_surface_for_ocr_with_scale(window_title)?;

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

    let mut read: Vec<ReadLine> = Vec::new();
    for (n, (_, engine)) in engines.iter().enumerate() {
        let lines = recognize_lines(engine, &bitmap)?;
        read = if n == 0 {
            lines
        } else {
            merge_lines(read, lines)
        };
    }
    drop(bitmap);
    let tags: Vec<&str> = engines.iter().map(|(tag, _)| tag.as_str()).collect();
    let language = tags.join("+");

    let surface = VirtualScreen {
        x: origin_x,
        y: origin_y,
        w: orig_w as i32,
        h: orig_h as i32,
    };
    record_capture_surface(surface);
    let mut all_targets = Vec::with_capacity(read.len());

    for line in read {
        let sanitized: String = line
            .text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let clean_text = redact_secrets(sanitized.trim());
        if clean_text.is_empty() {
            continue;
        }

        let (min_x, min_y, max_x, max_y) = (line.x0, line.y0, line.x1, line.y1);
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

    store_ocr_targets(&source, &language, all_targets.clone());

    let cap = limit.clamp(1, MAX_OCR_LINES);
    let total_lines = all_targets.len();
    let targets: Vec<OcrTarget> = all_targets.into_iter().take(cap).collect();
    crate::capture::trim_working_set_if_windows();

    Ok(OcrObserveReport {
        source,
        language,
        missing,
        total_lines,
        returned: targets.len(),
        observe_ms: started.elapsed().as_millis() as u64,
        targets,
    })
}

/// A recognizer and its language tag.
#[cfg(windows)]
type TaggedEngine = (String, windows::Media::Ocr::OcrEngine);

/// The recognizers to read with, and the languages that are missing.
#[cfg(windows)]
fn ocr_engines(asked: Option<&str>) -> Result<(Vec<TaggedEngine>, Vec<String>)> {
    use windows::Globalization::Language;
    use windows::Media::Ocr::OcrEngine;

    let unavailable =
        |e: windows::core::Error| ExoError::InvalidInput(format!("Windows.Media.Ocr: {e}"));
    let installed: Vec<String> = OcrEngine::AvailableRecognizerLanguages()
        .map_err(unavailable)?
        .into_iter()
        .filter_map(|lang| lang.LanguageTag().ok())
        .map(|tag| tag.to_string_lossy())
        .collect();
    let user = OcrEngine::TryCreateFromUserProfileLanguages()
        .and_then(|engine| engine.RecognizerLanguage())
        .and_then(|lang| lang.LanguageTag())
        .map(|tag| tag.to_string_lossy())
        .ok();
    let (chosen, missing) = choose_languages(&installed, user.as_deref(), asked);
    let mut engines = Vec::new();
    for tag in chosen {
        let lang = Language::CreateLanguage(&windows::core::HSTRING::from(tag.as_str()))
            .map_err(unavailable)?;
        engines.push((
            tag,
            OcrEngine::TryCreateFromLanguage(&lang).map_err(unavailable)?,
        ));
    }
    if engines.is_empty() {
        let how = missing.first().map(|l| install_hint(l)).unwrap_or_default();
        return Err(ExoError::NotFound(format!(
            "Windows has no text recognition for {}; installed: {}. To add it: {how}",
            missing.join(", "),
            installed.join(", "),
        )));
    }
    Ok((engines, missing))
}

#[cfg(windows)]
fn recognize_lines(
    engine: &windows::Media::Ocr::OcrEngine,
    bitmap: &windows::Graphics::Imaging::SoftwareBitmap,
) -> Result<Vec<ReadLine>> {
    let lines = engine
        .RecognizeAsync(bitmap)
        .and_then(|op| op.join())
        .and_then(|res| res.Lines())
        .map_err(|e| ExoError::InvalidInput(format!("Windows.Media.Ocr failed: {e}")))?;
    let mut out = Vec::new();
    for line in lines {
        let Ok(words) = line.Words() else {
            continue;
        };
        let mut found = ReadLine {
            text: line.Text().map(|t| t.to_string_lossy()).unwrap_or_default(),
            x0: f64::INFINITY,
            y0: f64::INFINITY,
            x1: f64::NEG_INFINITY,
            y1: f64::NEG_INFINITY,
        };
        for r in words.into_iter().filter_map(|w| w.BoundingRect().ok()) {
            let (x, y) = (f64::from(r.X), f64::from(r.Y));
            found.x0 = found.x0.min(x);
            found.y0 = found.y0.min(y);
            found.x1 = found.x1.max(x + f64::from(r.Width));
            found.y1 = found.y1.max(y + f64::from(r.Height));
        }
        if found.x1 > found.x0 && found.y1 > found.y0 {
            out.push(found);
        }
    }
    Ok(out)
}

/// Captures a window or primary monitor and runs native OCR (`Windows.Media.Ocr` or Linux `tesseract`),
/// caching `#o1..#oN`. `lang` is `es`, `en`, `es,en`...; without it, what there is of both.
pub fn observe_screen_ocr(
    window_title: Option<&str>,
    lang: Option<&str>,
    limit: usize,
) -> Result<OcrObserveReport> {
    crate::platform::current_backend().run_ocr(window_title, lang, limit)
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
    let rep = observe_screen_ocr(window_title, None, MAX_OCR_LINES)?;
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

    fn tags(list: &[&str]) -> Vec<String> {
        list.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn reads_with_the_installed_languages_spanish_first() {
        let pick = |installed: &[&str], user, asked| {
            let (chosen, missing) = choose_languages(&tags(installed), user, asked);
            (chosen.join("+"), missing.join("+"))
        };
        let said = |a: &str, b: &str| (a.to_string(), b.to_string());
        let both = ["en-US", "es-ES", "es-MX"];
        assert_eq!(pick(&both, Some("en-US"), None), said("es-ES+en-US", ""));
        // The variant of the user is preferred.
        assert_eq!(pick(&both, Some("es-MX"), None), said("es-MX+en-US", ""));
        assert_eq!(pick(&both, None, Some("en")), said("en-US", ""));
        assert_eq!(pick(&both, None, Some("en,es-MX")), said("en-US+es-MX", ""));
        assert_eq!(pick(&both, None, Some("auto")), said("es-ES+en-US", ""));
        // Only English installed: it is used, and it says what is missing.
        assert_eq!(pick(&["en-US"], Some("en-US"), None), said("en-US", "es"));
        assert_eq!(pick(&["en-US"], Some("en-US"), Some("es")), said("", "es"));
        // The language of the user comes first, whatever it is.
        assert_eq!(
            pick(&["pt-BR", "en-US"], Some("pt-BR"), None),
            said("pt-BR+en-US", "es")
        );
        assert_eq!(pick(&["ja"], None, None), said("ja", "es+en"));
        assert!(install_hint("es").contains("Language.OCR~~~es-MX~0.0.1.0"));
    }

    #[test]
    fn two_languages_add_up_without_repeating() {
        let at = |text: &str, x: f64, y: f64, w: f64| ReadLine {
            text: text.to_string(),
            x0: x,
            y0: y,
            x1: x + w,
            y1: y + 20.0,
        };
        let spanish = vec![
            at("Configuración", 10.0, 10.0, 200.0),
            at("Año", 10.0, 90.0, 50.0),
        ];
        let english = vec![
            at("Configuracion", 11.0, 11.0, 198.0),
            at("Settings", 10.0, 50.0, 100.0),
            at("Ano", 10.0, 91.0, 48.0),
        ];
        let all = merge_lines(spanish, english);
        let texts: Vec<&str> = all.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, ["Configuración", "Settings", "Año"]);
    }

    #[test]
    fn compact_text_is_never_cut_inside_a_line() {
        let targets: Vec<OcrTarget> = (1..=200)
            .map(|n| OcrTarget {
                ref_id: format!("o{n}"),
                index: n,
                text: format!("Línea \"{n}\" con ñ y acentuación"),
                x: 100,
                y: n as i32 * 20,
                w: 300,
                h: 18,
                center_x: 250,
                center_y: n as i32 * 20 + 9,
                norm_x: 130,
                norm_y: 40,
            })
            .collect();
        let (first, given, next) = compact_lines(&targets, 0, MAX_OCR_LINES, 2_200);
        assert!(first.len() <= 2_200);
        assert!(first.starts_with("#o1 \"Línea '1' con ñ y acentuación\" @250,29\n#o2 "));
        assert_eq!((next, first.lines().count()), (Some(given), given));

        // Going on gives every line, whole and once.
        let (mut at, mut all) = (0, Vec::new());
        loop {
            let (text, _, next) = compact_lines(&targets, at, MAX_OCR_LINES, 2_200);
            all.extend(text.lines().map(ToString::to_string));
            match next {
                Some(next) => at = next,
                None => break,
            }
        }
        let whole: Vec<String> = targets.iter().map(OcrTarget::line).collect();
        assert_eq!(all, whole);
        // The same lines, as they were sent until now, were several times larger.
        let old = serde_json::to_string(&targets[..given]).expect("json");
        assert!(old.len() > first.len() * 3, "{} {}", old.len(), first.len());

        // A line longer than the room is given all the same.
        let (one, given, next) = compact_lines(&targets, 5, MAX_OCR_LINES, 10);
        assert_eq!((one, given, next), (targets[5].line(), 1, Some(6)));
        assert_eq!(compact_lines(&[], 0, 80, 100), (String::new(), 0, None));
    }
}
