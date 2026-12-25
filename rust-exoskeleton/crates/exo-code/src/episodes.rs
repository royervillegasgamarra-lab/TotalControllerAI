//! What went wrong and what fixed it, learned from checked work.
//!
//! When a check fails, the files involved are kept as they were. When the same check passes later,
//! the difference between both is what fixed it: an episode. The next time the same error shows
//! up in that project, the episode comes with it as a hint. A hint that does not help is retired.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use exo_core::Result;
use exo_core::config::{ControlPaths, normalize_rel_path};
use exo_core::privacy::{is_sensitive_path, redact_secrets};
use exo_core::shelf;
use exo_core::trajectories::error_signature;
use exo_core::workspaces::project_key;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::diff::{content_hash, unified};
use crate::verify::VerifyReport;

const MAX_EPISODES: usize = 200;
const MAX_FILES: usize = 6;
const MAX_FILE_BYTES: u64 = 400 * 1024;
/// A longer change is not a lesson, it is a piece of work.
const MAX_FIX_LINES: usize = 24;
const MAX_FIX_BYTES: usize = 1_200;
const HINT_BYTES: usize = 400;
const WINDOW: Duration = Duration::from_secs(45 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// Seen to work once.
    Candidate,
    /// Its hint was followed by a pass.
    Validated,
    /// It helped in two different files.
    Active,
    /// It misled more than it helped.
    Retired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    /// Compiler code, or name of the test.
    code: String,
    /// The message without names, numbers and paths.
    shape: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Episode {
    pub id: String,
    pub project: String,
    pub error: Failure,
    pub file: String,
    /// From what failed to what passed.
    pub fix: String,
    pub state: State,
    #[serde(default)]
    pub helped_in: BTreeSet<String>,
    #[serde(default)]
    pub misled: u32,
    pub seen: u32,
    pub last_used_at: String,
}

/// A failure waiting for its solution.
struct Open {
    at: Instant,
    steps: Vec<String>,
    errors: Vec<Failure>,
    files: Vec<(String, String)>,
    /// Hashes of those files after the failed edit was undone.
    undone: Vec<String>,
    hinted: Vec<String>,
}

static OPEN: Mutex<Option<HashMap<String, Open>>> = Mutex::new(None);

fn with_open<T>(f: impl FnOnce(&mut HashMap<String, Open>) -> T) -> T {
    let mut open = OPEN.lock().unwrap_or_else(PoisonError::into_inner);
    f(open.get_or_insert_default())
}

fn store(paths: &ControlPaths) -> PathBuf {
    paths.memory_dir.join("episodes.json")
}

pub fn load(paths: &ControlPaths) -> Vec<Episode> {
    shelf::read(&store(paths))
        .ok()
        .flatten()
        .unwrap_or_default()
}

fn save(paths: &ControlPaths, mut list: Vec<Episode>) -> Result<()> {
    if list.len() > MAX_EPISODES {
        // The retired and the oldest go first.
        list.sort_by(|a, b| {
            (a.state == State::Retired)
                .cmp(&(b.state == State::Retired))
                .then_with(|| b.last_used_at.cmp(&a.last_used_at))
        });
        list.truncate(MAX_EPISODES);
    }
    shelf::write(&store(paths), &list)
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

fn errors_of(report: &VerifyReport) -> Vec<Failure> {
    let mut out: Vec<Failure> = Vec::new();
    for d in report
        .steps
        .iter()
        .filter(|s| !s.ok)
        .flat_map(|s| s.diagnostics.as_deref().unwrap_or_default())
    {
        let message: String = redact_secrets(&d.message).chars().take(400).collect();
        let failure = Failure {
            code: d.test.clone().or(d.code.clone()).unwrap_or_default(),
            shape: error_signature(&message),
            message,
        };
        if !failure.shape.is_empty() && !out.contains(&failure) && out.len() < 3 {
            out.push(failure);
        }
    }
    out
}

fn words(text: &str) -> BTreeSet<&str> {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|w| w.len() > 1)
        .collect()
}

/// Same code, same shape and at least half of the words in common.
fn alike(a: &Failure, b: &Failure) -> bool {
    if a.code != b.code || a.shape != b.shape {
        return false;
    }
    let (x, y) = (words(&a.message), words(&b.message));
    let common = x.intersection(&y).count();
    common * 2 >= x.union(&y).count()
}

fn cut(text: &str, bytes: usize) -> &str {
    &text[..text.floor_char_boundary(bytes.min(text.len()))]
}

/// Notes a failed check, to be called before the edit is undone. Returns what fixed it before.
pub fn failed(
    paths: &ControlPaths,
    repo: &Path,
    report: &VerifyReport,
    edited: &[String],
) -> Option<Value> {
    let errors = errors_of(report);
    if errors.is_empty() {
        return None;
    }
    let project = project_key(repo);
    let folder = repo.to_string_lossy().to_string();
    // Another session may be learning at the same time, and in the same file.
    let own = shelf::hold(&paths.memory_dir).ok()?;
    let mut list = load(paths);

    // The hints given for this very error did not solve it.
    let before = with_open(|open| open.remove(&folder)).filter(|o| o.at.elapsed() < WINDOW);
    let mut changed = false;
    if let Some(before) = &before {
        for id in &before.hinted {
            if let Some(e) = list.iter_mut().find(|e| e.id == *id)
                && errors.iter().any(|now| alike(&e.error, now))
            {
                e.misled += 1;
                if e.misled as usize > e.helped_in.len() + 1 {
                    e.state = State::Retired;
                }
                changed = true;
            }
        }
    }

    let mut hints: Vec<&mut Episode> = list
        .iter_mut()
        .filter(|e| {
            e.project == project
                && e.state != State::Retired
                && errors.iter().any(|now| alike(&e.error, now))
        })
        .collect();
    hints.sort_by_key(|e| std::cmp::Reverse((e.helped_in.len(), e.seen)));
    hints.truncate(2);
    let share = HINT_BYTES / hints.len().max(1);
    let mut hinted = Vec::new();
    let mut said = Vec::new();
    for e in hints {
        e.last_used_at = now();
        changed = true;
        hinted.push(e.id.clone());
        let head = format!("{} fixed before in {}:\n", e.id, e.file);
        let fix = cut(&e.fix, share.saturating_sub(head.len()));
        said.push(format!("{head}{fix}"));
    }
    if changed {
        let _ = save(paths, list);
    }
    drop(own);

    let named = report
        .steps
        .iter()
        .flat_map(|s| s.diagnostics.as_deref().unwrap_or_default())
        .filter_map(|d| d.file.as_deref());
    let mut names: Vec<String> = Vec::new();
    for name in edited.iter().map(String::as_str).chain(named) {
        let rel = normalize_rel_path(Path::new(name));
        if !names.contains(&rel) && names.len() < MAX_FILES {
            names.push(rel);
        }
    }
    let files = names
        .into_iter()
        .filter_map(|rel| {
            let path = repo.join(&rel);
            let small = fs::metadata(&path).is_ok_and(|m| m.len() <= MAX_FILE_BYTES);
            (small && !is_sensitive_path(&path))
                .then(|| fs::read_to_string(&path).ok().map(|text| (rel, text)))
                .flatten()
        })
        .collect();
    let steps = report.steps.iter().filter(|s| !s.ok);
    let entry = Open {
        at: Instant::now(),
        steps: steps.map(|s| s.step.clone()).collect(),
        errors,
        files,
        undone: Vec::new(),
        hinted,
    };
    with_open(|open| open.insert(folder, entry));
    (!said.is_empty()).then(|| json!(said))
}

/// The failed edit is no longer on disk: coming back to this state teaches nothing.
pub fn undone(repo: &Path) {
    with_open(|open| {
        if let Some(o) = open.get_mut(&*repo.to_string_lossy()) {
            o.undone = o.files.iter().map(|(rel, _)| hash(repo, rel)).collect();
        }
    });
}

fn hash(repo: &Path, rel: &str) -> String {
    fs::read_to_string(repo.join(rel)).map_or_else(|_| String::new(), |t| content_hash(&t))
}

/// Notes a check that passed. Returns the episode if there was something to learn.
pub fn passed(paths: &ControlPaths, repo: &Path, report: &VerifyReport) -> Option<String> {
    let project = project_key(repo);
    let folder = repo.to_string_lossy().to_string();
    let open = with_open(|open| {
        let o = open.get(&folder)?;
        if o.at.elapsed() >= WINDOW {
            open.remove(&folder);
            return None;
        }
        // It only counts if what failed was checked again.
        let checked = |step: &String| report.steps.iter().any(|s| s.ok && s.step == *step);
        let same = !o.undone.is_empty()
            && o.files
                .iter()
                .zip(&o.undone)
                .all(|((rel, _), h)| hash(repo, rel) == *h);
        if !o.steps.iter().all(checked) || same {
            return None;
        }
        open.remove(&folder)
    })?;

    let _own = shelf::hold(&paths.memory_dir).ok()?;
    let mut list = load(paths);
    let mut diffs: Vec<(String, String)> = Vec::new();
    for (rel, old) in &open.files {
        let new = fs::read_to_string(repo.join(rel)).unwrap_or_default();
        let diff = unified(old, &new, 0);
        let lines: Vec<&str> = diff.lines().filter(|l| !l.starts_with("@@")).collect();
        if !lines.is_empty() {
            diffs.push((rel.clone(), lines.join("\n")));
        }
    }
    let where_ = diffs.first().map(|(rel, _)| rel.clone())?;
    let mut learned = None;
    for id in &open.hinted {
        if let Some(e) = list.iter_mut().find(|e| e.id == *id) {
            e.helped_in.insert(where_.clone());
            e.state = if e.helped_in.len() > 1 {
                State::Active
            } else {
                State::Validated
            };
            e.last_used_at = now();
            learned = Some(e.id.clone());
        }
    }
    let total: usize = diffs.iter().map(|(_, d)| d.lines().count()).sum();
    let bytes: usize = diffs.iter().map(|(_, d)| d.len()).sum();
    if learned.is_none() && total <= MAX_FIX_LINES && bytes <= MAX_FIX_BYTES {
        let error = open.errors.first()?.clone();
        let fix = diffs
            .iter()
            .enumerate()
            .map(|(i, (rel, d))| {
                if i == 0 {
                    d.clone()
                } else {
                    format!("{rel}:\n{d}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let fix = redact_secrets(&fix);
        let known = list
            .iter_mut()
            .find(|e| e.project == project && alike(&e.error, &error) && e.fix == fix);
        learned = Some(match known {
            Some(e) => {
                e.seen += 1;
                e.last_used_at = now();
                e.id.clone()
            }
            None => {
                let key = content_hash(&format!("{project}{error:?}{fix}"));
                let id = format!("ep-{}", cut(&key, 8));
                list.push(Episode {
                    id: id.clone(),
                    project,
                    error,
                    file: where_,
                    fix,
                    state: State::Candidate,
                    helped_in: BTreeSet::new(),
                    misled: 0,
                    seen: 1,
                    last_used_at: now(),
                });
                id
            }
        });
    }
    save(paths, list).ok()?;
    learned
}

/// What was learned in a project that is about these files or these words, the most proven first.
pub fn about(list: &[Episode], repo: &Path, files: &[String], words_: &str) -> Vec<Episode> {
    let project = project_key(repo);
    let wanted = words(words_);
    let weight = |e: &Episode| {
        let same_file = files.contains(&e.file) || e.helped_in.iter().any(|f| files.contains(f));
        let common = words(&e.error.message).intersection(&wanted).count();
        (
            usize::from(same_file) * 8 + common.min(6),
            e.helped_in.len(),
        )
    };
    let mut found: Vec<Episode> = list
        .iter()
        .filter(|e| e.project == project && e.state != State::Retired && weight(e).0 >= 3)
        .cloned()
        .collect();
    found.sort_by_key(|e| std::cmp::Reverse((weight(e), e.seen)));
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify::{VerifyOptions, VerifyStepResult, run_verify_pipeline};
    use exo_core::workspaces::resolve_workspace;

    #[test]
    fn learns_the_fix_reminds_it_and_retires_what_misleads() {
        let root = std::env::temp_dir().join(format!("tca_episodes_{}", std::process::id()));
        let repo = root.join("repo");
        fs::create_dir_all(&repo).expect("repo");
        let paths = ControlPaths::from_root(root.join("ctrl"));
        let ws = resolve_workspace(&paths, Some(&repo.to_string_lossy())).expect("ws");
        let mut report = run_verify_pipeline(&ws, &VerifyOptions::default());
        let mut check = |ok: bool, message: &str| {
            let mut d = crate::diagnostics::Diagnostic::new(message);
            d.file = Some("a.rs".to_string());
            d.code = Some("E0308".to_string());
            let mut step = VerifyStepResult::default();
            step.step = "cargo-check".to_string();
            step.ok = ok;
            step.diagnostics = (!ok).then(|| vec![d]);
            report.steps = vec![step];
            report.ok = ok;
            report.clone()
        };
        let write = |text: &str| fs::write(repo.join("a.rs"), text).expect("write");
        let msg = "mismatched types: expected `u32`, found `usize` in the size of the table";

        write("let n: u32 = v.len();\n");
        assert!(failed(&paths, &repo, &check(false, msg), &[]).is_none());
        // Undoing the edit and passing is no lesson.
        write("let n = 0;\n");
        undone(&repo);
        assert!(passed(&paths, &repo, &check(true, "")).is_none());
        write("let n: u32 = v.len() as u32;\n");
        let id = passed(&paths, &repo, &check(true, "")).expect("learned");
        assert_eq!(load(&paths)[0].state, State::Candidate);

        // Another error with the same code is not the same case.
        assert!(
            failed(
                &paths,
                &repo,
                &check(
                    false,
                    "mismatched types: expected `String`, found `&str` when naming"
                ),
                &[]
            )
            .is_none()
        );
        write("let m: u32 = w.len();\n");
        let hint = failed(&paths, &repo, &check(false, msg), &[]).expect("hint");
        let text = hint[0].as_str().expect("text");
        assert!(
            text.contains("as u32") && text.len() <= HINT_BYTES,
            "{text}"
        );
        write("let m: u32 = w.len() as u32;\n");
        assert_eq!(passed(&paths, &repo, &check(true, "")), Some(id));
        assert_eq!(load(&paths)[0].state, State::Validated);

        for _ in 0..4 {
            write("let z: u32 = q;\n");
            failed(&paths, &repo, &check(false, msg), &[]);
        }
        assert_eq!(load(&paths)[0].state, State::Retired);
        assert!(failed(&paths, &repo, &check(false, msg), &[]).is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn what_is_learned_in_a_worktree_is_known_in_the_others_and_in_no_other_project() {
        let root = std::env::temp_dir().join(format!("tca_episodes_two_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let paths = ControlPaths::from_root(root.join("ctrl"));
        let main = root.join("shop");
        let folder = |name: &str| {
            let tree = root.join("wt").join(name);
            fs::create_dir_all(tree.join("src")).expect("tree");
            let git = main.join(".git/worktrees").join(name);
            fs::write(tree.join(".git"), format!("gitdir: {}\n", git.display())).expect(".git");
            tree
        };
        let (a, b) = (folder("agent-a"), folder("agent-b"));
        assert_eq!(project_key(&a), project_key(&main));
        assert_eq!(project_key(&a.join("src")), project_key(&main.join("src")));
        assert_ne!(project_key(&a), project_key(&root));

        let ws = resolve_workspace(&paths, Some(&a.to_string_lossy())).expect("ws");
        let mut report = run_verify_pipeline(&ws, &VerifyOptions::default());
        let mut check = |ok: bool| {
            let mut d = crate::diagnostics::Diagnostic::new("cannot find value `total` here");
            d.file = Some("src/tax.rs".to_string());
            d.code = Some("E0425".to_string());
            let mut step = VerifyStepResult::default();
            step.step = "cargo-check".to_string();
            step.ok = ok;
            step.diagnostics = (!ok).then(|| vec![d]);
            report.steps = vec![step];
            report.ok = ok;
            report.clone()
        };
        fs::write(a.join("src/tax.rs"), "total\n").expect("write");
        assert!(failed(&paths, &a, &check(false), &[]).is_none());
        fs::write(a.join("src/tax.rs"), "self.total\n").expect("write");
        let id = passed(&paths, &a, &check(true)).expect("learned");

        fs::write(b.join("src/tax.rs"), "total\n").expect("write");
        let hint = failed(&paths, &b, &check(false), &[]).expect("it is told");
        assert!(
            hint[0]
                .as_str()
                .is_some_and(|h| h.contains(&id) && h.contains("self.total"))
        );

        let list = load(&paths);
        let files = ["src/tax.rs".to_string()];
        assert_eq!(about(&list, &b, &files, "").len(), 1);
        assert_eq!(about(&list, &main, &[], "cannot find value here").len(), 1);
        assert!(about(&list, &b, &[], "other matters").is_empty());
        assert!(
            about(&list, &root, &files, "").is_empty(),
            "another project"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
