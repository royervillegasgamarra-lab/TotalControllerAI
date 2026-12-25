//! What the Orb has to show, independent of how it is drawn.
//!
//! Every engine process owns one [`Slot`] in a small block of memory shared by the sessions of the
//! same user. Each one writes what it is doing in its own slot; the process that draws the Orb
//! reads them all, so several sessions share a single Orb and nobody ever waits for it.
//!
//! The block begins with a [`Header`]: a version, so that two programs with another idea of its
//! shape never read each other, and an epoch, so that after an update the old one stops drawing.

use std::cell::Cell;
use std::sync::atomic::{AtomicI32, AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use exo_core::task::{Phase, TaskEvent};

use crate::embodied::{Embodied, GESTURE_COOLDOWN_MS, Gesture, Posture, WHISPER_BYTES, WHISPER_MS};
use crate::overlay_sdf::OrbState;

pub const MAX_SESSIONS: usize = 16;
/// Version of the shared block. It is part of its name, so versions never share memory. To be
/// raised with any change to [`Header`] or [`Slot`].
pub const SHM_ABI_VERSION: u32 = 2;
pub const SHM_MAGIC: u32 = u32::from_le_bytes(*b"TCAO");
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
        Phase::Queued => OrbState::Queued,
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

/// Start of the shared block. All zeroes is a block that nobody has used yet.
#[repr(C)]
#[derive(Default)]
pub struct Header {
    magic: AtomicU32,
    abi: AtomicU32,
    /// Goes up when a newer binary starts. The ones that drew until then stop doing it.
    shutdown_epoch: AtomicU64,
    /// Newest binary that has joined, by the date of its file.
    build: AtomicU64,
    reserved: [AtomicU64; 5],
}

/// The memory shared by the sessions of a user on a desktop.
#[repr(C)]
#[derive(Default)]
pub struct Board {
    pub header: Header,
    pub slots: [Slot; MAX_SESSIONS],
}

impl Board {
    /// Enters with a binary of date `build` and returns the epoch it belongs to. `None` when the
    /// block has another shape: nothing in it can be trusted then.
    pub fn join(&self, build: u64) -> Option<u64> {
        let is = |cell: &AtomicU32, wanted: u32| match cell.compare_exchange(
            0,
            wanted,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => true,
            Err(found) => found == wanted,
        };
        if !is(&self.header.magic, SHM_MAGIC) || !is(&self.header.abi, SHM_ABI_VERSION) {
            return None;
        }
        let before = self.header.build.fetch_max(build, Ordering::AcqRel);
        if before != 0 && before < build {
            self.header.shutdown_epoch.fetch_add(1, Ordering::AcqRel);
        }
        Some(self.epoch())
    }

    pub fn epoch(&self) -> u64 {
        self.header.shutdown_epoch.load(Ordering::Acquire)
    }

    pub fn snapshot(&self) -> Vec<Snapshot> {
        self.slots.iter().map(Slot::snapshot).collect()
    }

    /// Takes a free slot, or that of a process that no longer exists.
    pub fn claim(&self, me: u32, alive: impl Fn(u32) -> bool) -> Option<&Slot> {
        self.slots.iter().find(|slot| {
            let owner = slot.pid.load(Ordering::Acquire);
            let taken = (owner == 0 || !alive(owner))
                && slot
                    .pid
                    .compare_exchange(owner, me, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok();
            if taken {
                slot.clear();
            }
            taken
        })
    }

    pub fn drop_dead_sessions(&self, alive: impl Fn(u32) -> bool) {
        for slot in &self.slots {
            let pid = slot.pid.load(Ordering::Acquire);
            if pid != 0 && !alive(pid) {
                slot.clear();
                let _ = slot
                    .pid
                    .compare_exchange(pid, 0, Ordering::AcqRel, Ordering::Acquire);
            }
        }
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
    /// Odd while any of the texts is being written.
    text_seq: AtomicU32,
    reserved: AtomicU32,
    hold_until: AtomicU64,
    pulse: AtomicU64,
    impact: AtomicU64,
    updated: AtomicU64,
    started: AtomicU64,
    /// UTF-16 filled up with zeroes, like the other texts.
    agent: [AtomicU16; 16],
    task: [AtomicU16; 32],
    label: [AtomicU16; 32],
    label_rest: [AtomicU16; 32],
    /// What the AI says of itself. See [`crate::embodied`].
    posture: AtomicU8,
    gesture: AtomicU8,
    more_reserved: [AtomicU8; 6],
    /// UTF-8 filled up with zeroes.
    whisper: [AtomicU8; WHISPER_BYTES],
    embodied_at: AtomicU64,
    gesture_at: AtomicU64,
}

/// A consistent copy of a slot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub state: u8,
    pub in_flight: u32,
    pub target: Option<(i32, i32)>,
    pub progress: Option<(u32, u32)>,
    pub label: String,
    /// `CLAUDE`, `CODEX`, `GEMINI`, `CURSOR` or what the client calls itself.
    pub agent: String,
    /// File in hand: `auth.rs`.
    pub task: String,
    pub hold_until: u64,
    pub pulse: u64,
    pub impact: u64,
    pub updated: u64,
    pub started: u64,
    pub embodied: Embodied,
    pub embodied_at: u64,
    pub gesture_at: u64,
}

impl Snapshot {
    /// What it whispers, while there is time to read it.
    pub fn whisper(&self, now: u64) -> Option<&str> {
        let is_new = now.saturating_sub(self.embodied_at) < WHISPER_MS;
        Some(self.embodied.whisper.as_str()).filter(|w| is_new && !w.is_empty())
    }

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

/// Writes whole characters, since half a surrogate pair is not text, and zeroes after them.
fn write_units<'a>(mut cells: impl ExactSizeIterator<Item = &'a AtomicU16>, text: &str) {
    for c in text.chars().filter(|c| *c != '\0') {
        let mut units = [0u16; 2];
        let encoded = c.encode_utf16(&mut units);
        if encoded.len() > cells.len() {
            break;
        }
        for unit in encoded {
            if let Some(cell) = cells.next() {
                cell.store(*unit, Ordering::Release);
            }
        }
    }
    for cell in cells {
        cell.store(0, Ordering::Release);
    }
}

fn read_units<'a>(cells: impl Iterator<Item = &'a AtomicU16>) -> String {
    let units: Vec<u16> = cells
        .map(|u| u.load(Ordering::Acquire))
        .take_while(|u| *u != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

impl Slot {
    /// One writer at a time: the calls of a process share the lock of its [`Session`].
    fn write_texts(&self, write: impl FnOnce(&Self)) {
        self.text_seq.fetch_add(1, Ordering::AcqRel);
        write(self);
        self.text_seq.fetch_add(1, Ordering::AcqRel);
    }

    fn set_label(&self, text: &str) {
        self.write_texts(|slot| {
            let cells: [&AtomicU16; LABEL_UNITS] = std::array::from_fn(|i| {
                slot.label
                    .get(i)
                    .unwrap_or_else(|| &slot.label_rest[i - slot.label.len()])
            });
            write_units(cells.into_iter(), text);
        });
    }

    fn set_agent(&self, name: &str) {
        self.write_texts(|slot| write_units(slot.agent.iter(), name));
    }

    fn set_task(&self, task: &str) {
        self.write_texts(|slot| write_units(slot.task.iter(), task));
    }

    fn set_embodied(&self, one: &Embodied, now: u64) {
        let is_soon =
            now.saturating_sub(self.gesture_at.load(Ordering::Acquire)) < GESTURE_COOLDOWN_MS;
        self.write_texts(|slot| {
            slot.posture.store(one.posture as u8, Ordering::Release);
            // One gesture at a time: what comes too soon keeps its colour and its words.
            if one.gesture != Gesture::None && !is_soon {
                slot.gesture.store(one.gesture as u8, Ordering::Release);
                slot.gesture_at.store(now, Ordering::Release);
            }
            let bytes = one.whisper.bytes().chain(std::iter::repeat(0));
            for (cell, byte) in slot.whisper.iter().zip(bytes) {
                cell.store(byte, Ordering::Release);
            }
            slot.embodied_at.store(now, Ordering::Release);
        });
    }

    fn read_embodied(&self) -> Embodied {
        let bytes: Vec<u8> = self
            .whisper
            .iter()
            .map(|b| b.load(Ordering::Acquire))
            .take_while(|b| *b != 0)
            .collect();
        Embodied {
            posture: Posture::from_u8(self.posture.load(Ordering::Acquire)),
            gesture: Gesture::from_u8(self.gesture.load(Ordering::Acquire)),
            whisper: String::from_utf8_lossy(&bytes).into_owned(),
        }
    }

    /// Label, agent, task and expression, all of the same moment.
    fn texts(&self) -> (String, String, String, Embodied) {
        for _ in 0..8 {
            let before = self.text_seq.load(Ordering::Acquire);
            let texts = (
                read_units(self.label.iter().chain(&self.label_rest)),
                read_units(self.agent.iter()),
                read_units(self.task.iter()),
                self.read_embodied(),
            );
            if before.is_multiple_of(2) && self.text_seq.load(Ordering::Acquire) == before {
                return texts;
            }
            std::hint::spin_loop();
        }
        Default::default()
    }

    pub fn snapshot(&self) -> Snapshot {
        let (done, total) = (
            self.done.load(Ordering::Acquire),
            self.total.load(Ordering::Acquire),
        );
        let (label, agent, task, embodied) = self.texts();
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
            label,
            agent,
            task,
            hold_until: self.hold_until.load(Ordering::Acquire),
            pulse: self.pulse.load(Ordering::Acquire),
            impact: self.impact.load(Ordering::Acquire),
            updated: self.updated.load(Ordering::Acquire),
            started: self.started.load(Ordering::Acquire),
            embodied,
            embodied_at: self.embodied_at.load(Ordering::Acquire),
            gesture_at: self.gesture_at.load(Ordering::Acquire),
        }
    }

    pub fn clear(&self) {
        self.in_flight.store(0, Ordering::Release);
        self.hold_until.store(0, Ordering::Release);
        self.updated.store(0, Ordering::Release);
        self.has_target.store(0, Ordering::Release);
        self.total.store(0, Ordering::Release);
        self.state.store(OrbState::Idle as u32, Ordering::Release);
        // The one that had it may have died while it was writing.
        self.text_seq.store(0, Ordering::Release);
        self.set_label("");
        self.set_task("");
        self.set_agent("");
        self.set_embodied(&Embodied::default(), 0);
        self.gesture.store(0, Ordering::Release);
        self.gesture_at.store(0, Ordering::Release);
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
    // It is const already: with rust-src installed, clippy looks inside the macro and does not see it.
    #[allow(clippy::missing_const_for_thread_local)]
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

    /// Who works here, with the name that the user reads.
    pub fn set_agent(&self, name: &str) {
        let _calls = self.calls();
        self.slot.set_agent(name);
    }

    /// File in hand. Empty when there is none.
    pub fn set_task(&self, task: &str) {
        let _calls = self.calls();
        self.slot.set_task(task);
    }

    /// How the AI says that it is.
    pub fn embody(&self, one: &Embodied, now: u64) {
        let _calls = self.calls();
        self.slot.set_embodied(one, now);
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

/// Short name of an AI from what its client says of itself: `claude-ai`, `codex-mcp-client`. Empty
/// when it says nothing.
pub fn agent_name(client: &str) -> String {
    let client = client.trim().to_lowercase();
    let known = [
        ("claude", "CLAUDE"),
        ("codex", "CODEX"),
        ("chatgpt", "CODEX"),
        ("openai", "CODEX"),
        ("gemini", "GEMINI"),
        ("antigravity", "GEMINI"),
        ("cursor", "CURSOR"),
    ];
    if let Some((_, name)) = known.iter().find(|(part, _)| client.contains(part)) {
        return (*name).to_string();
    }
    let plain: String = client
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    let words: Vec<&str> = plain.split_whitespace().collect();
    let name: String = words.join(" ").to_uppercase().chars().take(16).collect();
    name.trim_end().to_string()
}

fn phase_text(state: OrbState) -> &'static str {
    match state {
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
        OrbState::Queued => "Espera memoria libre",
    }
}

/// The two lines next to the Orb. The first is what the AI whispers or, without that, what it is
/// doing; the second tells the rest: `auth.rs · Compilación · 12 s · 2 tareas`.
pub fn caption(shown: &Snapshot, sessions: &[Snapshot], now: u64) -> (String, String) {
    // Its own words come first, but not before what only the user can do.
    let asks = matches!(shown.orb(), OrbState::Waiting | OrbState::Alert);
    let whisper = shown.whisper(now).filter(|_| !asks);
    let title = match whisper {
        Some(whisper) => format!("«{whisper}»"),
        None if !shown.label.is_empty() => shown.label.clone(),
        None if !shown.task.is_empty() => shown.task.clone(),
        None => "TotalControllerAI".to_string(),
    };
    let what = phase_text(shown.orb());
    let mut parts = Vec::new();
    let active = sessions.iter().filter(|s| s.in_flight > 0).count();
    if active > 1 && !shown.agent.is_empty() {
        parts.push(shown.agent.clone());
    }
    if !shown.task.is_empty() && !title.contains(&shown.task) {
        parts.push(shown.task.clone());
    }
    parts.push(what.to_string());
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
    if active > 1 {
        parts.push(format!("{active} sesiones"));
    }
    (title, parts.join(" · "))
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
    fn long_texts_are_cut_between_characters() {
        let slot = Slot::default();
        slot.set_label(&"🧿".repeat(50));
        slot.set_task(&format!("a{}", "🧿".repeat(50)));
        slot.set_agent("ABCDEFGHIJKLMNOPQRS");
        let seen = slot.snapshot();
        assert_eq!(seen.label, "🧿".repeat(32));
        assert_eq!(seen.task, format!("a{}", "🧿".repeat(15)));
        assert_eq!(seen.agent, "ABCDEFGHIJKLMNOP");
        slot.set_label("ñ á");
        assert_eq!(slot.snapshot().label, "ñ á");
    }

    #[test]
    fn the_shared_block_keeps_its_shape_within_a_version() {
        // A change here is a change for the processes that already use the block: raise the version.
        assert_eq!(SHM_ABI_VERSION, 2);
        assert_eq!(size_of::<Header>(), 64);
        assert_eq!(size_of::<Slot>(), 360);
        assert_eq!(size_of::<Board>(), 64 + 360 * MAX_SESSIONS);
        assert_eq!(std::mem::offset_of!(Slot, agent), 80);
        assert_eq!(std::mem::offset_of!(Slot, posture), 304);
    }

    #[test]
    fn only_a_newer_binary_starts_an_epoch_and_another_shape_is_refused() {
        let board = Board::default();
        assert_eq!(board.join(100), Some(0), "the first one");
        assert_eq!(board.join(100), Some(0), "another with the same binary");
        assert_eq!(board.join(200), Some(1), "an update");
        assert_eq!(board.join(200), Some(1));
        assert_eq!(board.join(100), Some(1), "an old one that starts late");
        assert_eq!(board.epoch(), 1);

        let other = Board::default();
        other.header.magic.store(SHM_MAGIC, Ordering::Release);
        other
            .header
            .abi
            .store(SHM_ABI_VERSION + 1, Ordering::Release);
        assert_eq!(other.join(300), None);
        let not_ours = Board::default();
        not_ours.header.magic.store(1, Ordering::Release);
        assert_eq!(not_ours.join(300), None);
    }

    #[test]
    fn an_expression_is_whole_and_a_gesture_is_not_repeated_at_once() {
        let slot = Slot::default();
        let one = Embodied::parse("eureka:spark:¡Qué rápido!").expect("orb");
        slot.set_embodied(&one, 10_000);
        let seen = slot.snapshot();
        assert_eq!((&seen.embodied, seen.gesture_at), (&one, 10_000));
        assert_eq!(seen.whisper(10_100), Some("¡Qué rápido!"));
        assert_eq!(seen.whisper(10_000 + WHISPER_MS), None);
        assert_eq!(caption(&seen, &[], 10_100).0, "«¡Qué rápido!»");
        // Too soon for another gesture, not for other words.
        let two = Embodied::parse("warning:recoil:ojo").expect("orb");
        slot.set_embodied(&two, 12_000);
        let seen = slot.snapshot();
        assert_eq!(
            (seen.embodied.gesture, seen.gesture_at),
            (Gesture::Spark, 10_000)
        );
        assert_eq!(
            (seen.embodied.posture, seen.whisper(12_000)),
            (Posture::Warning, Some("ojo"))
        );
        slot.set_embodied(&two, 13_000);
        assert_eq!(slot.snapshot().embodied.gesture, Gesture::Recoil);
        slot.clear();
        assert_eq!(slot.snapshot(), Snapshot::default());
    }

    #[test]
    fn a_slot_of_a_dead_process_starts_clean_even_if_it_died_writing() {
        let board = Board::default();
        let slot = board.claim(5, |_| true).expect("free");
        slot.set_agent("CODEX");
        slot.set_task("auth.rs");
        slot.text_seq.fetch_add(1, Ordering::AcqRel);
        assert_eq!(slot.snapshot().agent, "", "half written is not read");
        let next = board.claim(6, |pid| pid != 5).expect("free");
        assert!(std::ptr::eq(slot, next));
        assert_eq!(next.snapshot(), Snapshot::default());
        next.set_agent("GEMINI");
        assert_eq!(next.snapshot().agent, "GEMINI");
        board.drop_dead_sessions(|_| false);
        assert_eq!(board.snapshot()[0], Snapshot::default());
    }

    #[test]
    fn agents_are_recognised_by_what_their_client_says() {
        for (client, name) in [
            ("claude-ai", "CLAUDE"),
            ("claude-code", "CLAUDE"),
            ("codex-mcp-client", "CODEX"),
            ("gemini-cli-mcp-client", "GEMINI"),
            ("cursor-vscode", "CURSOR"),
            ("windsurf_client v2 extended", "WINDSURF CLIENT"),
            ("", ""),
        ] {
            assert_eq!(agent_name(client), name, "{client}");
        }
    }

    #[test]
    fn the_caption_tells_what_the_file_the_time_and_the_sessions() {
        let mut one = Snapshot {
            state: OrbState::Compiling as u8,
            label: "Compilando exo-core".to_string(),
            agent: "CLAUDE".to_string(),
            in_flight: 2,
            started: 1_000,
            ..Snapshot::default()
        };
        let two = Snapshot {
            in_flight: 1,
            ..Snapshot::default()
        };
        let said = |s: &Snapshot, all: &[Snapshot]| {
            let (title, detail) = caption(s, all, 76_000);
            format!("{title} | {detail}")
        };
        assert_eq!(
            said(&one, &[one.clone(), two]),
            "Compilando exo-core | CLAUDE · Compilación · 1 min 15 s · 3 tareas · 2 sesiones"
        );
        one.in_flight = 1;
        one.task = "auth.rs".to_string();
        assert_eq!(
            said(&one, &[one.clone()]),
            "Compilando exo-core | auth.rs · Compilación · 1 min 15 s"
        );
        one.label = "Editando auth.rs".to_string();
        one.state = OrbState::Queued as u8;
        assert_eq!(
            said(&one, &[one.clone()]),
            "Editando auth.rs | Espera memoria libre · 1 min 15 s"
        );
        one.embodied = Embodied::new(Posture::Focused, Gesture::None, "casi");
        one.embodied_at = 75_000;
        assert!(said(&one, &[]).starts_with("«casi» | auth.rs · Espera"));
        one.state = OrbState::Waiting as u8;
        one.label = "¿Cierro la ventana?".to_string();
        assert_eq!(
            said(&one, &[one.clone()]),
            "¿Cierro la ventana? | auth.rs · Necesito tu permiso · 1 min 15 s"
        );
    }
}
