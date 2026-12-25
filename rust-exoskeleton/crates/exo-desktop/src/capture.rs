use exo_core::base64;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use chrono::Utc;
use exo_core::config::{ControlPaths, MAX_CAPTURES_AGE_SECS, MAX_CAPTURES_COUNT, prune_captures};
use exo_core::{ExoError, Result};
use serde::Serialize;
use xcap::image::codecs::jpeg::JpegEncoder;
use xcap::image::codecs::png::{CompressionType, FilterType as PngFilterType, PngEncoder};
use xcap::image::{ColorType, ImageEncoder, Rgba, RgbaImage, imageops};
use xcap::{Monitor, Window};

use crate::dpi_win32::{
    VirtualScreen, init_dpi_awareness, record_capture_surface, virtual_screen_bounds,
};
use crate::uia::latest_cached_uia_targets_for_hwnd;

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RoiRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

#[derive(Debug, Clone, Default)]
pub struct CaptureOptions<'a> {
    pub window_title: Option<&'a str>,
    /// Optional 0-based monitor index when capturing a full display (`None` = primary monitor).
    pub monitor: Option<usize>,
    pub custom_path: Option<&'a Path>,
    pub prev_hash: Option<&'a str>,
    pub roi: Option<RoiRect>,
    pub annotate_som: bool,
    pub inline_image: bool,
    pub max_width: u32,
    /// When true, encodes inline + saved screenshot as fast JPEG (Q78, 768px default) —
    /// ~4x faster and ~6x smaller than PNG for Freefall/Skydive-fluid live vision loops.
    pub fast_jpeg: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureReport {
    pub path: String,
    pub source: String,
    pub origin_x: i32,
    pub origin_y: i32,
    pub width: u32,
    pub height: u32,
    pub scale_factor: f32,
    pub dhash_hex: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dhash_hamming: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed_from_prev: Option<bool>,
    pub som_boxes_drawn: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inline_mime_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inline_bytes: Option<usize>,
    #[serde(skip)]
    pub inline_base64: Option<String>,
    pub observe_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VisualSettleReport {
    pub changed: bool,
    pub settled: bool,
    pub change_detected_ms: Option<u64>,
    pub elapsed_ms: u64,
    pub final_dhash_hex: String,
}

#[cfg(windows)]
pub(crate) fn trim_working_set_if_windows() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn SetProcessWorkingSetSizeEx(
            hprocess: *mut std::ffi::c_void,
            dwminimumworkingsetsize: usize,
            dwmaximumworkingsetsize: usize,
            flags: u32,
        ) -> i32;
    }
    unsafe {
        let proc_h = GetCurrentProcess();
        let _ = SetProcessWorkingSetSizeEx(proc_h, usize::MAX, usize::MAX, 0);
    }
}

#[cfg(not(windows))]
pub(crate) fn trim_working_set_if_windows() {}

/// The same picture (PNG or JPEG in base64) as a JPEG whose base64 is not longer than
/// `max_chars`: as large as fits. That is some 400 pixels for a screen full of text, where the
/// layout can be seen but not read, and 640 for a render.
pub fn thumbnail_base64(data_b64: &str, max_chars: usize) -> Option<String> {
    let bytes = base64::decode(data_b64)?;
    let full = xcap::image::load_from_memory(&bytes).ok()?.to_rgb8();
    drop(bytes);
    for side in [640u32, 560, 480, 400, 320, 240, 160, 96, 48] {
        let small = if full.width().max(full.height()) > side {
            let scale = f64::from(side) / f64::from(full.width().max(full.height()));
            let fit = |n: u32| ((f64::from(n) * scale).round() as u32).max(1);
            imageops::thumbnail(&full, fit(full.width()), fit(full.height()))
        } else {
            full.clone()
        };
        for quality in [70, 55, 42, 30] {
            let mut jpeg = Vec::new();
            JpegEncoder::new_with_quality(&mut jpeg, quality)
                .encode(
                    small.as_raw(),
                    small.width(),
                    small.height(),
                    ColorType::Rgb8.into(),
                )
                .ok()?;
            if jpeg.len().div_ceil(3) * 4 <= max_chars {
                return Some(base64::encode(&jpeg));
            }
        }
    }
    None
}

fn encode_fast_inline_png(img: &RgbaImage, max_width: u32) -> Option<(String, usize)> {
    let cap_w = if max_width == 0 {
        1024
    } else {
        max_width.clamp(320, 1920)
    };
    let scaled;
    let src: &RgbaImage = if img.width() > cap_w {
        let new_h =
            ((img.height() as u64 * cap_w as u64) / img.width().max(1) as u64).max(1) as u32;
        scaled = imageops::resize(img, cap_w, new_h, imageops::FilterType::Triangle);
        &scaled
    } else {
        img
    };

    // Strip alpha channel to RGB8 (25% smaller raw payload & faster deflate for screenshots)
    let mut rgb = Vec::with_capacity((src.width() * src.height() * 3) as usize);
    for px in src.pixels() {
        rgb.push(px.0[0]);
        rgb.push(px.0[1]);
        rgb.push(px.0[2]);
    }

    let mut png_bytes = Vec::with_capacity(rgb.len() / 6);
    let encoder =
        PngEncoder::new_with_quality(&mut png_bytes, CompressionType::Fast, PngFilterType::Sub);
    encoder
        .write_image(&rgb, src.width(), src.height(), ColorType::Rgb8.into())
        .ok()?;
    let byte_len = png_bytes.len();
    Some((base64::encode(&png_bytes), byte_len))
}

fn encode_rgb8_jpeg_bytes(img: &RgbaImage, max_width: u32, quality: u8) -> Option<Vec<u8>> {
    let cap_w = if max_width == 0 {
        768
    } else {
        max_width.clamp(320, 1920)
    };
    let scaled;
    let src: &RgbaImage = if img.width() > cap_w {
        let new_h =
            ((img.height() as u64 * cap_w as u64) / img.width().max(1) as u64).max(1) as u32;
        scaled = imageops::resize(img, cap_w, new_h, imageops::FilterType::Triangle);
        &scaled
    } else {
        img
    };

    let mut rgb = Vec::with_capacity((src.width() * src.height() * 3) as usize);
    for px in src.pixels() {
        rgb.push(px.0[0]);
        rgb.push(px.0[1]);
        rgb.push(px.0[2]);
    }

    let mut jpg_bytes = Vec::with_capacity((rgb.len() / 12).max(4096));
    let mut encoder = JpegEncoder::new_with_quality(&mut jpg_bytes, quality.clamp(40, 95));
    encoder
        .encode(&rgb, src.width(), src.height(), ColorType::Rgb8.into())
        .ok()?;
    Some(jpg_bytes)
}

/// Fast pure-Rust JPEG encoder (default 768px, Q78) for low-latency live visual loops (~15-25 ms, ~35 KB).
pub fn encode_fast_inline_jpeg(
    img: &RgbaImage,
    max_width: u32,
    quality: u8,
) -> Option<(String, usize)> {
    let jpg_bytes = encode_rgb8_jpeg_bytes(img, max_width, quality)?;
    let byte_len = jpg_bytes.len();
    Some((base64::encode(&jpg_bytes), byte_len))
}

/// Captures a raw in-memory `RgbaImage` of a target window or primary monitor without disk I/O.
pub fn capture_raw_frame(window_title: Option<&str>) -> Result<RgbaImage> {
    init_dpi_awareness();
    let _unseen = crate::overlay::orb_unseen(3_000);
    if let Some(needle) = window_title.map(str::trim).filter(|s| !s.is_empty()) {
        let lower = needle.to_ascii_lowercase();
        let windows = Window::all()
            .map_err(|e| ExoError::InvalidInput(format!("xcap Window::all failed: {e}")))?;
        let target = windows
            .into_iter()
            .find(|w| {
                w.title()
                    .map(|t| t.to_ascii_lowercase().contains(&lower))
                    .unwrap_or(false)
            })
            .ok_or_else(|| {
                ExoError::NotFound(format!("Window not found for live capture: {needle}"))
            })?;
        let wx = target.x().unwrap_or(0);
        let wy = target.y().unwrap_or(0);
        let img = target
            .capture_image()
            .map_err(|e| ExoError::InvalidInput(format!("xcap window capture failed: {e}")))?;
        record_capture_surface(VirtualScreen {
            x: wx,
            y: wy,
            w: img.width().max(1) as i32,
            h: img.height().max(1) as i32,
        });
        return Ok(img);
    }

    let monitors = Monitor::all()
        .map_err(|e| ExoError::InvalidInput(format!("xcap Monitor::all failed: {e}")))?;
    let primary = monitors
        .iter()
        .find(|m| m.is_primary().unwrap_or(false))
        .or_else(|| monitors.first())
        .ok_or_else(|| ExoError::NotFound("No monitors detected by xcap".to_string()))?;
    let mx = primary.x().unwrap_or(0);
    let my = primary.y().unwrap_or(0);
    let img = primary
        .capture_image()
        .map_err(|e| ExoError::InvalidInput(format!("xcap monitor capture failed: {e}")))?;
    record_capture_surface(VirtualScreen {
        x: mx,
        y: my,
        w: img.width().max(1) as i32,
        h: img.height().max(1) as i32,
    });
    Ok(img)
}

/// Draws a crisp `#N` corner index badge onto a tile using the built-in 5×7 bitmap font.
fn draw_corner_badge(img: &mut RgbaImage, ox: i32, oy: i32, index: usize) {
    let (iw, ih) = (img.width() as i32, img.height() as i32);
    let label = format!("#{index}");
    let badge_w = (label.len() as i32) * 6 + 5;
    let badge_h = 13;
    let bg = Rgba([20, 24, 34, 255]);
    let fg = Rgba([255, 200, 72, 255]);
    for py in oy..(oy + badge_h).min(ih) {
        for px in ox..(ox + badge_w).min(iw) {
            if px >= 0 && py >= 0 {
                img.put_pixel(px as u32, py as u32, bg);
            }
        }
    }
    for (ci, ch) in label.chars().enumerate() {
        let glyph = glyph_5x7(ch);
        let gx0 = ox + 3 + (ci as i32) * 6;
        let gy0 = oy + 3;
        for (row, &bits) in glyph.iter().enumerate() {
            for col in 0..5 {
                if (bits & (1 << (4 - col))) != 0 {
                    let px = gx0 + col;
                    let py = gy0 + (row as i32);
                    if px >= 0 && px < iw && py >= 0 && py < ih {
                        img.put_pixel(px as u32, py as u32, fg);
                    }
                }
            }
        }
    }
}

/// Stitches 1..=4 captured RGBA frames into a compact 2×2 studio inspection sheet encoded as
/// fast inline JPEG (Q80), with dark divider hairlines and `#1..#4` view badges.
pub fn stitch_2x2_contact_grid_jpeg(
    frames: &[RgbaImage],
    cell_w: u32,
) -> Option<(String, usize, u32, u32)> {
    let first = frames.first()?;
    if first.width() == 0 || first.height() == 0 {
        return None;
    }
    let tw = cell_w.clamp(256, 640);
    let th = (((first.height() as u64) * (tw as u64)) / (first.width().max(1) as u64))
        .clamp(144, 640) as u32;
    let gap = 2u32;
    let cols = if frames.len() <= 1 { 1 } else { 2 };
    let rows = if frames.len() <= 2 { 1 } else { 2 };
    let grid_w = cols * tw + (cols - 1) * gap;
    let grid_h = rows * th + (rows - 1) * gap;

    let mut canvas = RgbaImage::from_pixel(grid_w, grid_h, Rgba([22, 24, 30, 255]));
    for (idx, frame) in frames.iter().take(4).enumerate() {
        let resized = imageops::resize(frame, tw, th, imageops::FilterType::Triangle);
        let col = (idx as u32) % cols;
        let row = (idx as u32) / cols;
        let ox = col * (tw + gap);
        let oy = row * (th + gap);
        imageops::replace(&mut canvas, &resized, ox as i64, oy as i64);
        draw_corner_badge(&mut canvas, (ox + 6) as i32, (oy + 6) as i32, idx + 1);
    }

    let jpg_bytes = encode_rgb8_jpeg_bytes(&canvas, grid_w, 80)?;
    let byte_len = jpg_bytes.len();
    Some((base64::encode(&jpg_bytes), byte_len, grid_w, grid_h))
}

/// Computes a fast 64-bit difference hash (dHash, 9x8 luminance grid) directly over
/// an RGBA image buffer so static screens can be skipped without calling a vision LLM.
pub fn compute_dhash_64(img: &RgbaImage) -> u64 {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return 0;
    }
    let mut grid = [[0u16; 9]; 8];
    for (row, row_cells) in grid.iter_mut().enumerate() {
        let py = (((row as u64) * 2 + 1) * (h as u64) / 16).min((h - 1) as u64) as u32;
        for (col, cell) in row_cells.iter_mut().enumerate() {
            let px = (((col as u64) * 2 + 1) * (w as u64) / 18).min((w - 1) as u64) as u32;
            let p = img.get_pixel(px, py).0;
            *cell = ((p[0] as u16) * 77 + (p[1] as u16) * 150 + (p[2] as u16) * 29) >> 8;
        }
    }

    let mut hash = 0u64;
    let mut bit = 0u32;
    for row in &grid {
        for col in 0..8 {
            if row[col] > row[col + 1] {
                hash |= 1u64 << bit;
            }
            bit += 1;
        }
    }
    hash
}

pub fn format_dhash(hash: u64) -> String {
    format!("{hash:016x}")
}

/// Computes the perceptual 64-bit Hamming distance between two hex dHashes.
/// Distances `<= 2` typically correspond to cursor blink or minor subpixel noise.
pub fn hamming_distance_dhash(hex_a: &str, hex_b: &str) -> Option<u32> {
    let a = u64::from_str_radix(hex_a.trim(), 16).ok()?;
    let b = u64::from_str_radix(hex_b.trim(), 16).ok()?;
    Some((a ^ b).count_ones())
}

pub fn parse_roi_csv(raw: &str) -> Result<RoiRect> {
    let nums: Vec<u32> = raw
        .split(',')
        .map(|s| s.trim().parse::<u32>())
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|_| {
            ExoError::InvalidInput(
                "Invalid --roi format; expected x,y,w,h (e.g. 100,80,640,480)".to_string(),
            )
        })?;
    if nums.len() != 4 || nums[2] == 0 || nums[3] == 0 {
        return Err(ExoError::InvalidInput(
            "Invalid --roi dimensions; expected x,y,w,h with w>0 and h>0".to_string(),
        ));
    }
    Ok(RoiRect {
        x: nums[0],
        y: nums[1],
        w: nums[2],
        h: nums[3],
    })
}

/// Minimal 5x7 pixel bitmap font for `#` and `0..=9` to render Set-of-Mark (`#1..#99`) badges
/// directly onto RGBA buffers in pure Rust with zero font/C dependencies.
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        '#' => [
            0b01010, 0b11111, 0b01010, 0b01010, 0b11111, 0b01010, 0b00000,
        ],
        '0' => [
            0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
        ],
        '1' => [
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        '2' => [
            0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111,
        ],
        '3' => [
            0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        '4' => [
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ],
        '5' => [
            0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
        ],
        '6' => [
            0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
        ],
        '7' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ],
        '8' => [
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ],
        '9' => [
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100,
        ],
        _ => [0; 7],
    }
}

pub fn draw_som_box(img: &mut RgbaImage, bx: i32, by: i32, bw: i32, bh: i32, index: usize) -> bool {
    let (iw, ih) = (img.width() as i32, img.height() as i32);
    if bw <= 2 || bh <= 2 || iw <= 4 || ih <= 4 {
        return false;
    }
    let x0 = bx.clamp(0, iw - 1);
    let y0 = by.clamp(0, ih - 1);
    let x1 = (bx + bw - 1).clamp(0, iw - 1);
    let y1 = (by + bh - 1).clamp(0, ih - 1);
    if x1 <= x0 || y1 <= y0 {
        return false;
    }

    let accent = Rgba([225, 29, 72, 255]); // High-contrast crimson border & badge
    let white = Rgba([255, 255, 255, 255]);

    for t in 0..2 {
        let yt_top = (y0 + t).min(ih - 1);
        let yt_bot = (y1 - t).max(0);
        for x in x0..=x1 {
            img.put_pixel(x as u32, yt_top as u32, accent);
            img.put_pixel(x as u32, yt_bot as u32, accent);
        }
        let xt_left = (x0 + t).min(iw - 1);
        let xt_right = (x1 - t).max(0);
        for y in y0..=y1 {
            img.put_pixel(xt_left as u32, y as u32, accent);
            img.put_pixel(xt_right as u32, y as u32, accent);
        }
    }

    let label = format!("#{index}");
    let badge_w = (label.len() as i32) * 6 + 3;
    let badge_h = 11;
    let bx0 = x0;
    let by0 = if y0 >= badge_h { y0 - badge_h } else { y0 };
    let bx1 = (bx0 + badge_w).min(iw);
    let by1 = (by0 + badge_h).min(ih);

    for py in by0..by1 {
        for px in bx0..bx1 {
            img.put_pixel(px as u32, py as u32, accent);
        }
    }

    for (ci, ch) in label.chars().enumerate() {
        let glyph = glyph_5x7(ch);
        let gx0 = bx0 + 2 + (ci as i32) * 6;
        let gy0 = by0 + 2;
        for (row, &bits) in glyph.iter().enumerate() {
            for col in 0..5 {
                if (bits & (1 << (4 - col))) != 0 {
                    let px = gx0 + col;
                    let py = gy0 + (row as i32);
                    if px >= 0 && px < iw && py >= 0 && py < ih {
                        img.put_pixel(px as u32, py as u32, white);
                    }
                }
            }
        }
    }
    true
}

/// Captures a window or primary monitor via `xcap` (DXGI/GDI), optionally crops an ROI,
/// overlays Set-of-Mark (`#1..#N`) UIA bounding boxes (`ShowUI` / `OmniParser` / `UI-TARS`),
/// and computes perceptual `dHash` + Hamming delta.
pub fn capture_screen_with_options(
    paths: &ControlPaths,
    opts: &CaptureOptions<'_>,
) -> Result<CaptureReport> {
    init_dpi_awareness();
    let _unseen = crate::overlay::orb_unseen(3_000);
    let started = Instant::now();
    fs::create_dir_all(&paths.captures_dir)?;

    let out_path: PathBuf = match opts.custom_path {
        Some(p) => p.to_path_buf(),
        None => {
            let stamp = Utc::now().format("%Y-%m-%dT%H-%M-%S").to_string();
            let ext = if opts.fast_jpeg { "jpg" } else { "png" };
            paths.captures_dir.join(format!("screen-{stamp}.{ext}"))
        }
    };
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let (mut img, source, scale_factor, mut origin_x, mut origin_y) = match opts
        .window_title
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(needle) => {
            let lower = needle.to_ascii_lowercase();
            let windows = Window::all()
                .map_err(|e| ExoError::InvalidInput(format!("xcap Window::all failed: {e}")))?;
            let target = windows
                .into_iter()
                .find(|w| {
                    w.title()
                        .map(|t| t.to_ascii_lowercase().contains(&lower))
                        .unwrap_or(false)
                })
                .ok_or_else(|| {
                    ExoError::NotFound(format!("Window not found for capture: {needle}"))
                })?;
            let title = target.title().unwrap_or_else(|_| needle.to_string());
            let wx = target.x().unwrap_or(0);
            let wy = target.y().unwrap_or(0);
            let scale = target
                .current_monitor()
                .and_then(|m| m.scale_factor())
                .unwrap_or(1.0);
            let image = target
                .capture_image()
                .map_err(|e| ExoError::InvalidInput(format!("xcap window capture failed: {e}")))?;
            (image, format!("window:{title}"), scale, wx, wy)
        }
        None => {
            let monitors = Monitor::all()
                .map_err(|e| ExoError::InvalidInput(format!("xcap Monitor::all failed: {e}")))?;
            let chosen = if let Some(mon_idx) = opts.monitor {
                monitors.get(mon_idx).ok_or_else(|| {
                    ExoError::NotFound(format!(
                        "Monitor index {mon_idx} out of range (detected {} monitor(s))",
                        monitors.len()
                    ))
                })?
            } else {
                monitors
                    .iter()
                    .find(|m| m.is_primary().unwrap_or(false))
                    .or_else(|| monitors.first())
                    .ok_or_else(|| ExoError::NotFound("No monitors detected by xcap".to_string()))?
            };
            let name = chosen
                .name()
                .unwrap_or_else(|_| "primary-monitor".to_string());
            let mx = chosen.x().unwrap_or_else(|_| virtual_screen_bounds().x);
            let my = chosen.y().unwrap_or_else(|_| virtual_screen_bounds().y);
            let scale = chosen.scale_factor().unwrap_or(1.0);
            let image = chosen
                .capture_image()
                .map_err(|e| ExoError::InvalidInput(format!("xcap monitor capture failed: {e}")))?;
            (image, format!("monitor:{name}"), scale, mx, my)
        }
    };

    if let Some(roi) = opts.roi {
        let max_w = img.width();
        let max_h = img.height();
        let rx = roi.x.min(max_w.saturating_sub(1));
        let ry = roi.y.min(max_h.saturating_sub(1));
        let rw = roi.w.min(max_w.saturating_sub(rx)).max(1);
        let rh = roi.h.min(max_h.saturating_sub(ry)).max(1);
        img = imageops::crop_imm(&img, rx, ry, rw, rh).to_image();
        origin_x += rx as i32;
        origin_y += ry as i32;
    }

    // Record exact captured surface bounds so subsequent `normalized=true` clicks map 1:1
    // across multi-monitor, secondary-display, window, or ROI captures.
    record_capture_surface(VirtualScreen {
        x: origin_x,
        y: origin_y,
        w: img.width().max(1) as i32,
        h: img.height().max(1) as i32,
    });

    // Compute dHash BEFORE drawing SoM overlays so perceptual change detection reflects pure UI state
    let dhash_hex = format_dhash(compute_dhash_64(&img));
    let dhash_hamming = opts
        .prev_hash
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|prev| hamming_distance_dhash(prev, &dhash_hex));
    let changed_from_prev = dhash_hamming.map(|dist| dist > 2);

    let mut som_boxes_drawn = 0usize;
    if opts.annotate_som {
        for node in latest_cached_uia_targets_for_hwnd(None) {
            let local_x = (node.x - node.w / 2) - origin_x;
            let local_y = (node.y - node.h / 2) - origin_y;
            if draw_som_box(&mut img, local_x, local_y, node.w, node.h, node.index) {
                som_boxes_drawn += 1;
            }
        }
    }

    let width = img.width();
    let height = img.height();

    // Skip encoding redundant pixels when `prev_hash` confirms the UI did not visually change
    let should_inline = opts.inline_image && changed_from_prev != Some(false);
    let (inline_base64, inline_bytes, inline_mime_type) = if opts.fast_jpeg {
        let fast_cap_w = if opts.max_width == 0 {
            768
        } else {
            opts.max_width
        };
        if let Some(jpg_bytes) = encode_rgb8_jpeg_bytes(&img, fast_cap_w, 78) {
            fs::write(&out_path, &jpg_bytes)?;
            let _ = prune_captures(
                &paths.captures_dir,
                MAX_CAPTURES_COUNT,
                MAX_CAPTURES_AGE_SECS,
            );
            if should_inline {
                let len = jpg_bytes.len();
                (
                    Some(base64::encode(&jpg_bytes)),
                    Some(len),
                    Some("image/jpeg"),
                )
            } else {
                (None, None, None)
            }
        } else {
            img.save(&out_path)
                .map_err(|e| ExoError::InvalidInput(format!("Failed to save capture: {e}")))?;
            let _ = prune_captures(
                &paths.captures_dir,
                MAX_CAPTURES_COUNT,
                MAX_CAPTURES_AGE_SECS,
            );
            (None, None, None)
        }
    } else {
        img.save(&out_path)
            .map_err(|e| ExoError::InvalidInput(format!("Failed to save PNG capture: {e}")))?;

        // Enforce O(1) bounded capture retention on every screenshot save
        let _ = prune_captures(
            &paths.captures_dir,
            MAX_CAPTURES_COUNT,
            MAX_CAPTURES_AGE_SECS,
        );

        if should_inline && let Some((b64, len)) = encode_fast_inline_png(&img, opts.max_width) {
            (Some(b64), Some(len), Some("image/png"))
        } else {
            (None, None, None)
        }
    };

    // Release multi-MB RGBA capture buffer and trim Windows physical working set pages
    drop(img);
    trim_working_set_if_windows();

    Ok(CaptureReport {
        path: out_path.to_string_lossy().to_string(),
        source,
        origin_x,
        origin_y,
        width,
        height,
        scale_factor,
        dhash_hex,
        dhash_hamming,
        changed_from_prev,
        som_boxes_drawn,
        inline_mime_type,
        inline_bytes,
        inline_base64,
        observe_ms: started.elapsed().as_millis() as u64,
    })
}

pub fn capture_screen(
    paths: &ControlPaths,
    window_title: Option<&str>,
    custom_path: Option<&Path>,
    prev_hash: Option<&str>,
) -> Result<CaptureReport> {
    capture_screen_with_options(
        paths,
        &CaptureOptions {
            window_title,
            monitor: None,
            custom_path,
            prev_hash,
            roi: None,
            annotate_som: false,
            inline_image: false,
            max_width: 1024,
            fast_jpeg: false,
        },
    )
}

/// Fast in-memory primary screen dHash probe (no PNG disk write) for `app_response_ms` Six-Clock delta.
pub fn fast_screen_dhash_probe() -> Option<u64> {
    init_dpi_awareness();
    let _unseen = crate::overlay::orb_unseen(3_000);
    let monitors = Monitor::all().ok()?;
    let primary = monitors
        .iter()
        .find(|m| m.is_primary().unwrap_or(false))
        .or_else(|| monitors.first())?;
    let img = primary.capture_image().ok()?;
    Some(compute_dhash_64(&img))
}

/// Freefall-style Event-Driven Visual Settle: polls DXGI `dHash` every `35 ms` until the screen
/// visibly reacts (`hamming >= 2`) and then stays stable for `settle_ms` (`120 ms` default),
/// avoiding both premature clicks and blind multi-second sleeps.
pub fn wait_for_visual_settle(max_wait_ms: u64, settle_ms: u64) -> VisualSettleReport {
    // Its movement would look like the screen answering.
    let _unseen = crate::overlay::orb_unseen(9_000);
    let started = Instant::now();
    let cap_ms = max_wait_ms.clamp(100, 8_000);
    let settle_target = settle_ms.clamp(40, 1_500);
    let baseline = fast_screen_dhash_probe().unwrap_or(0);
    let mut last_hash = baseline;
    let mut changed = false;
    let mut change_detected_ms = None;
    let mut stable_since = Instant::now();

    while (started.elapsed().as_millis() as u64) < cap_ms {
        thread::sleep(Duration::from_millis(35));
        let cur = fast_screen_dhash_probe().unwrap_or(last_hash);
        if !changed && (cur ^ baseline).count_ones() >= 2 {
            changed = true;
            change_detected_ms = Some(started.elapsed().as_millis() as u64);
            stable_since = Instant::now();
            last_hash = cur;
            continue;
        }
        if (cur ^ last_hash).count_ones() >= 2 {
            stable_since = Instant::now();
            last_hash = cur;
        } else if changed && (stable_since.elapsed().as_millis() as u64) >= settle_target {
            return VisualSettleReport {
                changed: true,
                settled: true,
                change_detected_ms,
                elapsed_ms: started.elapsed().as_millis() as u64,
                final_dhash_hex: format_dhash(cur),
            };
        }
    }

    VisualSettleReport {
        changed,
        settled: changed && (stable_since.elapsed().as_millis() as u64) >= settle_target,
        change_detected_ms,
        elapsed_ms: started.elapsed().as_millis() as u64,
        final_dhash_hex: format_dhash(last_hash),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thumbnail_always_fits_and_keeps_the_shape() {
        // Noise is the hardest picture there is to compress.
        let mut seed = 7u32;
        let noise = RgbaImage::from_fn(1280, 720, |_, _| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let [r, g, b, _] = seed.to_be_bytes();
            Rgba([r, g, b, 255])
        });
        // And something like a window: flat areas with thin lines.
        let window = RgbaImage::from_fn(1920, 1080, |x, y| {
            let line = y % 24 == 0 || (y % 24 < 14 && x % 11 == 0);
            Rgba(if line {
                [40, 40, 60, 255]
            } else {
                [245, 245, 248, 255]
            })
        });
        for (img, at_least) in [(noise, 96), (window, 240)] {
            let (png, _) = encode_fast_inline_png(&img, 1920).expect("png");
            let thumb = thumbnail_base64(&png, 12_000).expect("thumbnail");
            assert!(thumb.len() <= 12_000, "{}", thumb.len());
            let jpeg = base64::decode(&thumb).expect("base64");
            assert_eq!(&jpeg[..2], [0xFF, 0xD8]);
            let small = xcap::image::load_from_memory(&jpeg).expect("picture");
            assert!(small.width() >= at_least, "{} wide", small.width());
            let ratio = f64::from(small.width()) / f64::from(small.height());
            assert!((ratio - 16.0 / 9.0).abs() < 0.05, "{ratio}");
        }
        assert!(thumbnail_base64("AAAA", 12_000).is_none());
    }
}
