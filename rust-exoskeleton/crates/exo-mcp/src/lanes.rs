//! Decides which calls may run at the same time.
//!
//! Every call declares what it touches. It starts when nothing running, and nothing that arrived
//! before it, is in its way: reads go in parallel, writes on one project keep their order, and
//! there is a single compilation, one desktop and one Blender.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::Value;

const MAX_RUNNING: usize = 8;
/// Parsers recurse deeply on generated code.
const WORKER_STACK_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resource {
    /// A project, by normalised path. It overlaps with any folder inside it.
    Project(PathBuf),
    Memory,
    Compiler,
    Desktop,
    Browser,
    Blender,
}

impl Resource {
    fn overlaps(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Project(a), Self::Project(b)) => a.starts_with(b) || b.starts_with(a),
            _ => self == other,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Read,
    /// Runs code of the project: others may read it meanwhile, but not change it.
    Run,
    Write,
}

pub type Claims = Vec<(Resource, Access)>;

fn conflict(a: &Claims, b: &Claims) -> bool {
    a.iter().any(|(ra, xa)| {
        b.iter().any(|(rb, xb)| {
            ra.overlaps(rb)
                && (*xa == Access::Write
                    || *xb == Access::Write
                    || (*xa == Access::Run && *xb == Access::Run))
        })
    })
}

type Work = Box<dyn FnOnce(Arc<AtomicBool>) + Send>;

struct Ticket {
    seq: u64,
    id: Value,
    claims: Claims,
    cancelled: Arc<AtomicBool>,
}

#[derive(Default)]
struct State {
    next_seq: u64,
    waiting: VecDeque<(Ticket, Work)>,
    running: Vec<Ticket>,
}

#[derive(Clone, Default)]
pub struct Lanes(Arc<(Mutex<State>, Condvar)>);

impl Lanes {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn submit(&self, id: Value, claims: Claims, work: Work) {
        let mut state = self.state();
        state.next_seq += 1;
        let ticket = Ticket {
            seq: state.next_seq,
            id,
            claims,
            cancelled: Arc::default(),
        };
        state.waiting.push_back((ticket, work));
        self.start_ready(&mut state);
    }

    fn start_ready(&self, state: &mut State) {
        let mut at = 0;
        while at < state.waiting.len() && state.running.len() < MAX_RUNNING {
            let claims = &state.waiting[at].0.claims;
            let blocked = state.running.iter().any(|t| conflict(&t.claims, claims))
                || state
                    .waiting
                    .iter()
                    .take(at)
                    .any(|(t, _)| conflict(&t.claims, claims));
            if blocked {
                at += 1;
                continue;
            }
            let Some((ticket, work)) = state.waiting.remove(at) else {
                break;
            };
            let (seq, cancelled) = (ticket.seq, Arc::clone(&ticket.cancelled));
            state.running.push(ticket);
            let lanes = self.clone();
            let slot = Slot { lanes, seq };
            // If the thread cannot start, dropping `slot` would lock `state` again.
            let run = move || {
                let _slot = slot;
                work(cancelled);
            };
            if let Err(err) = std::thread::Builder::new()
                .name("tca-call".to_string())
                .stack_size(WORKER_STACK_BYTES)
                .spawn(run)
            {
                eprintln!("[totalcontrollerai] cannot start a worker: {err}");
                std::process::exit(1);
            }
        }
    }

    /// Cancels a call. One that has not started is dropped; a running one is told to stop.
    pub fn cancel(&self, id: &Value) -> bool {
        let mut state = self.state();
        let before = state.waiting.len();
        state.waiting.retain(|(t, _)| t.id != *id);
        let mut found = state.waiting.len() != before;
        for ticket in state.running.iter().filter(|t| t.id == *id) {
            ticket.cancelled.store(true, Ordering::Release);
            found = true;
        }
        self.start_ready(&mut state);
        found
    }

    /// Waits until nothing is left, at most `limit`.
    fn wait_idle(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        let mut state = self.state();
        while !(state.running.is_empty() && state.waiting.is_empty()) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            state = self
                .0
                .1
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }

    /// Lets the pending calls finish; what is left after `grace` is cancelled, so that children
    /// die and transactions roll back before the process ends.
    pub fn close(&self, grace: Duration, cleanup: Duration) {
        if self.wait_idle(grace) {
            return;
        }
        {
            let mut state = self.state();
            state.waiting.clear();
            for ticket in &state.running {
                ticket.cancelled.store(true, Ordering::Release);
            }
        }
        self.wait_idle(cleanup);
    }
}

/// Frees the place of a call when its thread ends, however it ends.
struct Slot {
    lanes: Lanes,
    seq: u64,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut state = self.lanes.state();
        state.running.retain(|t| t.seq != self.seq);
        self.lanes.start_ready(&mut state);
        self.lanes.0.1.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::mpsc::{Sender, channel};

    fn project(path: &str, access: Access) -> Claims {
        vec![(Resource::Project(PathBuf::from(path)), access)]
    }

    /// A call that announces its start and ends when told, or when cancelled.
    fn held(name: &'static str, log: &Sender<&'static str>) -> (Work, Sender<()>) {
        let (release, wait) = channel::<()>();
        let log = log.clone();
        let work: Work = Box::new(move |cancelled| {
            let _ = log.send(name);
            while !cancelled.load(Ordering::Acquire)
                && wait.recv_timeout(Duration::from_millis(5))
                    == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            {}
        });
        (work, release)
    }

    #[test]
    fn reads_overlap_writes_keep_order_and_projects_are_independent() {
        let lanes = Lanes::default();
        let (log, seen) = channel();
        let next = || seen.recv_timeout(Duration::from_secs(5)).expect("started");
        let quiet = || seen.recv_timeout(Duration::from_millis(80)).is_err();
        let mut release = Vec::new();
        for (id, name, claims) in [
            (1, "run", project("/a", Access::Run)),
            (2, "read", project("/a/sub", Access::Read)),
            (3, "write", project("/a", Access::Write)),
            (4, "late read", project("/a", Access::Read)),
            (5, "other", project("/b", Access::Write)),
        ] {
            let (work, free) = held(name, &log);
            lanes.submit(json!(id), claims, work);
            release.push(free);
        }
        let mut started = [next(), next(), next()];
        started.sort_unstable();
        assert_eq!(started, ["other", "read", "run"]);
        assert!(quiet(), "the write waits, and the read after it too");
        drop(release.remove(0));
        assert!(quiet());
        drop(release.remove(0));
        assert_eq!(next(), "write");
        assert!(quiet());
        drop(release.remove(0));
        assert_eq!(next(), "late read");
        release.clear();
        assert!(lanes.wait_idle(Duration::from_secs(5)));
    }

    #[test]
    fn cancelling_drops_waiting_calls_and_stops_running_ones() {
        let lanes = Lanes::default();
        let (log, seen) = channel();
        let (first, _hold1) = held("first", &log);
        let (second, _hold2) = held("second", &log);
        let (third, _hold3) = held("third", &log);
        lanes.submit(json!("a"), project("/p", Access::Write), first);
        lanes.submit(json!(2), project("/p", Access::Write), second);
        lanes.submit(json!(3), project("/p", Access::Write), third);
        assert_eq!(seen.recv().expect("first"), "first");
        assert!(lanes.cancel(&json!(2)) && !lanes.cancel(&json!("2")));
        assert!(lanes.cancel(&json!("a")));
        assert_eq!(seen.recv().expect("third"), "third", "the second never ran");
        lanes.close(Duration::from_millis(20), Duration::from_secs(5));
        assert!(lanes.wait_idle(Duration::ZERO));
    }

    #[test]
    fn a_panic_frees_its_place() {
        let lanes = Lanes::default();
        lanes.submit(
            json!(1),
            project("/p", Access::Write),
            Box::new(|_| panic!("expected")),
        );
        let (tx, rx) = channel();
        lanes.submit(
            json!(2),
            project("/p", Access::Write),
            Box::new(move |_| {
                let _ = tx.send(());
            }),
        );
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());
    }
}
