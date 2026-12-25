//! Calls that take longer than their client waits.
//!
//! Some apps give up on a tool after sixty seconds and then ask again, which would run the same
//! tests twice and lose the result of both. Here a call that is not over in time is answered with
//! "still running", and the work goes on. When the same call comes again it does not start
//! anything: it takes the place of the first one, and gets the result when there is one.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// How long a result waits for somebody to ask for it.
const KEEP: Duration = Duration::from_secs(600);
/// Longest sleep of the one that answers in time, with nobody to answer.
const NAP: Duration = Duration::from_secs(30);

/// The request that will take the answer.
#[derive(Debug, Clone)]
pub struct Waiter<F> {
    pub id: Value,
    pub token: Option<Value>,
    pub framing: F,
    pub until: Option<Instant>,
}

struct Job<F> {
    number: u64,
    /// The request that began it: the lanes know it by this.
    first: Value,
    tool: String,
    args: Value,
    started: Instant,
    doing: String,
    waiter: Option<Waiter<F>>,
    done: Option<(Value, Instant)>,
    /// Something was written after it began, and nobody was waiting for it.
    is_old: bool,
}

impl<F> Job<F> {
    /// It only says how the project was, so what is written afterwards makes it old.
    fn is_check(&self) -> bool {
        let has = |key: &str| !self.args[key].is_null();
        self.tool == "tca_code_verify"
            || (self.tool == "tca_batch" && !has("ops") && !has("patch") && !has("patchId"))
    }
}

struct Desk_<F> {
    next: u64,
    jobs: Vec<Job<F>>,
}

/// The jobs, and the bell that rings when a request begins to wait.
pub struct Desk<F>(Arc<(Mutex<Desk_<F>>, Condvar)>);

impl<F> Clone for Desk<F> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

pub enum Place {
    /// It has to be done, under this number.
    New(u64),
    /// It is already being done; the answer will come.
    Joined,
    /// It was already done.
    Ready(Value),
}

impl<F: Clone> Desk<F> {
    pub fn new() -> Self {
        let jobs = Desk_ {
            next: 0,
            jobs: Vec::new(),
        };
        Self(Arc::new((Mutex::new(jobs), Condvar::new())))
    }

    fn open(&self) -> MutexGuard<'_, Desk_<F>> {
        self.0.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Only a call that was told to come back is joined: two equal ones at once are two calls.
    /// `writes` is whether it may change the project.
    pub fn arrive(&self, tool: &str, args: &Value, writes: bool, waiter: Waiter<F>) -> Place {
        let mut desk = self.open();
        let left = desk.jobs.iter().position(|j| {
            j.waiter.is_none() && j.tool == tool && j.args == *args && !(j.is_old && j.is_check())
        });
        if let Some(at) = left {
            if let Some((mut reply, ended)) = desk.jobs[at].done.take() {
                let job = desk.jobs.remove(at);
                reply["id"] = waiter.id;
                let secs = ended.elapsed().as_secs();
                if (secs > 0 || job.is_old)
                    && let Some(content) = reply["result"]["content"].as_array_mut()
                {
                    let old = if job.is_old {
                        ", before a later edit"
                    } else {
                        ""
                    };
                    let note = format!("This ended {secs} s ago{old}.");
                    content.push(json!({ "type": "text", "text": note }));
                }
                return Place::Ready(reply);
            }
            desk.jobs[at].waiter = Some(waiter);
            self.0.1.notify_all();
            return Place::Joined;
        }
        if writes {
            for job in desk.jobs.iter_mut().filter(|j| j.waiter.is_none()) {
                job.is_old = true;
            }
            desk.jobs
                .retain(|j| !(j.is_old && j.is_check() && j.done.is_some()));
        }
        desk.next += 1;
        let number = desk.next;
        desk.jobs.push(Job {
            number,
            first: waiter.id.clone(),
            tool: tool.to_string(),
            args: args.clone(),
            started: Instant::now(),
            doing: String::new(),
            waiter: Some(waiter),
            done: None,
            is_old: false,
        });
        self.0.1.notify_all();
        Place::New(number)
    }

    /// Sleeps until somebody has waited enough. With nobody waiting it costs nothing.
    pub fn sleep(&self) {
        let desk = self.open();
        let waits = desk.jobs.iter().filter_map(|j| j.waiter.as_ref()?.until);
        let nap = waits.min().map_or(NAP, |until| {
            until.saturating_duration_since(Instant::now()).min(NAP)
        });
        if !nap.is_zero() {
            drop(self.0.1.wait_timeout(desk, nap));
        }
    }

    /// Notes what a call is doing, and says who wants to know.
    pub fn doing(&self, number: u64, label: &str) -> Option<Waiter<F>> {
        let mut desk = self.open();
        let job = desk.jobs.iter_mut().find(|j| j.number == number)?;
        if job.doing != label {
            job.doing = label.to_string();
        }
        job.waiter.clone()
    }

    /// The answer and who takes it. Without anybody, it is kept.
    pub fn finish(&self, number: u64, mut reply: Value) -> Option<(Value, F)> {
        let mut desk = self.open();
        let at = desk.jobs.iter().position(|j| j.number == number)?;
        match desk.jobs[at].waiter.take() {
            Some(waiter) => {
                desk.jobs.remove(at);
                reply["id"] = waiter.id;
                Some((reply, waiter.framing))
            }
            None if desk.jobs[at].is_old && desk.jobs[at].is_check() => {
                desk.jobs.remove(at);
                None
            }
            None => {
                desk.jobs[at].done = Some((reply, Instant::now()));
                None
            }
        }
    }

    /// Takes out the call that a request was waiting for. Returns its name in the lanes.
    pub fn cancel(&self, id: &Value) -> Option<Value> {
        let mut desk = self.open();
        let of = |j: &Job<F>| j.waiter.as_ref().is_some_and(|w| w.id == *id);
        let at = desk.jobs.iter().position(of)?;
        Some(desk.jobs.remove(at).first)
    }

    /// Those that have waited enough, with what they are told.
    pub fn late(&self, now: Instant) -> Vec<(Value, F)> {
        let mut desk = self.open();
        desk.jobs.retain(|j| {
            j.done
                .as_ref()
                .is_none_or(|(_, at)| now.saturating_duration_since(*at) < KEEP)
        });
        let mut out = Vec::new();
        for job in &mut desk.jobs {
            let is_late = |w: &mut Waiter<F>| w.until.is_some_and(|until| now >= until);
            let Some(waiter) = job.waiter.take_if(is_late) else {
                continue;
            };
            let said = json!({
                "ok": true,
                "status": "still_running",
                "secs": job.started.elapsed().as_secs(),
                "doing": job.doing,
                "next": format!("Call {} again with exactly the same arguments. It does not start again: you get the result when it ends", job.tool),
            });
            let reply = json!({
                "jsonrpc": "2.0",
                "id": waiter.id,
                "result": { "content": [{ "type": "text", "text": said.to_string() }], "isError": false }
            });
            out.push((reply, waiter.framing));
        }
        out
    }

    /// Whether somebody else still has it.
    pub fn is_open(&self) -> bool {
        Arc::strong_count(&self.0) > 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn waiter(id: u64, until: Instant) -> Waiter<()> {
        Waiter {
            id: json!(id),
            token: Some(json!(format!("t{id}"))),
            framing: (),
            until: Some(until),
        }
    }

    #[test]
    fn a_long_call_is_done_once_and_its_result_reaches_who_comes_back() {
        let desk = Desk::new();
        let now = Instant::now();
        let later = now + Duration::from_secs(50);
        let args = json!({ "check": ["tests:all"] });
        let Place::New(one) = desk.arrive("tca_batch", &args, false, waiter(1, later)) else {
            panic!("new");
        };
        // An equal one while the first still waits is another call.
        assert!(matches!(
            desk.arrive("tca_batch", &args, false, waiter(2, later + KEEP)),
            Place::New(_)
        ));
        assert_eq!(desk.doing(one, "Probando").expect("waits").id, 1);
        assert!(desk.late(now).is_empty());
        let late = desk.late(later);
        assert_eq!(late.len(), 1);
        let text = late[0].0.to_string();
        assert!(
            text.contains("still_running") && text.contains("Probando"),
            "{text}"
        );
        assert!(desk.doing(one, "Probando").is_none());

        // Other arguments are other work; the same ones, the same.
        assert!(matches!(
            desk.arrive("tca_batch", &json!({}), false, waiter(3, later)),
            Place::New(_)
        ));
        assert!(matches!(
            desk.arrive("tca_batch", &args, false, waiter(4, later)),
            Place::Joined
        ));
        assert_eq!(
            desk.doing(one, "x").expect("waits").token,
            Some(json!("t4"))
        );
        desk.late(later);
        assert!(desk.finish(one, json!({ "id": 1, "result": 7 })).is_none());
        let Place::Ready(reply) = desk.arrive("tca_batch", &args, false, waiter(5, later)) else {
            panic!("ready");
        };
        assert_eq!(reply, json!({ "id": 5, "result": 7 }));
        // Given once: the next one is new work.
        assert!(matches!(
            desk.arrive("tca_batch", &args, false, waiter(6, later)),
            Place::New(_)
        ));
        assert_eq!(desk.cancel(&json!(6)), Some(json!(6)));
        assert_eq!(desk.cancel(&json!(6)), None);

        // What a check said is not worth anything after an edit.
        for (edits, ended) in [(false, true), (true, true), (false, false), (true, false)] {
            let Place::New(check) = desk.arrive("tca_batch", &args, false, waiter(7, later)) else {
                panic!("new");
            };
            desk.late(later);
            if ended {
                desk.finish(check, json!({ "result": "passed" }));
            }
            let edit = json!({ "ops": [edits, ended] });
            desk.arrive("tca_batch", &edit, edits, waiter(8, later));
            if !ended {
                desk.finish(check, json!({ "result": "passed" }));
            }
            let again = desk.arrive("tca_batch", &args, false, waiter(9, later));
            assert_eq!(matches!(again, Place::New(_)), edits);
            desk.cancel(&json!(9));
        }
    }
}
