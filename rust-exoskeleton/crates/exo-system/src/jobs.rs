//! Commands that keep running after the call that started them: servers, watchers, long builds and
//! interactive terminals. They belong to this session and end with it.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use exo_core::privacy::redact_secrets;
use exo_core::proc::{shell_invocation, strip_ansi};
use exo_core::{ExoError, Result, task};
use serde::Serialize;

mod spawn;
use spawn::Running;

/// Finished text kept per job; older lines are dropped.
const KEEP_BYTES: usize = 1024 * 1024;
const MAX_LIVE: usize = 8;
const MAX_KEPT: usize = 24;
const PAGE_BYTES: usize = 4_000;

#[derive(Default)]
struct Log {
    /// Whole lines, already without escape codes or secrets.
    text: String,
    /// Bytes dropped from the front of `text`.
    dropped: usize,
    partial: Vec<u8>,
    exit: Option<i32>,
    stopped: bool,
}

struct Job {
    id: String,
    command: String,
    terminal: bool,
    started: Instant,
    log: Mutex<Log>,
    news: Condvar,
    input: Mutex<Option<Box<dyn Write + Send>>>,
    running: Mutex<Option<Running>>,
}

/// What a job looks like from outside.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobReport {
    pub ok: bool,
    pub job_id: String,
    pub command: String,
    /// `running`, `finished` or `stopped`.
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub terminal: bool,
    pub seconds: u64,
    /// Whether the text of `until` has appeared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub found: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped_bytes: Option<usize>,
    pub next_offset: usize,
    /// More text is ready right now.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub more: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub output: String,
    /// The line being written, not counted in `nextOffset`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub partial: String,
}

static JOBS: Mutex<VecDeque<Arc<Job>>> = Mutex::new(VecDeque::new());

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a terminal would show of a line that was rewritten in place.
fn shown(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let text = text.trim_end_matches(['\r', '\n']);
    redact_secrets(&strip_ansi(text.rsplit('\r').next().unwrap_or(text)))
}

impl Job {
    fn absorb(&self, bytes: &[u8]) {
        let mut log = lock(&self.log);
        log.partial.extend_from_slice(bytes);
        while let Some(end) = log.partial.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = log.partial.drain(..=end).collect();
            log.text.push_str(&shown(&line));
            log.text.push('\n');
        }
        // A program that never ends its line must not fill the memory.
        if log.partial.len() > 64 * 1024 {
            let line = std::mem::take(&mut log.partial);
            log.text.push_str(&shown(&line));
            log.text.push('\n');
        }
        if log.text.len() > KEEP_BYTES {
            let over = log.text.len() - KEEP_BYTES * 3 / 4;
            let cut = log.text[..]
                .char_indices()
                .find(|(i, c)| *i >= over && *c == '\n')
                .map_or(log.text.len(), |(i, _)| i + 1);
            log.text.drain(..cut);
            log.dropped += cut;
        }
        self.news.notify_all();
    }

    fn report(&self, offset: usize, until: Option<&str>) -> JobReport {
        let log = lock(&self.log);
        let start = offset.saturating_sub(log.dropped).min(log.text.len());
        let start = (start..=log.text.len())
            .find(|i| log.text.is_char_boundary(*i))
            .unwrap_or(log.text.len());
        let rest = &log.text[start..];
        let mut end = rest.len();
        if end > PAGE_BYTES {
            end = (0..=PAGE_BYTES)
                .rev()
                .find(|i| rest.is_char_boundary(*i))
                .unwrap_or(0);
            // Whole lines, unless a single one is longer than the page.
            end = rest[..end].rfind('\n').map_or(end, |i| i + 1);
        }
        let partial = shown(&log.partial);
        JobReport {
            ok: log.stopped || log.exit.is_none_or(|code| code == 0),
            job_id: self.id.clone(),
            command: redact_secrets(&self.command),
            state: match (log.stopped, log.exit) {
                (true, _) => "stopped",
                (_, Some(_)) => "finished",
                _ => "running",
            },
            exit_code: log.exit.filter(|_| !log.stopped),
            terminal: self.terminal,
            seconds: self.started.elapsed().as_secs(),
            found: until.map(|u| rest.contains(u) || partial.contains(u)),
            skipped_bytes: Some(log.dropped.saturating_sub(offset)).filter(|n| *n > 0),
            next_offset: log.dropped + start + end,
            more: end < rest.len(),
            output: rest[..end].to_string(),
            partial,
        }
    }
}

pub struct StartOptions<'a> {
    pub command: &'a str,
    pub cwd: &'a Path,
    pub shell: Option<&'a str>,
    /// Behaves like a console window: for programs that ask questions or draw.
    pub terminal: bool,
}

/// Starts a command and returns at once. `on_end` hears how it finished, unless it was stopped.
pub fn start(
    opts: &StartOptions,
    on_end: impl FnOnce(&JobReport) + Send + 'static,
) -> Result<String> {
    let command = opts.command.trim();
    if command.is_empty() {
        return Err(ExoError::InvalidInput("a job needs 'command'".to_string()));
    }
    let mut jobs = lock(&JOBS);
    let live = jobs.iter().filter(|j| lock(&j.log).exit.is_none()).count();
    if live >= MAX_LIVE {
        return Err(ExoError::ResourceExhausted(format!(
            "{live} jobs are running already; stop one first (jobOp 'list' shows them)"
        )));
    }
    let (program, args, _) = shell_invocation(command, opts.shell);
    let (running, output, input) = Running::spawn(&program, &args, opts.cwd, opts.terminal)?;

    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(1);
    let job = Arc::new(Job {
        id: format!("j{}", NEXT.fetch_add(1, Ordering::Relaxed)),
        command: command.to_string(),
        terminal: opts.terminal,
        started: Instant::now(),
        log: Mutex::default(),
        news: Condvar::new(),
        input: Mutex::new(Some(input)),
        running: Mutex::new(Some(running)),
    });
    let mut readers = Vec::new();
    for mut pipe in output {
        let job = job.clone();
        readers.push(thread::spawn(move || {
            let mut buf = [0u8; 8 * 1024];
            while let Ok(n @ 1..) = pipe.read(&mut buf) {
                job.absorb(&buf[..n]);
            }
        }));
    }
    let watched = job.clone();
    thread::spawn(move || {
        let code = loop {
            let done = match lock(&watched.running).as_mut() {
                Some(running) => running.exit_code(),
                None => Some(-1),
            };
            if let Some(code) = done {
                break code;
            }
            thread::sleep(Duration::from_millis(60));
        };
        // Closing the console lets its last output through and ends the reader.
        let mut left = lock(&watched.running).take();
        if let Some(running) = &mut left {
            running.close_console();
        }
        let grace = Instant::now();
        while readers.iter().any(|r| !r.is_finished()) && grace.elapsed() < Duration::from_secs(1) {
            thread::sleep(Duration::from_millis(10));
        }
        lock(&watched.input).take();
        let stopped = {
            let mut log = lock(&watched.log);
            log.exit = Some(code);
            log.stopped
        };
        watched.news.notify_all();
        drop(left);
        if !stopped {
            on_end(&watched.report(0, None));
        }
    });
    let id = job.id.clone();
    jobs.push_back(job);
    while jobs.len() > MAX_KEPT {
        let Some(old) = jobs.iter().position(|j| lock(&j.log).exit.is_some()) else {
            break;
        };
        jobs.remove(old);
    }
    Ok(id)
}

fn find(id: &str) -> Result<Arc<Job>> {
    lock(&JOBS)
        .iter()
        .find(|j| j.id == id.trim())
        .cloned()
        .ok_or_else(|| {
            ExoError::NotFound(format!(
                "job '{id}' is not one of this session; jobOp 'list' shows them"
            ))
        })
}

/// The command of a job, to judge what is typed into it.
pub fn command_of(id: &str) -> Result<String> {
    Ok(find(id)?.command.clone())
}

/// Text from `offset` on. Waits up to `wait` for something to happen: `until` to appear, or any
/// new text without it, or the end.
pub fn read(id: &str, offset: usize, wait: Duration, until: Option<&str>) -> Result<JobReport> {
    let job = find(id)?;
    let until = until.filter(|u| !u.is_empty());
    let deadline = Instant::now() + wait.min(Duration::from_secs(55));
    loop {
        let now = job.report(offset, until);
        let happened = match now.found {
            Some(found) => found,
            None => !now.output.is_empty() || !now.partial.is_empty(),
        };
        let left = deadline.saturating_duration_since(Instant::now());
        if happened || now.state != "running" || left.is_zero() {
            return Ok(now);
        }
        task::check()?;
        let log = lock(&job.log);
        let _ = job
            .news
            .wait_timeout(log, left.min(Duration::from_millis(200)));
    }
}

/// Types into the job. `enter` adds the end of the line.
pub fn write(id: &str, text: &str, enter: bool) -> Result<usize> {
    let job = find(id)?;
    let offset = {
        let log = lock(&job.log);
        log.dropped + log.text.len()
    };
    let mut input = lock(&job.input);
    let Some(pipe) = input.as_mut() else {
        return Err(ExoError::InvalidInput(format!("job '{id}' has ended")));
    };
    let mut data = text.replace("\r\n", "\n");
    if enter {
        data.push('\n');
    }
    if job.terminal {
        // The Enter key of a console.
        data = data.replace('\n', "\r");
    }
    pipe.write_all(data.as_bytes())?;
    pipe.flush()?;
    Ok(offset)
}

/// Stops the command and everything it started.
pub fn stop(id: &str) -> Result<JobReport> {
    let job = find(id)?;
    {
        let mut log = lock(&job.log);
        if log.exit.is_none() {
            log.stopped = true;
        }
    }
    if let Some(running) = lock(&job.running).as_mut() {
        running.kill();
    }
    let started = Instant::now();
    while lock(&job.log).exit.is_none() && started.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(20));
    }
    let end = usize::MAX;
    Ok(job.report(end, None))
}

pub fn list() -> Vec<JobReport> {
    lock(&JOBS)
        .iter()
        .map(|j| j.report(usize::MAX, None))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn begin(command: &str, terminal: bool) -> String {
        let cwd = std::env::temp_dir();
        let shell = if cfg!(windows) { "cmd" } else { "sh" };
        let opts = StartOptions {
            command,
            cwd: &cwd,
            shell: Some(shell),
            terminal,
        };
        start(&opts, |_| {}).expect("start")
    }

    const LONG: Duration = Duration::from_secs(20);

    #[test]
    fn output_is_followed_answered_and_paged() {
        let ask = if cfg!(windows) {
            "echo ready& set /p X=& call echo got %X%& exit 3"
        } else {
            "echo ready; read X; echo got $X; exit 3"
        };
        let id = begin(ask, false);
        let seen = read(&id, 0, LONG, Some("ready")).expect("read");
        assert!(
            seen.found == Some(true) && seen.state == "running",
            "{seen:?}"
        );
        write(&id, "blue", true).expect("write");
        let end = read(&id, seen.next_offset, LONG, Some("never said")).expect("read");
        assert_eq!(
            (end.state, end.exit_code, end.ok),
            ("finished", Some(3), false)
        );
        assert!(
            end.output.contains("got") && !end.output.contains("ready"),
            "{end:?}"
        );
        assert!(write(&id, "x", true).is_err());
    }

    #[test]
    fn stopping_ends_the_whole_tree_at_once() {
        let id = begin(
            if cfg!(windows) {
                "ping -n 60 127.0.0.1"
            } else {
                "sleep 60"
            },
            false,
        );
        let started = Instant::now();
        assert_eq!(stop(&id).expect("stop").state, "stopped");
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    #[cfg(windows)]
    #[test]
    fn a_terminal_is_a_real_console() {
        // `mode con` only works when there is one.
        let id = begin("mode con & set /p X=Name? & echo done", true);
        let seen = read(&id, 0, LONG, Some("Name?")).expect("read");
        assert_eq!(seen.found, Some(true), "{seen:?}");
        assert!(seen.output.contains("120"), "{seen:?}");
        write(&id, "ana", true).expect("write");
        let end = read(&id, seen.next_offset, LONG, Some("never said")).expect("read");
        assert!(
            end.state == "finished" && end.output.contains("done"),
            "{end:?}"
        );
    }

    #[test]
    fn rewritten_lines_and_secrets_are_shown_as_they_should() {
        assert_eq!(shown(b"10%\r50%\r\x1b[32m100%\x1b[0m\r\n"), "100%");
        assert!(!shown(b"API_KEY=hunter2hunter2\n").contains("hunter2"));
    }
}
