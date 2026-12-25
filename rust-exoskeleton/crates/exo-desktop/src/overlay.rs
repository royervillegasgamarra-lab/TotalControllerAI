//! The Orb as the rest of the engine sees it: calls begin, report and finish, and the Orb shows
//! them. The state lives in `orb_state.rs`, the drawing in `overlay_sdf.rs` and the windows in
//! `orb_window.rs`. Without a desktop everything here does nothing.
//!
//! `TOTALCONTROLLER_ORB=0` turns it off, `TOTALCONTROLLER_SOUND=1` gives it sound,
//! `TOTALCONTROLLER_ORB_MOTION=reduced` calms it down and `TOTALCONTROLLER_AGENT_NAME` gives the AI
//! another name.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use exo_core::task::TaskEvent;

use crate::dpi_win32::VirtualScreen;
pub use crate::embodied::{Embodied, Gesture, Posture};
pub use crate::orb_state::state_of;
use crate::orb_state::{Session, agent_name, now_ms, private_slot};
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
    matches!(
        std::env::var("TOTALCONTROLLER_SOUND")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "on" | "yes"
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
// 1. Calls and their Place on the Screen
// =========================================================================

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

fn session() -> &'static Session {
    static SESSION: OnceLock<Session> = OnceLock::new();
    SESSION.get_or_init(|| {
        #[cfg(any(windows, target_os = "linux"))]
        if orb_enabled() {
            return Session::new(crate::orb_window::claim_slot());
        }
        Session::new(private_slot())
    })
}

/// Tells the one that draws that there is something new.
fn show() {
    #[cfg(any(windows, target_os = "linux"))]
    if orb_enabled() {
        crate::orb_window::start(&SHUTDOWN);
        crate::orb_window::wake();
    }
}

/// Who uses this session, from the name of its MCP client. It is shown when there are several.
/// `TOTALCONTROLLER_AGENT_NAME` wins over what the client says: the user wrote it.
pub fn orb_set_agent(client: &str) {
    let given = std::env::var("TOTALCONTROLLER_AGENT_NAME").unwrap_or_default();
    let name = if given.trim().is_empty() {
        client
    } else {
        &given
    };
    session().set_agent(&agent_name(name));
}

/// File in hand. Empty when there is none.
pub fn orb_set_task(task: &str) {
    session().set_task(task);
}

/// How the AI says that it is: `state:gesture:whisper`. `false` when the state is not known, and
/// then the Orb goes on as it was.
pub fn orb_embody(text: &str) -> bool {
    let clean = exo_core::privacy::redact_secrets(text);
    let Some(one) = Embodied::parse(&clean) else {
        return false;
    };
    session().embody(&one, now_ms());
    show();
    true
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

/// Shows what a running call is doing.
pub fn orb_report(event: &TaskEvent) {
    session().report(event);
    show();
}

/// One call in progress. The Orb stays for as long as it lives.
pub struct OrbWorkGuard(Option<u64>);

impl OrbWorkGuard {
    /// Ends the call showing how it went. `label` replaces what it was doing; `Idle` means there
    /// is nothing special to say.
    pub fn finish(mut self, outcome: OrbState, label: &str, hold_ms: u64) {
        if let Some(id) = self.0.take() {
            session().finish(id, outcome, label, hold_ms);
            show();
            match outcome {
                OrbState::Alert => orb_play_cue(HoloCue::Alert),
                OrbState::SelfEvolve => orb_play_cue(HoloCue::Evolve),
                OrbState::Done => orb_play_cue(HoloCue::Done),
                _ => {}
            }
        }
    }
}

impl Drop for OrbWorkGuard {
    fn drop(&mut self) {
        if let Some(id) = self.0.take() {
            session().finish(id, OrbState::Idle, "", 450);
            show();
        }
    }
}

pub fn orb_begin_work(state: OrbState, target_xy: Option<(i32, i32)>) -> OrbWorkGuard {
    let first = session().in_flight() == 0;
    let id = session().begin(state, target_xy);
    show();
    if first {
        orb_play_cue(HoloCue::Think);
    }
    OrbWorkGuard(Some(id))
}

/// Calls in progress in this process.
pub fn orb_in_flight_count() -> u32 {
    session().in_flight()
}

/// An action lands: a click, a control invoked, a window placed.
pub fn orb_pulse_impact(state: OrbState, target_xy: Option<(i32, i32)>) {
    session().pulse(state, target_xy, true, hold_for(state));
    show();
    if target_xy.is_some() {
        orb_play_cue(HoloCue::Act);
    }
}

/// The work goes on, maybe somewhere else on the screen.
pub fn orb_pulse_work(state: OrbState, target_xy: Option<(i32, i32)>) {
    session().pulse(state, target_xy, false, hold_for(state));
    show();
}

pub fn orb_set_state(state: OrbState, target_xy: Option<(i32, i32)>) {
    if state == OrbState::Alert {
        orb_play_cue(HoloCue::Alert);
    }
    orb_pulse_work(state, target_xy);
}

fn hold_for(state: OrbState) -> u64 {
    match state {
        OrbState::Idle => 0,
        OrbState::Alert => 2_200,
        _ => 1_350,
    }
}

/// While it lives, screenshots do not show the Orb. Windows leaves it out by itself; elsewhere
/// the Orb hides for a moment.
pub struct OrbUnseen {
    #[cfg(target_os = "linux")]
    _hidden: Option<crate::orb_window::Unseen>,
}

pub fn orb_unseen(at_most_ms: u64) -> OrbUnseen {
    #[cfg(target_os = "linux")]
    {
        OrbUnseen {
            _hidden: orb_enabled()
                .then(|| crate::orb_window::hide_for(at_most_ms))
                .flatten(),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = at_most_ms;
        OrbUnseen {}
    }
}

/// Leaves the Orb to the other sessions. To be called when the server closes.
pub fn orb_shutdown() {
    SHUTDOWN.store(true, Ordering::Release);
    session().close();
    #[cfg(any(windows, target_os = "linux"))]
    if orb_enabled() {
        crate::orb_window::wake();
    }
}

/// Benchmarks `render_orb_frame` over `bench_frames` frames and writes a crisp 144×144 PNG preview
/// (optionally composited over pure black, as seen on a dark desktop). `mood` is how it would look
/// after [`orb_embody`].
pub fn render_orb_preview_png(
    out_path: &std::path::Path,
    state: OrbState,
    mood: Option<&Embodied>,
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
        turned: phase * state.spin(),
        vel_x: 0.0,
        vel_y: 0.0,
        ram_used_pct,
        visibility: 1.0,
        work_energy,
        reach_x,
        reach_y,
        impact_pulse: 0.0,
        progress: (state == OrbState::Testing).then_some(0.44),
        pose: mood.map_or(Posture::Plain, |m| m.posture).pose(),
        spark: if mood.is_some_and(|m| m.gesture == Gesture::Spark) {
            0.35
        } else {
            0.0
        },
        order: PixelOrder::RgbaPremul,
    };
    // Warm up OnceLock 3D scene + LUT once before timing
    render_orb_frame(&mut buf, &params);

    let bench_frames = 200u32;
    let t0 = Instant::now();
    for i in 0..bench_frames {
        let mut p = params;
        p.phase = phase + (i as f32) * 0.05;
        p.turned = p.phase * state.spin();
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
// 2. Anti-Aliased Click-Through Target Bounding-Box Halo (`flash_guide_halo`)
// =========================================================================

/// Spawns a non-blocking, click-through 32-bit per-pixel alpha glowing halo around `(x, y, w, h)`
/// for `duration_ms` and glides the Neural Orb v3 to that target center.
pub fn flash_guide_halo(x: i32, y: i32, w: i32, h: i32, duration_ms: u64) {
    if cfg!(test) {
        return;
    }
    orb_pulse_work(OrbState::DesktopAct, Some((x + w / 2, y + h / 2)));

    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (x, y, w, h, duration_ms);
    }

    #[cfg(any(windows, target_os = "linux"))]
    {
        use crate::orb_loop::Canvas;

        let dur = duration_ms.clamp(200, 5_000);
        let pad = 8;
        let ox = x - pad;
        let oy = y - pad;
        let ow = (w.max(20) + pad * 2).min(1920);
        let oh = (h.max(20) + pad * 2).min(1080);

        let _ = std::thread::Builder::new()
            .name("tca-guide-halo".to_string())
            .spawn(move || {
                let Some(mut halo) = crate::orb_window::Surface::new(
                    "TCA_GuideHaloWnd",
                    "TotalControllerAI Guide Halo",
                    ow,
                    oh,
                ) else {
                    return;
                };
                for (i, px) in halo.pixels().as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let (px_x, px_y) = (i as i32 % ow, i as i32 / ow);
                    let edge = px_x.min(ow - 1 - px_x).min(px_y.min(oh - 1 - px_y)) as f32;
                    let glow = if edge < 3.5 {
                        1.0
                    } else {
                        (-(edge - 3.5) * 0.55).exp() * 0.65
                    };
                    let alpha = glow * 235.0;
                    // Electric cyan, premultiplied BGRA
                    *px = [248.0, 189.0, 56.0, 255.0].map(|c| (c * alpha / 255.0) as u8);
                }
                let started = Instant::now();
                loop {
                    let t = started.elapsed().as_millis() as f32 / dur as f32;
                    if t >= 1.0 {
                        break;
                    }
                    let fade = (t / 0.18).min((1.0 - t) / 0.32).min(1.0);
                    halo.present(ox, oy, fade);
                    crate::orb_window::pump_messages();
                    std::thread::sleep(std::time::Duration::from_millis(16));
                }
            });
    }
}
