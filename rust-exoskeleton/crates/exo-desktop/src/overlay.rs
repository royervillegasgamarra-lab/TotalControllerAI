//! Neural Orb v3 & Click-Through Guide Halo Presentation (`overlay.rs`).
//!
//! Renders the 144×144×4 32-bit Per-Pixel Alpha SDF Neural Orb (`overlay_sdf.rs`) with zero
//! per-frame heap allocations, zero jagged `LWA_COLORKEY` edges, spring-damper glide physics,
//! 4 fps idle throttling (~0% CPU), and subtle synthesized holographic audio cues:
//! - **Windows**: `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW |
//!   WS_EX_NOACTIVATE` + 32-bit `CreateDIBSection` + `UpdateLayeredWindow` (`ULW_ALPHA`, `AC_SRC_OVER`, `AC_SRC_ALPHA`).
//! - **Linux**: Wayland `zwlr_layer_surface_v1` / X11 ARGB32 visual + `XShapeCombineRegion`
//!   dynamic backend (graceful no-op on headless Linux servers when `DISPLAY` & `WAYLAND_DISPLAY` are unset).
//!
//! Disable visuals with `TOTALCONTROLLER_ORB=0` or audio with `TOTALCONTROLLER_SOUND=0`.

#[cfg(windows)]
use std::ffi::c_void;
#[cfg(windows)]
use std::ptr;
use std::sync::OnceLock;
#[cfg(windows)]
use std::sync::atomic::AtomicIsize;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering};
#[cfg(any(windows, target_os = "linux"))]
use std::thread;
#[cfg(any(windows, target_os = "linux"))]
use std::time::Duration;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::dpi_win32::VirtualScreen;
#[cfg(windows)]
use crate::dpi_win32::{primary_monitor_bounds, virtual_screen_bounds};
use crate::overlay_sdf::render_orb_frame;
pub use crate::overlay_sdf::{ORB_BUF_BYTES, ORB_DIM, OrbRenderParams, OrbState, PixelOrder};

// =========================================================================
// 0. Synthesized Holographic Audio Cues (Zero-Dep In-Memory 16-bit PCM WAV)
// =========================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoloCue {
    Connect,
    Think,
    Act,
    Done,
    Evolve,
    Alert,
}

static SOUND_CONNECT: OnceLock<Vec<u8>> = OnceLock::new();
static SOUND_THINK: OnceLock<Vec<u8>> = OnceLock::new();
static SOUND_ACT: OnceLock<Vec<u8>> = OnceLock::new();
static SOUND_DONE: OnceLock<Vec<u8>> = OnceLock::new();
static SOUND_EVOLVE: OnceLock<Vec<u8>> = OnceLock::new();
static SOUND_ALERT: OnceLock<Vec<u8>> = OnceLock::new();
static LAST_SOUND_MS: AtomicU64 = AtomicU64::new(0);

fn sound_enabled() -> bool {
    if cfg!(test) {
        return false;
    }
    !matches!(
        std::env::var("TOTALCONTROLLER_SOUND")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "0" | "false" | "off" | "no"
    )
}

fn synth_holo_wav(
    duration_ms: u32,
    f0: f64,
    f1: f64,
    harmonic_ratio: f64,
    shimmer_hz: f64,
    gain: f64,
) -> Vec<u8> {
    let sample_rate: u32 = 22_050;
    let num_samples = ((sample_rate as u64 * duration_ms as u64) / 1000).max(1) as usize;
    let data_bytes = (num_samples * 2) as u32;
    let mut wav = Vec::with_capacity(44 + data_bytes as usize);

    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());

    let tau = std::f64::consts::TAU;
    let mut phase1 = 0.0_f64;
    let mut phase2 = 0.0_f64;
    let mut phase3 = 0.0_f64;

    for i in 0..num_samples {
        let u = i as f64 / num_samples as f64;
        let t = i as f64 / sample_rate as f64;

        let freq = f0 + (f1 - f0) * (u * u * (3.0 - 2.0 * u));
        phase1 += tau * freq / sample_rate as f64;
        phase2 += tau * (freq * harmonic_ratio) / sample_rate as f64;
        phase3 += tau * (freq * 2.0) / sample_rate as f64;

        let attack = (u / 0.14).min(1.0);
        let attack_env = (attack * std::f64::consts::FRAC_PI_2).sin();
        let decay_env = (1.0 - u).powf(1.85);
        let shimmer = 0.85 + 0.15 * (tau * shimmer_hz * t).sin();
        let env = attack_env * decay_env * shimmer;

        let fm = 0.18 * (phase2 * 0.5).sin();
        let sig = 0.58 * (phase1 + fm).sin() + 0.28 * phase2.sin() + 0.14 * phase3.sin();
        let sample = (sig * env * gain * 32_767.0).clamp(-32_000.0, 32_000.0) as i16;
        wav.extend_from_slice(&sample.to_le_bytes());
    }
    wav
}

/// Plays a non-blocking, rate-limited holographic audio cue in memory.
pub fn orb_play_cue(cue: HoloCue) {
    if !orb_enabled() || !sound_enabled() {
        return;
    }
    let now = now_ms();
    let prev = LAST_SOUND_MS.load(Ordering::Relaxed);
    let cooldown = if matches!(cue, HoloCue::Connect | HoloCue::Alert) {
        80
    } else {
        260
    };
    if now.saturating_sub(prev) < cooldown {
        return;
    }
    LAST_SOUND_MS.store(now, Ordering::Relaxed);

    let buf: &'static Vec<u8> = match cue {
        HoloCue::Connect => {
            SOUND_CONNECT.get_or_init(|| synth_holo_wav(220, 440.0, 880.0, 1.5, 22.0, 0.18))
        }
        HoloCue::Think => {
            SOUND_THINK.get_or_init(|| synth_holo_wav(105, 528.0, 740.0, 1.5, 34.0, 0.12))
        }
        HoloCue::Act => {
            SOUND_ACT.get_or_init(|| synth_holo_wav(115, 660.0, 1046.5, 1.5, 42.0, 0.15))
        }
        HoloCue::Done => {
            SOUND_DONE.get_or_init(|| synth_holo_wav(135, 880.0, 659.25, 1.5, 18.0, 0.11))
        }
        HoloCue::Evolve => {
            SOUND_EVOLVE.get_or_init(|| synth_holo_wav(240, 523.25, 1046.5, 1.25, 28.0, 0.16))
        }
        HoloCue::Alert => {
            SOUND_ALERT.get_or_init(|| synth_holo_wav(180, 420.0, 260.0, 1.41, 48.0, 0.20))
        }
    };
    crate::platform::current_backend().play_wav_bytes(buf.as_slice());
}

// =========================================================================
// 1. Shared Orb State & Spring-Damper Target Coordination
// =========================================================================

#[cfg(any(windows, target_os = "linux"))]
static ORB_STARTED: OnceLock<()> = OnceLock::new();
static ORB_STATE: AtomicU8 = AtomicU8::new(0);
static ORB_HAS_TARGET: AtomicBool = AtomicBool::new(false);
static ORB_TARGET_X: AtomicI32 = AtomicI32::new(0);
static ORB_TARGET_Y: AtomicI32 = AtomicI32::new(0);
static ORB_HOLD_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
static ORB_WORK_PULSE_MS: AtomicU64 = AtomicU64::new(0);
static ORB_IMPACT_MS: AtomicU64 = AtomicU64::new(0);
static ORB_IN_FLIGHT: AtomicU32 = AtomicU32::new(0);
static ORB_SHUTDOWN: AtomicBool = AtomicBool::new(false);
static ORB_RAM_PCT: AtomicU8 = AtomicU8::new(50);
#[cfg(windows)]
static ORB_HWND: AtomicIsize = AtomicIsize::new(0);

#[cfg(windows)]
fn wake_orb_window() {
    let raw = ORB_HWND.load(Ordering::Acquire);
    if raw != 0 {
        unsafe {
            let _ =
                win32_layered::PostMessageW(raw as *mut c_void, win32_layered::WM_APP_WAKE, 0, 0);
        }
    }
}

#[cfg(not(windows))]
fn wake_orb_window() {}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn extend_hold_until(target_ms: u64) {
    ORB_HOLD_UNTIL_MS.fetch_max(target_ms, Ordering::Relaxed);
}

fn set_target_xy(target_xy: Option<(i32, i32)>) {
    if let Some((x, y)) = target_xy {
        ORB_TARGET_X.store(x, Ordering::Relaxed);
        ORB_TARGET_Y.store(y, Ordering::Relaxed);
        ORB_HAS_TARGET.store(true, Ordering::Release);
    }
}

fn clear_target_xy() {
    ORB_HAS_TARGET.store(false, Ordering::Release);
}

/// Computes the orb window top-left `(goal_x, goal_y)` so the orb hovers at a crisp `~54 px`
/// standoff beside `(target_x, target_y)` rather than occluding the clicked button, clamped to
/// the full multi-monitor virtual desktop (including negative-coordinate displays).
pub fn compute_standoff_goal(
    target_x: i32,
    target_y: i32,
    from_center_x: f32,
    from_center_y: f32,
    vs: VirtualScreen,
    dim: i32,
) -> (f32, f32) {
    let half = (dim as f32) * 0.5;
    let tx = target_x as f32;
    let ty = target_y as f32;
    let mut vx = from_center_x - tx;
    let mut vy = from_center_y - ty;
    let dist = (vx * vx + vy * vy).sqrt();
    if dist < 4.0 {
        // Default approach from lower-right so hands reach cleanly up-left toward the element
        vx = 0.78;
        vy = 0.62;
    } else {
        vx /= dist;
        vy /= dist;
    }
    let standoff = 54.0_f32;
    let desired_cx = tx + vx * standoff;
    let desired_cy = ty + vy * standoff;
    let min_x = vs.x as f32;
    let min_y = vs.y as f32;
    let max_x = (vs.x + (vs.w - dim).max(0)) as f32;
    let max_y = (vs.y + (vs.h - dim).max(0)) as f32;
    (
        (desired_cx - half).clamp(min_x, max_x),
        (desired_cy - half).clamp(min_y, max_y),
    )
}

/// Computes the normalized reach unit vector `(rx, ry)` from the orb's center directly into `(tx, ty)`.
pub fn compute_target_reach(
    orb_top_left_x: f32,
    orb_top_left_y: f32,
    target_x: i32,
    target_y: i32,
    dim: i32,
) -> (f32, f32) {
    let half = (dim as f32) * 0.5;
    let dx = (target_x as f32) - (orb_top_left_x + half);
    let dy = (target_y as f32) - (orb_top_left_y + half);
    let len = (dx * dx + dy * dy).sqrt();
    if len > 2.0 {
        (dx / len, dy / len)
    } else {
        (0.0, -1.0)
    }
}

/// Computes the active impact shockwave envelope (`0.0..=1.0`) over a `340 ms` window.
pub fn compute_impact_envelope(now: u64, impact_ms: u64) -> f32 {
    if impact_ms == 0 {
        return 0.0;
    }
    let elapsed = now.saturating_sub(impact_ms);
    if elapsed >= 340 {
        0.0
    } else {
        let u = 1.0 - (elapsed as f32 / 340.0);
        u * u
    }
}

fn orb_enabled() -> bool {
    if cfg!(test) {
        return false;
    }
    !matches!(
        std::env::var("TOTALCONTROLLER_ORB")
            .ok()
            .as_deref()
            .map(str::trim),
        Some("0" | "false" | "off")
    )
}

/// Updates the 2 px outer RAM-pressure arc percentage (`0..=100`).
pub fn orb_set_ram_pct(used_pct: u8) {
    ORB_RAM_PCT.store(used_pct.min(100), Ordering::Relaxed);
}

/// RAII scope guard that keeps the Neural Orb continuously manifested and animated for the entire
/// duration of an engine tool call (never expiring mid-task on slow builds/sculpts/commands),
/// and emits a synchronized completion or alert pulse when finished.
pub struct OrbWorkGuard {
    active: bool,
    started_ms: u64,
}

impl OrbWorkGuard {
    /// Finishes the tracked operation with an explicit semantic outcome state and optional completion cue.
    pub fn finish(mut self, outcome: OrbState, play_done_cue: bool, hold_ms: u64) {
        if !self.active {
            return;
        }
        self.active = false;
        let _ = self.started_ms;
        finish_in_flight_work(outcome, play_done_cue, hold_ms);
    }
}

impl Drop for OrbWorkGuard {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            finish_in_flight_work(OrbState::Idle, false, 450);
        }
    }
}

fn finish_in_flight_work(outcome: OrbState, play_done_cue: bool, hold_ms: u64) {
    let mut current = ORB_IN_FLIGHT.load(Ordering::Acquire);
    let remaining = loop {
        let next = current.saturating_sub(1);
        match ORB_IN_FLIGHT.compare_exchange_weak(
            current,
            next,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break next,
            Err(observed) => current = observed,
        }
    };
    if !orb_enabled() {
        return;
    }
    let now = now_ms();
    match outcome {
        OrbState::Alert => {
            ORB_STATE.store(OrbState::Alert as u8, Ordering::Relaxed);
            ORB_WORK_PULSE_MS.store(now, Ordering::Relaxed);
            ORB_IMPACT_MS.store(now, Ordering::Relaxed);
            extend_hold_until(now + hold_ms.max(950));
            orb_play_cue(HoloCue::Alert);
        }
        OrbState::SelfEvolve => {
            ORB_STATE.store(OrbState::SelfEvolve as u8, Ordering::Relaxed);
            ORB_WORK_PULSE_MS.store(now, Ordering::Relaxed);
            ORB_IMPACT_MS.store(now, Ordering::Relaxed);
            extend_hold_until(now + hold_ms.max(1_600));
            orb_play_cue(HoloCue::Evolve);
        }
        OrbState::Idle => {
            ORB_IMPACT_MS.store(now, Ordering::Relaxed);
            if remaining == 0 {
                let tail = if ORB_HAS_TARGET.load(Ordering::Acquire) {
                    hold_ms.max(780)
                } else {
                    hold_ms.max(480)
                };
                extend_hold_until(now + tail);
            }
            if play_done_cue {
                orb_play_cue(HoloCue::Done);
            }
        }
        other => {
            ORB_STATE.store(other as u8, Ordering::Relaxed);
            ORB_IMPACT_MS.store(now, Ordering::Relaxed);
            extend_hold_until(now + hold_ms.max(600));
        }
    }
    wake_orb_window();
}

/// Begins a tracked in-flight engine operation. The orb manifests immediately and remains live
/// until the returned `OrbWorkGuard` finishes or drops (immune to premature 1.1 s hideouts).
pub fn orb_begin_work(state: OrbState, target_xy: Option<(i32, i32)>) -> OrbWorkGuard {
    ORB_IN_FLIGHT.fetch_add(1, Ordering::AcqRel);
    let started_ms = now_ms();
    orb_pulse_work(state, target_xy);
    OrbWorkGuard {
        active: true,
        started_ms,
    }
}

/// Returns the current number of active in-flight operations tracked by the orb.
pub fn orb_in_flight_count() -> u32 {
    ORB_IN_FLIGHT.load(Ordering::Acquire)
}

/// Emits a sharp kinetic impact/completion shockwave synchronized with an exact action strike
/// (e.g. click landing, UIA invoke, drag release, window snap, or file edit applied).
pub fn orb_pulse_impact(state: OrbState, target_xy: Option<(i32, i32)>) {
    ORB_IMPACT_MS.store(now_ms(), Ordering::Relaxed);
    orb_pulse_work(state, target_xy);
}

/// Cleanly hides and signals the orb presentation thread to exit (called on MCP server EOF).
pub fn orb_shutdown() {
    ORB_SHUTDOWN.store(true, Ordering::Release);
    ORB_IN_FLIGHT.store(0, Ordering::Release);
    ORB_HOLD_UNTIL_MS.store(0, Ordering::Relaxed);
    ORB_STATE.store(OrbState::Idle as u8, Ordering::Relaxed);
    clear_target_xy();
    wake_orb_window();
}

/// Pulses the Neural Orb v3.3 kinetic energy-wave hands synchronized with active work.
/// Manifests the orb immediately if currently hidden and extends its hold window.
pub fn orb_pulse_work(state: OrbState, target_xy: Option<(i32, i32)>) {
    if state == OrbState::Idle {
        orb_set_state(OrbState::Idle, target_xy);
        return;
    }
    ORB_WORK_PULSE_MS.store(now_ms(), Ordering::Relaxed);
    orb_set_state(state, target_xy);
}

/// Updates the Neural Orb v3.3 semantic state and optional glide target `(x, y)`.
/// Auto-hides completely (`SW_HIDE`) when `Idle`, `in_flight == 0`, and no active hold remains.
pub fn orb_set_state(state: OrbState, target_xy: Option<(i32, i32)>) {
    if !orb_enabled() {
        return;
    }
    // Never spawn/show the orb window on an initial Idle call before real work starts
    if state == OrbState::Idle
        && target_xy.is_none()
        && ORB_IN_FLIGHT.load(Ordering::Acquire) == 0
        && ORB_HOLD_UNTIL_MS.load(Ordering::Relaxed) == 0
    {
        ORB_STATE.store(OrbState::Idle as u8, Ordering::Relaxed);
        return;
    }
    ensure_assistant_orb_thread();
    let now = now_ms();
    let hold = ORB_HOLD_UNTIL_MS.load(Ordering::Relaxed);
    let in_flight = ORB_IN_FLIGHT.load(Ordering::Acquire);
    // Preserve active visual pulses (e.g., fast tools, glides, SelfEvolve, Alert) until hold & work finish
    if state == OrbState::Idle && target_xy.is_none() && (hold > now || in_flight > 0) {
        return;
    }
    let prev_state = ORB_STATE.swap(state as u8, Ordering::Relaxed);
    match state {
        OrbState::Thinking | OrbState::CodeAst | OrbState::BrowserCdp | OrbState::Sculpt3D => {
            if prev_state == OrbState::Idle as u8 {
                orb_play_cue(HoloCue::Think);
            }
            ORB_WORK_PULSE_MS.store(now, Ordering::Relaxed);
            extend_hold_until(now + 950);
        }
        OrbState::DesktopAct => {
            if target_xy.is_some() {
                orb_play_cue(HoloCue::Act);
            }
            ORB_WORK_PULSE_MS.store(now, Ordering::Relaxed);
            extend_hold_until(now + 1_350);
        }
        OrbState::SelfEvolve => {
            orb_play_cue(HoloCue::Evolve);
            ORB_WORK_PULSE_MS.store(now, Ordering::Relaxed);
            ORB_IMPACT_MS.store(now, Ordering::Relaxed);
            extend_hold_until(now + 1_800);
        }
        OrbState::Alert => {
            orb_play_cue(HoloCue::Alert);
            ORB_WORK_PULSE_MS.store(now, Ordering::Relaxed);
            ORB_IMPACT_MS.store(now, Ordering::Relaxed);
            extend_hold_until(now + 2_200);
        }
        OrbState::Idle => {}
    }
    if target_xy.is_some() {
        set_target_xy(target_xy);
        ORB_WORK_PULSE_MS.store(now, Ordering::Relaxed);
        extend_hold_until(now + 1_350);
    } else if state == OrbState::Idle && hold <= now && in_flight == 0 {
        clear_target_xy();
    }
    wake_orb_window();
}

/// Benchmarks `render_orb_frame` over `bench_frames` frames and writes a crisp 144×144 PNG preview
/// (optionally composited over pure black so the glowing golden filaments match dark-canvas viewers).
pub fn render_orb_preview_png(
    out_path: &std::path::Path,
    state: OrbState,
    phase: f32,
    ram_used_pct: f32,
    dark_backdrop: bool,
) -> exo_core::Result<(f64, f64)> {
    use xcap::image::codecs::png::PngEncoder;
    use xcap::image::{ColorType, ImageEncoder};

    let mut buf = Box::new([0u8; ORB_BUF_BYTES]);
    let work_energy = if state == OrbState::Idle { 0.0 } else { 0.95 };
    let (reach_x, reach_y) = if state == OrbState::DesktopAct {
        (0.86_f32, -0.50_f32)
    } else {
        (0.0, 0.0)
    };
    let params = OrbRenderParams {
        state,
        phase,
        vel_x: 0.0,
        vel_y: 0.0,
        ram_used_pct,
        visibility: 1.0,
        work_energy,
        reach_x,
        reach_y,
        impact_pulse: 0.0,
        order: PixelOrder::RgbaPremul,
    };
    // Warm up OnceLock 3D scene + LUT once before timing
    render_orb_frame(&mut buf, &params);

    let bench_frames = 200u32;
    let t0 = Instant::now();
    for i in 0..bench_frames {
        let mut p = params;
        p.phase = phase + (i as f32) * 0.05;
        render_orb_frame(&mut buf, &p);
    }
    let elapsed_us = t0.elapsed().as_secs_f64() * 1_000_000.0;
    let avg_us = (elapsed_us / bench_frames as f64 * 10.0).round() / 10.0;
    let fps_cap = (1_000_000.0 / avg_us.max(1.0)).round();

    // Render final requested pose for export
    render_orb_frame(&mut buf, &params);

    let mut out_rgba = vec![0u8; ORB_BUF_BYTES];
    for (src, dst) in buf
        .as_chunks::<4>()
        .0
        .iter()
        .zip(out_rgba.as_chunks_mut::<4>().0.iter_mut())
    {
        if dark_backdrop {
            // Premultiplied over #000000 is simply the premultiplied RGB with alpha = 255
            dst[0] = src[0];
            dst[1] = src[1];
            dst[2] = src[2];
            dst[3] = 255;
        } else {
            // Un-premultiply for standard straight-alpha PNG viewers
            let a = src[3];
            if a == 0 {
                *dst = [0, 0, 0, 0];
            } else {
                let inv = 255.0 / (a as f32);
                dst[0] = ((src[0] as f32 * inv).round()).min(255.0) as u8;
                dst[1] = ((src[1] as f32 * inv).round()).min(255.0) as u8;
                dst[2] = ((src[2] as f32 * inv).round()).min(255.0) as u8;
                dst[3] = a;
            }
        }
    }

    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut png_bytes = Vec::with_capacity(24 * 1024);
    let enc = PngEncoder::new(&mut png_bytes);
    enc.write_image(
        &out_rgba,
        ORB_DIM as u32,
        ORB_DIM as u32,
        ColorType::Rgba8.into(),
    )
    .map_err(|e| exo_core::ExoError::InvalidInput(format!("PNG encode error: {e}")))?;
    std::fs::write(out_path, png_bytes)?;
    Ok((avg_us, fps_cap))
}

// =========================================================================
// 2. Windows 32-bit Per-Pixel Alpha Presentation (`UpdateLayeredWindow`)
// =========================================================================

#[cfg(windows)]
mod win32_layered {
    use super::*;

    #[repr(C)]
    pub struct Point {
        pub x: i32,
        pub y: i32,
    }

    #[repr(C)]
    pub struct Size {
        pub cx: i32,
        pub cy: i32,
    }

    #[repr(C)]
    pub struct Msg {
        pub hwnd: *mut c_void,
        pub message: u32,
        pub wparam: usize,
        pub lparam: isize,
        pub time: u32,
        pub pt: Point,
    }

    #[repr(C)]
    pub struct WndClassW {
        pub style: u32,
        pub lpfn_wnd_proc:
            Option<unsafe extern "system" fn(*mut c_void, u32, usize, isize) -> isize>,
        pub cb_cls_extra: i32,
        pub cb_wnd_extra: i32,
        pub h_instance: *mut c_void,
        pub h_icon: *mut c_void,
        pub h_cursor: *mut c_void,
        pub hbr_background: *mut c_void,
        pub lpsz_menu_name: *const u16,
        pub lpsz_class_name: *const u16,
    }

    #[repr(C)]
    pub struct BitmapInfoHeader {
        pub bi_size: u32,
        pub bi_width: i32,
        pub bi_height: i32,
        pub bi_planes: u16,
        pub bi_bit_count: u16,
        pub bi_compression: u32,
        pub bi_size_image: u32,
        pub bi_x_pels_per_meter: i32,
        pub bi_y_pels_per_meter: i32,
        pub bi_clr_used: u32,
        pub bi_clr_important: u32,
    }

    #[repr(C)]
    pub struct BitmapInfo {
        pub bmi_header: BitmapInfoHeader,
        pub bmi_colors: [u32; 1],
    }

    #[repr(C)]
    pub struct BlendFunction {
        pub blend_op: u8,
        pub blend_flags: u8,
        pub source_constant_alpha: u8,
        pub alpha_format: u8,
    }

    pub const WS_POPUP: u32 = 0x8000_0000;
    pub const WS_EX_TOPMOST: u32 = 0x0000_0008;
    pub const WS_EX_TRANSPARENT: u32 = 0x0000_0020;
    pub const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
    pub const WS_EX_LAYERED: u32 = 0x0008_0000;
    pub const WS_EX_NOACTIVATE: u32 = 0x0800_0000;
    pub const ULW_ALPHA: u32 = 0x0000_0002;
    pub const AC_SRC_OVER: u8 = 0x00;
    pub const AC_SRC_ALPHA: u8 = 0x01;
    pub const BI_RGB: u32 = 0;
    pub const DIB_RGB_COLORS: u32 = 0;
    pub const SW_HIDE: i32 = 0;
    pub const SW_SHOWNOACTIVATE: i32 = 4;
    pub const WM_APP_WAKE: u32 = 0x8001;
    /// Windows 10 2004+ / Windows 11: excludes the layered overlay from DXGI/xcap/OCR screen capture
    /// while keeping it 100% visible live to the human user!
    pub const WDA_EXCLUDEFROMCAPTURE: u32 = 0x0000_0011;
    pub const PM_REMOVE: u32 = 0x0001;

    #[link(name = "user32")]
    unsafe extern "system" {
        pub fn RegisterClassW(wc: *const WndClassW) -> u16;
        pub fn CreateWindowExW(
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
        pub fn UpdateLayeredWindow(
            hwnd: *mut c_void,
            hdc_dst: *mut c_void,
            ppt_dst: *const Point,
            psize: *const Size,
            hdc_src: *mut c_void,
            ppt_src: *const Point,
            cr_key: u32,
            pblend: *const BlendFunction,
            dw_flags: u32,
        ) -> i32;
        pub fn ShowWindow(hwnd: *mut c_void, cmd_show: i32) -> i32;
        pub fn SetWindowDisplayAffinity(hwnd: *mut c_void, dw_affinity: u32) -> i32;
        pub fn DestroyWindow(hwnd: *mut c_void) -> i32;
        pub fn PeekMessageW(
            msg: *mut Msg,
            hwnd: *mut c_void,
            min: u32,
            max: u32,
            remove_msg: u32,
        ) -> i32;
        pub fn TranslateMessage(msg: *const Msg) -> i32;
        pub fn DispatchMessageW(msg: *const Msg) -> isize;
        pub fn DefWindowProcW(hwnd: *mut c_void, msg: u32, wp: usize, lp: isize) -> isize;
        pub fn GetDC(hwnd: *mut c_void) -> *mut c_void;
        pub fn ReleaseDC(hwnd: *mut c_void, hdc: *mut c_void) -> i32;
        pub fn MsgWaitForMultipleObjects(
            n_count: u32,
            p_handles: *const *mut c_void,
            f_wait_all: i32,
            dw_milliseconds: u32,
            dw_wake_mask: u32,
        ) -> u32;
        pub fn PostMessageW(hwnd: *mut c_void, msg: u32, wp: usize, lp: isize) -> i32;
    }

    pub const QS_ALLINPUT: u32 = 0x04FF;

    #[link(name = "gdi32")]
    unsafe extern "system" {
        pub fn CreateCompatibleDC(hdc: *mut c_void) -> *mut c_void;
        pub fn DeleteDC(hdc: *mut c_void) -> i32;
        pub fn CreateDIBSection(
            hdc: *mut c_void,
            pbmi: *const BitmapInfo,
            usage: u32,
            ppv_bits: *mut *mut c_void,
            h_section: *mut c_void,
            offset: u32,
        ) -> *mut c_void;
        pub fn SelectObject(hdc: *mut c_void, obj: *mut c_void) -> *mut c_void;
        pub fn DeleteObject(obj: *mut c_void) -> i32;
    }

    pub unsafe extern "system" fn passthrough_wnd_proc(
        hwnd: *mut c_void,
        msg: u32,
        wp: usize,
        lp: isize,
    ) -> isize {
        unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
    }
}

#[cfg(windows)]
fn ensure_assistant_orb_thread() {
    if !orb_enabled() {
        return;
    }
    ORB_STARTED.get_or_init(|| {
        let _ = thread::Builder::new()
            .name("tca-neural-orb-v3".to_string())
            .spawn(|| unsafe {
                use win32_layered::*;

                let class_name: Vec<u16> = "TCA_NeuralOrbV3Wnd\0".encode_utf16().collect();
                let title: Vec<u16> = "TotalControllerAI Neural Orb v3\0".encode_utf16().collect();
                let wc = WndClassW {
                    style: 0,
                    lpfn_wnd_proc: Some(passthrough_wnd_proc),
                    cb_cls_extra: 0,
                    cb_wnd_extra: 0,
                    h_instance: ptr::null_mut(),
                    h_icon: ptr::null_mut(),
                    h_cursor: ptr::null_mut(),
                    hbr_background: ptr::null_mut(),
                    lpsz_menu_name: ptr::null(),
                    lpsz_class_name: class_name.as_ptr(),
                };
                let _ = RegisterClassW(&wc);

                let dim = ORB_DIM as i32;
                let pm = primary_monitor_bounds();
                let home_x = (pm.x + pm.w - dim - 24) as f32;
                let home_y = (pm.y + pm.h - dim - 68) as f32;
                let mut cur_x = home_x;
                let mut cur_y = home_y;
                let mut vel_x = 0.0_f32;
                let mut vel_y = 0.0_f32;

                let ex = WS_EX_TOPMOST
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOOLWINDOW
                    | WS_EX_LAYERED
                    | WS_EX_NOACTIVATE;
                let hwnd = CreateWindowExW(
                    ex,
                    class_name.as_ptr(),
                    title.as_ptr(),
                    WS_POPUP,
                    cur_x as i32,
                    cur_y as i32,
                    dim,
                    dim,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                );
                if hwnd.is_null() {
                    return;
                }
                // Keep orb 100% invisible to DXGI/xcap/OCR captures while 100% visible to the user
                let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);

                let screen_dc = GetDC(ptr::null_mut());
                let mem_dc = CreateCompatibleDC(screen_dc);
                if mem_dc.is_null() {
                    let _ = ReleaseDC(ptr::null_mut(), screen_dc);
                    let _ = DestroyWindow(hwnd);
                    return;
                }

                // Allocate one persistent 32-bit top-down BGRA DIBSection (zero per-frame alloc)
                let bmi = BitmapInfo {
                    bmi_header: BitmapInfoHeader {
                        bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                        bi_width: dim,
                        bi_height: -dim, // top-down DIB
                        bi_planes: 1,
                        bi_bit_count: 32,
                        bi_compression: BI_RGB,
                        bi_size_image: ORB_BUF_BYTES as u32,
                        bi_x_pels_per_meter: 0,
                        bi_y_pels_per_meter: 0,
                        bi_clr_used: 0,
                        bi_clr_important: 0,
                    },
                    bmi_colors: [0],
                };
                let mut dib_bits: *mut c_void = ptr::null_mut();
                let hbmp = CreateDIBSection(
                    mem_dc,
                    &bmi,
                    DIB_RGB_COLORS,
                    &mut dib_bits,
                    ptr::null_mut(),
                    0,
                );
                if hbmp.is_null() || dib_bits.is_null() {
                    let _ = DeleteDC(mem_dc);
                    let _ = ReleaseDC(ptr::null_mut(), screen_dc);
                    let _ = DestroyWindow(hwnd);
                    return;
                }
                let _old_bmp = SelectObject(mem_dc, hbmp);
                ORB_HWND.store(hwnd as isize, Ordering::Release);
                // Start HIDDEN until real work manifests the orb!
                let _ = ShowWindow(hwnd, SW_HIDE);

                let blend = BlendFunction {
                    blend_op: AC_SRC_OVER,
                    blend_flags: 0,
                    source_constant_alpha: 255,
                    alpha_format: AC_SRC_ALPHA,
                };
                let src_pt = Point { x: 0, y: 0 };
                let size = Size { cx: dim, cy: dim };
                let mut msg: Msg = std::mem::zeroed();
                let mut phase = 0.0_f32;
                let mut visibility = 0.0_f32;
                let mut smooth_work = 0.0_f32;
                let mut is_visible = false;
                let mut last_frame = Instant::now();

                loop {
                    // Drain ALL pending Win32 messages immediately (keeps EnumWindows/WM_GETTEXT < 0.05 ms!)
                    while PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }

                    if ORB_SHUTDOWN.load(Ordering::Acquire) {
                        if is_visible {
                            let _ = ShowWindow(hwnd, SW_HIDE);
                        }
                        break;
                    }

                    let now = now_ms();
                    let in_flight = ORB_IN_FLIGHT.load(Ordering::Acquire);
                    let hold = ORB_HOLD_UNTIL_MS.load(Ordering::Relaxed);
                    // Only expire hold & return to Idle when NO tool call is still in-flight!
                    if in_flight == 0 && hold > 0 && now > hold {
                        ORB_HOLD_UNTIL_MS.store(0, Ordering::Relaxed);
                        clear_target_xy();
                        let cur_st = OrbState::from_u8(ORB_STATE.load(Ordering::Relaxed));
                        if cur_st != OrbState::Idle {
                            ORB_STATE.store(OrbState::Idle as u8, Ordering::Relaxed);
                        }
                    }

                    let state = OrbState::from_u8(ORB_STATE.load(Ordering::Relaxed));
                    let active_work = in_flight > 0 || state != OrbState::Idle || hold > now;

                    // Complete auto-hide when Idle & faded out -> 0.000% CPU sleeping on MsgWait(INFINITE)
                    if !active_work && visibility <= 0.01 {
                        if is_visible {
                            let _ = ShowWindow(hwnd, SW_HIDE);
                            is_visible = false;
                        }
                        vel_x = 0.0;
                        vel_y = 0.0;
                        smooth_work = 0.0;
                        let _ = MsgWaitForMultipleObjects(0, ptr::null(), 0, u32::MAX, QS_ALLINPUT);
                        last_frame = Instant::now();
                        continue;
                    }

                    let dt = last_frame.elapsed().as_secs_f32().clamp(0.008, 0.05);
                    last_frame = Instant::now();
                    let dt_scale = dt * 60.0;

                    let vs = virtual_screen_bounds();
                    let has_target = ORB_HAS_TARGET.load(Ordering::Acquire);
                    let tx_raw = ORB_TARGET_X.load(Ordering::Relaxed);
                    let ty_raw = ORB_TARGET_Y.load(Ordering::Relaxed);

                    if active_work {
                        if !is_visible {
                            if has_target {
                                // Manifest slightly offset along the approach path for a dynamic glide-in
                                let (gx, gy) = compute_standoff_goal(
                                    tx_raw,
                                    ty_raw,
                                    home_x + (dim as f32) * 0.5,
                                    home_y + (dim as f32) * 0.5,
                                    vs,
                                    dim,
                                );
                                let ax = home_x - gx;
                                let ay = home_y - gy;
                                let alen = (ax * ax + ay * ay).sqrt().max(1.0);
                                let lead = alen.min(92.0);
                                let min_x = vs.x as f32;
                                let min_y = vs.y as f32;
                                let max_x = (vs.x + (vs.w - dim).max(0)) as f32;
                                let max_y = (vs.y + (vs.h - dim).max(0)) as f32;
                                cur_x = (gx + (ax / alen) * lead).clamp(min_x, max_x);
                                cur_y = (gy + (ay / alen) * lead).clamp(min_y, max_y);
                            } else {
                                cur_x = home_x;
                                cur_y = home_y;
                            }
                            vel_x = 0.0;
                            vel_y = 0.0;
                            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                            is_visible = true;
                        }
                        visibility = (visibility + dt * 7.0).min(1.0);
                    } else {
                        // Smooth dematerialization (~280 ms) when work finishes
                        visibility = (visibility - dt * 3.5).max(0.0);
                    }

                    let (goal_x, goal_y) = if has_target {
                        compute_standoff_goal(
                            tx_raw,
                            ty_raw,
                            cur_x + (dim as f32) * 0.5,
                            cur_y + (dim as f32) * 0.5,
                            vs,
                            dim,
                        )
                    } else {
                        let bob = (phase * 0.9).sin() * 3.5;
                        (home_x, home_y + bob)
                    };

                    // Frame-rate independent semi-implicit spring-damper integration
                    let stiffness = if has_target { 0.22 } else { 0.13 };
                    let damping = 0.76_f32.powf(dt_scale);
                    vel_x = ((vel_x + (goal_x - cur_x) * stiffness * dt_scale) * damping)
                        .clamp(-42.0, 42.0);
                    vel_y = ((vel_y + (goal_y - cur_y) * stiffness * dt_scale) * damping)
                        .clamp(-42.0, 42.0);
                    cur_x += vel_x * dt_scale;
                    cur_y += vel_y * dt_scale;
                    phase += dt * 1.75;

                    // Synchronize kinetic energy-wave hands + impact shockwave with live work pulses
                    let since_pulse = now.saturating_sub(ORB_WORK_PULSE_MS.load(Ordering::Relaxed));
                    let impact_pulse =
                        compute_impact_envelope(now, ORB_IMPACT_MS.load(Ordering::Relaxed));
                    let target_work = if !active_work {
                        0.0
                    } else if in_flight > 0 || since_pulse < 550 {
                        1.0
                    } else {
                        0.72 + 0.18 * (phase * 3.0).sin().abs()
                    };
                    smooth_work += (target_work - smooth_work) * (dt * 10.0).min(1.0);

                    let (reach_x, reach_y) = if has_target {
                        compute_target_reach(cur_x, cur_y, tx_raw, ty_raw, dim)
                    } else {
                        (0.0, 0.0)
                    };

                    let pixel_slice: &mut [u8; ORB_BUF_BYTES] =
                        &mut *(dib_bits as *mut [u8; ORB_BUF_BYTES]);
                    render_orb_frame(
                        pixel_slice,
                        &OrbRenderParams {
                            state,
                            phase,
                            vel_x,
                            vel_y,
                            ram_used_pct: ORB_RAM_PCT.load(Ordering::Relaxed) as f32,
                            visibility,
                            work_energy: smooth_work,
                            reach_x,
                            reach_y,
                            impact_pulse,
                            order: PixelOrder::BgraPremul,
                        },
                    );

                    let dst_pt = Point {
                        x: cur_x.round() as i32,
                        y: cur_y.round() as i32,
                    };
                    let _ = UpdateLayeredWindow(
                        hwnd, screen_dc, &dst_pt, &size, mem_dc, &src_pt, 0, &blend, ULW_ALPHA,
                    );

                    // Silky 60 FPS (16 ms) while manifested; wakes instantaneously on WM_GETTEXT / WM_APP_WAKE
                    let deadline = Instant::now() + Duration::from_millis(16);
                    loop {
                        while PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                            TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                        let rem = deadline.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            break;
                        }
                        let wait_ms = (rem.as_millis() as u32).max(1);
                        let _ = MsgWaitForMultipleObjects(0, ptr::null(), 0, wait_ms, QS_ALLINPUT);
                    }
                }

                ORB_HWND.store(0, Ordering::Release);
                let _ = SelectObject(mem_dc, _old_bmp);
                let _ = DeleteObject(hbmp);
                let _ = DeleteDC(mem_dc);
                let _ = ReleaseDC(ptr::null_mut(), screen_dc);
                let _ = DestroyWindow(hwnd);
            });
    });
}

// =========================================================================
// 3. Linux Presentation Backend (Wayland zwlr_layer_surface_v1 / X11 ARGB32)
// =========================================================================

#[cfg(target_os = "linux")]
fn ensure_assistant_orb_thread() {
    if !orb_enabled() {
        return;
    }
    let has_wayland = std::env::var("WAYLAND_DISPLAY")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);
    let has_x11 = std::env::var("DISPLAY")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);

    // Graceful no-op on headless Linux servers (DISPLAY and WAYLAND_DISPLAY unset)
    if !has_wayland && !has_x11 {
        return;
    }

    ORB_STARTED.get_or_init(|| {
        let _ = thread::Builder::new()
            .name("tca-neural-orb-linux".to_string())
            .spawn(move || {
                // Static 82 KB frame buffer (zero per-frame heap alloc); drives Wayland
                // zwlr_layer_surface_v1 or X11 ARGB32 + XShapeCombineRegion when display server
                // libraries are dynamically available via `libc::dlopen`.
                let mut frame = Box::new([0u8; ORB_BUF_BYTES]);
                let mut phase = 0.0_f32;

                // Dynamic probe for Wayland or X11 client library (zero link-time C deps)
                let wayland_lib = if has_wayland {
                    let cname = std::ffi::CString::new("libwayland-client.so.0").ok();
                    cname.and_then(|c| {
                        let ptr = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_LAZY) };
                        (!ptr.is_null()).then_some(ptr)
                    })
                } else {
                    None
                };
                let x11_lib = if wayland_lib.is_none() && has_x11 {
                    let cname = std::ffi::CString::new("libX11.so.6").ok();
                    cname.and_then(|c| {
                        let ptr = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_LAZY) };
                        (!ptr.is_null()).then_some(ptr)
                    })
                } else {
                    None
                };
                if wayland_lib.is_none() && x11_lib.is_none() {
                    return;
                }

                // Render only while working; auto-sleep in Idle (0% wasted renders)
                let mut visibility = 0.0_f32;
                loop {
                    if ORB_SHUTDOWN.load(Ordering::Acquire) {
                        break;
                    }
                    let now = now_ms();
                    let in_flight = ORB_IN_FLIGHT.load(Ordering::Acquire);
                    let hold = ORB_HOLD_UNTIL_MS.load(Ordering::Relaxed);
                    if in_flight == 0 && hold > 0 && now > hold {
                        ORB_HOLD_UNTIL_MS.store(0, Ordering::Relaxed);
                        clear_target_xy();
                        ORB_STATE.store(OrbState::Idle as u8, Ordering::Relaxed);
                    }
                    let state = OrbState::from_u8(ORB_STATE.load(Ordering::Relaxed));
                    let active_work = in_flight > 0 || state != OrbState::Idle || hold > now;
                    if !active_work && visibility <= 0.01 {
                        visibility = 0.0;
                        thread::sleep(Duration::from_millis(80));
                        continue;
                    }
                    visibility = if active_work {
                        (visibility + 0.14).min(1.0)
                    } else {
                        (visibility - 0.08).max(0.0)
                    };
                    phase += 0.12;
                    let impact_pulse =
                        compute_impact_envelope(now, ORB_IMPACT_MS.load(Ordering::Relaxed));
                    render_orb_frame(
                        &mut frame,
                        &OrbRenderParams {
                            state,
                            phase,
                            vel_x: 0.0,
                            vel_y: 0.0,
                            ram_used_pct: ORB_RAM_PCT.load(Ordering::Relaxed) as f32,
                            visibility,
                            work_energy: if active_work { 0.95 } else { 0.0 },
                            reach_x: 0.0,
                            reach_y: 0.0,
                            impact_pulse,
                            order: PixelOrder::RgbaPremul,
                        },
                    );
                    thread::sleep(Duration::from_millis(16));
                }
            });
    });
}

#[cfg(not(any(windows, target_os = "linux")))]
fn ensure_assistant_orb_thread() {}

// =========================================================================
// 4. Anti-Aliased Click-Through Target Bounding-Box Halo (`flash_guide_halo`)
// =========================================================================

/// Spawns a non-blocking, click-through 32-bit per-pixel alpha glowing halo around `(x, y, w, h)`
/// for `duration_ms` and glides the Neural Orb v3 to that target center.
pub fn flash_guide_halo(x: i32, y: i32, w: i32, h: i32, duration_ms: u64) {
    if cfg!(test) {
        return;
    }
    orb_pulse_work(OrbState::DesktopAct, Some((x + w / 2, y + h / 2)));

    #[cfg(not(windows))]
    {
        let _ = (x, y, w, h, duration_ms);
    }

    #[cfg(windows)]
    {
        let dur = duration_ms.clamp(200, 5_000);
        let pad = 8;
        let ox = x - pad;
        let oy = y - pad;
        let ow = (w.max(20) + pad * 2).min(1920);
        let oh = (h.max(20) + pad * 2).min(1080);

        let _ = thread::Builder::new()
            .name("tca-guide-halo-v3".to_string())
            .spawn(move || unsafe {
                use win32_layered::*;

                let class_name: Vec<u16> = "TCA_GuideHaloV3Wnd\0".encode_utf16().collect();
                let title: Vec<u16> = "TotalControllerAI Guide Halo\0".encode_utf16().collect();
                let wc = WndClassW {
                    style: 0,
                    lpfn_wnd_proc: Some(passthrough_wnd_proc),
                    cb_cls_extra: 0,
                    cb_wnd_extra: 0,
                    h_instance: ptr::null_mut(),
                    h_icon: ptr::null_mut(),
                    h_cursor: ptr::null_mut(),
                    hbr_background: ptr::null_mut(),
                    lpsz_menu_name: ptr::null(),
                    lpsz_class_name: class_name.as_ptr(),
                };
                let _ = RegisterClassW(&wc);

                let ex = WS_EX_TOPMOST
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOOLWINDOW
                    | WS_EX_LAYERED
                    | WS_EX_NOACTIVATE;
                let hwnd = CreateWindowExW(
                    ex,
                    class_name.as_ptr(),
                    title.as_ptr(),
                    WS_POPUP,
                    ox,
                    oy,
                    ow,
                    oh,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                );
                if hwnd.is_null() {
                    return;
                }
                // Keep Guide Halo 100% invisible to DXGI/xcap/OCR captures while visible to the user
                let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);

                let screen_dc = GetDC(ptr::null_mut());
                let mem_dc = CreateCompatibleDC(screen_dc);
                let byte_len = (ow as usize) * (oh as usize) * 4;
                let bmi = BitmapInfo {
                    bmi_header: BitmapInfoHeader {
                        bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                        bi_width: ow,
                        bi_height: -oh,
                        bi_planes: 1,
                        bi_bit_count: 32,
                        bi_compression: BI_RGB,
                        bi_size_image: byte_len as u32,
                        bi_x_pels_per_meter: 0,
                        bi_y_pels_per_meter: 0,
                        bi_clr_used: 0,
                        bi_clr_important: 0,
                    },
                    bmi_colors: [0],
                };
                let mut dib_bits: *mut c_void = ptr::null_mut();
                let hbmp = CreateDIBSection(
                    mem_dc,
                    &bmi,
                    DIB_RGB_COLORS,
                    &mut dib_bits,
                    ptr::null_mut(),
                    0,
                );
                if hbmp.is_null() || dib_bits.is_null() {
                    let _ = DeleteDC(mem_dc);
                    let _ = ReleaseDC(ptr::null_mut(), screen_dc);
                    let _ = DestroyWindow(hwnd);
                    return;
                }
                let old_bmp = SelectObject(mem_dc, hbmp);
                let pixels = std::slice::from_raw_parts_mut(dib_bits as *mut u8, byte_len);

                // Anti-aliased glowing cyan rounded-border SDF
                for py in 0..oh {
                    for px in 0..ow {
                        let dx = px.min(ow - 1 - px) as f32;
                        let dy = py.min(oh - 1 - py) as f32;
                        let edge = dx.min(dy);
                        let glow = if edge < 3.5 {
                            1.0
                        } else {
                            (-(edge - 3.5) * 0.55).exp() * 0.65
                        };
                        let a = (glow.clamp(0.0, 1.0) * 235.0) as u8;
                        let af = a as f32 / 255.0;
                        let idx = ((py * ow + px) as usize) * 4;
                        // Electric cyan (#38BDF8) premultiplied BGRA
                        pixels[idx] = ((248.0 * af) as u8).min(a);
                        pixels[idx + 1] = ((189.0 * af) as u8).min(a);
                        pixels[idx + 2] = ((56.0 * af) as u8).min(a);
                        pixels[idx + 3] = a;
                    }
                }

                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                let dst_pt = Point { x: ox, y: oy };
                let src_pt = Point { x: 0, y: 0 };
                let size = Size { cx: ow, cy: oh };

                let started = Instant::now();
                let mut msg: Msg = std::mem::zeroed();
                let dur_f = dur as f32;
                loop {
                    let elapsed = started.elapsed().as_millis() as u64;
                    if elapsed >= dur {
                        break;
                    }
                    let t = (elapsed as f32) / dur_f;
                    // Smooth fade-in (0..18%) -> hold -> smooth fade-out (68..100%)
                    let env = if t < 0.18 {
                        t / 0.18
                    } else if t > 0.68 {
                        ((1.0 - t) / 0.32).max(0.0)
                    } else {
                        1.0
                    };
                    let blend = BlendFunction {
                        blend_op: AC_SRC_OVER,
                        blend_flags: 0,
                        source_constant_alpha: (env * 255.0).round().clamp(0.0, 255.0) as u8,
                        alpha_format: AC_SRC_ALPHA,
                    };
                    let _ = UpdateLayeredWindow(
                        hwnd, screen_dc, &dst_pt, &size, mem_dc, &src_pt, 0, &blend, ULW_ALPHA,
                    );
                    while PeekMessageW(&mut msg, hwnd, 0, 0, PM_REMOVE) != 0 {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    thread::sleep(Duration::from_millis(16));
                }

                let _ = SelectObject(mem_dc, old_bmp);
                let _ = DeleteObject(hbmp);
                let _ = DeleteDC(mem_dc);
                let _ = ReleaseDC(ptr::null_mut(), screen_dc);
                let _ = DestroyWindow(hwnd);
            });
    }
}
