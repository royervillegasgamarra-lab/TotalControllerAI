//! What the Orb has to show, independent of how it is drawn.
//!
//! Every engine process owns one [`Slot`] in a small block of memory shared by the sessions of the
//! same user. Each one writes what it is doing in its own slot; the process that draws the Orb
//! reads them all, so several sessions share a single Orb and nobody ever waits for it.

use std::cell::Cell;
use std::sync::atomic::{AtomicI32, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use exo_core::task::{Phase, TaskEvent};

use crate::overlay_sdf::OrbState;

pub const MAX_SESSIONS: usize = 16;
const LABEL_UNITS: usize = 64;
/// After the last call the Orb stays, dimmed: the next call of a turn usually comes in seconds.
pub const REST_MS: u64 = 9_000;
/// Shortest time a session keeps the Orb before an equally important one takes it.
const DWELL_MS: u64 = 1_500;

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Look of the Orb for each phase of the work.
pub fn state_of(phase: Phase) -> OrbState {
    match phase {
        Phase::Orient => OrbState::Thinking,
        Phase::Read => OrbState::Reading,
        Phase::Edit => OrbState::CodeAst,
        Phase::Compile => OrbState::Compiling,
        Phase::Test => OrbState::Testing,
        Phase::Execute => OrbState::Executing,
        Phase::Desktop => OrbState::DesktopAct,
        Phase::Browser => OrbState::BrowserCdp,
        Phase::Blender => OrbState::Sculpt3D,
        Phase::Evolve => OrbState::SelfEvolve,
        Phase::Waiting => OrbState::Waiting,
    }
}

/// All zeroes is a valid, free slot: that is how the system hands out shared memory.
#[repr(C)]
#[derive(Default)]
pub struct Slot {
    pub pid: AtomicU32,
    state: AtomicU32,
    in_flight: AtomicU32,
    has_target: AtomicU32,
    target_x: AtomicI32,
    target_y: AtomicI32,
    done: AtomicU32,
    total: AtomicU32,
    /// Odd while the label is being written.
    label_seq: AtomicU32,
    label_len: AtomicU32,
    hold_until: AtomicU64,
    pulse: AtomicU64,
    impact: AtomicU64,
    updated: AtomicU64,
    started: AtomicU64,
    label: [AtomicU16; 32],
    label_rest: [AtomicU16; 32],
}

/// A consistent copy of a slot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub state: u8,
    pub in_flight: u32,
    pub target: Option<(i32, i32)>,
    pub progress: Option<(u32, u32)>,
    pub label: String,
    pub hold_until: u64,
    pub pulse: u64,
    pub impact: u64,
    pub updated: u64,
    pub started: u64,
}

impl Snapshot {
    pub fn orb(&self) -> OrbState {
        OrbState::from_u8(self.state)
    }

    pub fn is_active(&self, now: u64) -> bool {
        self.in_flight > 0 || self.hold_until > now
    }

    pub fn is_resting(&self, now: u64) -> bool {
        !self.is_active(now) && self.updated > 0 && now.saturating_sub(self.updated) < REST_MS
    }

    fn urgency(&self, now: u64) -> u8 {
        if !self.is_active(now) {
            return u8::from(self.is_resting(now));
        }
        match self.orb() {
            OrbState::Waiting => 6,
            OrbState::Alert => 5,
            _ if self.target.is_some() => 4,
            _ if self.in_flight > 0 => 3,
            _ => 2,
        }
    }
}

impl Slot {
    fn units(&self) -> impl Iterator<Item = &AtomicU16> {
        self.label.iter().chain(&self.label_rest)
    }

    fn set_label(&self, text: &str) {
        self.label_seq.fetch_add(1, Ordering::AcqRel);
        let mut len = 0;
        // Whole characters only: half a surrogate pair is not text.
        for c in text.chars() {
            let mut units = [0u16; 2];
            let encoded = c.encode_utf16(&mut units);
            if len as usize + encoded.len() > LABEL_UNITS {
                break;
            }
            for unit in encoded {
                if let Some(cell) = self.units().nth(len as usize) {
                    cell.store(*unit, Ordering::Release);
                }
                len += 1;
            }
        }
        self.label_len.store(len, Ordering::Release);
        self.label_seq.fetch_add(1, Ordering::AcqRel);
    }

    fn label(&self) -> String {
        for _ in 0..8 {
            let before = self.label_seq.load(Ordering::Acquire);
            let len = (self.label_len.load(Ordering::Acquire) as usize).min(LABEL_UNITS);
            let units: Vec<u16> = self
                .units()
                .take(len)
                .map(|u| u.load(Ordering::Acquire))
                .collect();
            if before.is_multiple_of(2) && self.label_seq.load(Ordering::Acquire) == before {
                return String::from_utf16_lossy(&units);
            }
            std::hint::spin_loop();
        }
        String::new()
    }

    pub fn snapshot(&self) -> Snapshot {
        let (done, total) = (
            self.done.load(Ordering::Acquire),
            self.total.load(Ordering::Acquire),
        );
        Snapshot {
            state: self.state.load(Ordering::Acquire) as u8,
            in_flight: self.in_flight.load(Ordering::Acquire),
            target: (self.has_target.load(Ordering::Acquire) != 0).then(|| {
                (
                    self.target_x.load(Ordering::Acquire),
                    self.target_y.load(Ordering::Acquire),
                )
            }),
            progress: (total > 0).then_some((done.min(total), total)),
            label: self.label(),
            hold_until: self.hold_until.load(Ordering::Acquire),
            pulse: self.pulse.load(Ordering::Acquire),
            impact: self.impact.load(Ordering::Acquire),
            updated: self.updated.load(Ordering::Acquire),
            started: self.started.load(Ordering::Acquire),
        }
    }

    pub fn clear(&self) {
        self.in_flight.store(0, Ordering::Release);
        self.hold_until.store(0, Ordering::Release);
        self.updated.store(0, Ordering::Release);
        self.has_target.store(0, Ordering::Release);
        self.total.store(0, Ordering::Release);
        self.state.store(OrbState::Idle as u32, Ordering::Release);
        self.set_label("");
    }

    fn set_target(&self, target: Option<(i32, i32)>) {
        if let Some((x, y)) = target {
            self.target_x.store(x, Ordering::Release);
            self.target_y.store(y, Ordering::Release);
        }
        self.has_target
            .store(u32::from(target.is_some()), Ordering::Release);
    }
}

/// Which session the Orb shows. It changes hands for something more urgent, or when the current
/// one has had its time.
pub fn choose(
    sessions: &[Snapshot],
    now: u64,
    current: Option<usize>,
    since: u64,
) -> Option<usize> {
    let best = (0..sessions.len())
        .max_by_key(|&i| (sessions[i].urgency(now), sessions[i].updated))
        .filter(|&i| sessions[i].urgency(now) > 0)?;
    match current.filter(|&i| i < sessions.len()) {
        Some(i)
            if sessions[i].urgency(now) == sessions[best].urgency(now)
                && now.saturating_sub(since) < DWELL_MS =>
        {
            Some(i)
        }
        _ => Some(best),
    }
}

/// One call in progress in this process.
struct Call {
    id: u64,
    state: OrbState,
    label: String,
    progress: Option<(u32, u32)>,
    target: Option<(i32, i32)>,
    started: u64,
    updated: u64,
}

thread_local! {
    static THIS_CALL: Cell<u64> = const { Cell::new(0) };
}

/// The calls of this process and the slot they are written to.
pub struct Session {
    slot: &'static Slot,
    calls: Mutex<Vec<Call>>,
    next_id: AtomicU64,
}

impl Session {
    pub fn new(slot: &'static Slot) -> Self {
        Self {
            slot,
            calls: Mutex::default(),
            next_id: AtomicU64::new(1),
        }
    }

    fn calls(&self) -> MutexGuard<'_, Vec<Call>> {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn in_flight(&self) -> u32 {
        self.calls().len() as u32
    }

    pub fn begin(&self, state: OrbState, target: Option<(i32, i32)>) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let now = now_ms();
        let mut calls = self.calls();
        calls.push(Call {
            id,
            state,
            label: String::new(),
            progress: None,
            target,
            started: now,
            updated: now,
        });
        THIS_CALL.with(|c| c.set(id));
        self.publish(&calls);
        self.slot.pulse.store(now, Ordering::Release);
        id
    }

    /// Changes the call of this thread. `false` when the thread is not running one.
    fn with_call(&self, change: impl FnOnce(&mut Call)) -> bool {
        let id = THIS_CALL.with(Cell::get);
        let mut calls = self.calls();
        let Some(call) = calls.iter_mut().find(|c| c.id == id) else {
            return false;
        };
        change(call);
        call.updated = now_ms();
        self.publish(&calls);
        true
    }

    pub fn report(&self, event: &TaskEvent) {
        let state = state_of(event.phase);
        let mut stepped = false;
        let ours = self.with_call(|call| {
            stepped = call.state != state;
            call.state = state;
            call.label.clone_from(&event.label);
            call.progress = event.progress;
        });
        if ours {
            let now = now_ms();
            self.slot.pulse.store(now, Ordering::Release);
            if stepped {
                self.slot.impact.store(now, Ordering::Release);
            }
        }
    }

    /// A visible moment of the work: a click, a glide, a control reached.
    pub fn pulse(&self, state: OrbState, target: Option<(i32, i32)>, impact: bool, hold: u64) {
        let now = now_ms();
        self.slot.pulse.store(now, Ordering::Release);
        if impact {
            self.slot.impact.store(now, Ordering::Release);
        }
        let ours = self.with_call(|call| {
            call.state = state;
            if target.is_some() {
                call.target = target;
            }
        });
        if !ours || state == OrbState::Alert {
            // Outside a call, or an alert that must be seen even if the call goes on.
            self.slot.state.store(state as u32, Ordering::Release);
            if target.is_some() {
                self.slot.set_target(target);
            }
            self.slot.updated.store(now, Ordering::Release);
            self.slot.hold_until.fetch_max(now + hold, Ordering::AcqRel);
        }
    }

    pub fn finish(&self, id: u64, outcome: OrbState, label: &str, hold: u64) {
        let now = now_ms();
        let mut calls = self.calls();
        let Some(at) = calls.iter().position(|c| c.id == id) else {
            return;
        };
        let call = calls.remove(at);
        self.slot.impact.store(now, Ordering::Release);
        let last = calls.is_empty();
        if last || outcome == OrbState::Alert {
            let shown = if outcome == OrbState::Idle {
                call.state
            } else {
                outcome
            };
            self.slot
                .in_flight
                .store(calls.len() as u32, Ordering::Release);
            self.slot.state.store(shown as u32, Ordering::Release);
            self.slot.started.store(call.started, Ordering::Release);
            self.slot.total.store(0, Ordering::Release);
            self.slot.set_target(call.target);
            self.slot
                .set_label(if label.is_empty() { &call.label } else { label });
            self.slot.hold_until.store(now + hold, Ordering::Release);
            self.slot.updated.store(now, Ordering::Release);
        } else {
            self.publish(&calls);
        }
    }

    /// Writes the most recent call to the slot.
    fn publish(&self, calls: &[Call]) {
        let Some(call) = calls.iter().max_by_key(|c| (c.updated, c.id)) else {
            return;
        };
        let slot = self.slot;
        let (done, total) = call.progress.unwrap_or((0, 0));
        slot.state.store(call.state as u32, Ordering::Release);
        slot.done.store(done, Ordering::Release);
        slot.total.store(total, Ordering::Release);
        slot.set_target(call.target);
        slot.started.store(call.started, Ordering::Release);
        slot.set_label(&call.label);
        slot.updated.store(call.updated, Ordering::Release);
        slot.in_flight.store(calls.len() as u32, Ordering::Release);
    }

    pub fn close(&self) {
        self.calls().clear();
        self.slot.clear();
        self.slot.pid.store(0, Ordering::Release);
    }
}

/// A slot that only this process sees.
pub fn private_slot() -> &'static Slot {
    static SLOT: OnceLock<Slot> = OnceLock::new();
    SLOT.get_or_init(Slot::default)
}

/// `Compilación · 12 s · 2 tareas`.
pub fn subtitle(shown: &Snapshot, sessions: &[Snapshot], now: u64) -> String {
    let what = match shown.orb() {
        OrbState::Idle => "TotalControllerAI",
        OrbState::Thinking => "Contexto",
        OrbState::Reading => "Lectura",
        OrbState::CodeAst => "Edición",
        OrbState::Compiling => "Compilación",
        OrbState::Testing => "Pruebas",
        OrbState::Executing => "Comando",
        OrbState::DesktopAct => "Escritorio",
        OrbState::BrowserCdp => "Navegador",
        OrbState::Sculpt3D => "Blender",
        OrbState::SelfEvolve => "Evolución",
        OrbState::Alert => "Atención",
        OrbState::Waiting => "Necesito tu permiso",
        OrbState::Done => "Terminado",
    };
    let mut parts = vec![what.to_string()];
    let end = if shown.in_flight > 0 {
        now
    } else {
        shown.updated
    };
    let secs = end.saturating_sub(shown.started) / 1_000;
    if shown.started > 0 && secs >= 1 {
        parts.push(if secs < 60 {
            format!("{secs} s")
        } else {
            format!("{} min {} s", secs / 60, secs % 60)
        });
    }
    let calls: u32 = sessions.iter().map(|s| s.in_flight).sum();
    if calls > 1 {
        parts.push(format!("{calls} tareas"));
    }
    let active = sessions.iter().filter(|s| s.in_flight > 0).count();
    if active > 1 {
        parts.push(format!("{active} sesiones"));
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> Session {
        Session::new(Box::leak(Box::default()))
    }

    fn event(phase: Phase, label: &str, progress: Option<(u32, u32)>) -> TaskEvent {
        TaskEvent {
            phase,
            label: label.to_string(),
            progress,
        }
    }

    #[test]
    fn a_call_is_followed_from_start_to_result() {
        let s = session();
        let id = s.begin(OrbState::Compiling, None);
        s.report(&event(Phase::Test, "Tests 18/41", Some((18, 41))));
        let seen = s.slot.snapshot();
        assert_eq!(seen.orb(), OrbState::Testing);
        assert_eq!(
            (seen.label.as_str(), seen.progress),
            ("Tests 18/41", Some((18, 41)))
        );
        assert!(seen.is_active(now_ms()) && seen.impact > 0);
        s.finish(id, OrbState::Alert, "2 errores", 500);
        let seen = s.slot.snapshot();
        assert_eq!(
            (seen.orb(), seen.label.as_str(), seen.in_flight),
            (OrbState::Alert, "2 errores", 0)
        );
        let later = now_ms() + 600;
        assert!(!seen.is_active(later) && seen.is_resting(later));
        assert!(!seen.is_resting(later + REST_MS));
    }

    #[test]
    fn parallel_calls_do_not_steal_each_other_s_label() {
        let s = session();
        let slow = s.begin(OrbState::Compiling, None);
        s.report(&event(Phase::Compile, "Compilando x", None));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let quick = s.begin(OrbState::Reading, None);
                std::thread::sleep(std::time::Duration::from_millis(5));
                s.report(&event(Phase::Read, "Leyendo y", None));
                assert_eq!(s.slot.snapshot().label, "Leyendo y");
                assert_eq!(s.slot.snapshot().in_flight, 2);
                s.finish(quick, OrbState::Idle, "", 100);
            });
        });
        let seen = s.slot.snapshot();
        assert_eq!((seen.label.as_str(), seen.in_flight), ("Compilando x", 1));
        s.finish(slow, OrbState::Done, "Listo", 100);
        assert_eq!(s.in_flight(), 0);
    }

    #[test]
    fn the_orb_goes_to_the_most_urgent_session_without_flickering() {
        let now = 100_000;
        let at = |state: OrbState, in_flight: u32, updated: u64| Snapshot {
            state: state as u8,
            in_flight,
            updated,
            hold_until: if in_flight == 0 { now + 500 } else { 0 },
            ..Snapshot::default()
        };
        let busy = at(OrbState::Compiling, 1, now - 900);
        let newer = at(OrbState::Reading, 1, now - 10);
        let alert = at(OrbState::Alert, 0, now - 2_000);
        let idle = Snapshot::default();
        assert_eq!(choose(std::slice::from_ref(&idle), now, None, 0), None);
        let two = [idle.clone(), busy.clone(), newer.clone()];
        assert_eq!(choose(&two, now, None, 0), Some(2));
        assert_eq!(
            choose(&two, now, Some(1), now - 100),
            Some(1),
            "keeps its time"
        );
        assert_eq!(choose(&two, now, Some(1), now - DWELL_MS), Some(2));
        assert_eq!(choose(&[busy, newer, alert], now, Some(0), now), Some(2));
    }

    #[test]
    fn long_labels_are_cut_between_characters() {
        let slot = Slot::default();
        slot.set_label(&"🧿".repeat(50));
        assert_eq!(slot.label(), "🧿".repeat(32));
        slot.set_label("ñ á");
        assert_eq!(slot.label(), "ñ á");
    }

    #[test]
    fn subtitle_tells_time_tasks_and_sessions() {
        let one = Snapshot {
            state: OrbState::Compiling as u8,
            in_flight: 2,
            started: 1_000,
            ..Snapshot::default()
        };
        let two = Snapshot {
            in_flight: 1,
            ..Snapshot::default()
        };
        assert_eq!(
            subtitle(&one, &[one.clone(), two], 76_000),
            "Compilación · 1 min 15 s · 3 tareas · 2 sesiones"
        );
    }
}
