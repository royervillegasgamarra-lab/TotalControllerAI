//! Cross-Platform Native OCR (`Windows.Media.Ocr` on Windows; `tesseract stdin stdout --psm 6 tsv` on Linux)
//! + Cached `#o1..#oN` Visual Text Grounding.

use std::collections::HashMap;
#[cfg(windows)]
use std::fs;
#[cfg(windows)]
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(windows)]
use exo_core::privacy::redact_secrets;
use exo_core::{ExoError, Result};
use serde::{Deserialize, Serialize};
use xcap::{Monitor, Window};

use crate::dpi_win32::init_dpi_awareness;
#[cfg(windows)]
use crate::dpi_win32::{normalize_coord, virtual_screen_bounds};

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

#[cfg(windows)]
#[derive(Debug, Deserialize)]
struct RawOcrLine {
    text: String,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

#[cfg(windows)]
#[derive(Debug, Deserialize)]
struct RawOcrPayload {
    lang: String,
    lines: Vec<RawOcrLine>,
}

#[cfg(windows)]
const WINRT_OCR_PS1: &str = r#"
param([string]$ImgPath, [string]$OutJson)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Runtime.WindowsRuntime
$asTaskGeneric = ([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object {
  $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1'
})[0]
function Await($WinRtTask, $ResultType) {
  $asTask = $asTaskGeneric.MakeGenericMethod($ResultType)
  $netTask = $asTask.Invoke($null, @($WinRtTask))
  $netTask.Wait(-1) | Out-Null
  $netTask.Result
}
$null = [Windows.Storage.StorageFile,Windows.Storage,ContentType=WindowsRuntime]
$null = [Windows.Graphics.Imaging.BitmapDecoder,Windows.Graphics.Imaging,ContentType=WindowsRuntime]
$null = [Windows.Graphics.Imaging.SoftwareBitmap,Windows.Graphics.Imaging,ContentType=WindowsRuntime]
$null = [Windows.Media.Ocr.OcrEngine,Windows.Foundation,ContentType=WindowsRuntime]
$null = [Windows.Media.Ocr.OcrResult,Windows.Foundation,ContentType=WindowsRuntime]

$eng = [Windows.Media.Ocr.OcrEngine]::TryCreateFromUserProfileLanguages()
if ($null -eq $eng) { throw "Windows.Media.Ocr engine unavailable" }

$file = Await ([Windows.Storage.StorageFile]::GetFileFromPathAsync($ImgPath)) ([Windows.Storage.StorageFile])
$stream = Await ($file.OpenAsync([Windows.Storage.FileAccessMode]::Read)) ([Windows.Storage.Streams.IRandomAccessStream])
$decoder = Await ([Windows.Graphics.Imaging.BitmapDecoder]::CreateAsync($stream)) ([Windows.Graphics.Imaging.BitmapDecoder])
$bitmap = Await ($decoder.GetSoftwareBitmapAsync()) ([Windows.Graphics.Imaging.SoftwareBitmap])
$res = Await ($eng.RecognizeAsync($bitmap)) ([Windows.Media.Ocr.OcrResult])
$stream.Dispose()

$outLines = New-Object System.Collections.ArrayList
foreach ($line in $res.Lines) {
  $minX = 1e9; $minY = 1e9; $maxX = -1e9; $maxY = -1e9
  foreach ($w in $line.Words) {
    $r = $w.BoundingRect
    if ($r.X -lt $minX) { $minX = $r.X }
    if ($r.Y -lt $minY) { $minY = $r.Y }
    if (($r.X + $r.Width) -gt $maxX) { $maxX = $r.X + $r.Width }
    if (($r.Y + $r.Height) -gt $maxY) { $maxY = $r.Y + $r.Height }
  }
  if ($maxX -gt $minX -and $maxY -gt $minY) {
    $cleanText = ($line.Text -replace '[\x00-\x1F]', ' ').Trim()
    [void]$outLines.Add(@{
      text = $cleanText
      x = [math]::Round($minX, 1)
      y = [math]::Round($minY, 1)
      w = [math]::Round($maxX - $minX, 1)
      h = [math]::Round($maxY - $minY, 1)
    })
  }
}
$json = (@{ lang = $eng.RecognizerLanguage.LanguageTag; lines = @($outLines) } | ConvertTo-Json -Depth 4 -Compress)
[System.IO.File]::WriteAllText($OutJson, $json, [System.Text.UTF8Encoding]::new($false))
"#;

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
    let started = Instant::now();
    let (source, origin_x, origin_y, img) = capture_surface_for_ocr(window_title)?;

    let pid = std::process::id();
    let stamp = unix_ms_now();
    let tmp_dir = std::env::temp_dir().join(format!("tca-ocr-{pid}-{stamp}"));
    fs::create_dir_all(&tmp_dir)?;
    let img_path = tmp_dir.join("surface.png");
    let ps_path = tmp_dir.join("ocr.ps1");
    let out_json_path = tmp_dir.join("ocr_out.json");
    img.save(&img_path)
        .map_err(|e| ExoError::InvalidInput(format!("Failed to save OCR temp PNG: {e}")))?;
    fs::write(&ps_path, WINRT_OCR_PS1)?;

    let output = Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            &ps_path.to_string_lossy(),
            "-ImgPath",
            &img_path.to_string_lossy(),
            "-OutJson",
            &out_json_path.to_string_lossy(),
        ])
        .output();

    let json_raw = fs::read_to_string(&out_json_path).ok();
    let _ = fs::remove_dir_all(&tmp_dir);

    let output = output?;
    if !output.status.success() {
        let stderr = redact_secrets(&String::from_utf8_lossy(&output.stderr));
        return Err(ExoError::InvalidInput(format!(
            "Windows Native OCR failed: {}",
            stderr.trim()
        )));
    }

    let json_text = json_raw.unwrap_or_default();
    let parsed: RawOcrPayload = serde_json::from_str(json_text.trim()).map_err(|e| {
        ExoError::InvalidInput(format!(
            "Failed to parse Windows OCR JSON: {e} (raw: {})",
            json_text.chars().take(160).collect::<String>()
        ))
    })?;

    let vs = virtual_screen_bounds();
    let mut all_targets = Vec::with_capacity(parsed.lines.len());

    for (idx, line) in parsed.lines.into_iter().enumerate() {
        let clean_text = redact_secrets(line.text.trim());
        if clean_text.is_empty() {
            continue;
        }
        let x = origin_x + line.x.round() as i32;
        let y = origin_y + line.y.round() as i32;
        let w = (line.w.round() as i32).max(4);
        let h = (line.h.round() as i32).max(4);
        let cx = x + w / 2;
        let cy = y + h / 2;
        let ref_id = format!("o{}", idx + 1);
        all_targets.push(OcrTarget {
            ref_id,
            index: idx + 1,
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

    store_ocr_targets(&source, all_targets.clone());

    let cap = limit.clamp(1, 200);
    let total_lines = all_targets.len();
    let targets: Vec<OcrTarget> = all_targets.into_iter().take(cap).collect();
    crate::capture::trim_working_set_if_windows();

    Ok(OcrObserveReport {
        source,
        language: parsed.lang,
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
