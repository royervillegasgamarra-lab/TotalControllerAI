//! The picture of the Orb, drawn by the processor without asking for memory: one `144 × 144`
//! premultiplied frame.
//!
//! It is always the same figure: a core of neural filaments inside a glass shell, with the two
//! rings of a gyroscope. What it does is told by its colour, by its hands and by a sign of each
//! phase (a sweep while it reads, arcs while it compiles, a ring while it waits for the user, the
//! part of the work that is done). What the AI says of itself is told by the stance
//! ([`Pose`]): how open its rings are, its size, its energy and the tint of the rings.
//!
//! Hidden, it is not drawn at all.

use std::f32::consts::{PI, TAU};
use std::sync::OnceLock;

use crate::embodied::{Pose, Posture};

pub const ORB_DIM: usize = 144;
pub const ORB_PIXELS: usize = ORB_DIM * ORB_DIM;
pub const ORB_BUF_BYTES: usize = ORB_PIXELS * 4;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrbState {
    Idle = 0,
    Thinking = 1,
    CodeAst = 2,
    DesktopAct = 3,
    BrowserCdp = 4,
    Sculpt3D = 5,
    SelfEvolve = 6,
    Alert = 7,
    Reading = 8,
    Compiling = 9,
    Testing = 10,
    Executing = 11,
    /// Nothing goes on until the user answers.
    Waiting = 12,
    Done = 13,
    /// Another heavy work is using the memory, and this one waits for it.
    Queued = 14,
}

impl OrbState {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Thinking,
            2 => Self::CodeAst,
            3 => Self::DesktopAct,
            4 => Self::BrowserCdp,
            5 => Self::Sculpt3D,
            6 => Self::SelfEvolve,
            7 => Self::Alert,
            8 => Self::Reading,
            9 => Self::Compiling,
            10 => Self::Testing,
            11 => Self::Executing,
            12 => Self::Waiting,
            13 => Self::Done,
            14 => Self::Queued,
            _ => Self::Idle,
        }
    }

    /// Speed at which the figure turns: 1 is a turn of the phase for each turn of the figure.
    pub fn spin(self) -> f32 {
        match self {
            Self::Waiting => 0.12,
            Self::Queued => 0.30,
            Self::Idle => 0.55,
            Self::Done => 0.70,
            Self::Reading => 0.95,
            Self::Sculpt3D => 1.15,
            Self::CodeAst => 1.25,
            Self::BrowserCdp => 1.30,
            Self::Testing => 1.40,
            Self::Thinking => 1.45,
            Self::Executing => 1.60,
            Self::DesktopAct => 1.70,
            Self::SelfEvolve => 1.85,
            Self::Compiling => 2.05,
            Self::Alert => 2.35,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelOrder {
    /// Windows `CreateDIBSection` + `UpdateLayeredWindow` (`ULW_ALPHA`, `AC_SRC_ALPHA`)
    BgraPremul,
    /// Linux Wayland / X11 / portable RGBA premultiplied
    RgbaPremul,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OrbRenderParams {
    pub state: OrbState,
    /// Animation phase in radians
    pub phase: f32,
    /// What the figure has turned. It is added up by whoever draws, so that a change of state
    /// changes its speed and never its place.
    pub turned: f32,
    /// Glide velocity `(vx, vy)` in pixels/frame (drives directional thrust streaks & forward reach)
    pub vel_x: f32,
    pub vel_y: f32,
    /// Retained for API compatibility (outer RAM circle removed in v3.2)
    pub ram_used_pct: f32,
    /// Materialization envelope `0.0` (hidden) .. `1.0` (fully manifested)
    pub visibility: f32,
    /// Active kinetic work intensity `0.0` (resting) .. `1.0` (extending energy-wave hands)
    pub work_energy: f32,
    /// Normalized directional reach vector `(reach_x, reach_y)` toward active screen/work target
    pub reach_x: f32,
    pub reach_y: f32,
    /// Instantaneous strike/completion ripple intensity `0.0` (none) .. `1.0` (fresh impact burst)
    pub impact_pulse: f32,
    /// Part of the work done, `0.0..=1.0`, drawn as an arc around the sphere
    pub progress: Option<f32>,
    /// What the AI says of itself.
    pub pose: Pose,
    /// How far the sparks have gone, from 0 to 1. At both ends there are none.
    pub spark: f32,
    pub order: PixelOrder,
}

impl Default for OrbRenderParams {
    fn default() -> Self {
        Self {
            state: OrbState::Idle,
            phase: 0.0,
            turned: 0.0,
            vel_x: 0.0,
            vel_y: 0.0,
            ram_used_pct: 50.0,
            visibility: 1.0,
            work_energy: 0.0,
            reach_x: 0.0,
            reach_y: 0.0,
            impact_pulse: 0.0,
            progress: None,
            pose: Posture::Plain.pose(),
            spark: 0.0,
            order: PixelOrder::RgbaPremul,
        }
    }
}

#[derive(Clone, Copy)]
struct Seg3D {
    p0: [f32; 3],
    p1: [f32; 3],
    /// 0 = dense inner core, 1 = dendrites & mid-sphere web, 2 and 3 = the two rings,
    /// 4 = polar holographic shell crowns
    layer: u8,
    weight: f32,
    accent: u8,
}

struct OrbScene3D {
    segments: Vec<Seg3D>,
    core_glow_lut: Box<[u16; ORB_PIXELS]>,
    in_bounds_mask: Box<[u8; ORB_PIXELS]>,
}

struct XorShift64(u64);

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    #[inline]
    fn f32(&mut self) -> f32 {
        ((self.next_u64() >> 40) as f32) * (1.0 / 16_777_216.0)
    }

    #[inline]
    fn signed(&mut self) -> f32 {
        self.f32() * 2.0 - 1.0
    }
}

#[inline]
fn norm3(v: [f32; 3]) -> [f32; 3] {
    let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt().max(1e-6);
    [v[0] / l, v[1] / l, v[2] / l]
}

#[inline]
fn cross3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[inline]
fn scale3(v: [f32; 3], s: f32) -> [f32; 3] {
    [v[0] * s, v[1] * s, v[2] * s]
}

#[inline]
fn add3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn rand_unit_sphere(rng: &mut XorShift64) -> [f32; 3] {
    let z = rng.signed();
    let phi = rng.f32() * TAU;
    let r = (1.0 - z * z).max(0.0).sqrt();
    [r * phi.cos(), z, r * phi.sin()]
}

fn tangent_basis(n: [f32; 3]) -> ([f32; 3], [f32; 3]) {
    let up = if n[1].abs() < 0.85 {
        [0.0, 1.0, 0.0]
    } else {
        [1.0, 0.0, 0.0]
    };
    let t1 = norm3(cross3(up, n));
    let t2 = cross3(n, t1);
    (t1, t2)
}

#[allow(clippy::too_many_arguments)]
fn push_circuit_branch(
    out: &mut Vec<Seg3D>,
    rng: &mut XorShift64,
    start: [f32; 3],
    dir: [f32; 3],
    steps: usize,
    step_len: f32,
    radius_target: Option<f32>,
    layer: u8,
    weight: f32,
    accent: u8,
) {
    let mut cur = start;
    let mut heading = norm3(dir);
    for s in 0..steps {
        let (t1, t2) = tangent_basis(heading);
        let j1 = rng.signed() * 0.58;
        let j2 = rng.signed() * 0.58;
        let mut next = add3(
            cur,
            add3(
                scale3(heading, step_len),
                add3(scale3(t1, j1 * step_len), scale3(t2, j2 * step_len)),
            ),
        );
        if let Some(rad) = radius_target {
            next = scale3(norm3(next), rad + rng.signed() * 0.015);
        }
        let fade = 1.0 - (s as f32 / (steps as f32 + 2.0)) * 0.35;
        out.push(Seg3D {
            p0: cur,
            p1: next,
            layer,
            weight: weight * fade,
            accent,
        });
        heading = norm3(add3(
            scale3(heading, 0.65),
            add3(scale3(t1, j1 * 0.6), scale3(t2, j2 * 0.6)),
        ));
        if s == steps / 2 && steps >= 5 && rng.f32() < 0.65 {
            let fork_dir = norm3(add3(scale3(heading, 0.5), scale3(t1, rng.signed() * 0.95)));
            push_circuit_branch(
                out,
                rng,
                next,
                fork_dir,
                steps / 2,
                step_len * 0.85,
                radius_target,
                layer,
                weight * 0.78,
                accent,
            );
        }
        cur = next;
    }
}

fn build_scene_3d() -> OrbScene3D {
    let mut rng = XorShift64::new(0x7CA3_0001_CAFE_BABE);
    let mut segments = Vec::with_capacity(2200);

    // LAYER 0: Dense Luminous Inner Neural Core Sphere (r = 0.22..0.44)
    let golden_angle = PI * (3.0 - 5.0_f32.sqrt());
    let core_nodes = 140usize;
    let mut core_pts: Vec<[f32; 3]> = Vec::with_capacity(core_nodes);
    for i in 0..core_nodes {
        let y = 1.0 - (i as f32 / (core_nodes - 1) as f32) * 2.0;
        let r_xz = (1.0 - y * y).max(0.0).sqrt();
        let theta = golden_angle * i as f32;
        let shell_r = 0.30 + 0.12 * rng.f32();
        core_pts.push([
            theta.cos() * r_xz * shell_r,
            y * shell_r,
            theta.sin() * r_xz * shell_r,
        ]);
    }
    for i in 0..core_nodes {
        let p = core_pts[i];
        let mut linked = 0usize;
        for &q in core_pts.iter().skip(i + 1) {
            let dx = p[0] - q[0];
            let dy = p[1] - q[1];
            let dz = p[2] - q[2];
            if dx * dx + dy * dy + dz * dz < 0.036 {
                let mid = [
                    (p[0] + q[0]) * 0.5 + rng.signed() * 0.022,
                    (p[1] + q[1]) * 0.5 + rng.signed() * 0.022,
                    (p[2] + q[2]) * 0.5 + rng.signed() * 0.022,
                ];
                let w = 0.85 + 0.35 * rng.f32();
                segments.push(Seg3D {
                    p0: p,
                    p1: mid,
                    layer: 0,
                    weight: w,
                    accent: 0,
                });
                segments.push(Seg3D {
                    p0: mid,
                    p1: q,
                    layer: 0,
                    weight: w,
                    accent: 0,
                });
                linked += 1;
                if linked >= 3 {
                    break;
                }
            }
        }
    }
    for ring_idx in 0..3 {
        let n_seg = 44usize;
        let tilt = (ring_idx as f32) * 1.05 - 0.5;
        let (st, ct) = tilt.sin_cos();
        let r = 0.43 + (ring_idx as f32) * 0.015;
        for k in 0..n_seg {
            let a0 = (k as f32 / n_seg as f32) * TAU;
            let a1 = ((k + 1) as f32 / n_seg as f32) * TAU;
            segments.push(Seg3D {
                p0: [a0.cos() * r, a0.sin() * r * ct, a0.sin() * r * st],
                p1: [a1.cos() * r, a1.sin() * r * ct, a1.sin() * r * st],
                layer: 0,
                weight: 0.72,
                accent: 0,
            });
        }
    }

    // LAYER 1: Radiating Branching Neural Dendrites + Mid-Sphere Web (r = 0.42..0.86)
    for _ in 0..42 {
        let dir = rand_unit_sphere(&mut rng);
        push_circuit_branch(
            &mut segments,
            &mut rng,
            scale3(dir, 0.40),
            dir,
            7,
            0.068,
            None,
            1,
            0.92,
            0,
        );
    }
    for _ in 0..34 {
        let n = rand_unit_sphere(&mut rng);
        let (t1, t2) = tangent_basis(n);
        let ang = rng.f32() * TAU;
        let dir = add3(scale3(t1, ang.cos()), scale3(t2, ang.sin()));
        push_circuit_branch(
            &mut segments,
            &mut rng,
            scale3(n, 0.84),
            dir,
            7,
            0.075,
            Some(0.84),
            1,
            0.78,
            40,
        );
    }

    // LAYERS 2 and 3: the two rings of the gyroscope, both made flat. The second one is raised
    // when it is drawn, as much as the stance says.
    for (layer, radius, accent) in [(2u8, 0.98_f32, 215u8), (3, 0.90, 255)] {
        for strand in 0..4usize {
            let n_pts = 72usize;
            let r_base = radius + (strand as f32 - 1.5) * 0.022;
            let middle = strand == 1 || strand == 2;
            let mut prev: Option<[f32; 3]> = None;
            for k in 0..=n_pts {
                let a = (k as f32 / n_pts as f32) * TAU;
                let j = if middle { 0.004 } else { 0.014 };
                let r = r_base + rng.signed() * j;
                let pt = [a.cos() * r, rng.signed() * j, a.sin() * r];
                if let Some(p0) = prev {
                    segments.push(Seg3D {
                        p0,
                        p1: pt,
                        layer,
                        weight: if middle { 1.45 } else { 0.85 },
                        accent,
                    });
                }
                prev = Some(pt);
            }
        }
    }

    // LAYER 4: Outer Fragmented Polar Holographic Crown Shells (top & bottom caps + side arcs)
    for &pole_sign in &[-1.0_f32, 1.0_f32] {
        for band in 0..5usize {
            let lat = pole_sign * (1.02 + (band as f32) * 0.075);
            let r_band = 0.98 + (band as f32) * 0.014;
            let span_start =
                -1.15 + rng.signed() * 0.25 + if pole_sign < 0.0 { 0.35 } else { -0.25 };
            let span_end = span_start + 1.85 + rng.f32() * 0.55;
            let steps = 22usize;
            let mut prev: Option<[f32; 3]> = None;
            for k in 0..=steps {
                let u = k as f32 / steps as f32;
                let lon = span_start + (span_end - span_start) * u;
                let lat_j = lat + rng.signed() * 0.028;
                let (sl, cl) = lat_j.sin_cos();
                let pt = [
                    lon.sin() * cl * r_band,
                    sl * r_band,
                    lon.cos() * cl * r_band,
                ];
                if let Some(p0) = prev {
                    segments.push(Seg3D {
                        p0,
                        p1: pt,
                        layer: 4,
                        weight: 0.78 + 0.25 * (1.0 - (u - 0.5).abs() * 1.6).max(0.0),
                        accent: 75,
                    });
                }
                prev = Some(pt);
            }
        }
    }
    for &side in &[-1.0_f32, 1.0_f32] {
        for arc in 0..3usize {
            let r_arc = 0.95 + (arc as f32) * 0.026;
            let lon_base = side * (1.35 + (arc as f32) * 0.12);
            let steps = 16usize;
            let mut prev: Option<[f32; 3]> = None;
            for k in 0..=steps {
                let lat = (k as f32 / steps as f32) * 1.4 - 0.7 + rng.signed() * 0.03;
                let lon = lon_base + rng.signed() * 0.04;
                let pt = [
                    lon.sin() * lat.cos() * r_arc,
                    lat.sin() * r_arc,
                    lon.cos() * lat.cos() * r_arc,
                ];
                if let Some(p0) = prev {
                    segments.push(Seg3D {
                        p0,
                        p1: pt,
                        layer: 4,
                        weight: 0.72,
                        accent: 90,
                    });
                }
                prev = Some(pt);
            }
        }
    }

    // PRECOMPUTED PIXEL LUTS (Zero per-frame `sqrt` / `exp` / `atan2`, ZERO outer ring!)
    let mut core_glow_lut = Box::new([0u16; ORB_PIXELS]);
    let mut in_bounds_mask = Box::new([0u8; ORB_PIXELS]);
    let half = (ORB_DIM as f32) * 0.5;

    for py in 0..ORB_DIM {
        let y = (py as f32 + 0.5) - half;
        for px in 0..ORB_DIM {
            let x = (px as f32 + 0.5) - half;
            let r = (x * x + y * y).sqrt();
            let idx = py * ORB_DIM + px;

            // Smooth circular envelope strictly keeping corners 100% transparent
            if r <= 70.0 {
                in_bounds_mask[idx] = 255;
            }

            // Controlled warm amber-gold inner glow centered inside the 46px neural sphere
            if r < 48.0 {
                let core = (-(r * r) / (2.0 * 10.5 * 10.5)).exp() * 450.0;
                let halo = (-(r * r) / (2.0 * 24.0 * 24.0)).exp() * 54.0;
                core_glow_lut[idx] = (core + halo).round().min(560.0) as u16;
            }
        }
    }

    OrbScene3D {
        segments,
        core_glow_lut,
        in_bounds_mask,
    }
}

fn scene_3d() -> &'static OrbScene3D {
    static SCENE: OnceLock<OrbScene3D> = OnceLock::new();
    SCENE.get_or_init(build_scene_3d)
}

/// Colour of a state, as used by the sphere and by its label.
pub fn accent_rgb(state: OrbState) -> [f32; 3] {
    state_palette(state).1
}

/// Deep, primary, secondary and hottest colour, in `0.0..=1.0`.
type Palette = ([f32; 3], [f32; 3], [f32; 3], [f32; 3]);

/// The colours of what it does, tinged by what the AI says of itself: the rings take most of it.
/// What must not be missed keeps its own.
fn palette(state: OrbState, pose: &Pose) -> Palette {
    let own = state_palette(state);
    if matches!(state, OrbState::Alert | OrbState::Waiting) {
        return own;
    }
    let mix = |a: [f32; 3], b: [f32; 3], t: f32| [0, 1, 2].map(|i| a[i] + (b[i] - a[i]) * t);
    let dark = pose.colour.map(|c| c * 0.45);
    (
        mix(own.0, dark, pose.tint * 0.5),
        mix(own.1, pose.colour, pose.tint * 0.5),
        mix(own.2, pose.colour, (pose.tint * 1.5).min(1.0)),
        own.3,
    )
}

fn state_palette(state: OrbState) -> Palette {
    match state {
        OrbState::Idle => (
            [0.72, 0.31, 0.07],
            [1.00, 0.68, 0.30],
            [1.00, 0.80, 0.48],
            [1.00, 0.96, 0.86],
        ),
        OrbState::Thinking => (
            [0.07, 0.22, 0.78],
            [0.30, 0.56, 1.00],
            [0.62, 0.80, 1.00],
            [0.94, 0.97, 1.00],
        ),
        OrbState::Reading => (
            [0.03, 0.42, 0.62],
            [0.16, 0.82, 1.00],
            [0.62, 0.95, 1.00],
            [0.94, 1.00, 1.00],
        ),
        OrbState::CodeAst => (
            [0.34, 0.10, 0.74],
            [0.66, 0.42, 1.00],
            [0.88, 0.70, 1.00],
            [0.98, 0.94, 1.00],
        ),
        OrbState::Compiling => (
            [0.74, 0.40, 0.02],
            [1.00, 0.74, 0.14],
            [1.00, 0.90, 0.50],
            [1.00, 0.99, 0.90],
        ),
        OrbState::Testing => (
            [0.28, 0.54, 0.03],
            [0.66, 0.96, 0.20],
            [0.86, 1.00, 0.56],
            [0.98, 1.00, 0.92],
        ),
        OrbState::Executing => (
            [0.24, 0.32, 0.50],
            [0.62, 0.74, 0.94],
            [0.86, 0.92, 1.00],
            [0.98, 0.99, 1.00],
        ),
        OrbState::DesktopAct => (
            [0.02, 0.48, 0.46],
            [0.14, 0.92, 0.84],
            [0.60, 1.00, 0.94],
            [0.93, 1.00, 0.98],
        ),
        OrbState::BrowserCdp => (
            [0.04, 0.38, 0.56],
            [0.18, 0.76, 0.92],
            [0.98, 0.72, 0.32],
            [0.94, 0.99, 1.00],
        ),
        OrbState::Sculpt3D => (
            [0.78, 0.24, 0.05],
            [1.00, 0.54, 0.14],
            [1.00, 0.80, 0.42],
            [1.00, 0.96, 0.85],
        ),
        OrbState::SelfEvolve => (
            [0.64, 0.10, 0.48],
            [1.00, 0.36, 0.80],
            [1.00, 0.74, 0.30],
            [1.00, 0.95, 0.96],
        ),
        OrbState::Waiting => (
            [0.50, 0.50, 0.56],
            [0.94, 0.94, 1.00],
            [1.00, 1.00, 1.00],
            [1.00, 1.00, 1.00],
        ),
        OrbState::Alert => (
            [0.72, 0.06, 0.12],
            [1.00, 0.22, 0.22],
            [1.00, 0.60, 0.22],
            [1.00, 0.92, 0.90],
        ),
        OrbState::Queued => (
            [0.42, 0.26, 0.10],
            [0.86, 0.62, 0.28],
            [0.96, 0.80, 0.52],
            [1.00, 0.95, 0.86],
        ),
        OrbState::Done => (
            [0.05, 0.50, 0.20],
            [0.22, 0.94, 0.48],
            [0.66, 1.00, 0.74],
            [0.95, 1.00, 0.96],
        ),
    }
}

/// Retained public helper mapping RAM usage to green (<70%), amber (70–85%), red (>85%).
pub fn ram_pressure_rgb(ram_used_pct: f32) -> [f32; 3] {
    if ram_used_pct > 85.0 {
        [0.96, 0.20, 0.26]
    } else if ram_used_pct >= 70.0 {
        [0.98, 0.68, 0.12]
    } else {
        [0.10, 0.84, 0.48]
    }
}

#[derive(Clone, Copy)]
struct Rot3 {
    m: [[f32; 3]; 3],
}

impl Rot3 {
    #[inline]
    fn from_euler(yaw: f32, pitch: f32, roll: f32) -> Self {
        let (sy, cy) = yaw.sin_cos();
        let (sp, cp) = pitch.sin_cos();
        let (sr, cr) = roll.sin_cos();
        Self {
            m: [
                [cy * cr + sy * sp * sr, -cy * sr + sy * sp * cr, sy * cp],
                [cp * sr, cp * cr, -sp],
                [-sy * cr + cy * sp * sr, sy * sr + cy * sp * cr, cy * cp],
            ],
        }
    }

    #[inline]
    fn mul(&self, v: [f32; 3]) -> [f32; 3] {
        [
            self.m[0][0] * v[0] + self.m[0][1] * v[1] + self.m[0][2] * v[2],
            self.m[1][0] * v[0] + self.m[1][1] * v[1] + self.m[1][2] * v[2],
            self.m[2][0] * v[0] + self.m[2][1] * v[1] + self.m[2][2] * v[2],
        ]
    }

    /// First `inner` and then this one.
    fn after(&self, inner: &Self) -> Self {
        let mut m = [[0.0; 3]; 3];
        for (row, own) in m.iter_mut().zip(&self.m) {
            for (k, cell) in row.iter_mut().enumerate() {
                *cell = (0..3).map(|i| own[i] * inner.m[i][k]).sum();
            }
        }
        Self { m }
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn splat_aa_line(
    energy: &mut [u16; ORB_PIXELS],
    accent_buf: &mut [u8; ORB_PIXELS],
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    intensity: f32,
    accent: u8,
) {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let dist = dx.abs().max(dy.abs());
    let steps = (dist.ceil() as i32).clamp(1, 72);
    let inv = 1.0 / (steps as f32);
    let sx = dx * inv;
    let sy = dy * inv;
    let mut x = x0;
    let mut y = y0;
    let e_base = intensity.clamp(0.0, 950.0);

    for _ in 0..=steps {
        let ix = x.floor() as i32;
        let iy = y.floor() as i32;
        if ix >= 1 && ix < (ORB_DIM as i32 - 2) && iy >= 1 && iy < (ORB_DIM as i32 - 2) {
            let fx = x - ix as f32;
            let fy = y - iy as f32;
            let w00 = (1.0 - fx) * (1.0 - fy);
            let w10 = fx * (1.0 - fy);
            let w01 = (1.0 - fx) * fy;
            let w11 = fx * fy;

            let row0 = (iy as usize) * ORB_DIM + (ix as usize);
            let row1 = row0 + ORB_DIM;

            energy[row0] = energy[row0].saturating_add((e_base * w00) as u16);
            energy[row0 + 1] = energy[row0 + 1].saturating_add((e_base * w10) as u16);
            energy[row1] = energy[row1].saturating_add((e_base * w01) as u16);
            energy[row1 + 1] = energy[row1 + 1].saturating_add((e_base * w11) as u16);

            if accent > 0 {
                accent_buf[row0] = accent_buf[row0].max(accent);
                accent_buf[row0 + 1] = accent_buf[row0 + 1].max(accent);
            }
        }
        x += sx;
        y += sy;
    }
}

/// Draws a single articulated holographic energy-wave "hand" stretching from radius `r_start`
/// outward along `base_angle` with fluid sinusoidal wave articulation and 3 branching finger tips.
#[allow(clippy::too_many_arguments)]
fn draw_wave_hand(
    energy: &mut [u16; ORB_PIXELS],
    accent_buf: &mut [u8; ORB_PIXELS],
    half: f32,
    base_angle: f32,
    r_start: f32,
    reach_len: f32,
    phase: f32,
    hand_seed: f32,
    work_energy: f32,
) {
    let (sa, ca) = base_angle.sin_cos();
    let (px, py) = (-sa, ca); // perpendicular wave axis
    let segs = 10usize;
    let mut prev_x = half + ca * r_start;
    let mut prev_y = half + sa * r_start;
    let mut tip_x = prev_x;
    let mut tip_y = prev_y;

    for s in 1..=segs {
        let u = s as f32 / segs as f32;
        // Articulated sinusoidal wave flexing like an organic luminous arm
        let flex = ((u * 4.2) - phase * 4.8 + hand_seed).sin() * (5.8 * u * work_energy);
        let r = r_start + reach_len * u;
        let nx = half + ca * r + px * flex;
        let ny = half + sa * r + py * flex;

        // Traveling kinetic pulse from inner sphere -> outstretched fingertips
        let pulse_wave = 0.65 + 0.55 * ((u * 5.0) - phase * 6.5 + hand_seed).sin().max(0.0);
        let intensity = (260.0 * work_energy * pulse_wave) * (1.15 - u * 0.45);
        let accent = (120.0 + 135.0 * u).min(255.0) as u8;

        splat_aa_line(
            energy, accent_buf, prev_x, prev_y, nx, ny, intensity, accent,
        );

        // Twin fine braided companion filament around the main hand wave
        let braid = ((u * 6.5) + phase * 5.2 + hand_seed).cos() * (2.6 * (1.0 - u * 0.3));
        splat_aa_line(
            energy,
            accent_buf,
            prev_x + px * braid * 0.6,
            prev_y + py * braid * 0.6,
            nx + px * braid,
            ny + py * braid,
            intensity * 0.58,
            210,
        );

        prev_x = nx;
        prev_y = ny;
        if s == segs - 2 {
            tip_x = nx;
            tip_y = ny;
        }
    }

    // 3 articulated energy "fingers" fanning out & curling dynamically at the hand tip
    for &finger_idx in &[-1.0_f32, 0.0_f32, 1.0_f32] {
        let spread =
            finger_idx * (0.42 + 0.16 * (phase * 4.2 + hand_seed).sin()) * work_energy.max(0.3);
        let f_ang = base_angle + spread;
        let (fsa, fca) = f_ang.sin_cos();
        let f_len = (7.5 + 4.5 * work_energy) * if finger_idx == 0.0 { 1.15 } else { 0.88 };
        let mid_x = tip_x + fca * (f_len * 0.55);
        let mid_y = tip_y + fsa * (f_len * 0.55);
        let curl = (phase * 5.5 + hand_seed + finger_idx).sin() * 2.2;
        let end_x = tip_x + fca * f_len - fsa * curl;
        let end_y = tip_y + fsa * f_len + fca * curl;

        splat_aa_line(
            energy,
            accent_buf,
            tip_x,
            tip_y,
            mid_x,
            mid_y,
            255.0 * work_energy,
            240,
        );
        splat_aa_line(
            energy,
            accent_buf,
            mid_x,
            mid_y,
            end_x,
            end_y,
            195.0 * work_energy,
            255,
        );
    }
}

/// Renders one complete `144 × 144` premultiplied frame without using the heap.
pub fn render_orb_frame(buf: &mut [u8; ORB_BUF_BYTES], params: &OrbRenderParams) {
    let vis = params.visibility.clamp(0.0, 1.0);
    if vis <= 0.01 {
        buf.fill(0);
        return;
    }

    let scene = scene_3d();
    let phase = params.phase;
    let work = params.work_energy.clamp(0.0, 1.0);
    let impact = params.impact_pulse.clamp(0.0, 1.0);
    let pose = &params.pose;
    let (deep, primary, secondary, core_col) = palette(params.state, pose);

    let pulse_gain = match params.state {
        OrbState::Idle => 0.90 + 0.12 * (phase * 1.1).sin(),
        OrbState::Thinking => 1.04 + 0.18 * (phase * 2.4).sin(),
        OrbState::CodeAst => 1.06 + 0.16 * (phase * 2.8).sin(),
        OrbState::DesktopAct => 1.12 + 0.16 * (phase * 3.2).sin(),
        OrbState::BrowserCdp => 1.04 + 0.16 * (phase * 2.5).sin(),
        OrbState::Sculpt3D => 1.10 + 0.18 * (phase * 2.2).sin(),
        OrbState::SelfEvolve => 1.16 + 0.22 * (phase * 3.6).sin(),
        OrbState::Alert => 0.95 + 0.45 * (phase * 7.5).sin().abs(),
        OrbState::Reading => 1.02 + 0.10 * (phase * 2.0).sin(),
        OrbState::Compiling => 1.08 + 0.14 * (phase * 3.0).sin(),
        OrbState::Testing => 1.06 + 0.16 * (phase * 3.4).sin(),
        OrbState::Executing => 1.04 + 0.16 * (phase * 2.6).sin(),
        OrbState::Waiting => 0.85 + 0.40 * (phase * 2.0).sin().abs(),
        OrbState::Done => 1.12,
        OrbState::Queued => 0.72 + 0.50 * (phase * 1.6).sin().abs(),
    };
    let pulse_gain = pulse_gain + impact * 0.32 + pose.energy * (0.08 + 0.10 * (phase * 2.6).sin());

    let p = params.turned;
    let gyro = Rot3::from_euler(p * 0.62, 0.30 + 0.10 * (p * 0.6).cos(), 0.42 + p * 0.10);
    let raised = Rot3::from_euler(0.0, 0.0, pose.open * PI * 0.5);
    let rots = [
        Rot3::from_euler(p * 0.95, p * 0.38, 0.12 * (p * 0.5).sin()),
        Rot3::from_euler(p * 0.55, 0.18 * (p * 0.4).sin(), 0.08 * (p * 0.3).cos()),
        gyro,
        gyro.after(&raised),
        Rot3::from_euler(-p * 0.34, 0.12 * (p * 0.35).sin(), 0.0),
    ];

    let mut energy = [0u16; ORB_PIXELS];
    let mut accent_buf = [0u8; ORB_PIXELS];

    // 1. Seed warm radial core bloom scaled smoothly by materialization visibility
    let glow_scale = ((pulse_gain * vis * 256.0) as u32).min(420);
    for (dst, &lut) in energy.iter_mut().zip(scene.core_glow_lut.iter()) {
        *dst = (((lut as u32) * glow_scale) >> 8) as u16;
    }

    // 2. Project & splat all 3D holographic neural filaments (smooth expand on materialize)
    let half = (ORB_DIM as f32) * 0.5;
    let scale_px = (45.5 + 3.0 * work) * (0.65 + 0.35 * vis) * pose.size;
    let cam_dist = 3.25_f32;
    let base_gain = 205.0 * pulse_gain * vis;

    for seg in &scene.segments {
        let rot = &rots[seg.layer as usize];
        let a = rot.mul(seg.p0);
        let b = rot.mul(seg.p1);

        let inv_za = cam_dist / (cam_dist - a[2]);
        let inv_zb = cam_dist / (cam_dist - b[2]);

        let sx0 = half + a[0] * inv_za * scale_px;
        let sy0 = half - a[1] * inv_za * scale_px;
        let sx1 = half + b[0] * inv_zb * scale_px;
        let sy1 = half - b[1] * inv_zb * scale_px;

        let z_mid = (a[2] + b[2]) * 0.5;
        let depth_cue = (0.36 + 0.64 * ((z_mid + 1.05) * 0.48).clamp(0.0, 1.0)) * seg.weight;
        let intensity = base_gain * depth_cue;

        splat_aa_line(
            &mut energy,
            &mut accent_buf,
            sx0,
            sy0,
            sx1,
            sy1,
            intensity,
            seg.accent,
        );
    }

    // 2b. The glass: light where the shell is seen from the side.
    for (py, row) in energy.as_chunks_mut::<ORB_DIM>().0.iter_mut().enumerate() {
        let y = (py as f32 + 0.5 - half) / scale_px;
        for (px, dst) in row.iter_mut().enumerate() {
            let x = (px as f32 + 0.5 - half) / scale_px;
            let from_edge = (x * x + y * y).sqrt() / 0.84;
            if from_edge < 1.0 {
                *dst = dst.saturating_add((95.0 * from_edge.powi(5) * vis) as u16);
            }
        }
    }

    // 3. Synchronized Kinetic Energy-Wave "Hands" extending dynamically while working
    let speed2 = params.vel_x * params.vel_x + params.vel_y * params.vel_y;
    let reach2 = params.reach_x * params.reach_x + params.reach_y * params.reach_y;
    let effective_work = work.max(if speed2 > 0.25 { 0.85 } else { 0.0 }) * vis;

    if effective_work > 0.04 {
        let r_start = scale_px * 0.72;
        if reach2 > 0.04 || speed2 > 0.25 {
            // Directional reaching hands toward screen target / glide heading
            let (rx, ry) = if reach2 > 0.04 {
                (params.reach_x, params.reach_y)
            } else {
                let inv = 1.0 / speed2.sqrt();
                (params.vel_x * inv, params.vel_y * inv)
            };
            let target_angle = ry.atan2(rx);
            let reach_len = (16.0 + 16.0 * effective_work).min(30.0);
            for (idx, &offset) in [-0.46_f32, 0.0_f32, 0.46_f32].iter().enumerate() {
                let len_mul = if idx == 1 { 1.05 } else { 0.86 };
                draw_wave_hand(
                    &mut energy,
                    &mut accent_buf,
                    half,
                    target_angle + offset,
                    r_start,
                    reach_len * len_mul,
                    phase,
                    idx as f32 * 2.1,
                    effective_work,
                );
            }
        } else {
            // Articulated crafting wave-hands stretching & flexing symmetrically around the orb
            let num_hands = match params.state {
                OrbState::CodeAst | OrbState::SelfEvolve => 4usize,
                OrbState::Sculpt3D | OrbState::BrowserCdp => 3usize,
                _ => 2usize,
            };
            for h in 0..num_hands {
                let base = (h as f32 / num_hands as f32) * TAU
                    + phase * 0.45
                    + 0.28 * (phase * 2.2 + h as f32 * 1.7).sin();
                let beat = 0.76 + 0.24 * (phase * 4.0 + h as f32 * 1.4).sin();
                let reach_len = (14.0 + 16.0 * effective_work * beat).min(29.0);
                draw_wave_hand(
                    &mut energy,
                    &mut accent_buf,
                    half,
                    base,
                    r_start,
                    reach_len,
                    phase,
                    h as f32 * 1.9,
                    effective_work,
                );
            }
        }
    }

    // 4. Directional thrust plasma streaks opposite velocity vector during glide to (x, y)
    if speed2 > 0.16 {
        let speed = speed2.sqrt();
        let inv_s = 1.0 / speed;
        let dx = params.vel_x * inv_s;
        let dy = params.vel_y * inv_s;
        let px_perp = -dy;
        let py_perp = dx;
        let strength = ((speed - 0.35) / 12.0).clamp(0.0, 1.0) * vis;
        for k in 0..9i32 {
            let spread = (k - 4) as f32 * 3.8;
            let len = (22.0 + 32.0 * strength) * (1.0 - (k - 4).abs() as f32 * 0.12);
            let x0 = half - dx * 12.0 + px_perp * spread;
            let y0 = half - dy * 12.0 + py_perp * spread;
            let x1 = x0 - dx * len + px_perp * (spread * 0.35);
            let y1 = y0 - dy * len + py_perp * (spread * 0.35);
            splat_aa_line(
                &mut energy,
                &mut accent_buf,
                x0,
                y0,
                x1,
                y1,
                if k == 4 { 420.0 } else { 290.0 } * strength,
                220,
            );
        }
    }

    // 4b. Transient kinetic impact/completion shockwave ripple (expands 26 -> 60 px & fades cleanly)
    if impact > 0.02 {
        let wave_t = 1.0 - impact;
        let ring_r = 26.0 + wave_t * 34.0;
        let ring_intensity = (360.0 * impact * vis).min(420.0);
        let segs = 36usize;
        let step_a = TAU / segs as f32;
        for s in 0..segs {
            let a0 = s as f32 * step_a + phase * 0.4;
            let a1 = a0 + step_a * 0.72;
            let (s0, c0) = a0.sin_cos();
            let (s1, c1) = a1.sin_cos();
            splat_aa_line(
                &mut energy,
                &mut accent_buf,
                half + c0 * ring_r,
                half + s0 * ring_r,
                half + c1 * ring_r,
                half + s1 * ring_r,
                ring_intensity,
                250,
            );
        }
    }

    // 4b'. Sparks: lights that leave the figure in every direction and go out on the way.
    if params.spark > 0.0 && params.spark < 1.0 {
        const SPARKS: usize = 14;
        let gone = 1.0 - (1.0 - params.spark) * (1.0 - params.spark);
        let light = (params.spark * 8.0).min(1.0) * (1.0 - params.spark) * vis;
        for k in 0..SPARKS {
            // Not all as far, nor at the same distance from each other.
            let odd = (k * 7 % 5) as f32 / 5.0;
            let (sin, cos) = ((k as f32 + odd * 0.6) / SPARKS as f32 * TAU).sin_cos();
            let head = 28.0 + gone * (28.0 + 12.0 * odd);
            let tail = head - 7.0 * (1.0 - params.spark);
            splat_aa_line(
                &mut energy,
                &mut accent_buf,
                half + cos * tail,
                half + sin * tail,
                half + cos * head,
                half + sin * head,
                900.0 * light,
                250,
            );
        }
    }

    // 4c. What tells the phases apart at a glance: a sweep while reading, turning arcs while
    // compiling, a blinking ring while waiting, and the progress arc whenever it is known.
    let mut arc = |radius: f32, from: f32, sweep: f32, intensity: f32| {
        let steps = ((sweep.abs() * radius / 5.0) as usize).max(1);
        for s in 0..steps {
            let a0 = from + sweep * s as f32 / steps as f32;
            let a1 = from + sweep * (s + 1) as f32 / steps as f32;
            splat_aa_line(
                &mut energy,
                &mut accent_buf,
                half + a0.cos() * radius,
                half + a0.sin() * radius,
                half + a1.cos() * radius,
                half + a1.sin() * radius,
                intensity * vis,
                250,
            );
        }
    };
    match (params.state, params.progress) {
        (_, Some(done)) => {
            arc(63.0, -PI * 0.5, TAU, 60.0);
            arc(63.0, -PI * 0.5, TAU * done.clamp(0.0, 1.0), 460.0);
            arc(61.5, -PI * 0.5, TAU * done.clamp(0.0, 1.0), 300.0);
        }
        (OrbState::Compiling | OrbState::Executing, None) => {
            for k in 0..3 {
                arc(62.0, phase * 2.4 + k as f32 * TAU / 3.0, 1.1, 330.0);
            }
        }
        (OrbState::Waiting, None) => {
            arc(60.0, 0.0, TAU, 420.0 * (phase * 2.0).sin().abs());
        }
        _ => {}
    }
    if params.state == OrbState::Reading {
        let y = (phase * 1.9).sin() * 44.0;
        let width = (50.0_f32 * 50.0 - y * y).max(0.0).sqrt();
        for (dy, gain) in [(-1.5, 150.0), (0.0, 430.0), (1.5, 150.0)] {
            splat_aa_line(
                &mut energy,
                &mut accent_buf,
                half - width,
                half + y + dy,
                half + width,
                half + y + dy,
                gain * vis,
                250,
            );
        }
    }

    // 5. Branchless HDR holographic tone-map -> strict premultiplied BGRA / RGBA (NO outer ring!)
    let is_bgra = params.order == PixelOrder::BgraPremul;
    for idx in 0..ORB_PIXELS {
        let out_i = idx * 4;
        if scene.in_bounds_mask[idx] == 0 {
            buf[out_i] = 0;
            buf[out_i + 1] = 0;
            buf[out_i + 2] = 0;
            buf[out_i + 3] = 0;
            continue;
        }
        let e = energy[idx];
        if e == 0 {
            buf[out_i] = 0;
            buf[out_i + 1] = 0;
            buf[out_i + 2] = 0;
            buf[out_i + 3] = 0;
            continue;
        }

        let ef = (e as f32) * (1.0 / 340.0);
        let acc = (accent_buf[idx] as f32) * (1.0 / 255.0);

        let pr = primary[0] + (secondary[0] - primary[0]) * acc;
        let pg = primary[1] + (secondary[1] - primary[1]) * acc;
        let pb = primary[2] + (secondary[2] - primary[2]) * acc;

        let mid_t = (ef * 1.15).clamp(0.0, 1.0);
        let hot_t = ((ef - 1.35) * 0.42).clamp(0.0, 0.82);

        let cr = (deep[0] + (pr - deep[0]) * mid_t) * (1.0 - hot_t) + core_col[0] * hot_t;
        let cg = (deep[1] + (pg - deep[1]) * mid_t) * (1.0 - hot_t) + core_col[1] * hot_t;
        let cb = (deep[2] + (pb - deep[2]) * mid_t) * (1.0 - hot_t) + core_col[2] * hot_t;

        let alpha = ((1.0 - 1.0 / (1.0 + ef * 2.85)) * vis).clamp(0.0, 0.99);
        let a_u8 = (alpha * 255.0 + 0.5) as u8;
        let a_f = (a_u8 as f32) * (1.0 / 255.0);

        let r_u8 = ((cr.clamp(0.0, 1.0) * a_f * 255.0 + 0.5) as u8).min(a_u8);
        let g_u8 = ((cg.clamp(0.0, 1.0) * a_f * 255.0 + 0.5) as u8).min(a_u8);
        let b_u8 = ((cb.clamp(0.0, 1.0) * a_f * 255.0 + 0.5) as u8).min(a_u8);

        if is_bgra {
            buf[out_i] = b_u8;
            buf[out_i + 1] = g_u8;
            buf[out_i + 2] = r_u8;
            buf[out_i + 3] = a_u8;
        } else {
            buf[out_i] = r_u8;
            buf[out_i + 1] = g_u8;
            buf[out_i + 2] = b_u8;
            buf[out_i + 3] = a_u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(params: &OrbRenderParams) -> Vec<[u8; 4]> {
        let mut buf = Box::new([0u8; ORB_BUF_BYTES]);
        render_orb_frame(&mut buf, params);
        buf.as_chunks::<4>().0.to_vec()
    }

    fn apart(a: &[[u8; 4]], b: &[[u8; 4]]) -> f32 {
        let off = |(p, q): (&[u8; 4], &[u8; 4])| (0..4).map(|c| p[c].abs_diff(q[c])).max();
        let sum: u32 = a.iter().zip(b).filter_map(off).map(u32::from).sum();
        sum as f32 / a.len() as f32
    }

    #[test]
    fn every_stance_is_a_valid_picture_of_the_same_figure() {
        let plain = frame(&OrbRenderParams::default());
        // From the first to the last lit point of each row: inside, the threads always move.
        let outline = |f: &[[u8; 4]]| {
            let mut inside = vec![false; ORB_PIXELS];
            for (row, filled) in f.chunks(ORB_DIM).zip(inside.chunks_mut(ORB_DIM)) {
                let first = row.iter().position(|p| p[3] > 90);
                let last = row.iter().rposition(|p| p[3] > 90);
                if let (Some(first), Some(last)) = (first, last) {
                    filled[first..=last].fill(true);
                }
            }
            inside
        };
        for posture in Posture::ALL {
            let seen = frame(&OrbRenderParams {
                pose: posture.pose(),
                spark: 0.4,
                work_energy: 1.0,
                ..OrbRenderParams::default()
            });
            assert!(seen.iter().all(|p| p[..3].iter().all(|c| *c <= p[3])));
            assert_eq!((seen[0][3], seen[ORB_PIXELS - 1][3]), (0, 0), "corners");
            let still = frame(&OrbRenderParams {
                pose: posture.pose(),
                ..OrbRenderParams::default()
            });
            let (a, b) = (outline(&plain), outline(&still));
            let both = a.iter().zip(&b).filter(|(a, b)| **a && **b).count();
            let any = a.iter().zip(&b).filter(|(a, b)| **a || **b).count();
            assert!(both * 100 > any * 80, "{posture:?}: {both} of {any}");
            if posture != Posture::Plain {
                assert!(apart(&plain, &still) > 4.0, "{posture:?} is seen");
            }
        }
    }

    #[test]
    fn what_needs_the_user_keeps_its_colour_whatever_the_ai_feels() {
        for state in [OrbState::Alert, OrbState::Waiting] {
            let pose = Posture::Harmonized.pose();
            assert_eq!(palette(state, &pose), state_palette(state));
        }
        let pose = Posture::Harmonized.pose();
        let (_, _, ring, _) = palette(OrbState::Thinking, &pose);
        assert!(ring[1] > ring[2], "green rings while it thinks: {ring:?}");
    }

    #[test]
    fn a_change_of_state_does_not_move_the_figure_at_once() {
        let at = |state, turned| {
            frame(&OrbRenderParams {
                state,
                turned,
                phase: 40.0,
                ..OrbRenderParams::default()
            })
        };
        let bright = |f: &[[u8; 4]]| f.iter().map(|p| [p[3]; 4]).collect::<Vec<_>>();
        let before = bright(&at(OrbState::CodeAst, 50.0));
        let same = bright(&at(OrbState::SelfEvolve, 50.0));
        let turned = bright(&at(OrbState::CodeAst, 51.0));
        assert!(apart(&before, &same) * 2.0 < apart(&before, &turned));
    }
}
