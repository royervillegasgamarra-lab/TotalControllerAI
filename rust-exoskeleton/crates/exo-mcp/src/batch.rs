//! `tca_batch`: edit, check and read again in one call.
//!
//! What the edit broke is told apart from what was already broken: an edit is not undone for
//! errors that the project had before it.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use exo_code::edit_tx::{
    EditOptions, EditTxReport, FileEditOp, apply_edits, cargo_lockfiles_for, keep_failed_ops,
    ops_from_args,
};
use exo_code::episodes;
use exo_code::graph::invalidate_ram_graph_cache;
use exo_code::read::{ReadSpec, read_many};
use exo_code::verify::{VerifyOptions, VerifyReport, run_verify_pipeline};
use exo_core::checkpoint::rollback_transaction;
use exo_core::config::ControlPaths;
use exo_core::git_info::run_git;
use exo_core::workspaces::Workspace;
use exo_core::{ExoError, Result, task};
use serde_json::{Value, json};

/// One failure, without what changes when lines move.
type Signature = (String, String, String, String);

/// What a check found in a known state of the project.
#[derive(Clone, Default)]
struct Findings {
    failed_steps: Vec<String>,
    signatures: Vec<Signature>,
}

fn findings(report: &VerifyReport) -> Findings {
    let mut out = Findings::default();
    for step in report.steps.iter().filter(|s| !s.ok) {
        out.failed_steps.push(step.step.clone());
        let found = step.diagnostics.as_deref().unwrap_or_default();
        for d in found {
            if let Some(test) = &d.test {
                // A red test is the same red test whatever values it shows this time.
                let test = test.clone();
                let place = step.workspace.clone().unwrap_or_default();
                out.signatures
                    .push((step.step.clone(), place, test, String::new()));
                continue;
            }
            out.signatures.push((
                step.step.clone(),
                d.file.clone().unwrap_or_default().replace('\\', "/"),
                d.code.clone().unwrap_or_default(),
                d.message.lines().next().unwrap_or_default().to_string(),
            ));
        }
        if found.is_empty() {
            // No parser understood it: only an identical output counts as the same failure.
            let text = step.failure_brief();
            out.signatures
                .push((step.step.clone(), String::new(), String::new(), text));
        }
    }
    out
}

/// Position in `now` of the failures that `before` does not explain.
fn new_failures(before: &Findings, now: &Findings) -> Vec<usize> {
    let mut left = before.signatures.clone();
    (0..now.signatures.len())
        .filter(
            |&i| match left.iter().position(|s| *s == now.signatures[i]) {
                Some(at) => {
                    left.swap_remove(at);
                    false
                }
                None => true,
            },
        )
        .collect()
}

/// Identifies the exact content of a git project, so a result can be reused only for it.
fn state_of(repo: &Path) -> Option<String> {
    let head = run_git(repo, &["rev-parse", "HEAD"])?;
    let changes = run_git(repo, &["diff", "HEAD", "--no-ext-diff", "--binary"])?;
    let new = run_git(repo, &["ls-files", "--others", "--exclude-standard"])?;
    let mut text = format!("{head}\n{changes}\n");
    for file in new.lines().take(2_000) {
        let hash = std::fs::read_to_string(repo.join(file.trim_matches('"')))
            .map_or_else(|e| e.to_string(), |t| exo_code::diff::content_hash(&t));
        text.push_str(&format!("{file} {hash}\n"));
    }
    Some(exo_code::diff::content_hash(&text))
}

/// Last results, by project, state and checks made.
static KNOWN: Mutex<Option<HashMap<String, Findings>>> = Mutex::new(None);

fn recall(key: &str) -> Option<Findings> {
    let known = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
    known.as_ref()?.get(key).cloned()
}

fn remember(key: String, findings: Findings) {
    let mut known = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
    let known = known.get_or_insert_default();
    if known.len() >= 64 {
        known.clear();
    }
    known.insert(key, findings);
}

/// `check: ["types", "lint", "format", "tests", "tests:all", "test:name"]`. Without it, everything
/// the project has, with the tests the change can affect. An empty list checks only the syntax.
pub fn checks(args: &Value, paths: &ControlPaths) -> Result<Option<VerifyOptions>> {
    let flag = |key: &str, default: bool| args.get(key).and_then(Value::as_bool).unwrap_or(default);
    let mut opts = VerifyOptions {
        auto_tests: flag("autoTests", true),
        tests_requested: flag("autoTests", false),
        skip_tsc: flag("skipTsc", false),
        stop_early: true,
        ast_cache_dir: Some(paths.ast_cache_dir.clone()),
        control_paths: Some(paths.clone()),
        ..VerifyOptions::default()
    };
    let Some(list) = args.get("check") else {
        return Ok(Some(opts));
    };
    let list = crate::json_str_vec(Some(list));
    if list.iter().all(|c| c == "syntax") {
        return Ok(None);
    }
    opts.auto_tests = false;
    opts.tests_requested = false;
    opts.skip_tsc = true;
    opts.skip_lint = true;
    opts.skip_format = true;
    opts.skip_arch = true;
    for check in &list {
        match check.as_str() {
            "syntax" => {}
            "types" => {
                opts.skip_tsc = false;
                opts.check_types = true;
            }
            "lint" => opts.skip_lint = false,
            "format" => opts.skip_format = false,
            "arch" => opts.skip_arch = false,
            "tests" | "tests:affected" => {
                opts.auto_tests = true;
                opts.tests_requested = true;
            }
            "tests:all" => opts.all_tests = true,
            other => match other.strip_prefix("test:").map(str::trim) {
                Some(name) if !name.is_empty() => opts.tests.push(name.to_string()),
                _ => {
                    return Err(ExoError::InvalidInput(format!(
                        "Unknown check '{other}'. Use: syntax, types, lint, format, arch, tests, tests:all, test:<name or file>"
                    )));
                }
            },
        }
    }
    Ok(Some(opts))
}

/// What is worth telling of a check. A step that went well fits in a line.
pub fn brief_verify(report: &VerifyReport) -> Value {
    let steps: Vec<Value> = report
        .steps
        .iter()
        .map(|step| {
            if !step.ok {
                return serde_json::to_value(step).unwrap_or_default();
            }
            let tests = step
                .tests
                .map(|t| {
                    let ignored = match t.ignored {
                        0 => String::new(),
                        n => format!(", {n} ignored"),
                    };
                    format!(": {} passed{ignored}", t.passed)
                })
                .unwrap_or_default();
            let place = step
                .workspace
                .as_ref()
                .map(|w| format!(" in {w}"))
                .unwrap_or_default();
            json!(format!("{}{place} ok{tests} ({} ms)", step.step, step.ms))
        })
        .collect();
    let mut out = json!({ "ok": report.ok, "profile": report.profile, "totalMs": report.total_ms, "steps": steps });
    if let Some(reason) = report.reason {
        out["reason"] = json!(reason);
    }
    let has_code = !report.target_files.is_empty();
    if report.ok && has_code && !report.tested() && report.oracle.is_none() {
        out["tests"] = json!("none ran");
    }
    if report.degraded_for_ram {
        out["degradedForRam"] = json!(true);
    }
    if let Some(oracle) = &report.oracle {
        out["oracle"] = oracle.clone();
    }
    out
}

fn edit_failure(paths: &ControlPaths, ops: &[FileEditOp], err: ExoError) -> Result<Value> {
    let correctable = matches!(
        err,
        ExoError::InvalidInput(_) | ExoError::NotFound(_) | ExoError::IntegrityMismatch(_)
    );
    // Not worth it for an edit as short as its correction.
    let bytes: usize = ops
        .iter()
        .map(|o| o.old_text.len() + o.new_text.len())
        .sum();
    if !correctable || bytes < 400 {
        return Err(err);
    }
    let Some(id) = keep_failed_ops(paths, ops) else {
        return Err(err);
    };
    Ok(json!({
        "ok": false,
        "applied": false,
        "error": err.to_string(),
        "patchId": id,
        "retry": "Call again with this patchId and only the corrected fields: ops:[{index, ...}]",
    }))
}

pub fn run_edit(paths: &ControlPaths, ws: &Workspace, args: &Value) -> Result<Value> {
    let ops = ops_from_args(paths, args)?;
    let apply = args.get("apply").and_then(Value::as_bool).unwrap_or(false);
    let options = EditOptions {
        dry_run: !apply,
        expected_intent_digest: args.get("intentDigest").and_then(Value::as_str),
        operator_override: false,
        format: args.get("format").and_then(Value::as_bool).unwrap_or(false),
    };
    let label = args
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or("edit-tx");
    match apply_edits(paths, ws, label, &ops, options) {
        Ok(report) => Ok(json!({ "applied": report.applied, "result": report })),
        Err(err) => edit_failure(paths, &ops, err),
    }
}

/// Remembers what failed or what fixed it, and brings back what fixed it before.
pub fn learn(
    paths: &ControlPaths,
    repo: &Path,
    report: &VerifyReport,
    edited: &[String],
    out: &mut Value,
) {
    if task::is_cancelled() {
        return;
    }
    if report.ok {
        if let Some(id) = episodes::passed(paths, repo, report) {
            out["learned"] = json!(id);
        }
    } else if let Some(hint) = episodes::failed(paths, repo, report, edited) {
        out["hint"] = hint;
    }
}

struct Attempt<'a> {
    paths: &'a ControlPaths,
    ws: &'a Workspace,
    label: &'a str,
    ops: &'a [FileEditOp],
    format: bool,
}

impl Attempt<'_> {
    fn apply(&self) -> Result<EditTxReport> {
        let options = EditOptions {
            format: self.format,
            ..EditOptions::default()
        };
        apply_edits(self.paths, self.ws, self.label, self.ops, options)
    }

    fn undo(&self, edit: &EditTxReport) -> Result<()> {
        let id = edit
            .checkpoint_id
            .as_deref()
            .ok_or_else(|| ExoError::NotFound("the edit reported no checkpoint".to_string()))?;
        rollback_transaction(self.paths, id)?;
        invalidate_ram_graph_cache(Path::new(&self.ws.path));
        Ok(())
    }
}

pub fn run_batch(paths: &ControlPaths, ws: &Workspace, args: &Value) -> Result<Value> {
    let started = Instant::now();
    let repo = Path::new(&ws.path);
    let reads: Vec<ReadSpec> = match args.get("read") {
        Some(list) => serde_json::from_value(list.clone())?,
        None => Vec::new(),
    };
    let has_edit = ["ops", "edit", "patch", "patchId"]
        .iter()
        .any(|k| args.get(k).is_some());
    let mut out = json!({ "ok": true });
    if has_edit {
        out = edit_and_check(paths, ws, args)?;
    } else if let Some(opts) = args.get("check").map(|_| checks(args, paths)).transpose()? {
        let report = run_verify_pipeline(ws, &opts.unwrap_or_default());
        out = json!({ "ok": report.ok, "verify": brief_verify(&report) });
        learn(paths, repo, &report, &[], &mut out);
    } else if reads.is_empty() {
        return Err(ExoError::InvalidInput(
            "Nothing to do: pass 'ops', 'patch', 'patchId', 'check' or 'read'".to_string(),
        ));
    }
    if !reads.is_empty() {
        let (text, failed) = read_many(repo, Some(&paths.versions_dir()), &reads);
        out["__exoText"] = json!(text);
        if failed > 0 {
            out["readErrors"] = json!(failed);
        }
    }
    out["totalMs"] = json!(started.elapsed().as_millis() as u64);
    Ok(out)
}

fn edit_and_check(paths: &ControlPaths, ws: &Workspace, args: &Value) -> Result<Value> {
    let repo = Path::new(&ws.path);
    let ops = ops_from_args(paths, args)?;
    let opts = checks(args, paths)?;
    let keep = args.get("onFail").and_then(Value::as_str) == Some("keep")
        || args.get("rollbackOnVerifyFail").and_then(Value::as_bool) == Some(false);
    let attempt = Attempt {
        paths,
        ws,
        label: args
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or("batch-tx"),
        ops: &ops,
        format: args.get("format").and_then(Value::as_bool).unwrap_or(true),
    };
    // Which checks were made is part of what makes two results comparable.
    let key = |state: &str, files: &[String]| {
        format!(
            "{}|{state}|{files:?}|{}",
            ws.path,
            args.get("check").unwrap_or(&Value::Null)
        )
    };
    let base = opts.as_ref().and_then(|_| state_of(repo));

    let mut edit = match attempt.apply() {
        Ok(edit) => edit,
        Err(err) => return edit_failure(paths, &ops, err),
    };
    let Some(mut opts) = opts else {
        return Ok(json!({ "ok": true, "applied": true, "rolledBack": false, "edit": edit }));
    };
    let files: Vec<String> = edit
        .edits
        .iter()
        .filter(|e| e.hash.is_some())
        .map(|e| e.path.clone())
        .collect();
    opts.files = files.clone();
    let verify = run_verify_pipeline(ws, &opts);
    let now = findings(&verify);
    // A cancelled check says nothing about the edit, and nobody will read this reply.
    let cancelled = task::is_cancelled();
    // Nothing broke, but nothing was proved either: the edit stays and the answer is not "ok".
    let unproven = verify.only_lacks_tests();
    if verify.ok || ((keep || unproven) && !cancelled) {
        if let Some(state) = state_of(repo) {
            remember(key(&state, &files), now);
        }
        let mut out = json!({
            "ok": verify.ok,
            "applied": true,
            "rolledBack": false,
            "edit": edit,
            "verify": brief_verify(&verify),
        });
        if unproven {
            out["reason"] = json!(verify.reason);
            out["note"] = json!(
                "The edit is in place and broke nothing, but no test ran, so it is not proved."
            );
        }
        learn(paths, repo, &verify, &files, &mut out);
        return Ok(out);
    }

    let mut out = json!({ "ok": false, "applied": false, "rolledBack": true });
    if !cancelled {
        learn(paths, repo, &verify, &files, &mut out);
    }
    if let Err(err) = attempt.undo(&edit) {
        out["rolledBack"] = json!(false);
        out["rollbackError"] = json!(err.to_string());
        out["applied"] = json!(true);
        out["verify"] = brief_verify(&verify);
        return Ok(out);
    }
    if cancelled {
        return Err(ExoError::Cancelled);
    }
    episodes::undone(repo);

    // The project is as it was: what fails now was already failing.
    let base_key = base.as_deref().map(|state| key(state, &files));
    let touched_only = now
        .signatures
        .iter()
        .all(|(_, file, _, _)| files.iter().any(|f| !file.is_empty() && file.ends_with(f)));
    let before = match base_key.as_deref().and_then(recall) {
        Some(known) => Some(known),
        // Compiler errors only in the edited files: checking again would tell nothing.
        None if touched_only && !now.failed_steps.iter().any(|s| is_test_step(s)) => None,
        None => {
            task::report(task::Phase::Compile, "Comprobando cómo estaba antes", None);
            // This run must not leave a lockfile that was not there.
            let locks: Vec<_> = cargo_lockfiles_for(repo, &files)
                .into_iter()
                .map(|rel| repo.join(rel))
                .map(|path| (std::fs::read(&path).ok(), path))
                .collect();
            let found = findings(&run_verify_pipeline(ws, &opts));
            for (old, path) in locks {
                match old {
                    None if path.exists() => std::fs::remove_file(&path)?,
                    Some(old) if std::fs::read(&path).ok().as_ref() != Some(&old) => {
                        std::fs::write(&path, old)?;
                    }
                    _ => {}
                }
            }
            if task::is_cancelled() {
                return Err(ExoError::Cancelled);
            }
            if let Some(key) = base_key {
                remember(key, found.clone());
            }
            Some(found)
        }
    };
    if let Some(before) = &before {
        let fresh = new_failures(before, &now);
        out["alreadyFailing"] = json!(now.signatures.len() - fresh.len());
        if fresh.is_empty() {
            edit = attempt.apply()?;
            return Ok(json!({
                "ok": true,
                "applied": true,
                "rolledBack": false,
                "alreadyFailing": now.signatures.len(),
                "note": "Every failure was there before this edit, so it was kept. Later checks may not have run.",
                "edit": edit,
                "verify": brief_verify(&verify),
            }));
        }
        if fresh.len() < now.signatures.len() {
            let brief: Vec<Value> = fresh
                .iter()
                .map(|&i| {
                    let (step, file, name, message) = &now.signatures[i];
                    json!(format!("{step} {file} {name}: {message}"))
                })
                .collect();
            out["newFailures"] = json!(brief);
        }
    }
    out["verify"] = brief_verify(&verify);
    if let Some(id) = keep_failed_ops(paths, &ops) {
        out["patchId"] = json!(id);
        out["retry"] = json!(
            "The edit was undone. Call again with this patchId and only what changes: ops:[{index, ...}]"
        );
    }
    Ok(out)
}

fn is_test_step(step: &str) -> bool {
    step.contains("test") || step == "readiness" || step == "architecture"
}

#[cfg(test)]
mod tests {
    use super::*;
    use exo_core::workspaces::resolve_workspace;
    use std::fs;

    /// A small crate with one error of its own.
    fn project(tag: &str, code: &str) -> (ControlPaths, Workspace, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("tca_batch_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let repo = root.join("repo");
        fs::create_dir_all(repo.join("src")).expect("src");
        fs::write(
            repo.join("Cargo.toml"),
            "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .expect("manifest");
        fs::write(repo.join("src/lib.rs"), code).expect("lib");
        let paths = ControlPaths::from_root(root);
        let ws = resolve_workspace(&paths, Some(&repo.to_string_lossy())).expect("workspace");
        (paths, ws, repo)
    }

    #[test]
    fn keeps_good_edits_despite_old_failures_and_undoes_bad_ones() {
        let code = "pub fn a() -> u8 {\n    1\n}\n\n#[test]\nfn old_failure() {\n    assert_eq!(a(), 9);\n}\n\n#[test]\nfn good() {\n    assert!(a() > 0);\n}\n";
        let (paths, ws, repo) = project("base", code);
        let run = |from: &str, to: &str| {
            let args = json!({ "check": ["tests"], "read": [{ "target": "src/lib.rs", "endLine": 2 }],
                "ops": [{ "path": "src/lib.rs", "oldText": from, "newText": to }] });
            run_batch(&paths, &ws, &args).expect("batch")
        };
        let kept = run("    1\n", "    2\n");
        assert_eq!(
            (&kept["ok"], &kept["alreadyFailing"]),
            (&json!(true), &json!(1)),
            "{kept}"
        );
        assert!(
            kept["__exoText"]
                .as_str()
                .is_some_and(|t| t.contains("    2") || t.contains("a() -> u8"))
        );
        assert!(
            fs::read_to_string(repo.join("src/lib.rs"))
                .expect("lib")
                .contains("    2\n")
        );

        let undone = run("    2\n", "    0\n");
        assert_eq!(
            (&undone["ok"], &undone["rolledBack"]),
            (&json!(false), &json!(true)),
            "{undone}"
        );
        assert!(
            undone["newFailures"][0]
                .as_str()
                .is_some_and(|t| t.contains("good")),
            "{undone}"
        );
        assert!(undone["patchId"].is_string());
        assert!(
            fs::read_to_string(repo.join("src/lib.rs"))
                .expect("lib")
                .contains("    2\n")
        );
        let _ = fs::remove_dir_all(&paths.control_root);
    }

    #[test]
    fn an_edit_without_the_tests_that_were_asked_for_stays_but_is_not_ok() {
        let code = "pub fn a() -> u8 {\n    1\n}\n";
        let (paths, ws, root) = project("zero", code);
        let ops = json!([{ "path": "src/lib.rs", "oldText": "    1\n", "newText": "    2\n" }]);
        let args = json!({ "ops": ops, "check": ["tests"] });
        let out = run_batch(&paths, &ws, &args).expect("batch");
        assert_eq!(
            (&out["ok"], &out["applied"], &out["rolledBack"]),
            (&json!(false), &json!(true), &json!(false)),
            "{out}"
        );
        assert_eq!(out["reason"], "zero_tests_executed");
        assert_eq!(out["verify"]["reason"], "zero_tests_executed");
        let now = fs::read_to_string(Path::new(&ws.path).join("src/lib.rs")).expect("lib");
        assert!(now.contains("    2\n"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn failures_are_compared_one_by_one() {
        let sig = |m: &str| {
            (
                "s".to_string(),
                "f".to_string(),
                String::new(),
                m.to_string(),
            )
        };
        let set = |list: &[&str]| Findings {
            failed_steps: vec!["s".to_string()],
            signatures: list.iter().map(|m| sig(m)).collect(),
        };
        assert!(new_failures(&set(&["a", "b"]), &set(&["b"])).is_empty());
        assert_eq!(new_failures(&set(&["a"]), &set(&["a", "a"])), [1]);
        assert!(
            checks(
                &json!({ "check": ["typo"] }),
                &ControlPaths::from_root("x".into())
            )
            .is_err()
        );
    }
}
