//! How the Orb moves and what its label says, the same on every system. Windows, text and shared
//! memory come from `orb_window.rs` (Windows) or `orb_linux.rs` and `orb_x11.rs` (Linux).

use std::sync::atomic::{AtomicBool, Ordering};

use crate::dpi_win32::VirtualScreen;
use crate::embodied::{Gesture, Life, Moment, evade};
use crate::orb_state::{Board, Snapshot, caption, choose, now_ms};
use crate::overlay::{compute_impact_envelope, compute_standoff_goal, compute_target_reach};
use crate::overlay_sdf::{
    ORB_BUF_BYTES, ORB_DIM, OrbRenderParams, OrbState, PixelOrder, accent_rgb, render_orb_frame,
};

/// While it works or something moves.
const FRAME_MS: u32 = 30;
/// While it only waits for the next call. Hidden, there are no frames at all.
const REST_FRAME_MS: u32 = 250;
const CALM_FRAME_MS: u32 = 50;
/// Time to leave the screen when a newer binary takes over.
const RETIRE_MS: f32 = 150.0;
/// Pixels that the figure may go towards its label.
const LABEL_ROOM: f32 = 8.0;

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
    fn board(&self) -> &'static Board;
    fn drop_dead_sessions(&self);
    fn screen(&self) -> VirtualScreen;
    fn primary(&self) -> VirtualScreen;
    /// Where the pointer of the user is, if it can be known.
    fn pointer(&self) -> Option<(i32, i32)> {
        None
    }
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
    /// What was needed to draw is not needed for now.
    fn give_back_memory(&mut self) {}
    fn now(&self) -> u64 {
        now_ms()
    }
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

/// The sphere is smaller than its window; the hands may touch the label.
const OVERLAP: f32 = 14.0;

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

    /// Whether the Orb is at the left of its label: the side where there is room.
    fn goes_right(&mut self, orb: (f32, f32), screen: VirtualScreen) -> bool {
        let (width, _) = self.text.canvas().size();
        orb.0 - width as f32 + OVERLAP < screen.x as f32
    }

    /// Next to the place of the Orb: the figure may move, and what is written stays.
    fn show(
        &mut self,
        shown: &Snapshot,
        (title, detail): (String, String),
        orb: (f32, f32),
        alpha: f32,
        screen: VirtualScreen,
    ) {
        let (width, height) = self.text.canvas().size();
        let (width, height) = (width as f32, height as f32);
        let dim = ORB_DIM as f32;
        let orb_at_left = self.goes_right(orb, screen);
        let content = LabelContent {
            title,
            detail,
            state: shown.orb(),
            progress: shown
                .progress
                .map(|(done, total)| done * 1_000 / total.max(1)),
            orb_at_left,
        };
        self.draw(&content);
        let x = if orb_at_left {
            orb.0 + dim - OVERLAP
        } else {
            orb.0 - width + OVERLAP
        };
        let y = orb.1 + (dim - height) * 0.5;
        self.text.canvas().present(x as i32, y as i32, alpha);
    }
}

/// Where the Orb is and how fast it goes, in pixels and pixels for each 60th of a second.
#[derive(Debug, Clone, Copy, Default)]
struct Motion {
    x: f32,
    y: f32,
    vx: f32,
    vy: f32,
}

impl Motion {
    /// Goes towards `goal` like a weight on a spring. A long frame is done in short steps: the
    /// spring would throw it off the screen otherwise.
    fn glide(&mut self, goal: (f32, f32), stiffness: f32, ticks: f32) {
        let steps = ticks.ceil().max(1.0);
        let step = ticks / steps;
        let damping = 0.76_f32.powf(step);
        for _ in 0..steps as u32 {
            self.vx =
                ((self.vx + (goal.0 - self.x) * stiffness * step) * damping).clamp(-42.0, 42.0);
            self.vy =
                ((self.vy + (goal.1 - self.y) * stiffness * step) * damping).clamp(-42.0, 42.0);
            self.x += self.vx * step;
            self.y += self.vy * step;
        }
    }

    fn is_at(&self, goal: (f32, f32)) -> bool {
        self.vx.hypot(self.vy) < 0.1 && (self.x - goal.0).hypot(self.y - goal.1) < 0.5
    }
}

/// From one point to another, of length 1.
fn direction(from: (f32, f32), to: (f32, f32)) -> (f32, f32) {
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    let length = dx.hypot(dy).max(1.0);
    (dx / length, dy / length)
}

/// Draws until the server closes, the screen is gone or a newer binary takes over: `joined` is the
/// epoch of this one.
pub fn run<D: Desk, C: Canvas, T: TextCanvas>(
    desk: &mut D,
    mut orb: C,
    mut label: Option<Label<T>>,
    joined: u64,
    shutdown: &AtomicBool,
) {
    let dim = ORB_DIM as i32;
    let half = dim as f32 * 0.5;
    let calm = match std::env::var("TOTALCONTROLLER_ORB_MOTION").as_deref() {
        Ok("reduced") => true,
        Ok("full") => false,
        _ => desk.wants_calm(),
    };
    let pace = if calm { 0.4 } else { 1.75 };
    let mut place = Motion::default();
    let mut life = Life::default();
    let (mut phase, mut visibility, mut work) = (0.0_f32, 0.0_f32, 0.0_f32);
    let mut current: Option<usize> = None;
    let mut since = 0u64;
    let mut shown = Snapshot::default();
    let mut drawn: Option<(OrbRenderParams, (i32, i32))> = None;
    let mut last_frame = desk.now();
    let mut last_census = last_frame;

    while !shutdown.load(Ordering::Acquire) && desk.begin_frame() {
        let now = desk.now();
        let retired = desk.board().epoch() != joined;
        let mut sessions = desk.board().snapshot();
        let chosen = choose(&sessions, now, current, since).filter(|_| !retired);
        if chosen != current {
            current = chosen;
            since = now;
        }
        if let Some(i) = chosen {
            shown.clone_from(&sessions[i]);
        }
        let active = chosen.is_some() && shown.is_active(now);
        if now.saturating_sub(last_census) > 2_000 {
            desk.drop_dead_sessions();
            last_census = now;
        }

        if chosen.is_none() && visibility <= 0.01 {
            // Nothing to show: no windows and no processor until someone calls.
            orb.hide();
            if let Some(label) = &mut label {
                label.hide();
            }
            desk.set_shown(false);
            if retired {
                return;
            }
            drawn = None;
            sessions.clear();
            desk.give_back_memory();
            desk.sleep();
            last_frame = desk.now();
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
            last_frame = desk.now();
            continue;
        }

        // 1. Where it wants to be
        let screen = desk.screen();
        let primary = desk.primary();
        let home = (
            (primary.x + primary.w - dim - 24) as f32,
            (primary.y + primary.h - dim - 68) as f32,
        );
        let target = shown.target.filter(|_| active);
        let goal = match target {
            Some((tx, ty)) => {
                let from = if orb.is_visible() {
                    (place.x, place.y)
                } else {
                    home
                };
                compute_standoff_goal(tx, ty, from.0 + half, from.1 + half, screen, dim)
            }
            None => {
                let (x, y) = evade((home.0 + half, home.1 + half), desk.pointer());
                let (left, top) = (screen.x as f32, screen.y as f32);
                (
                    (x - half).clamp(left, left + (screen.w - dim).max(0) as f32),
                    (y - half).clamp(top, top + (screen.h - dim).max(0) as f32),
                )
            }
        };
        let dt = (now.saturating_sub(last_frame) as f32 / 1_000.0).clamp(0.004, 0.25);
        last_frame = now;
        if !orb.is_visible() {
            // Appears a little before its goal and glides in.
            let (dx, dy) = (home.0 - goal.0, home.1 - goal.1);
            let len = dx.hypot(dy).max(1.0);
            let lead = if calm { 0.0 } else { len.min(92.0) / len };
            place = Motion {
                x: goal.0 + dx * lead,
                y: goal.1 + dy * lead,
                ..Motion::default()
            };
        }
        if calm {
            (place.x, place.y) = goal;
        } else {
            let stiffness = if target.is_some() { 0.22 } else { 0.13 };
            place.glide(goal, stiffness, dt * 60.0);
        }

        // 2. How it looks
        let presence = match (chosen, active) {
            (None, _) => 0.0,
            (_, true) => 1.0,
            (_, false) => 0.55,
        };
        let fade_out = if retired { 1_000.0 / RETIRE_MS } else { 2.5 };
        visibility = if presence > visibility {
            (visibility + dt * 7.0).min(presence)
        } else {
            (visibility - dt * fade_out).max(presence)
        };
        let state = if active { shown.orb() } else { OrbState::Idle };
        // At rest nothing turns: a still picture does not have to be drawn again.
        let turn = if active { dt * pace } else { 0.0 };
        phase += turn;
        let centre = (place.x + half, place.y + half);
        let middle = (
            (primary.x + primary.w / 2) as f32,
            (primary.y + primary.h / 2) as f32,
        );
        let said = &shown.embodied;
        let moment = Moment {
            posture: said.posture,
            gesture: said.gesture,
            gesture_age: now.saturating_sub(shown.gesture_at),
            towards: direction(centre, target.map_or(middle, |t| (t.0 as f32, t.1 as f32))),
        };
        let (mut aside, changing) = life.step(&moment, dt, turn * state.spin());
        let still = matches!(state, OrbState::Waiting | OrbState::Queued);
        let pose = life.pose();
        let effort = if !active || calm || still {
            0.0
        } else if now.saturating_sub(shown.pulse) < 550 {
            1.0
        } else {
            0.72 + 0.18 * (phase * 3.0).sin().abs() + 0.10 * pose.energy
        };
        work += (effort - work) * (dt * 10.0).min(1.0);
        if !active && work < 0.01 {
            work = 0.0;
        }
        if calm || target.is_some() {
            // It points at something, and has to do it from where it is.
            aside = (0.0, 0.0);
        } else if active {
            aside.1 += (phase * 0.9).sin() * 3.5;
        }
        if let Some(label) = &mut label {
            if label.goes_right((place.x, place.y), screen) {
                aside.0 = aside.0.min(LABEL_ROOM);
            } else {
                aside.0 = aside.0.max(-LABEL_ROOM);
            }
        }
        let at = (
            (place.x + aside.0).round() as i32,
            (place.y + aside.1).round() as i32,
        );
        let reach = target.map_or((0.0, 0.0), |(tx, ty)| {
            compute_target_reach(place.x, place.y, tx, ty, dim)
        });
        let age = now.saturating_sub(shown.gesture_at);
        let lasts = said.gesture.lasts_ms();
        let beat = match said.gesture {
            Gesture::Pulse | Gesture::Spark => compute_impact_envelope(now, shown.gesture_at),
            _ => 0.0,
        };
        let params = OrbRenderParams {
            state,
            phase,
            turned: life.turned,
            vel_x: place.vx,
            vel_y: place.vy,
            visibility,
            work_energy: work,
            reach_x: reach.0,
            reach_y: reach.1,
            impact_pulse: compute_impact_envelope(now, shown.impact).max(beat),
            progress: shown
                .progress
                .filter(|_| active)
                .map(|(done, total)| done as f32 / total.max(1) as f32),
            pose,
            spark: if said.gesture == Gesture::Spark && age < lasts {
                age as f32 / lasts as f32
            } else {
                0.0
            },
            order: PixelOrder::BgraPremul,
            ..OrbRenderParams::default()
        };

        // 3. On the screen, if there is anything new
        if drawn != Some((params, at)) || !orb.is_visible() {
            if drawn.is_none_or(|(before, _)| before != params)
                && let Ok(frame) = <&mut [u8; ORB_BUF_BYTES]>::try_from(orb.pixels())
            {
                render_orb_frame(frame, &params);
            }
            orb.present(at.0, at.1, 1.0);
            drawn = Some((params, at));
        }
        if let Some(label) = &mut label {
            // Resting, the Orb is enough. Quick calls do not deserve a flash of text either.
            let has_words = !shown.label.is_empty() || shown.whisper(now).is_some();
            let settled =
                has_words && (shown.in_flight == 0 || now.saturating_sub(shown.started) > 120);
            if active && settled {
                let words = caption(&shown, &sessions, now);
                label.show(&shown, words, (place.x, place.y), visibility, screen);
            } else if !active {
                label.hide();
            }
        }

        // Smooth while it works, slow while it rests. Any news wakes it at once.
        let busy = active || changing || retired || visibility != presence || !place.is_at(goal);
        let frame = match (busy, calm) {
            (true, false) => FRAME_MS,
            (true, true) => CALM_FRAME_MS,
            (false, _) => REST_FRAME_MS,
        };
        let spent = desk.now().saturating_sub(now) as u32;
        desk.wait(frame.saturating_sub(spent).max(1), !active);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use super::*;
    use crate::embodied::Embodied;
    use crate::orb_state::Session;

    #[derive(Debug, Clone, Default)]
    struct Window {
        at: (i32, i32),
        alpha: f32,
        visible: bool,
        pixels: Vec<u8>,
        /// Times that it was shown again.
        presented: u32,
    }

    struct Paper {
        size: (i32, i32),
        window: Rc<RefCell<Window>>,
        pixels: Vec<u8>,
    }

    impl Paper {
        fn new((width, height): (i32, i32)) -> Self {
            Self {
                size: (width, height),
                window: Rc::default(),
                pixels: vec![0; (width * height * 4) as usize],
            }
        }
    }

    impl Canvas for Paper {
        fn size(&self) -> (i32, i32) {
            self.size
        }
        fn is_visible(&self) -> bool {
            self.window.borrow().visible
        }
        fn pixels(&mut self) -> &mut [u8] {
            &mut self.pixels
        }
        fn present(&mut self, x: i32, y: i32, alpha: f32) {
            let mut w = self.window.borrow_mut();
            (w.at, w.alpha, w.visible) = ((x, y), alpha, true);
            w.pixels.clone_from(&self.pixels);
            w.presented += 1;
        }
        fn hide(&mut self) {
            self.window.borrow_mut().visible = false;
        }
    }

    impl TextCanvas for Paper {
        type Canvas = Self;
        fn canvas(&mut self) -> &mut Self {
            self
        }
        fn measure(&mut self, line: Line, text: &str) -> f32 {
            text.chars().count() as f32 * line.size() * 0.7
        }
        fn write(&mut self, _: Line, _: i32, _: i32, _: &str) {}
    }

    /// Gets the time and the pointer, which it may move.
    type EachFrame<'a> = dyn FnMut(u64, &mut Option<(i32, i32)>) + 'a;

    /// What the screenshot of an X server needs: nobody sees it for a moment, and then it is back.
    #[test]
    fn hidden_for_a_picture_at_rest_it_comes_back_though_nothing_changed() {
        let board = new_board();
        let session = enter(board, 10);
        let call = session.begin(OrbState::Reading, None);
        session.finish(call, OrbState::Done, "Listo", 0);
        let shutdown = AtomicBool::new(false);
        let (orb, label) = papers();
        let window = Rc::clone(&orb.window);
        let start = now_ms();
        let hidden = Cell::new(false);
        let mut back = false;
        let mut desk = Fake::new(board, |now, _| {
            let t = now.saturating_sub(start);
            if !hidden.get() && t > 3_000 {
                assert!(window.borrow().visible);
                window.borrow_mut().visible = false;
                hidden.set(true);
            } else if hidden.get() && window.borrow().visible {
                back = true;
                shutdown.store(true, Ordering::Release);
            }
        });
        desk.asleep = Box::new(|| shutdown.store(true, Ordering::Release));
        run(&mut desk, orb, Some(label), 0, &shutdown);
        drop(desk);
        assert!(back);
    }

    /// A desktop without a screen, where time passes only while the loop waits.
    struct Fake<'a> {
        board: &'static Board,
        clock: Cell<u64>,
        pointer: Option<(i32, i32)>,
        waits: Vec<(u32, bool)>,
        sleeps: u32,
        given_back: u32,
        each_frame: Box<EachFrame<'a>>,
        asleep: Box<dyn FnMut() + 'a>,
    }

    impl<'a> Fake<'a> {
        fn new(
            board: &'static Board,
            each_frame: impl FnMut(u64, &mut Option<(i32, i32)>) + 'a,
        ) -> Self {
            Self {
                board,
                clock: Cell::new(now_ms()),
                pointer: None,
                waits: Vec::new(),
                sleeps: 0,
                given_back: 0,
                each_frame: Box::new(each_frame),
                asleep: Box::new(|| panic!("it had something to show")),
            }
        }
    }

    impl Desk for Fake<'_> {
        fn board(&self) -> &'static Board {
            self.board
        }
        fn drop_dead_sessions(&self) {}
        fn screen(&self) -> VirtualScreen {
            VirtualScreen {
                x: 0,
                y: 0,
                w: 1920,
                h: 1080,
            }
        }
        fn primary(&self) -> VirtualScreen {
            self.screen()
        }
        fn pointer(&self) -> Option<(i32, i32)> {
            self.pointer
        }
        fn wants_calm(&self) -> bool {
            false
        }
        fn begin_frame(&mut self) -> bool {
            true
        }
        fn sleep(&mut self) {
            self.sleeps += 1;
            (self.asleep)();
        }
        fn wait(&mut self, ms: u32, for_news: bool) {
            self.waits.push((ms, for_news));
            (self.each_frame)(self.clock.get(), &mut self.pointer);
            self.clock.set(self.clock.get() + u64::from(ms));
        }
        fn give_back_memory(&mut self) {
            self.given_back += 1;
        }
        fn now(&self) -> u64 {
            self.clock.get()
        }
    }

    fn new_board() -> &'static Board {
        let board: &'static Board = Box::leak(Box::default());
        assert_eq!(board.join(1), Some(0));
        board
    }

    fn enter(board: &'static Board, pid: u32) -> Session {
        Session::new(board.claim(pid, |_| true).expect("a free slot"))
    }

    fn papers() -> (Paper, Label<Paper>) {
        let dim = ORB_DIM as i32;
        (
            Paper::new((dim, dim)),
            Label::new(Paper::new(label_size(1.0)), 1.0),
        )
    }

    #[test]
    fn it_slows_down_at_rest_without_drawing_and_stops_with_nothing_to_show() {
        let board = new_board();
        let session = enter(board, 10);
        let call = session.begin(OrbState::Reading, None);
        let shutdown = AtomicBool::new(false);
        let (orb, label) = papers();
        let window = Rc::clone(&orb.window);
        let start = now_ms();
        let mut done = false;
        let mut presented = Vec::new();
        let mut desk = Fake::new(board, |now, _| {
            presented.push((now.saturating_sub(start), window.borrow().presented));
            if now.saturating_sub(start) > 1_000 && !done {
                done = true;
                session.finish(call, OrbState::Done, "Listo", 0);
            }
        });
        desk.asleep = Box::new(|| shutdown.store(true, Ordering::Release));
        run(&mut desk, orb, Some(label), 0, &shutdown);
        let (waits, sleeps, given) = (
            std::mem::take(&mut desk.waits),
            desk.sleeps,
            desk.given_back,
        );
        drop(desk);
        let count = |ms: u32| waits.iter().filter(|w| w.0 == ms).count();
        assert!(count(FRAME_MS) >= 33, "30 a second while it works");
        let rest = count(REST_FRAME_MS);
        assert!((25..=40).contains(&rest), "9 s at four a second: {rest}");
        assert_eq!((sleeps, given), (1, 1), "and then no frames at all");
        assert!(!window.borrow().visible);
        let at = |ms: u64| presented.iter().find(|(t, _)| *t >= ms).expect("a frame").1;
        assert_eq!(at(5_000), at(8_000), "a still picture is not drawn again");
    }

    #[test]
    fn a_newer_binary_makes_it_fade_and_leave_within_250_ms() {
        let board = new_board();
        enter(board, 10).begin(OrbState::Compiling, None);
        let shutdown = AtomicBool::new(false);
        let (orb, label) = papers();
        let window = Rc::clone(&orb.window);
        let start = now_ms();
        let left_at = Cell::new(0);
        let mut lights = Vec::new();
        let mut desk = Fake::new(board, |now, _| {
            if now.saturating_sub(start) > 1_000 {
                if left_at.get() == 0 {
                    left_at.set(now);
                    assert_eq!(board.join(2), Some(1));
                }
                let w = window.borrow();
                lights.push(w.pixels.iter().map(|b| u64::from(*b)).sum::<u64>());
            }
        });
        run(&mut desk, orb, Some(label), 0, &shutdown);
        let took = desk.now() - left_at.get();
        drop(desk);
        assert!(!window.borrow().visible);
        assert!(took < 250, "{took} ms");
        assert!(
            lights.len() > 3 && lights.is_sorted_by(|a, b| a >= b),
            "{lights:?}"
        );
        assert!(!shutdown.load(Ordering::Acquire), "the server goes on");
    }

    #[test]
    fn gestures_move_the_figure_calmly_and_leave_the_words_where_they_are() {
        let board = new_board();
        let session = enter(board, 10);
        session.begin(OrbState::CodeAst, None);
        session.report(&exo_core::task::TaskEvent {
            phase: exo_core::task::Phase::Edit,
            label: "Editando".to_string(),
            progress: None,
        });
        let said = [
            "divergent:recoil:Busco otra idea",
            "harmonized:orbit:De acuerdo",
            "eureka:pulse:Más rápido",
        ];
        let shutdown = AtomicBool::new(false);
        let (orb, label) = papers();
        let window = Rc::clone(&orb.window);
        let words = Rc::clone(&label.text.window);
        let start = now_ms();
        let mut next = 0;
        let mut places: Vec<((i32, i32), (i32, i32))> = Vec::new();
        let mut desk = Fake::new(board, |now, _| {
            let t = now.saturating_sub(start);
            if next < said.len() && t > 1_500 + next as u64 * 3_100 {
                session.embody(&Embodied::parse(said[next]).expect("orb"), now);
                next += 1;
            }
            if t > 1_400 {
                places.push((window.borrow().at, words.borrow().at));
            }
            if t > 10_900 {
                shutdown.store(true, Ordering::Release);
            }
        });
        run(&mut desk, orb, Some(label), 0, &shutdown);
        drop(desk);
        let far = |a: (i32, i32), b: (i32, i32)| f64::from(a.0 - b.0).hypot(f64::from(a.1 - b.1));
        let (home, text) = places[0];
        for pair in places.windows(2) {
            assert!(far(pair[0].0, pair[1].0) < 8.0, "a jump: {pair:?}");
        }
        assert!(places.iter().all(|(_, words)| far(*words, text) <= 1.5));
        let farthest = places.iter().map(|(at, _)| far(*at, home));
        let farthest = farthest.fold(0.0, f64::max);
        assert!((12.0..40.0).contains(&farthest), "{farthest}");
    }

    #[test]
    fn it_gets_out_from_under_the_pointer_and_comes_back() {
        let board = new_board();
        let session = enter(board, 10);
        session.begin(OrbState::Compiling, None);
        let shutdown = AtomicBool::new(false);
        let (orb, label) = papers();
        let window = Rc::clone(&orb.window);
        let start = now_ms();
        let mut seen = Vec::new();
        let mut desk = Fake::new(board, |now, pointer| {
            let t = now.saturating_sub(start);
            // The middle of its place at the corner.
            *pointer = (1_500..3_500).contains(&t).then_some((1_824, 940));
            seen.push((t, window.borrow().at));
            if t > 5_500 {
                shutdown.store(true, Ordering::Release);
            }
        });
        run(&mut desk, orb, Some(label), 0, &shutdown);
        drop(desk);
        let from_pointer = |ms: u64| {
            let (_, at) = seen.iter().find(|(t, _)| *t >= ms).expect("a frame");
            f64::from(at.0 + 72 - 1_824).hypot(f64::from(at.1 + 72 - 940))
        };
        assert!(from_pointer(1_400) < 10.0);
        assert!(from_pointer(3_400) > 100.0, "{}", from_pointer(3_400));
        assert!(from_pointer(5_400) < 10.0);
    }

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
