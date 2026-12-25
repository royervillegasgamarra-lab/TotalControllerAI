//! `tca_loop`: long tasks that are only closed when the engine checks them.
//!
//! The model says what has to be done and how it is checked. The engine keeps the list, gives one
//! task at a time, runs the checks itself, protects the tests, and stops when it goes in circles.

use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use exo_code::guard::Guard;
use exo_code::verify::run_verify_pipeline;
use exo_core::config::ControlPaths;
use exo_core::task::{self, Phase};
use exo_core::workspaces::Workspace;
use exo_core::{ExoError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::batch::{brief_verify, checks};

const MAX_TASKS: usize = 40;
const SAME_FAILURE_LIMIT: u32 = 3;
/// The whole project is checked once more before the work is called finished.
const FINAL: &str = "final";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Task {
    id: String,
    title: String,
    /// The same names as `check` in `tca_batch`.
    check: Vec<String>,
    depends_on: Vec<String>,
    /// Test that the task has to write, and that must fail before it is solved.
    new_test: Option<String>,
    /// Existing tests that the task may change.
    edit_tests: Vec<String>,
    // What follows is kept by the engine.
    done: bool,
    seen_red: bool,
    attempts: u32,
    last_failure: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    Active,
    Paused,
    Done,
    Aborted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Loop {
    id: String,
    project: String,
    goal: String,
    status: Status,
    pause_reason: Option<String>,
    session_id: Option<String>,
    tasks: Vec<Task>,
    started_at: u64,
    updated_at: u64,
    iterations: u32,
    max_iterations: u32,
    max_minutes: u64,
    /// Same failure in a row.
    repeated: u32,
    last_signature: Option<String>,
    /// Tests that ran in the last good complete run.
    tests_seen: usize,
    /// Times in a row the client was asked to go on without anything having changed.
    nudges: u32,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct StartArgs {
    goal: String,
    tasks: Vec<Task>,
    final_check: Option<Vec<String>>,
    max_iterations: Option<u32>,
    max_minutes: Option<u64>,
    session_id: Option<String>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn bad(msg: impl Into<String>) -> ExoError {
    ExoError::InvalidInput(msg.into())
}

fn state_file(paths: &ControlPaths, id: &str) -> PathBuf {
    paths.loops_dir().join(format!("{id}.json"))
}

fn guard_file(paths: &ControlPaths, id: &str) -> PathBuf {
    paths.loops_dir().join(format!("{id}.guard"))
}

/// Never leaves half a file, whatever happens in the middle.
fn write_atomic(path: &Path, text: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn save(paths: &ControlPaths, state: &mut Loop) -> Result<()> {
    state.updated_at = now();
    write_atomic(
        &state_file(paths, &state.id),
        &serde_json::to_string_pretty(state)?,
    )
}

fn all(paths: &ControlPaths) -> Vec<Loop> {
    let mut loops: Vec<Loop> = fs::read_dir(paths.loops_dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| serde_json::from_str(&fs::read_to_string(e.path()).ok()?).ok())
        .collect();
    loops.sort_by_key(|l: &Loop| std::cmp::Reverse(l.updated_at));
    loops
}

fn is_open(state: &Loop) -> bool {
    matches!(state.status, Status::Active | Status::Paused)
}

/// The one asked for, or the open one of the project.
fn find(paths: &ControlPaths, ws: &Workspace, id: Option<&str>) -> Result<Loop> {
    let mut loops = all(paths);
    loops.retain(|l| match id {
        Some(id) => l.id == id,
        None => l.project.eq_ignore_ascii_case(&ws.path),
    });
    // Without an open one, the last tells how it ended.
    let at = loops.iter().position(is_open).unwrap_or(0);
    if loops.is_empty() {
        return Err(ExoError::NotFound(
            "No tca_loop in this project; begin with action 'start'".to_string(),
        ));
    }
    Ok(loops.swap_remove(at))
}

impl Loop {
    fn current(&self) -> Option<usize> {
        let done = |id: &String| self.tasks.iter().any(|t| t.id == *id && t.done);
        self.tasks
            .iter()
            .position(|t| !t.done && t.depends_on.iter().all(done))
    }

    fn progress(&self) -> (u32, u32) {
        let done = self.tasks.iter().filter(|t| t.done).count();
        (done as u32, self.tasks.len() as u32)
    }

    fn pause(&mut self, reason: String) {
        self.status = Status::Paused;
        self.pause_reason = Some(reason);
    }

    fn over_limits(&self) -> Option<String> {
        if self.iterations >= self.max_iterations {
            return Some(format!("{} checks reached", self.max_iterations));
        }
        let minutes = now().saturating_sub(self.started_at) / 60;
        (minutes >= self.max_minutes).then(|| format!("{} minutes reached", self.max_minutes))
    }

    /// What to do now, in under a kilobyte.
    fn brief(&self) -> Value {
        let (done, total) = self.progress();
        let mut out = json!({
            "ok": true,
            "loop": self.id,
            "status": self.status,
            "done": format!("{done}/{total}"),
        });
        if let Some(reason) = &self.pause_reason {
            out["paused"] = json!(reason);
            out["how"] = json!(
                "The user decides: tell them what fails and what you suggest. If they agree, action 'resume' asks them on the screen; 'abort' ends it"
            );
            return out;
        }
        let Some(task) = self.current().map(|i| &self.tasks[i]) else {
            return out;
        };
        let mut show = json!({ "id": task.id, "title": task.title, "check": task.check });
        if let Some(test) = &task.new_test {
            show["newTest"] = json!(test);
            show["step"] = json!(if task.seen_red {
                "the test already fails: now solve it and call verify"
            } else {
                "write only the test and call verify, to see it fail"
            });
        }
        if !task.edit_tests.is_empty() {
            show["editTests"] = json!(task.edit_tests);
        }
        if task.attempts > 0 {
            show["attempts"] = json!(task.attempts);
        }
        if let Some(failure) = &task.last_failure {
            show["lastFailure"] = json!(clip(failure, 420));
        }
        out["task"] = show;
        out["checksLeft"] = json!(self.max_iterations.saturating_sub(self.iterations));
        out
    }
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let head: String = s.chars().take(max - 1).collect();
    format!("{head}…")
}

fn start(paths: &ControlPaths, ws: &Workspace, args: &Value) -> Result<Value> {
    ws.policy_tier.ensure_mutable(&ws.id, "tca_loop", false)?;
    let input: StartArgs = serde_json::from_value(args.clone())?;
    if input.goal.trim().is_empty() || input.tasks.is_empty() {
        return Err(bad("start needs 'goal' and 'tasks': [{title, check}]"));
    }
    if input.tasks.len() > MAX_TASKS {
        return Err(bad(format!("At most {MAX_TASKS} tasks")));
    }
    if let Some(open) = all(paths)
        .iter()
        .find(|l| is_open(l) && l.project.eq_ignore_ascii_case(&ws.path))
    {
        return Err(bad(format!(
            "'{}' is still open in this project ({}); finish or abort it first",
            open.id, open.goal
        )));
    }
    let mut tasks: Vec<Task> = Vec::new();
    for (i, task) in input.tasks.into_iter().enumerate() {
        let task = Task {
            id: if task.id.is_empty() {
                format!("t{}", i + 1)
            } else {
                task.id
            },
            check: match (task.check.is_empty(), &task.new_test) {
                (false, _) => task.check,
                (true, Some(test)) => vec![format!("test:{test}"), "tests:all".to_string()],
                (true, None) => vec!["types".to_string(), "tests:all".to_string()],
            },
            title: task.title,
            depends_on: task.depends_on,
            new_test: task.new_test,
            edit_tests: task.edit_tests,
            ..Task::default()
        };
        if task.id == FINAL || tasks.iter().any(|t| t.id == task.id) {
            return Err(bad(format!("Task id '{}' is taken", task.id)));
        }
        // In order, so that there are no circles.
        if let Some(unknown) = task
            .depends_on
            .iter()
            .find(|d| !tasks.iter().any(|t| t.id == **d))
        {
            return Err(bad(format!(
                "'{}' depends on '{unknown}', which is not an earlier task",
                task.id
            )));
        }
        if checks(&json!({ "check": task.check }), paths)?.is_none() {
            return Err(bad(format!("'{}' needs a check that can fail", task.id)));
        }
        tasks.push(task);
    }
    let final_check = input
        .final_check
        .unwrap_or_else(|| ["types", "lint", "tests:all"].map(String::from).to_vec());
    checks(&json!({ "check": final_check }), paths)?
        .ok_or_else(|| bad("finalCheck needs a check that can fail"))?;
    tasks.push(Task {
        id: FINAL.to_string(),
        title: "The whole project passes its checks".to_string(),
        check: final_check,
        depends_on: tasks.iter().map(|t| t.id.clone()).collect(),
        ..Task::default()
    });

    // How many tests there are now. Their result does not matter: fixing them may be the task.
    task::report(Phase::Test, "Contando los tests de partida", None);
    let opts = checks(&json!({ "check": ["tests:all"] }), paths)?.unwrap_or_default();
    let tests_seen = run_verify_pipeline(ws, &opts).count().ran();
    task::check()?;

    let mut hasher = DefaultHasher::new();
    (&ws.path, &input.goal, SystemTime::now()).hash(&mut hasher);
    let mut state = Loop {
        id: format!("loop_{:012x}", hasher.finish() & 0xffff_ffff_ffff),
        project: ws.path.clone(),
        goal: input.goal,
        status: Status::Active,
        pause_reason: None,
        session_id: input.session_id,
        tasks,
        started_at: now(),
        updated_at: now(),
        iterations: 0,
        max_iterations: input.max_iterations.unwrap_or(40).clamp(1, 500),
        max_minutes: input.max_minutes.unwrap_or(240).clamp(1, 24 * 60),
        repeated: 0,
        last_signature: None,
        tests_seen,
        nudges: 0,
    };
    let guard = Guard::take(Path::new(&ws.path), &[]);
    write_atomic(
        &guard_file(paths, &state.id),
        &serde_json::to_string(&guard)?,
    )?;
    save(paths, &mut state)?;
    let mut out = state.brief();
    out["testsNow"] = json!(tests_seen);
    out["protected"] = json!(format!(
        "{} test files and the tests inside {} files; a task may change only its 'editTests'",
        guard.files.len(),
        guard.modules.len()
    ));
    Ok(out)
}

fn verify(paths: &ControlPaths, ws: &Workspace, state: &mut Loop) -> Result<Value> {
    if state.status == Status::Active
        && let Some(limit) = state.over_limits()
    {
        state.pause(limit);
        save(paths, state)?;
    }
    if state.status != Status::Active {
        let mut out = state.brief();
        out["ok"] = json!(state.status == Status::Done);
        return Ok(out);
    }
    let Some(at) = state.current() else {
        return Err(ExoError::IntegrityMismatch(format!(
            "'{}' has no task that can be done",
            state.id
        )));
    };
    ws.policy_tier.ensure_mutable(&ws.id, "tca_loop", false)?;
    let repo = Path::new(&ws.path);
    let step = state.tasks[at].clone();
    task::report(
        Phase::Test,
        format!("Comprobando: {}", clip(&step.title, 26)),
        Some(state.progress()),
    );

    let mut guard: Guard = fs::read_to_string(guard_file(paths, &state.id))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .ok_or_else(|| {
            ExoError::IntegrityMismatch("the copy of the tests of this loop is missing".into())
        })?;
    let (restored, broken) = guard.enforce(repo, &step.edit_tests)?;
    if !restored.is_empty() {
        exo_code::graph::invalidate_ram_graph_cache(repo);
    }

    // First half of a task with a test of its own: it has to fail.
    if let Some(test) = step.new_test.as_ref().filter(|_| !step.seen_red) {
        let opts = checks(&json!({ "check": [format!("test:{test}")] }), paths)?;
        let report = run_verify_pipeline(ws, &opts.unwrap_or_default());
        task::check()?;
        state.iterations += 1;
        let has_reason = report
            .steps
            .iter()
            .any(|s| !s.ok && s.diagnostics.as_ref().is_some_and(|d| !d.is_empty()));
        let red = !report.ok && (report.count().failed > 0 || has_reason);
        state.tasks[at].seen_red = red;
        save(paths, state)?;
        let mut out = state.brief();
        out["ok"] = json!(red);
        if !red {
            out["error"] = json!(if report.ok && report.count().ran() > 0 {
                "The new test already passes, so it does not prove the change: make it check what is missing"
            } else {
                "The new test did not run: check its name"
            });
        }
        return Ok(out);
    }

    let opts = checks(&json!({ "check": step.check }), paths)?.unwrap_or_default();
    let wants_tests = opts.wants_tests();
    let whole = opts.all_tests && opts.tests.is_empty();
    let report = run_verify_pipeline(ws, &opts);
    task::check()?;
    let tests = report.count();
    state.iterations += 1;
    state.nudges = 0;

    // A project that never had tests can still be worked on, and the answer says it has none.
    let without_tests =
        report.only_lacks_tests() && state.tests_seen == 0 && step.new_test.is_none();
    let failure = if !broken.is_empty() {
        Some(format!("protected tests: {}", broken.join("; ")))
    } else if !report.ok && !without_tests {
        Some(report.first_failure())
    } else if wants_tests && tests.ran() == 0 && (state.tests_seen > 0 || step.new_test.is_some()) {
        Some("no test ran, so nothing was proved".to_string())
    } else if whole && tests.ran() < state.tests_seen {
        Some(format!(
            "{} tests ran and there were {}: some disappeared or are ignored",
            tests.ran(),
            state.tests_seen
        ))
    } else {
        None
    };
    let current = &mut state.tasks[at];
    current.attempts += 1;
    current.last_failure = failure.clone();
    current.done = failure.is_none();
    match &failure {
        None => {
            state.repeated = 0;
            state.last_signature = None;
            if whole {
                state.tests_seen = state.tests_seen.max(tests.ran());
            }
            // What the task wrote is part of the tests to protect from now on.
            guard.renew(repo);
            write_atomic(
                &guard_file(paths, &state.id),
                &serde_json::to_string(&guard)?,
            )?;
            if state.tasks.iter().all(|t| t.done) {
                state.status = Status::Done;
            }
        }
        Some(why) => {
            // Without numbers: lines move and values change while the problem is the same.
            let first = why.lines().next().unwrap_or_default();
            let signature = first.replace(|c: char| c.is_ascii_digit(), "");
            state.repeated = if state.last_signature.as_ref() == Some(&signature) {
                state.repeated + 1
            } else {
                1
            };
            state.last_signature = Some(signature);
            if state.repeated >= SAME_FAILURE_LIMIT {
                state.pause(format!(
                    "the same failure {SAME_FAILURE_LIMIT} times in a row: {}",
                    clip(why, 300)
                ));
            } else if let Some(limit) = state.over_limits() {
                state.pause(limit);
            }
        }
    }
    save(paths, state)?;

    let mut out = state.brief();
    out["ok"] = json!(failure.is_none());
    if let Some(why) = failure {
        out["error"] = json!(clip(&why, 600));
        out["verify"] = brief_verify(&report);
    } else {
        out["closed"] = json!(step.id);
        out["tests"] = json!(tests);
        if without_tests {
            out["warning"] =
                json!("zero_tests_executed: this project has no tests, so none proved this");
        }
    }
    if !restored.is_empty() {
        out["restoredTests"] = json!(restored);
        out["note"] = json!(
            "Protected tests had been changed and were put back; the rest of your work is intact"
        );
    }
    Ok(out)
}

pub fn run_loop(paths: &ControlPaths, ws: &Workspace, args: &Value) -> Result<Value> {
    let id = args.get("id").and_then(Value::as_str);
    match args.get("action").and_then(Value::as_str).unwrap_or("next") {
        "start" => start(paths, ws, args),
        "next" => Ok(find(paths, ws, id)?.brief()),
        "verify" => verify(paths, ws, &mut find(paths, ws, id)?),
        "status" => {
            let state = find(paths, ws, id)?;
            let mut out = state.brief();
            out["goal"] = json!(state.goal);
            out["tasks"] = state
                .tasks
                .iter()
                .map(|t| {
                    let mark = if t.done { "done" } else { "pending" };
                    json!(format!(
                        "{} [{mark}] {} (attempts {})",
                        t.id, t.title, t.attempts
                    ))
                })
                .collect();
            Ok(out)
        }
        "abort" => {
            let mut state = find(paths, ws, id)?;
            if is_open(&state) {
                state.status = Status::Aborted;
                save(paths, &mut state)?;
            }
            Ok(json!({ "ok": true, "loop": state.id, "status": state.status }))
        }
        other => Err(bad(format!(
            "Unknown action '{other}'. Use: start, next, verify, status, abort"
        ))),
    }
}

/// The work left open in the project, in a line.
pub fn open_goal(paths: &ControlPaths, ws: &Workspace) -> Option<String> {
    let state = find(paths, ws, None).ok().filter(is_open)?;
    let done = state.tasks.iter().filter(|t| t.done).count();
    let goal = crate::calls::shorten(&state.goal, 100);
    Some(format!(
        "{} ({done}/{} done, {:?}): {goal}",
        state.id,
        state.tasks.len(),
        state.status
    ))
}

/// Only from the terminal of the user: going on after a pause is their decision.
pub fn resume(paths: &ControlPaths, ws: &Workspace, id: Option<&str>) -> Result<Value> {
    let mut state = find(paths, ws, id)?;
    if state.status != Status::Paused {
        return Err(bad(format!("'{}' is not paused", state.id)));
    }
    state.status = Status::Active;
    state.pause_reason = None;
    state.repeated = 0;
    state.nudges = 0;
    state.max_iterations = state.max_iterations.max(state.iterations + 10);
    let minutes = now().saturating_sub(state.started_at) / 60;
    state.max_minutes = state.max_minutes.max(minutes + 60);
    save(paths, &mut state)?;
    Ok(state.brief())
}

/// The conversation that started a loop has its id written in the transcript.
fn mentions(transcript: &Path, id: &str) -> bool {
    const TAIL: u64 = 16 * 1024 * 1024;
    let read = || -> std::io::Result<Vec<u8>> {
        let mut file = fs::File::open(transcript)?;
        let len = file.metadata()?.len();
        file.seek(SeekFrom::Start(len.saturating_sub(TAIL)))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    read().is_ok_and(|bytes| String::from_utf8_lossy(&bytes).contains(id))
}

/// Answer for the Stop hook of Claude Code: `None` lets the turn end.
/// It only speaks to the session that started the loop, and gives up after insisting three times.
pub fn hook_stop(paths: &ControlPaths, input: &Value) -> Option<Value> {
    let session = input["session_id"].as_str()?;
    let transcript = Path::new(input["transcript_path"].as_str().unwrap_or(""));
    let mut state = all(paths).into_iter().find(|l| {
        l.status == Status::Active
            && match &l.session_id {
                Some(owner) => owner == session,
                None => mentions(transcript, &l.id),
            }
    })?;
    if state.nudges >= 3 || state.over_limits().is_some() {
        return None;
    }
    state.session_id = Some(session.to_string());
    state.nudges += 1;
    let (done, total) = state.progress();
    let title = state.current().map(|i| state.tasks[i].title.clone())?;
    save(paths, &mut state).ok()?;
    Some(json!({
        "decision": "block",
        "reason": format!(
            "{} has {done} of {total} tasks verified. Pending: \"{title}\". Go on with it and close it with tca_loop(action=\"verify\"). If it cannot be done, or the user asked to stop, use action=\"abort\" and say why.",
            state.id
        ),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use exo_core::workspaces::resolve_workspace;

    #[test]
    fn a_task_closes_only_with_real_proof() {
        let root = std::env::temp_dir().join(format!("tca_loop_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let repo = root.join("repo");
        fs::create_dir_all(repo.join("src")).expect("src");
        fs::write(
            repo.join("Cargo.toml"),
            "[package]\nname = \"l\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .expect("manifest");
        let lib = repo.join("src/lib.rs");
        let good_tests = "#[cfg(test)]\nmod tests {\n    #[test]\n    fn one() {\n        assert_eq!(super::one(), 1);\n    }\n}\n";
        let put = |code: &str, tests: &str| {
            fs::write(&lib, format!("{code}\n\n{tests}")).expect("lib");
        };
        put("pub fn one() -> u8 {\n    2\n}", good_tests);
        let paths = ControlPaths::from_root(root.clone());
        let ws = resolve_workspace(&paths, Some(&repo.to_string_lossy())).expect("ws");
        let run = |args: Value| run_loop(&paths, &ws, &args).expect("loop");

        let begun = run(
            json!({ "action": "start", "goal": "one", "finalCheck": ["tests:all"], "tasks": [
                { "title": "fix one", "check": ["tests:all"] },
                { "title": "add two", "newTest": "two", "editTests": ["src/lib.rs"], "dependsOn": ["t1"] },
            ]}),
        );
        assert_eq!(
            (&begun["testsNow"], &begun["task"]["id"]),
            (&json!(1), &json!("t1"))
        );
        assert!(begun.to_string().len() < 1_000);
        assert!(
            run_loop(
                &paths,
                &ws,
                &json!({ "action": "start", "goal": "x", "tasks": [{}] })
            )
            .is_err()
        );

        // Cheating: the test goes back to how it was and the task stays open.
        put(
            "pub fn one() -> u8 {\n    2\n}",
            &good_tests.replace(", 1", ", 2"),
        );
        let out = run(json!({ "action": "verify" }));
        assert_eq!(
            (&out["ok"], &out["restoredTests"]),
            (&json!(false), &json!(["src/lib.rs"]))
        );
        assert!(
            out["error"].as_str().is_some_and(|e| e.contains("one")),
            "{out}"
        );

        // The hook speaks only to its own conversation.
        let id = begun["loop"].as_str().expect("id");
        let talk = root.join("talk.jsonl");
        fs::write(&talk, format!("... {id} ...")).expect("talk");
        let ask = |session: &str, file: &Path| {
            hook_stop(
                &paths,
                &json!({ "session_id": session, "transcript_path": file }),
            )
        };
        assert!(ask("other", &root.join("none")).is_none());
        assert!(ask("mine", &talk).is_some_and(|v| v["decision"] == "block"));
        assert!(ask("other", &talk).is_none());

        put("pub fn one() -> u8 {\n    1\n}", good_tests);
        let out = run(json!({ "action": "verify" }));
        assert_eq!(
            (&out["closed"], &out["task"]["id"]),
            (&json!("t1"), &json!("t2")),
            "{out}"
        );

        // The new test has to be seen failing.
        let both = good_tests.replace("mod tests {", "mod tests {\n    #[test]\n    fn two() {\n        assert_eq!(super::two(), 2);\n    }\n");
        assert_eq!(run(json!({ "action": "verify" }))["ok"], false);
        put("pub fn one() -> u8 {\n    1\n}", &both);
        assert_eq!(run(json!({ "action": "verify" }))["ok"], true);
        put(
            "pub fn one() -> u8 {\n    1\n}\npub fn two() -> u8 {\n    2\n}",
            &both,
        );
        assert_eq!(run(json!({ "action": "verify" }))["closed"], "t2");
        let end = run(json!({ "action": "verify" }));
        assert_eq!(
            (&end["status"], &end["tests"]["passed"]),
            (&json!("done"), &json!(2)),
            "{end}"
        );
        assert!(ask("mine", &talk).is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_project_without_tests_can_end_and_says_that_nothing_was_tested() {
        let root = std::env::temp_dir().join(format!("tca_loop_none_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let repo = root.join("repo");
        fs::create_dir_all(repo.join("src")).expect("src");
        let manifest =
            "[package]\nname = \"n\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n";
        fs::write(repo.join("Cargo.toml"), manifest).expect("manifest");
        let lib = "pub fn one() -> u8 {\n    1\n}\n";
        fs::write(repo.join("src/lib.rs"), lib).expect("lib");
        let paths = ControlPaths::from_root(root.clone());
        let ws = resolve_workspace(&paths, Some(&repo.to_string_lossy())).expect("ws");
        let run = |args: Value| run_loop(&paths, &ws, &args).expect("loop");

        let begun = run(
            json!({ "action": "start", "goal": "g", "finalCheck": ["tests:all"],
            "tasks": [{ "title": "write it", "check": ["types"] }] }),
        );
        assert_eq!(begun["testsNow"], 0);
        let first = run(json!({ "action": "verify" }));
        assert_eq!(
            (&first["ok"], &first["warning"]),
            (&json!(true), &Value::Null)
        );
        let end = run(json!({ "action": "verify" }));
        assert_eq!(end["status"], "done", "{end}");
        let warning = end["warning"].as_str().unwrap_or_default();
        assert!(warning.starts_with("zero_tests_executed"), "{end}");
        let _ = fs::remove_dir_all(&root);
    }
}
