//! How the Orb moves and what its label says, the same on every system. Windows, text and shared
//! memory come from `orb_window.rs` (Windows) or `orb_linux.rs` and `orb_x11.rs` (Linux).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::dpi_win32::VirtualScreen;
use crate::orb_state::{Slot, Snapshot, choose, now_ms, subtitle};
use crate::overlay::{compute_impact_envelope, compute_standoff_goal, compute_target_reach};
use crate::overlay_sdf::{
    ORB_BUF_BYTES, ORB_DIM, OrbRenderParams, OrbState, PixelOrder, accent_rgb, render_orb_frame,
};

/// A click-through window with its own picture, in premultiplied BGRA.
pub trait Canvas {
    fn size(&self) -> (i32, i32);
    fn is_visible(&self) -> bool;
    fn pixels(&mut self) -> &mut [u8];
    fn present(&mut self, x: i32, y: i32, alpha: f32);
    fn hide(&mut self);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Line {
    Title,
    Detail,
}

impl Line {
    /// In pixels, on a screen of normal density.
    pub fn size(self) -> f32 {
        match self {
            Self::Title => 16.0,
            Self::Detail => 12.0,
        }
    }
}

/// A canvas that can be written on, in white. `y` is the top of the line.
pub trait TextCanvas {
    type Canvas: Canvas;
    fn canvas(&mut self) -> &mut Self::Canvas;
    fn measure(&mut self, line: Line, text: &str) -> f32;
    fn write(&mut self, line: Line, x: i32, y: i32, text: &str);
}

/// The screen and the sessions that share the Orb.
pub trait Desk {
    fn slots(&self) -> &'static [Slot];
    fn drop_dead_sessions(&self);
    fn screen(&self) -> VirtualScreen;
    fn primary(&self) -> VirtualScreen;
    /// The user asked the system for less movement.
    fn wants_calm(&self) -> bool;
    /// `false` when the screen is gone.
    fn begin_frame(&mut self) -> bool;
    /// Until a session has something to show.
    fn sleep(&mut self);
    /// For a while, or less if there is news and it matters.
    fn wait(&mut self, ms: u32, for_news: bool);
    /// Where windows cannot be left out of screenshots, they hide during one.
    fn is_being_captured(&self) -> bool {
        false
    }
    fn set_shown(&mut self, _shown: bool) {}
}

/// Geometry and colours of the label, apart from the text.
pub struct Pill {
    pub scale: f32,
    pub width: f32,
    /// The Orb is at the left of the label.
    pub orb_at_left: bool,
    pub accent: [f32; 3],
    pub progress: Option<f32>,
    /// First row of the second line of text.
    pub second_line: i32,
}

/// Turns text drawn in white on black into the finished label, in premultiplied BGRA.
pub fn compose_pill(pixels: &mut [u8], width: i32, height: i32, pill: &Pill) {
    let s = pill.scale;
    let x0 = if pill.orb_at_left {
        0.0
    } else {
        width as f32 - pill.width
    };
    let (w, h) = (pill.width, height as f32);
    let radius = 13.0 * s;
    let bar_top = h - 4.0 * s;
    let (rows, _) = pixels.as_chunks_mut::<4>();
    for (i, px) in rows.iter_mut().enumerate() {
        let (col, row) = ((i as i32 % width) as f32, i as i32 / width);
        let text = f32::from(px[0].max(px[1]).max(px[2])) / 255.0;
        let (x, y) = (col + 0.5 - x0, row as f32 + 0.5);
        // Signed distance to the rounded rectangle: negative inside.
        let qx = (x - w * 0.5).abs() - (w * 0.5 - radius);
        let qy = (y - h * 0.5).abs() - (h * 0.5 - radius);
        let d = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - radius;
        let inside = (0.5 - d).clamp(0.0, 1.0);
        if inside <= 0.0 {
            *px = [0; 4];
            continue;
        }
        let mut rgb = [0.045, 0.055, 0.085];
        let mix = |rgb: &mut [f32; 3], to: [f32; 3], t: f32| {
            for (c, target) in rgb.iter_mut().zip(to) {
                *c += (target - *c) * t;
            }
        };
        let edge = (1.0 - (d + 0.8 * s).abs() / (1.0 * s)).clamp(0.0, 1.0);
        mix(&mut rgb, pill.accent, edge * 0.55);
        if let Some(done) = pill.progress
            && y > bar_top
        {
            let reached = x <= w * done.clamp(0.0, 1.0);
            mix(&mut rgb, pill.accent, if reached { 0.95 } else { 0.18 });
        }
        let ink = if row < pill.second_line {
            [1.0, 1.0, 1.0]
        } else {
            let a = pill.accent;
            [0.35 + a[0] * 0.6, 0.35 + a[1] * 0.6, 0.35 + a[2] * 0.6]
        };
        mix(&mut rgb, ink, text);
        let alpha = inside * (0.86 + 0.14 * text.max(edge * 0.5));
        let byte = |c: f32| (c.clamp(0.0, 1.0) * alpha * 255.0) as u8;
        *px = [
            byte(rgb[2]),
            byte(rgb[1]),
            byte(rgb[0]),
            (alpha * 255.0).round() as u8,
        ];
    }
}

/// Everything that changes how the label looks. While it is equal nothing is drawn again.
#[derive(Clone, PartialEq)]
struct LabelContent {
    title: String,
    detail: String,
    state: OrbState,
    /// In thousandths.
    progress: Option<u32>,
    orb_at_left: bool,
}

pub fn label_size(scale: f32) -> (i32, i32) {
    ((400.0 * scale) as i32, (50.0 * scale) as i32)
}

pub struct Label<T> {
    text: T,
    scale: f32,
    drawn: Option<LabelContent>,
}

impl<T: TextCanvas> Label<T> {
    pub fn new(text: T, scale: f32) -> Self {
        Self {
            text,
            scale,
            drawn: None,
        }
    }

    pub fn hide(&mut self) {
        self.text.canvas().hide();
    }

    fn draw(&mut self, content: &LabelContent) {
        if self.drawn.as_ref() == Some(content) {
            return;
        }
        let s = self.scale;
        let (width, height) = self.text.canvas().size();
        self.text.canvas().pixels().fill(0);
        let pad = 14.0 * s;
        let room = width as f32 - 2.0 * pad;
        let mut title = content.title.clone();
        while self.text.measure(Line::Title, &title) > room && title.chars().count() > 2 {
            title.truncate(title.trim_end_matches('…').trim_end().len());
            title.pop();
            title.push('…');
        }
        let lines = [
            (Line::Title, title.as_str(), 5.0 * s),
            (Line::Detail, content.detail.as_str(), 26.0 * s),
        ];
        let text_width = lines
            .iter()
            .map(|(line, text, _)| self.text.measure(*line, text))
            .fold(0.0, f32::max);
        let pill_width = (text_width + 2.0 * pad).min(width as f32);
        let x0 = if content.orb_at_left {
            0.0
        } else {
            width as f32 - pill_width
        };
        for (line, text, y) in lines {
            self.text.write(line, (x0 + pad) as i32, y as i32, text);
        }
        let pill = Pill {
            scale: s,
            width: pill_width,
            orb_at_left: content.orb_at_left,
            accent: accent_rgb(content.state),
            progress: content.progress.map(|p| p as f32 / 1_000.0),
            second_line: (27.0 * s) as i32,
        };
        compose_pill(self.text.canvas().pixels(), width, height, &pill);
        self.drawn = Some(content.clone());
    }

    /// Next to the Orb, on the side where there is room.
    fn show(
        &mut self,
        shown: &Snapshot,
        detail: String,
        orb: (f32, f32),
        alpha: f32,
        screen: VirtualScreen,
    ) {
        let (width, height) = self.text.canvas().size();
        let (width, height) = (width as f32, height as f32);
        let dim = ORB_DIM as f32;
        // The sphere is smaller than its window; the hands may touch the label.
        let overlap = 14.0;
        let orb_at_left = orb.0 - width + overlap < screen.x as f32;
        let content = LabelContent {
            title: if shown.label.is_empty() {
                "TotalControllerAI".to_string()
            } else {
                shown.label.clone()
            },
            detail,
            state: shown.orb(),
            progress: shown
                .progress
                .map(|(done, total)| done * 1_000 / total.max(1)),
            orb_at_left,
        };
        self.draw(&content);
        let x = if orb_at_left {
            orb.0 + dim - overlap
        } else {
            orb.0 - width + overlap
        };
        let y = orb.1 + (dim - height) * 0.5;
        self.text.canvas().present(x as i32, y as i32, alpha);
    }
}

/// Draws until the server closes or the screen is gone.
pub fn run<D: Desk, C: Canvas, T: TextCanvas>(
    desk: &mut D,
    mut orb: C,
    mut label: Option<Label<T>>,
    shutdown: &AtomicBool,
) {
    let dim = ORB_DIM as i32;
    let calm = match std::env::var("TOTALCONTROLLER_ORB_MOTION").as_deref() {
        Ok("reduced") => true,
        Ok("full") => false,
        _ => desk.wants_calm(),
    };
    let half = dim as f32 * 0.5;
    let (mut x, mut y, mut vx, mut vy) = (0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32);
    let (mut phase, mut visibility, mut work) = (0.0_f32, 0.0_f32, 0.0_f32);
    let mut current: Option<usize> = None;
    let mut since = 0u64;
    let mut last_shown = Snapshot::default();
    let mut last_frame = Instant::now();
    let mut last_census = Instant::now();

    while !shutdown.load(Ordering::Acquire) && desk.begin_frame() {
        let now = now_ms();
        let sessions: Vec<Snapshot> = desk.slots().iter().map(Slot::snapshot).collect();
        let chosen = choose(&sessions, now, current, since);
        if chosen != current {
            current = chosen;
            since = now;
        }
        if let Some(i) = chosen {
            last_shown = sessions[i].clone();
        }
        let shown = &last_shown;
        let active = chosen.is_some() && shown.is_active(now);
        if last_census.elapsed() > Duration::from_secs(2) {
            desk.drop_dead_sessions();
            last_census = Instant::now();
        }

        if chosen.is_none() && visibility <= 0.01 {
            // Nothing to show: no windows and no processor until someone calls.
            orb.hide();
            if let Some(label) = &mut label {
                label.hide();
            }
            desk.set_shown(false);
            desk.sleep();
            last_frame = Instant::now();
            continue;
        }
        // Said before looking, so that a capture that starts now is seen here or sees us there.
        desk.set_shown(true);
        if desk.is_being_captured() {
            orb.hide();
            if let Some(label) = &mut label {
                label.hide();
            }
            desk.set_shown(false);
            desk.wait(100, true);
            last_frame = Instant::now();
            continue;
        }

        let screen = desk.screen();
        let primary = desk.primary();
        let home = (
            (primary.x + primary.w - dim - 24) as f32,
            (primary.y + primary.h - dim - 68) as f32,
        );
        let target = shown.target.filter(|_| active);
        let goal = match target {
            Some((tx, ty)) => {
                let from = if orb.is_visible() { (x, y) } else { home };
                compute_standoff_goal(tx, ty, from.0 + half, from.1 + half, screen, dim)
            }
            None if calm => home,
            None => (home.0, home.1 + (phase * 0.9).sin() * 3.5),
        };
        let dt = last_frame.elapsed().as_secs_f32().clamp(0.008, 0.06);
        last_frame = Instant::now();
        let ticks = dt * 60.0;

        if !orb.is_visible() {
            // Appears a little before its goal and glides in.
            let (dx, dy) = (home.0 - goal.0, home.1 - goal.1);
            let len = dx.hypot(dy).max(1.0);
            let lead = if calm { 0.0 } else { len.min(92.0) / len };
            (x, y) = (goal.0 + dx * lead, goal.1 + dy * lead);
            (vx, vy) = (0.0, 0.0);
        }
        if calm {
            (x, y, vx, vy) = (goal.0, goal.1, 0.0, 0.0);
        } else {
            let stiffness = if target.is_some() { 0.22 } else { 0.13 };
            let damping = 0.76_f32.powf(ticks);
            vx = ((vx + (goal.0 - x) * stiffness * ticks) * damping).clamp(-42.0, 42.0);
            vy = ((vy + (goal.1 - y) * stiffness * ticks) * damping).clamp(-42.0, 42.0);
            x += vx * ticks;
            y += vy * ticks;
        }
        phase += dt * if calm { 0.4 } else { 1.75 };

        let presence = match (chosen, active) {
            (None, _) => 0.0,
            (_, true) => 1.0,
            (_, false) => 0.55,
        };
        visibility = if presence > visibility {
            (visibility + dt * 7.0).min(presence)
        } else {
            (visibility - dt * 2.5).max(presence)
        };
        let since_pulse = now.saturating_sub(shown.pulse);
        let effort = if !active || calm || shown.orb() == OrbState::Waiting {
            0.0
        } else if since_pulse < 550 {
            1.0
        } else {
            0.72 + 0.18 * (phase * 3.0).sin().abs()
        };
        work += (effort - work) * (dt * 10.0).min(1.0);

        let reach = target.map_or((0.0, 0.0), |(tx, ty)| {
            compute_target_reach(x, y, tx, ty, dim)
        });
        if let Ok(frame) = <&mut [u8; ORB_BUF_BYTES]>::try_from(orb.pixels()) {
            render_orb_frame(
                frame,
                &OrbRenderParams {
                    state: if active { shown.orb() } else { OrbState::Idle },
                    phase,
                    vel_x: vx,
                    vel_y: vy,
                    visibility,
                    work_energy: work,
                    reach_x: reach.0,
                    reach_y: reach.1,
                    impact_pulse: compute_impact_envelope(now, shown.impact),
                    progress: shown
                        .progress
                        .filter(|_| active)
                        .map(|(done, total)| done as f32 / total.max(1) as f32),
                    order: PixelOrder::BgraPremul,
                    ..OrbRenderParams::default()
                },
            );
        }
        orb.present(x.round() as i32, y.round() as i32, 1.0);
        if let Some(label) = &mut label {
            // Resting, the Orb is enough. Quick calls do not deserve a flash of text either.
            let settled = !shown.label.is_empty()
                && (shown.in_flight == 0 || now.saturating_sub(shown.started) > 120);
            if active && settled {
                label.show(
                    shown,
                    subtitle(shown, &sessions, now),
                    (x, y),
                    visibility,
                    screen,
                );
            } else if !active {
                label.hide();
            }
        }

        // Smooth while it works, slow while it rests. Any news wakes it at once.
        let frame = Duration::from_millis(if active && !calm { 16 } else { 50 });
        let left = frame.saturating_sub(last_frame.elapsed());
        desk.wait((left.as_millis() as u32).max(1), !active);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_is_valid_premultiplied_and_shows_text_and_progress() {
        let (w, h) = (200, 50);
        let mut px = vec![0u8; (w * h * 4) as usize];
        let at = |x: i32, y: i32| ((y * w + x) * 4) as usize;
        px[at(120, 15)..at(120, 15) + 3].fill(255);
        let pill = Pill {
            scale: 1.0,
            width: 150.0,
            orb_at_left: false,
            accent: [0.0, 1.0, 0.0],
            progress: Some(0.5),
            second_line: 27,
        };
        compose_pill(&mut px, w, h, &pill);
        for p in px.as_chunks::<4>().0 {
            assert!(p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]);
        }
        assert_eq!(px[at(10, 25) + 3], 0, "outside the pill");
        assert_eq!(px[at(50, 0) + 3], 0, "rounded corner");
        assert!(px[at(120, 15)] > 240, "text is white");
        assert!(
            px[at(80, 47) + 1] > 150 && px[at(180, 47) + 1] < 110,
            "half the bar"
        );
    }
}
