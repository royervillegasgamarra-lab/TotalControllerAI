//! How the AI shows what it feels about the work: a posture, a gesture and a few words, given by
//! itself in one short text that goes with any call (`"eureka:pulse:Física 4x más rápida"`).
//!
//! The figure never changes: it is always the same sphere with its two rings, so it is always the
//! same one. What changes is its stance, and it is told calmly: nothing jumps ([`EASE_MS`]), a
//! gesture is not repeated before [`GESTURE_COOLDOWN_MS`], and all the colours come from one small
//! set.

use std::f32::consts::{PI, TAU};

/// Shortest time from one look to the next.
pub const EASE_MS: f32 = 350.0;
pub const GESTURE_COOLDOWN_MS: u64 = 3_000;
/// The words stay for as long as it takes to look at the Orb and read them.
pub const WHISPER_MS: u64 = 12_000;
/// Bytes of the words in the shared memory.
pub const WHISPER_BYTES: usize = 32;

#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Posture {
    /// Nothing was said: the Orb looks as its work does.
    #[default]
    Plain = 0,
    Focused = 1,
    Divergent = 2,
    Skeptical = 3,
    Eureka = 4,
    Speculating = 5,
    Warning = 6,
    Harmonized = 7,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Gesture {
    #[default]
    None = 0,
    /// A beat towards what it is doing.
    Pulse = 1,
    Orbit = 2,
    Recoil = 3,
    Spark = 4,
}

/// The stance of a posture. Everything here goes from one value to the next little by little.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pose {
    pub colour: [f32; 3],
    /// How much of that colour is seen.
    pub tint: f32,
    /// Pixels towards what it is doing, or away from it.
    pub lean: f32,
    /// Speed at which it turns: 1 is its own, and below 0 it turns the other way.
    pub speed: f32,
    /// Angle between its two rings: one closed over the other, or wide open.
    pub open: f32,
    pub size: f32,
    /// How alive it is, from 0 to 1.
    pub energy: f32,
}

/// Rings at a right angle: the figure as it is when nothing is said.
const PLAIN: Pose = Pose {
    colour: [1.0; 3],
    tint: 0.0,
    lean: 0.0,
    speed: 1.0,
    open: 1.0,
    size: 1.0,
    energy: 0.0,
};

impl Posture {
    pub const ALL: [Self; 8] = [
        Self::Plain,
        Self::Focused,
        Self::Divergent,
        Self::Skeptical,
        Self::Eureka,
        Self::Speculating,
        Self::Warning,
        Self::Harmonized,
    ];

    pub fn from_u8(v: u8) -> Self {
        Self::ALL.get(usize::from(v)).copied().unwrap_or_default()
    }

    fn named(word: &str) -> Option<Self> {
        Some(match word {
            "focused" | "focus" | "concentrado" | "enfocado" | "foco" => Self::Focused,
            "divergent" | "divergente" => Self::Divergent,
            "skeptical" | "esceptico" | "duda" | "doubt" => Self::Skeptical,
            "eureka" | "idea" => Self::Eureka,
            "speculating" | "especulando" | "assuming" | "suponiendo" => Self::Speculating,
            "warning" | "alerta" | "aviso" | "cuidado" => Self::Warning,
            "harmonized" | "harmony" | "armonia" | "acuerdo" | "agreed" => Self::Harmonized,
            _ => return None,
        })
    }

    /// The colours are far apart from each other, and all of them can be read on dark.
    pub fn pose(self) -> Pose {
        let of = |colour, lean, speed, open, size, energy| Pose {
            colour,
            tint: 0.62,
            lean,
            speed,
            open,
            size,
            energy,
        };
        match self {
            Self::Plain => PLAIN,
            // Sky: the rings almost closed, like an eye that looks at one thing.
            Self::Focused => of([0.38, 0.70, 0.98], 6.0, 0.8, 0.35, 0.97, 0.35),
            // Violet: open, and turning the other way.
            Self::Divergent => of([0.75, 0.52, 0.99], -8.0, -1.1, 1.30, 1.03, 0.60),
            // Amber: it gets near to look better.
            Self::Skeptical => of([0.98, 0.75, 0.35], 12.0, 0.6, 0.65, 0.98, 0.40),
            // Gold: as big and as quick as it gets.
            Self::Eureka => of([1.00, 0.88, 0.35], 4.0, 1.6, 1.15, 1.08, 0.90),
            // Orange: neither open nor closed yet.
            Self::Speculating => of([0.98, 0.62, 0.22], 0.0, 1.2, 0.85, 1.0, 0.60),
            // Coral: small and away from it.
            Self::Warning => of([0.98, 0.45, 0.42], -12.0, 0.7, 0.50, 0.93, 0.60),
            // Green: at rest, whole.
            Self::Harmonized => of([0.35, 0.86, 0.55], 0.0, 0.7, 1.0, 1.02, 0.30),
        }
    }
}

impl Gesture {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Pulse,
            2 => Self::Orbit,
            3 => Self::Recoil,
            4 => Self::Spark,
            _ => Self::None,
        }
    }

    fn named(word: &str) -> Option<Self> {
        Some(match word {
            "none" | "nada" | "" => Self::None,
            "pulse" | "pulso" => Self::Pulse,
            "orbit" | "orbita" => Self::Orbit,
            "recoil" | "retroceso" => Self::Recoil,
            "spark" | "chispa" | "chispas" => Self::Spark,
            _ => return None,
        })
    }

    pub fn lasts_ms(self) -> u64 {
        match self {
            Self::None => 0,
            Self::Pulse | Self::Recoil | Self::Spark => 900,
            Self::Orbit => 2_200,
        }
    }
}

/// What the AI says of itself at a moment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Embodied {
    pub posture: Posture,
    pub gesture: Gesture,
    pub whisper: String,
}

impl Embodied {
    pub fn new(posture: Posture, gesture: Gesture, whisper: &str) -> Self {
        Self {
            posture,
            gesture,
            whisper: clip(whisper),
        }
    }

    /// `state:gesture:whisper`, in English or Spanish. The last two may be missing, and an
    /// unknown gesture is taken for the beginning of the words. `None` with an unknown state: the
    /// Orb goes on as it was.
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.splitn(3, ':');
        let posture = Posture::named(&plain(parts.next()?))?;
        let (second, third) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
        Some(match Gesture::named(&plain(second)) {
            Some(gesture) => Self::new(posture, gesture, third),
            None => Self::new(posture, Gesture::None, text.split_once(':')?.1),
        })
    }
}

fn plain(word: &str) -> String {
    word.trim()
        .to_lowercase()
        .chars()
        .map(|c| match c {
            'á' => 'a',
            'é' => 'e',
            'í' => 'i',
            'ó' => 'o',
            'ú' => 'u',
            other => other,
        })
        .collect()
}

/// Whole characters that fit, in one line.
fn clip(text: &str) -> String {
    let text: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let text = text.trim();
    text[..text.floor_char_boundary(WHISPER_BYTES)]
        .trim_end()
        .to_string()
}

/// Between 0 and 1 with a soft beginning and end.
fn soft(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// What the movement of a frame depends on.
#[derive(Debug, Clone, Copy, Default)]
pub struct Moment {
    pub posture: Posture,
    pub gesture: Gesture,
    /// Since the gesture began.
    pub gesture_age: u64,
    /// Direction of what it is doing, of length 1.
    pub towards: (f32, f32),
}

/// The Orb between one posture and the next: never at once.
#[derive(Debug, Clone, Copy)]
pub struct Life {
    from: Pose,
    to: Pose,
    t: f32,
    /// What it has turned.
    pub turned: f32,
}

impl Default for Life {
    fn default() -> Self {
        Self {
            from: PLAIN,
            to: PLAIN,
            t: 1.0,
            turned: 0.0,
        }
    }
}

impl Life {
    pub fn pose(&self) -> Pose {
        if self.t >= 1.0 {
            // To the last bit: what stays the same is not drawn again.
            return self.to;
        }
        let k = soft(self.t);
        let mix = |a: f32, b: f32| a + (b - a) * k;
        let (a, b) = (&self.from, &self.to);
        Pose {
            colour: std::array::from_fn(|i| mix(a.colour[i], b.colour[i])),
            tint: mix(a.tint, b.tint),
            lean: mix(a.lean, b.lean),
            speed: mix(a.speed, b.speed),
            open: mix(a.open, b.open),
            size: mix(a.size, b.size),
            energy: mix(a.energy, b.energy),
        }
    }

    /// Goes on for `dt` seconds, and says how far from its place the Orb is drawn and whether it
    /// is still changing. `turn` is what an Orb turns in that time.
    pub fn step(&mut self, m: &Moment, dt: f32, turn: f32) -> ((f32, f32), bool) {
        let mut wanted = m.posture.pose();
        if wanted.tint == 0.0 {
            // The same colour, fading: white in between would be a flash.
            wanted.colour = self.to.colour;
        }
        if wanted != self.to {
            self.from = self.pose();
            if self.from.tint < 0.01 {
                // From nothing, it is the new colour from the beginning.
                self.from.colour = wanted.colour;
            }
            self.to = wanted;
            self.t = 0.0;
        }
        self.t = (self.t + dt * 1_000.0 / EASE_MS).min(1.0);
        let pose = self.pose();
        self.turned += turn * pose.speed;

        let (ux, uy) = m.towards;
        let mut at = (ux * pose.lean, uy * pose.lean);
        let lasts = m.gesture.lasts_ms();
        let acts = m.gesture_age < lasts;
        if acts {
            let u = m.gesture_age as f32 / lasts as f32;
            // Out and back, without a jump at any end.
            let swell = (u * PI).sin();
            let (dx, dy) = match m.gesture {
                Gesture::Pulse => (ux * 16.0 * swell, uy * 16.0 * swell),
                Gesture::Recoil => (ux * -20.0 * swell, uy * -20.0 * swell),
                Gesture::Orbit => {
                    let (sin, cos) = (u * TAU).sin_cos();
                    ((1.0 - cos) * 10.0 * swell, sin * 14.0)
                }
                Gesture::Spark | Gesture::None => (0.0, 0.0),
            };
            at = (at.0 + dx, at.1 + dy);
        }
        (at, acts || self.t < 1.0)
    }
}

/// Where the Orb rests when the pointer of the user is on it: beside it, so that it never covers
/// what is being looked at. All of them are centres.
pub fn evade(place: (f32, f32), pointer: Option<(i32, i32)>) -> (f32, f32) {
    const NEAR: f32 = 120.0;
    let Some((px, py)) = pointer else {
        return place;
    };
    let (dx, dy) = (place.0 - px as f32, place.1 - py as f32);
    let distance = dx.hypot(dy);
    if distance >= NEAR {
        return place;
    }
    let (ux, uy) = if distance < 1.0 {
        (0.0, -1.0)
    } else {
        (dx / distance, dy / distance)
    };
    (px as f32 + ux * NEAR, py as f32 + uy * NEAR)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_short_text_says_state_gesture_and_words() {
        let one = Embodied::parse("eureka:pulse:Física AABB 4x más rápida").expect("orb");
        assert_eq!(
            (one.posture, one.gesture),
            (Posture::Eureka, Gesture::Pulse)
        );
        assert_eq!(one.whisper, "Física AABB 4x más rápida");
        let bare = Embodied::parse(" Escéptico ").expect("orb");
        assert_eq!(bare, Embodied::new(Posture::Skeptical, Gesture::None, ""));
        // Words with a colon of their own, and without a gesture.
        let words = Embodied::parse("focused:ojo: línea 3").expect("orb");
        assert_eq!(
            (words.gesture, words.whisper.as_str()),
            (Gesture::None, "ojo: línea 3")
        );
        assert!(Embodied::parse("furious:pulse:x").is_none());
        let long = Embodied::parse(&format!("warning::{}", "ñ".repeat(40))).expect("orb");
        assert_eq!(long.whisper.len(), WHISPER_BYTES);
        assert_eq!(
            Embodied::new(Posture::Plain, Gesture::None, "a\nb").whisper,
            "a b"
        );
    }

    #[test]
    fn nothing_jumps_and_a_gesture_comes_back_to_its_place() {
        for gesture in [Gesture::Pulse, Gesture::Orbit, Gesture::Recoil] {
            let mut life = Life::default();
            let mut m = Moment {
                posture: Posture::Eureka,
                gesture,
                towards: (-0.6, -0.8),
                ..Moment::default()
            };
            let (mut last, mut before) = (life.pose(), (0.0, 0.0));
            let mut farthest = 0.0_f32;
            for frame in 0..90 {
                m.gesture_age = frame * 30;
                if frame == 20 {
                    m.posture = Posture::Harmonized;
                }
                let (at, _) = life.step(&m, 0.03, 0.05);
                let now = life.pose();
                assert!((now.tint - last.tint).abs() < 0.12, "{last:?} {now:?}");
                assert!((now.open - last.open).abs() < 0.12, "{last:?} {now:?}");
                assert!((now.size - last.size).abs() < 0.03, "{last:?} {now:?}");
                if last.tint > 0.05 {
                    for (a, b) in now.colour.iter().zip(last.colour) {
                        assert!((a - b).abs() < 0.12, "{frame}: {last:?} {now:?}");
                    }
                }
                let step = (at.0 - before.0).hypot(at.1 - before.1);
                assert!(step < 6.0, "{gesture:?} {frame}: {before:?} {at:?}");
                farthest = farthest.max(at.0.hypot(at.1));
                (last, before) = (now, at);
            }
            assert!((12.0..30.0).contains(&farthest), "{gesture:?} {farthest}");
            assert!(before.0.hypot(before.1) < 0.5, "{gesture:?} {before:?}");
            assert!(!life.step(&m, 0.03, 0.05).1, "it rests");
        }
    }

    #[test]
    fn a_posture_takes_350_ms_and_then_stays() {
        let mut life = Life::default();
        let m = Moment {
            posture: Posture::Divergent,
            gesture_age: u64::MAX,
            ..Moment::default()
        };
        let mut spent = 0.0;
        while life.step(&m, 0.01, 0.0).1 {
            spent += 10.0;
        }
        assert!((EASE_MS - 20.0..EASE_MS + 20.0).contains(&spent), "{spent}");
        assert_eq!(life.pose(), Posture::Divergent.pose());
        life.step(&m, 0.01, 1.0);
        assert!(life.turned < -1.0, "the other way");
    }

    #[test]
    fn an_orb_gets_out_from_under_the_pointer() {
        assert_eq!(evade((100.0, 100.0), None), (100.0, 100.0));
        assert_eq!(evade((100.0, 100.0), Some((400, 100))), (100.0, 100.0));
        let (x, y) = evade((100.0, 100.0), Some((90, 100)));
        assert!(
            (x - 210.0).abs() < 0.1 && (y - 100.0).abs() < 0.1,
            "{x} {y}"
        );
        assert!(evade((100.0, 100.0), Some((100, 100))).1 < 0.0);
    }
}
