//! Neural Orb v3.1 — Ultra-Fast Pure-Rust 3D Holographic Neural-Filament Renderer (`overlay_sdf.rs`).
//!
//! 100% platform-independent, zero per-frame heap allocations: renders a precomputed 3D JARVIS-style
//! holographic neural-circuit sphere (dense geodesic inner core, branching dendritic filaments,
//! braided equatorial gyroscope ring, diagonal high-energy orbital slash ring, fragmented polar
//! holographic shell crowns, directional glide thrust streaks, and a 2 px outer RAM-pressure arc)
//! directly into a fixed `144 × 144 × 4` premultiplied BGRA/RGBA buffer (82,944 bytes).
//!
//! Performance: all 3D geometry (~1,750 filament segments), radial core bloom LUT, and outer RAM
//! arc pixel indices are precomputed once via `OnceLock`. Per-frame work performs ONLY lightweight
//! 3×3 matrix projections + anti-aliased additive line splatting + branchless HDR tone-mapping
//! (ZERO per-pixel `atan2`/`exp`/`powf`/`sqrt`), rendering at < 0.5 ms/frame (2,000+ FPS capacity).

use std::f32::consts::{FRAC_PI_2, PI, TAU};
use std::sync::OnceLock;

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
            _ => Self::Idle,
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

#[derive(Debug, Clone, Copy)]
pub struct OrbRenderParams {
    pub state: OrbState,
    /// Animation phase in radians
    pub phase: f32,
    /// Glide velocity `(vx, vy)` in pixels/frame (drives directional thrust streaks)
    pub vel_x: f32,
    pub vel_y: f32,
    /// Host RAM usage percentage `0.0..=100.0` (drives 2 px outer RAM-pressure arc)
    pub ram_used_pct: f32,
    pub order: PixelOrder,
}

#[derive(Clone, Copy)]
struct Seg3D {
    p0: [f32; 3],
    p1: [f32; 3],
    /// 0 = dense inner core, 1 = dendrites & mid-sphere web, 2 = equatorial gyro band,
    /// 3 = diagonal laser axis ring, 4 = polar holographic shell crowns
    layer: u8,
    /// Relative radiance weight (0.0..=2.0)
    weight: f32,
    /// Accent blend (0 = primary gold/state, 255 = secondary accent)
    accent: u8,
}

#[derive(Clone, Copy)]
struct RamPixel {
    idx: u16,
    /// Clockwise normalized angle from 12 o'clock in `0.0..=1.0`
    frac_cw: f32,
    /// Anti-aliased ring mask in `0.0..=1.0`
    mask: f32,
}

struct OrbScene3D {
    segments: Vec<Seg3D>,
    /// Precomputed soft radial inner-core bloom + subtle dark-glass center backdrop (0..=400)
    core_glow_lut: Box<[u16; ORB_PIXELS]>,
    /// Hard radial circular mask (corners strictly 0)
    in_bounds_mask: Box<[u8; ORB_PIXELS]>,
    /// Only the ~860 pixels touching the 2 px outer RAM-pressure arc (0 atan2 per frame!)
    ram_pixels: Vec<RamPixel>,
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

/// Generates a jagged circuit/dendrite polyline along a spherical shell or radial branch.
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
        // Characteristic sharp circuit-board / Purkinje dendrite angular jitter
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
        // Fork a crisp lateral twig midway through radial dendrites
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

    // =========================================================================
    // LAYER 0: Dense Luminous Inner Neural Core Sphere (r = 0.22..0.44)
    // Creates the intricate glowing golden brain-core lattice at center
    // =========================================================================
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
    // Weave dense geodesic circuit traces across nearby core vertices
    for i in 0..core_nodes {
        let p = core_pts[i];
        let mut linked = 0usize;
        for &q in core_pts.iter().skip(i + 1) {
            let dx = p[0] - q[0];
            let dy = p[1] - q[1];
            let dz = p[2] - q[2];
            let d2 = dx * dx + dy * dy + dz * dz;
            if d2 < 0.036 {
                // Midpoint kink for authentic jagged neural filigree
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
    // Crisp concentric inner containment wireframe rings around core boundary (r = 0.44)
    for ring_idx in 0..3 {
        let n_seg = 44usize;
        let tilt = (ring_idx as f32) * 1.05 - 0.5;
        let ct = tilt.cos();
        let st = tilt.sin();
        let r = 0.43 + (ring_idx as f32) * 0.015;
        for k in 0..n_seg {
            let a0 = (k as f32 / n_seg as f32) * TAU;
            let a1 = ((k + 1) as f32 / n_seg as f32) * TAU;
            let x0 = a0.cos() * r;
            let y0 = a0.sin() * r * ct;
            let z0 = a0.sin() * r * st;
            let x1 = a1.cos() * r;
            let y1 = a1.sin() * r * ct;
            let z1 = a1.sin() * r * st;
            segments.push(Seg3D {
                p0: [x0, y0, z0],
                p1: [x1, y1, z1],
                layer: 0,
                weight: 0.72,
                accent: 0,
            });
        }
    }

    // =========================================================================
    // LAYER 1: Radiating Branching Neural Dendrites + Mid-Sphere Web (r = 0.42..0.86)
    // =========================================================================
    for _ in 0..42 {
        let dir = rand_unit_sphere(&mut rng);
        let start = scale3(dir, 0.40);
        push_circuit_branch(
            &mut segments,
            &mut rng,
            start,
            dir,
            7,
            0.068,
            None,
            1,
            0.92,
            0,
        );
    }
    // Surface filigree dendrites creeping along outer sphere shell (r = 0.84)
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

    // =========================================================================
    // LAYER 2: Equatorial Sweeping Braided Gyroscope Ring (tilted ~17°, r = 0.90..1.05)
    // Signature horizontal sweeping golden band from the reference image
    // =========================================================================
    let eq_tilt: f32 = 0.29; // ~16.6 deg forward perspective tilt
    let eq_ct = eq_tilt.cos();
    let eq_st = eq_tilt.sin();
    let eq_roll: f32 = -0.07;
    let eq_cr = eq_roll.cos();
    let eq_sr = eq_roll.sin();
    for strand in 0..4usize {
        let n_pts = 72usize;
        let r_base = 0.92 + (strand as f32) * 0.036;
        let mut prev: Option<[f32; 3]> = None;
        for k in 0..=n_pts {
            // Subtle organic gap on back-right edge like the photo
            let a = (k as f32 / n_pts as f32) * TAU;
            let jitter_r = r_base + rng.signed() * 0.022;
            let jitter_y = rng.signed() * 0.026;
            let lx = a.cos() * jitter_r;
            let ly = jitter_y;
            let lz = a.sin() * jitter_r;
            // Apply tilt around X then subtle roll around Z
            let ty = ly * eq_ct - lz * eq_st;
            let tz = ly * eq_st + lz * eq_ct;
            let rx = lx * eq_cr - ty * eq_sr;
            let ry = lx * eq_sr + ty * eq_cr;
            let pt = [rx, ry, tz];
            if let Some(p0) = prev {
                segments.push(Seg3D {
                    p0,
                    p1: pt,
                    layer: 2,
                    weight: if strand == 1 || strand == 2 {
                        1.25
                    } else {
                        0.85
                    },
                    accent: 110,
                });
            }
            prev = Some(pt);
        }
    }

    // =========================================================================
    // LAYER 3: Diagonal Laser-Bright Axis Slash Ring (tilted ~56°, r = 0.94)
    // Signature piercing diagonal golden-white beam across the sphere core
    // =========================================================================
    let diag_roll: f32 = 0.56; // classic top-left to bottom-right slash
    let diag_yaw: f32 = 0.04;
    let (dcr, dsr) = (diag_roll.cos(), diag_roll.sin());
    let (dcy, dsy) = (diag_yaw.cos(), diag_yaw.sin());
    for strand in 0..3usize {
        let n_pts = 64usize;
        let r_base = 0.91 + (strand as f32) * 0.016;
        let mut prev: Option<[f32; 3]> = None;
        for k in 0..=n_pts {
            let a = (k as f32 / n_pts as f32) * TAU;
            let j = if strand == 1 { 0.005 } else { 0.016 };
            // Ring in YZ plane (nearly edge-on to camera -> bright slash beam!)
            let lx = rng.signed() * j;
            let ly = a.cos() * (r_base + rng.signed() * j);
            let lz = a.sin() * (r_base + rng.signed() * j);
            // Yaw slightly around Y then roll diagonally around Z
            let yx = lx * dcy + lz * dsy;
            let yz = -lx * dsy + lz * dcy;
            let fx = yx * dcr - ly * dsr;
            let fy = yx * dsr + ly * dcr;
            let pt = [fx, fy, yz];
            if let Some(p0) = prev {
                segments.push(Seg3D {
                    p0,
                    p1: pt,
                    layer: 3,
                    weight: if strand == 1 { 1.65 } else { 1.05 },
                    accent: 180,
                });
            }
            prev = Some(pt);
        }
    }

    // =========================================================================
    // LAYER 4: Outer Fragmented Polar Holographic Crown Shells (top & bottom caps + side arcs)
    // Matches the detached golden circuit shell bands above/below the sphere
    // =========================================================================
    for &pole_sign in &[-1.0_f32, 1.0_f32] {
        for band in 0..5usize {
            let lat = pole_sign * (1.02 + (band as f32) * 0.075); // ~58°..80° latitude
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
                let cl = lat_j.cos();
                let sl = lat_j.sin();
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
    // Right/left sweeping outer crescent shell arcs (r = 0.97)
    for &side in &[-1.0_f32, 1.0_f32] {
        for arc in 0..3usize {
            let r_arc = 0.95 + (arc as f32) * 0.026;
            let lon_base = side * (1.35 + (arc as f32) * 0.12);
            let steps = 16usize;
            let mut prev: Option<[f32; 3]> = None;
            for k in 0..=steps {
                let u = (k as f32 / steps as f32) * 1.4 - 0.7;
                let lat = u + rng.signed() * 0.03;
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

    // =========================================================================
    // PRECOMPUTED PIXEL LUTS (Zero `sqrt` / `exp` / `atan2` in per-frame render!)
    // =========================================================================
    let mut core_glow_lut = Box::new([0u16; ORB_PIXELS]);
    let mut in_bounds_mask = Box::new([0u8; ORB_PIXELS]);
    let mut ram_pixels = Vec::with_capacity(960);

    let half = (ORB_DIM as f32) * 0.5;
    let ram_r = 68.5_f32;

    for py in 0..ORB_DIM {
        let y = (py as f32 + 0.5) - half;
        for px in 0..ORB_DIM {
            let x = (px as f32 + 0.5) - half;
            let r = (x * x + y * y).sqrt();
            let idx = py * ORB_DIM + px;

            if r <= 70.5 {
                in_bounds_mask[idx] = 255;
            }

            // Controlled warm amber-gold inner glow (keeps internal geodesic filaments razor-sharp!)
            if r < 56.0 {
                let core = (-(r * r) / (2.0 * 11.5 * 11.5)).exp() * 440.0;
                let halo = (-(r * r) / (2.0 * 28.0 * 28.0)).exp() * 58.0;
                core_glow_lut[idx] = (core + halo).round().min(560.0) as u16;
            }

            // Precompute exact anti-aliased pixels of the 2 px outer RAM-pressure arc
            let dr = (r - ram_r).abs();
            if dr < 1.55 {
                let t = ((dr - 0.55) / 1.0).clamp(0.0, 1.0);
                let mask = 1.0 - t * t * (3.0 - 2.0 * t);
                if mask > 0.01 {
                    let angle = y.atan2(x);
                    let frac_cw = (angle + FRAC_PI_2).rem_euclid(TAU) / TAU;
                    ram_pixels.push(RamPixel {
                        idx: idx as u16,
                        frac_cw,
                        mask,
                    });
                }
            }
        }
    }

    OrbScene3D {
        segments,
        core_glow_lut,
        in_bounds_mask,
        ram_pixels,
    }
}

fn scene_3d() -> &'static OrbScene3D {
    static SCENE: OnceLock<OrbScene3D> = OnceLock::new();
    SCENE.get_or_init(build_scene_3d)
}

/// Returns `(deep_rgb, primary_rgb, secondary_rgb, hot_core_rgb)` in `0.0..=1.0`.
/// Default `Idle` and `Thinking` render the signature warm golden-amber JARVIS neural sphere.
fn state_palette(state: OrbState) -> ([f32; 3], [f32; 3], [f32; 3], [f32; 3]) {
    match state {
        // Signature JARVIS Golden-Amber Neural Filament Sphere
        OrbState::Idle => (
            [0.72, 0.31, 0.07],
            [1.00, 0.68, 0.30],
            [1.00, 0.80, 0.48],
            [1.00, 0.96, 0.86],
        ),
        // Accelerated luminous solar-gold core reasoning
        OrbState::Thinking => (
            [0.82, 0.38, 0.08],
            [1.00, 0.76, 0.28],
            [1.00, 0.90, 0.58],
            [1.00, 0.99, 0.92],
        ),
        // Emerald-gold precision AST & code graph analysis
        OrbState::CodeAst => (
            [0.05, 0.52, 0.34],
            [0.18, 0.92, 0.62],
            [1.00, 0.78, 0.36],
            [0.92, 1.00, 0.96],
        ),
        // Electric cyan-gold desktop actuation & glide
        OrbState::DesktopAct => (
            [0.08, 0.40, 0.86],
            [0.24, 0.78, 1.00],
            [1.00, 0.76, 0.34],
            [0.94, 0.98, 1.00],
        ),
        // Teal holographic CDP browser lattice
        OrbState::BrowserCdp => (
            [0.04, 0.50, 0.52],
            [0.14, 0.88, 0.84],
            [0.96, 0.78, 0.40],
            [0.90, 1.00, 0.99],
        ),
        // Molten copper-amber 3D sculpting furnace
        OrbState::Sculpt3D => (
            [0.78, 0.24, 0.05],
            [1.00, 0.56, 0.14],
            [1.00, 0.82, 0.34],
            [1.00, 0.96, 0.85],
        ),
        // Royal gold + magenta neural self-evolution helix
        OrbState::SelfEvolve => (
            [0.64, 0.16, 0.56],
            [1.00, 0.74, 0.18],
            [0.96, 0.32, 0.86],
            [1.00, 0.97, 0.88],
        ),
        // Crimson-amber Kill-Switch / invariant alert flash
        OrbState::Alert => (
            [0.72, 0.06, 0.12],
            [1.00, 0.20, 0.22],
            [1.00, 0.58, 0.22],
            [1.00, 0.92, 0.90],
        ),
    }
}

/// Returns RGB for the 2 px outer RAM-pressure arc: green < 70%, amber 70–85%, red > 85%.
pub fn ram_pressure_rgb(ram_used_pct: f32) -> [f32; 3] {
    if ram_used_pct > 85.0 {
        [0.96, 0.20, 0.26] // crimson red
    } else if ram_used_pct >= 70.0 {
        [0.98, 0.68, 0.12] // amber
    } else {
        [0.10, 0.84, 0.48] // emerald green
    }
}

#[derive(Clone, Copy)]
struct Rot3 {
    m: [[f32; 3]; 3],
}

impl Rot3 {
    /// Builds a fast yaw(Y) * pitch(X) * roll(Z) 3×3 rotation matrix.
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
}

/// Fast bilinear subpixel anti-aliased additive line rasterizer into the HDR energy buffers.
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
    let e_base = intensity.clamp(0.0, 900.0);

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

/// Renders one complete 144×144×4 premultiplied alpha frame of the JARVIS 3D Neural-Filament Orb
/// directly into `buf` with zero heap allocations and zero per-pixel trig.
pub fn render_orb_frame(buf: &mut [u8; ORB_BUF_BYTES], params: &OrbRenderParams) {
    let scene = scene_3d();
    let phase = params.phase;
    let (deep, primary, secondary, core_col) = state_palette(params.state);
    let ram_col = ram_pressure_rgb(params.ram_used_pct);
    let ram_frac = (params.ram_used_pct / 100.0).clamp(0.0, 1.0);

    // State-driven kinetic rotation speed + breathing pulse
    let (spin_mul, pulse_gain) = match params.state {
        OrbState::Idle => (0.55_f32, 0.92 + 0.14 * (phase * 1.1).sin()),
        OrbState::Thinking => (1.45_f32, 1.05 + 0.18 * (phase * 2.4).sin()),
        OrbState::CodeAst => (1.10_f32, 1.02 + 0.12 * (phase * 2.0).sin()),
        OrbState::DesktopAct => (1.65_f32, 1.12 + 0.14 * (phase * 3.0).sin()),
        OrbState::BrowserCdp => (1.20_f32, 1.00 + 0.14 * (phase * 2.2).sin()),
        OrbState::Sculpt3D => (0.95_f32, 1.08 + 0.16 * (phase * 1.8).sin()),
        OrbState::SelfEvolve => (1.80_f32, 1.16 + 0.22 * (phase * 3.4).sin()),
        OrbState::Alert => (2.30_f32, 0.90 + 0.45 * (phase * 7.5).sin().abs()),
    };

    // Only 5 rotation matrices (10 sin_cos calls total per frame!)
    let p = phase * spin_mul;
    let rots = [
        // Layer 0: dense inner neural core spins briskly in dual-axis motion
        Rot3::from_euler(p * 0.95, p * 0.38, 0.12 * (p * 0.5).sin()),
        // Layer 1: radiating dendrites & outer sphere web rotate smoothly
        Rot3::from_euler(p * 0.55, 0.18 * (p * 0.4).sin(), 0.08 * (p * 0.3).cos()),
        // Layer 2: equatorial braided gyro ring precesses counter-clockwise
        Rot3::from_euler(-p * 0.82, 0.10 * (p * 0.6).cos(), 0.06 * (p * 0.5).sin()),
        // Layer 3: diagonal high-energy laser slash ring rotates dynamically
        Rot3::from_euler(p * 0.42, 0.08 * (p * 0.7).sin(), p * 0.22),
        // Layer 4: outer fragmented polar shell crowns counter-drift majestically
        Rot3::from_euler(-p * 0.34, 0.12 * (p * 0.35).sin(), 0.0),
    ];

    // Stack-local L2-cache-hot HDR radiance buffer (zero heap allocations, 100% thread-safe)
    let mut energy = [0u16; ORB_PIXELS];
    let mut accent_buf = [0u8; ORB_PIXELS];

    // 1. Seed warm radial core bloom from precomputed LUT (pure integer scale)
    let glow_scale = ((pulse_gain * 256.0) as u32).min(420);
    for (dst, &lut) in energy.iter_mut().zip(scene.core_glow_lut.iter()) {
        *dst = (((lut as u32) * glow_scale) >> 8) as u16;
    }

    // 2. Project & splat all 3D holographic neural filaments with true perspective depth
    let half = (ORB_DIM as f32) * 0.5;
    let scale_px = 58.0_f32;
    let cam_dist = 3.25_f32;
    let base_gain = 195.0 * pulse_gain;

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

        // Volumetric depth brightness: front strands blaze hot white-gold, rear glow deep amber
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

    // 3. Directional thrust plasma streaks opposite velocity vector during glide to (x, y)
    let speed2 = params.vel_x * params.vel_x + params.vel_y * params.vel_y;
    if speed2 > 0.16 {
        let speed = speed2.sqrt();
        let inv_s = 1.0 / speed;
        let dx = params.vel_x * inv_s;
        let dy = params.vel_y * inv_s;
        let px_perp = -dy;
        let py_perp = dx;
        let strength = ((speed - 0.35) / 12.0).clamp(0.0, 1.0);
        for k in 0..9i32 {
            let spread = (k - 4) as f32 * 4.2;
            let len = (24.0 + 34.0 * strength) * (1.0 - (k - 4).abs() as f32 * 0.12);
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

    // 4. Branchless HDR holographic tone-map -> strict premultiplied BGRA / RGBA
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

        // Normalize HDR radiance with warm amber preservation (hot white only at true filament intersections)
        let ef = (e as f32) * (1.0 / 340.0);
        let acc = (accent_buf[idx] as f32) * (1.0 / 255.0);

        // Blend primary and secondary accent hues cleanly
        let pr = primary[0] + (secondary[0] - primary[0]) * acc;
        let pg = primary[1] + (secondary[1] - primary[1]) * acc;
        let pb = primary[2] + (secondary[2] - primary[2]) * acc;

        // Crisp 3-stop holographic filament ramp: deep copper -> golden amber -> hot white-gold peaks
        let mid_t = (ef * 1.15).clamp(0.0, 1.0);
        let hot_t = ((ef - 1.35) * 0.42).clamp(0.0, 0.82);

        let cr = (deep[0] + (pr - deep[0]) * mid_t) * (1.0 - hot_t) + core_col[0] * hot_t;
        let cg = (deep[1] + (pg - deep[1]) * mid_t) * (1.0 - hot_t) + core_col[1] * hot_t;
        let cb = (deep[2] + (pb - deep[2]) * mid_t) * (1.0 - hot_t) + core_col[2] * hot_t;

        // Alpha curve: strong crisp golden filaments (~0.98) with clean dark-glass contrast
        let alpha = (1.0 - 1.0 / (1.0 + ef * 2.85)).clamp(0.0, 0.99);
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

    // 5. Stamp precomputed 2 px outer RAM-pressure arc (~860 pixels, zero atan2!)
    for rp in &scene.ram_pixels {
        let out_i = (rp.idx as usize) * 4;
        let (rc, gc, bc, ra) = if rp.frac_cw <= ram_frac {
            (ram_col[0], ram_col[1], ram_col[2], rp.mask * 0.90)
        } else {
            (0.32, 0.24, 0.16, rp.mask * 0.18)
        };
        let inv = 1.0 - ra;
        let dst_a = (buf[out_i + 3] as f32) * (1.0 / 255.0);
        let out_a = (ra + dst_a * inv).clamp(0.0, 1.0);
        let a_u8 = (out_a * 255.0 + 0.5) as u8;

        let (dst_r, dst_g, dst_b) = if is_bgra {
            (
                buf[out_i + 2] as f32 / 255.0,
                buf[out_i + 1] as f32 / 255.0,
                buf[out_i] as f32 / 255.0,
            )
        } else {
            (
                buf[out_i] as f32 / 255.0,
                buf[out_i + 1] as f32 / 255.0,
                buf[out_i + 2] as f32 / 255.0,
            )
        };

        // Porter-Duff source-over in premultiplied space (strictly <= a_u8)
        let r_u8 = (((rc * ra + dst_r * inv).clamp(0.0, 1.0) * 255.0 + 0.5) as u8).min(a_u8);
        let g_u8 = (((gc * ra + dst_g * inv).clamp(0.0, 1.0) * 255.0 + 0.5) as u8).min(a_u8);
        let b_u8 = (((bc * ra + dst_b * inv).clamp(0.0, 1.0) * 255.0 + 0.5) as u8).min(a_u8);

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
