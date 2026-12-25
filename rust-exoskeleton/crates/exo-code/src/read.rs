//! Reading several pieces of code in one call, as plain text.
//!
//! What was asked for is never cut in silence: when it does not fit, the header says from which
//! line to go on. A piece the model already has is answered with "unchanged" or its differences.

use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use exo_core::config::normalize_rel_path;
use exo_core::privacy::{is_sensitive_path, redact_secrets};
use exo_core::{ExoError, Result, shelf};
use serde::Deserialize;

use crate::diff::{content_hash, unified};
use crate::parser::{extract_file_skeleton_from_source, find_symbols, resolve_target_path};

/// Text returned by one call. A whole file of 350 lines fits with room to spare.
pub const READ_BUDGET: usize = 28_000;
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
const DEFAULT_LINES: usize = 200;
const REMEMBERED_BYTES: usize = 6 * 1024 * 1024;
const MAX_KEPT_FILE: usize = 512 * 1024;
const KEPT_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ReadSpec {
    #[serde(alias = "file", alias = "path")]
    pub target: String,
    #[serde(alias = "start")]
    pub start_line: usize,
    #[serde(alias = "end")]
    pub end_line: usize,
    pub symbol: Option<String>,
    /// Version the caller still has in view.
    pub known_hash: Option<String>,
}

/// A version already sent, without secrets, and which of its lines were.
struct Seen {
    hash: String,
    text: String,
    lines: Vec<(usize, usize)>,
}

/// Versions already sent by this process, to answer with the differences.
static SEEN: Mutex<VecDeque<Seen>> = Mutex::new(VecDeque::new());

fn seen() -> MutexGuard<'static, VecDeque<Seen>> {
    SEEN.lock().unwrap_or_else(PoisonError::into_inner)
}

fn remember(kept: Option<&Path>, hash: &str, text: &str, lines: &[(usize, usize)]) {
    let mut seen = seen();
    let mut all = lines.to_vec();
    if let Some(at) = seen.iter().position(|s| s.hash == hash) {
        all.extend(seen.remove(at).map(|s| s.lines).unwrap_or_default());
    } else if let Some(folder) = kept {
        keep(folder, hash, text);
    }
    seen.push_back(Seen {
        hash: hash.to_string(),
        text: text.to_string(),
        lines: all,
    });
    let mut bytes: usize = seen.iter().map(|s| s.text.len()).sum();
    while bytes > REMEMBERED_BYTES {
        let Some(old) = seen.pop_front() else {
            break;
        };
        bytes -= old.text.len();
    }
}

/// Leaves a version where the server of another session, or this one after a restart, finds it.
fn keep(folder: &Path, hash: &str, text: &str) {
    static KEPT: AtomicUsize = AtomicUsize::new(0);
    let path = folder.join(hash);
    if text.len() > MAX_KEPT_FILE || path.exists() {
        return;
    }
    // Without it the whole file is sent, which is only longer.
    let _ = shelf::write_text(&path, text);
    if KEPT.fetch_add(1, Ordering::Relaxed).is_multiple_of(32) {
        forget_old(folder);
    }
}

fn forget_old(folder: &Path) {
    let mut all: Vec<_> = fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            Some((meta.modified().ok()?, meta.len(), e.path()))
        })
        .collect();
    all.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut bytes = 0;
    for (_, len, path) in all {
        bytes += len;
        if bytes > KEPT_BYTES {
            let _ = fs::remove_file(path);
        }
    }
}

fn version(kept: Option<&Path>, hash: &str) -> Option<String> {
    if let Some(found) = seen().iter().find(|s| s.hash == hash) {
        return Some(found.text.clone());
    }
    let is_hash = hash.len() >= 8 && hash.bytes().all(|b| b.is_ascii_hexdigit());
    let folder = kept.filter(|_| is_hash)?;
    fs::read_to_string(folder.join(hash)).ok()
}

/// Whether these lines of a version were sent. The hash is of the whole file, so having it does
/// not mean having read this part.
fn was_sent(hash: &str, ranges: &[(usize, usize)]) -> bool {
    let seen = seen();
    let Some(found) = seen.iter().find(|s| s.hash == hash) else {
        return false;
    };
    ranges.iter().all(|&(from, to)| {
        let mut next = from;
        let mut parts = found.lines.clone();
        parts.sort_unstable();
        for (a, b) in parts {
            if a <= next && b >= next {
                next = b + 1;
            }
        }
        next > to
    })
}

pub fn load_text(repo: &Path, target: &str) -> Result<(String, String)> {
    let abs = resolve_target_path(repo, target);
    if is_sensitive_path(&abs) {
        return Err(ExoError::PrivacyBlocked(format!(
            "Refusing to read sensitive file: {target}"
        )));
    }
    if !abs.is_file() {
        return Err(ExoError::NotFound(format!("File not found: {target}")));
    }
    if fs::metadata(&abs)?.len() > MAX_FILE_BYTES {
        return Err(ExoError::InvalidInput(format!(
            "File exceeds the 4 MB limit for text: {target}"
        )));
    }
    let raw = fs::read_to_string(&abs)
        .map_err(|e| ExoError::InvalidInput(format!("'{target}' is not UTF-8 text: {e}")))?;
    let label = abs
        .strip_prefix(repo)
        .map_or_else(|_| normalize_rel_path(&abs), normalize_rel_path);
    Ok((label, raw))
}

/// The lines that are asked for.
fn ranges_of(spec: &ReadSpec, file: &str, text: &str) -> Result<Vec<(usize, usize)>> {
    let total = text.lines().count();
    let symbol = spec.symbol.as_deref().map(str::trim);
    let Some(name) = symbol.filter(|s| !s.is_empty()) else {
        let start = spec.start_line.max(1);
        let end = match spec.end_line {
            // A little more than the default is better than a call for a few lines.
            0 if total <= start + DEFAULT_LINES * 3 / 2 => total,
            0 => start + DEFAULT_LINES - 1,
            end => end,
        };
        return Ok(vec![(start, end.max(start))]);
    };
    let skeleton = extract_file_skeleton_from_source(file.to_string(), Path::new(file), text);
    let found = find_symbols(&skeleton, name);
    if found.is_empty() {
        let known: Vec<&str> = skeleton.symbols.iter().map(|s| s.name.as_str()).collect();
        return Err(ExoError::NotFound(format!(
            "Symbol '{name}' not found in {file}. It has: {}",
            exo_core::privacy::elide_middle(&known.join(", "), 600).0
        )));
    }
    Ok(found.iter().map(|s| (s.start_line, s.end_line)).collect())
}

/// `==> file 10-40/350 #hash` and the text below. `budget` is what is left for this call.
fn read_one(
    repo: &Path,
    kept: Option<&Path>,
    spec: &ReadSpec,
    budget: &mut usize,
) -> Result<String> {
    let (file, raw) = load_text(repo, spec.target.trim())?;
    let hash = content_hash(&raw);
    // Whole file first: a private key block is only recognisable from its first line.
    let clean = redact_secrets(&raw);
    let ranges = ranges_of(spec, &file, &raw);
    let known = spec
        .known_hash
        .as_deref()
        .map(|k| k.trim().trim_start_matches('#'));
    if let Some(known) = known.filter(|k| !k.is_empty()) {
        let is_part = spec.symbol.is_some() || spec.start_line > 0 || spec.end_line > 0;
        let total = clean.lines().count();
        let within = |ranges: &[(usize, usize)], total: usize| -> Vec<(usize, usize)> {
            let cut = |&(a, b): &(usize, usize)| (a, b.min(total));
            ranges.iter().map(cut).filter(|(a, b)| a <= b).collect()
        };
        if known == hash {
            let has = |r: &Vec<_>| was_sent(&hash, &within(r, total));
            if !is_part || ranges.as_ref().is_ok_and(has) {
                return Ok(format!("==> {file} #{hash} unchanged\n"));
            }
        } else if let Some(old) = version(kept, known) {
            // Changes to a part that was never sent explain nothing.
            let had = !is_part
                || ranges_of(spec, &file, &old)
                    .is_ok_and(|r| was_sent(known, &within(&r, old.lines().count())));
            let changes = unified(&old, &clean, 3);
            if had && changes.len() < clean.len() && changes.len() < *budget {
                *budget -= changes.len();
                let now = if is_part {
                    ranges.map(|r| within(&r, total)).unwrap_or_default()
                } else {
                    vec![(1, total)]
                };
                remember(kept, &hash, &clean, &now);
                return Ok(format!(
                    "==> {file} #{hash} changes since #{known}\n{changes}"
                ));
            }
        }
    }
    let ranges = ranges?;
    let lines: Vec<&str> = clean.lines().collect();
    let total = lines.len();
    let mut sent = Vec::new();
    let mut out = String::new();
    for (start, end) in ranges {
        if start > total {
            out.push_str(&format!("==> {file} #{hash} has {total} lines\n"));
            continue;
        }
        let mut last = start - 1;
        let mut body = String::new();
        for line in &lines[start - 1..end.min(total)] {
            if line.len() + 1 > *budget {
                break;
            }
            *budget -= line.len() + 1;
            body.push_str(line);
            body.push('\n');
            last += 1;
        }
        let more = if last < end.min(total) {
            format!(" (cut: go on with startLine={})", last + 1)
        } else {
            String::new()
        };
        sent.push((start, last));
        out.push_str(&format!(
            "==> {file} {start}-{last}/{total} #{hash}{more}\n{body}"
        ));
    }
    remember(kept, &hash, &clean, &sent);
    Ok(out)
}

/// Reads every piece. One that fails says why in its place and does not spoil the others.
/// Returns the text and how many failed. `kept` is where the versions are for all the sessions.
pub fn read_many(repo: &Path, kept: Option<&Path>, specs: &[ReadSpec]) -> (String, usize) {
    let mut budget = READ_BUDGET;
    let mut out = String::new();
    let mut failed = 0;
    for spec in specs {
        match read_one(repo, kept, spec, &mut budget) {
            Ok(text) => out.push_str(&text),
            Err(err) => {
                failed += 1;
                out.push_str(&format!("==> {} ERROR: {err}\n", spec.target));
            }
        }
    }
    (out, failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn several_pieces_known_versions_and_continuation() {
        let repo = std::env::temp_dir().join(format!("tca_read_{}", std::process::id()));
        fs::create_dir_all(&repo).expect("dir");
        let code = &("struct A;\nimpl A {\n    fn go(&self) {\n        1;\n    }\n}\nstruct B;\nimpl B {\n    fn go(&self) {}\n}\n".to_string() + &"// filler\n".repeat(30));
        fs::write(repo.join("a.rs"), code).expect("a.rs");
        let spec = |v: serde_json::Value| serde_json::from_value::<ReadSpec>(v).expect("spec");
        let hash = content_hash(code);
        let (text, failed) = read_many(
            &repo,
            None,
            &[
                spec(serde_json::json!({ "target": "a.rs", "symbol": "A::go" })),
                spec(serde_json::json!({ "file": "a.rs", "start": 7, "end": 7 })),
                spec(serde_json::json!({ "target": "none.rs" })),
            ],
        );
        assert_eq!(failed, 1);
        assert!(text.starts_with(&format!(
            "==> a.rs 3-5/40 #{hash}\n    fn go(&self) {{\n        1;\n    }}\n==> a.rs 7-7/40 #{hash}\nstruct B;\n==> none.rs ERROR"
        )), "{text}");

        let known = spec(serde_json::json!({ "target": "a.rs", "knownHash": hash }));
        assert_eq!(
            read_many(&repo, None, std::slice::from_ref(&known)).0,
            format!("==> a.rs #{hash} unchanged\n")
        );
        fs::write(repo.join("a.rs"), code.replace("1;", "2;")).expect("a.rs");
        let (text, _) = read_many(&repo, None, &[known]);
        assert!(
            text.contains("-        1;\n+        2;") && !text.contains("filler"),
            "{text}"
        );

        let long = "x".repeat(99);
        fs::write(repo.join("b.txt"), format!("{long}\n").repeat(400)).expect("b.txt");
        let (text, _) = read_many(
            &repo,
            None,
            &[spec(
                serde_json::json!({ "target": "b.txt", "endLine": 400 }),
            )],
        );
        assert!(
            text.starts_with("==> b.txt 1-280/400 #") && text.contains("go on with startLine=281")
        );
        let _ = fs::remove_dir_all(repo);
    }

    #[test]
    fn a_part_that_was_not_sent_is_sent_and_another_session_gets_the_changes() {
        let repo = std::env::temp_dir().join(format!("tca_read_part_{}", std::process::id()));
        let kept = repo.join("versions");
        fs::create_dir_all(&repo).expect("dir");
        let code = format!(
            "fn one() {{\n    1;\n}}\nfn two() {{\n    let api_key = \"sk-proj-{}\";\n}}\n{}",
            "a1B2".repeat(12),
            "// filler\n".repeat(40)
        );
        fs::write(repo.join("a.rs"), &code).expect("a.rs");
        let hash = content_hash(&code);
        let ask = |v: serde_json::Value| {
            let spec = serde_json::from_value::<ReadSpec>(v).expect("spec");
            read_many(&repo, Some(&kept), &[spec]).0
        };
        let one = serde_json::json!({ "target": "a.rs", "symbol": "one", "knownHash": hash });
        let two = serde_json::json!({ "target": "a.rs", "symbol": "two", "knownHash": hash });
        assert!(ask(one.clone()).contains("1;"), "never sent");
        assert!(ask(one.clone()).ends_with("unchanged\n"));
        // The same hash, and lines that nobody has seen.
        assert!(ask(two.clone()).contains("fn two"));
        assert!(ask(two).ends_with("unchanged\n"));

        // As the server of another session, which has never sent anything.
        let on_disk = fs::read_to_string(kept.join(&hash)).expect("kept");
        assert!(
            on_disk.contains("fn one") && !on_disk.contains("a1B2a1B2"),
            "{on_disk}"
        );
        seen().retain(|s| s.hash != hash);
        fs::write(repo.join("a.rs"), code.replace("1;", "3;")).expect("a.rs");
        let text = ask(serde_json::json!({ "target": "a.rs", "knownHash": hash }));
        assert!(
            text.contains("-    1;\n+    3;") && !text.contains("filler"),
            "{text}"
        );
        let whole = ask(serde_json::json!({ "target": "a.rs" }));
        assert!(
            text.len() * 3 < whole.len(),
            "{} {}",
            text.len(),
            whole.len()
        );
        // Not a hash: nothing outside the folder is read.
        let text = ask(serde_json::json!({ "target": "a.rs", "knownHash": "../a.rs" }));
        assert!(text.contains("filler"));
        let _ = fs::remove_dir_all(repo);
    }
}
