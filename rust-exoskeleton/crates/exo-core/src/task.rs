//! The running call, as seen from any layer: whether it was cancelled and who wants to know what
//! it is doing. Tools report with [`report`]; the server turns that into Orb states and MCP
//! progress. Outside a call (CLI, tests) both do nothing.

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::{ExoError, Result};

/// What the engine is doing, in the words the user sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Orient,
    Read,
    Edit,
    Compile,
    Test,
    Execute,
    Desktop,
    Browser,
    Blender,
    Evolve,
    /// Nothing goes on until the user answers.
    Waiting,
    /// Nothing goes on until another build or test run ends.
    Queued,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskEvent {
    pub phase: Phase,
    /// Short and in Spanish: `Leyendo verify.rs`.
    pub label: String,
    /// Steps done and total, when both are known.
    pub progress: Option<(u32, u32)>,
}

type Listener = Arc<dyn Fn(&TaskEvent) + Send + Sync>;

#[derive(Clone, Default)]
pub struct TaskContext {
    pub cancelled: Arc<AtomicBool>,
    pub listener: Option<Listener>,
}

thread_local! {
    // It is const already: with rust-src installed, clippy looks inside the macro and does not see it.
    #[allow(clippy::missing_const_for_thread_local)]
    static CURRENT: RefCell<Option<TaskContext>> = const { RefCell::new(None) };
}

/// Restores the previous context when the call ends, also if it panics.
pub struct TaskScope(Option<TaskContext>);

impl Drop for TaskScope {
    fn drop(&mut self) {
        CURRENT.with(|c| *c.borrow_mut() = self.0.take());
    }
}

/// Makes `ctx` the running call of this thread.
pub fn enter(ctx: TaskContext) -> TaskScope {
    TaskScope(CURRENT.with(|c| c.borrow_mut().replace(ctx)))
}

pub fn is_cancelled() -> bool {
    CURRENT.with(|c| {
        c.borrow()
            .as_ref()
            .is_some_and(|t| t.cancelled.load(Ordering::Acquire))
    })
}

/// Stops a call that was cancelled. To be used where stopping leaves nothing half done.
pub fn check() -> Result<()> {
    if is_cancelled() {
        return Err(ExoError::Cancelled);
    }
    Ok(())
}

pub fn has_listener() -> bool {
    CURRENT.with(|c| c.borrow().as_ref().is_some_and(|t| t.listener.is_some()))
}

pub fn report(phase: Phase, label: impl Into<String>, progress: Option<(u32, u32)>) {
    let listener = CURRENT.with(|c| c.borrow().as_ref().and_then(|t| t.listener.clone()));
    if let Some(listener) = listener {
        listener(&TaskEvent {
            phase,
            label: label.into(),
            progress,
        });
    }
}

/// Last component of a path, for labels.
pub fn short_name(path: &str) -> &str {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
}

/// Follows the output of a command while it runs: crates being compiled, tests done, and the
/// steps that our own scripts tell with `@tca ["label", [done, total]]`.
#[derive(Debug, Default)]
pub struct CargoWatcher {
    partial: String,
    total: u32,
    done: u32,
}

impl CargoWatcher {
    /// Takes the next piece of output and returns the newest event in it.
    pub fn feed(&mut self, chunk: &str) -> Option<TaskEvent> {
        self.partial.push_str(chunk);
        let mut event = None;
        while let Some(end) = self.partial.find('\n') {
            let line: String = self.partial.drain(..=end).collect();
            event = self.line(line.trim_end()).or(event);
        }
        event
    }

    fn line(&mut self, line: &str) -> Option<TaskEvent> {
        if let Some(told) = line.strip_prefix("@tca ") {
            let (label, count): (String, Option<(u32, u32)>) = serde_json::from_str(told).ok()?;
            return Some(TaskEvent {
                phase: Phase::Blender,
                label,
                progress: count,
            });
        }
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed
            .strip_prefix("Compiling ")
            .or_else(|| trimmed.strip_prefix("Checking "))
            .filter(|_| line.starts_with("   "))
        {
            let name = rest.split(' ').next().unwrap_or(rest);
            return Some(TaskEvent {
                phase: Phase::Compile,
                label: format!("Compilando {name}"),
                progress: None,
            });
        }
        if let Some(count) = line
            .strip_prefix("running ")
            .and_then(|r| r.strip_suffix(" tests").or_else(|| r.strip_suffix(" test")))
            .and_then(|n| n.parse::<u32>().ok())
        {
            self.total += count;
        } else if line.starts_with("test ") && line.contains(" ... ") {
            self.done += 1;
        } else {
            return None;
        }
        (self.total > 0).then(|| TaskEvent {
            phase: Phase::Test,
            label: format!("Tests {}/{}", self.done, self.total.max(self.done)),
            progress: Some((self.done, self.total.max(self.done))),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn context_belongs_to_its_thread_and_ends_with_the_call() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let ctx = TaskContext {
            cancelled: Arc::default(),
            listener: Some(Arc::new(move |e: &TaskEvent| {
                sink.lock().expect("lock").push(e.label.clone());
            })),
        };
        report(Phase::Read, "before", None);
        {
            let _scope = enter(ctx.clone());
            report(Phase::Read, "during", None);
            assert!(check().is_ok());
            ctx.cancelled.store(true, Ordering::Release);
            assert!(matches!(check(), Err(ExoError::Cancelled)));
            assert!(!std::thread::spawn(is_cancelled).join().expect("thread"));
        }
        assert!(!is_cancelled() && !has_listener());
        assert_eq!(*seen.lock().expect("lock"), ["during"]);
    }

    #[test]
    fn cargo_output_becomes_compile_and_test_progress() {
        let mut w = CargoWatcher::default();
        let e = w
            .feed("   Compiling exo-core v3.2.0 (C:\\x)\n   Comp")
            .expect("event");
        assert_eq!(
            (e.phase, e.label.as_str()),
            (Phase::Compile, "Compilando exo-core")
        );
        assert_eq!(w.feed("iling b v1\n").expect("event").label, "Compilando b");
        assert_eq!(
            w.feed("\nrunning 3 tests\n").expect("event").label,
            "Tests 0/3"
        );
        let e = w
            .feed("test a ... ok\ntest b ... FAILED\nnoise\n")
            .expect("event");
        assert_eq!(e.progress, Some((2, 3)));
        assert!(w.feed("hello\n").is_none());
    }
}
