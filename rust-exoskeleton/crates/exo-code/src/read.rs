//! Reading several pieces of code in one call, as plain text.
//!
//! What was asked for is never cut in silence: when it does not fit, the header says from which
//! line to go on. A piece the model already has is answered with "unchanged" or its differences.

use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use exo_core::config::normalize_rel_path;
use exo_core::privacy::{is_sensitive_path, redact_secrets};
use exo_core::{ExoError, Result};
use serde::Deserialize;

use crate::diff::{content_hash, unified};
use crate::parser::{extract_file_skeleton_from_source, find_symbols, resolve_target_path};

/// Text returned by one call. A whole file of 350 lines fits with room to spare.
pub const READ_BUDGET: usize = 28_000;
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
const DEFAULT_LINES: usize = 200;
const REMEMBERED_BYTES: usize = 6 * 1024 * 1024;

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

/// Versions already sent, to answer with the differences.
static SEEN: Mutex<VecDeque<(String, String)>> = Mutex::new(VecDeque::new());

fn remember(hash: &str, raw: &str) {
    let mut seen = SEEN.lock().unwrap_or_else(PoisonError::into_inner);
    seen.retain(|(h, _)| h != hash);
    seen.push_back((hash.to_string(), raw.to_string()));
    let mut bytes: usize = seen.iter().map(|(_, t)| t.len()).sum();
    while bytes > REMEMBERED_BYTES {
        let Some((_, old)) = seen.pop_front() else {
            break;
        };
        bytes -= old.len();
    }
}

fn version(hash: &str) -> Option<String> {
    let seen = SEEN.lock().unwrap_or_else(PoisonError::into_inner);
    seen.iter().find(|(h, _)| h == hash).map(|(_, t)| t.clone())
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

/// `==> file 10-40/350 #hash` and the text below. `budget` is what is left for this call.
fn read_one(repo: &Path, spec: &ReadSpec, budget: &mut usize) -> Result<String> {
    let (file, raw) = load_text(repo, spec.target.trim())?;
    let hash = content_hash(&raw);
    // Whole file first: a private key block is only recognisable from its first line.
    let clean = redact_secrets(&raw);
    if let Some(known) = spec.known_hash.as_deref().map(str::trim) {
        if known == hash {
            return Ok(format!("==> {file} #{hash} unchanged\n"));
        }
        if let Some(old) = version(known) {
            let changes = unified(&redact_secrets(&old), &clean, 3);
            if changes.len() < clean.len() && changes.len() < *budget {
                *budget -= changes.len();
                remember(&hash, &raw);
                return Ok(format!(
                    "==> {file} #{hash} changes since #{known}\n{changes}"
                ));
            }
        }
    }
    let lines: Vec<&str> = clean.lines().collect();
    let total = lines.len();
    let ranges = match spec
        .symbol
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(name) => {
            let skeleton = extract_file_skeleton_from_source(file.clone(), Path::new(&file), &raw);
            let found = find_symbols(&skeleton, name);
            if found.is_empty() {
                let known: Vec<&str> = skeleton.symbols.iter().map(|s| s.name.as_str()).collect();
                return Err(ExoError::NotFound(format!(
                    "Symbol '{name}' not found in {file}. It has: {}",
                    exo_core::privacy::elide_middle(&known.join(", "), 600).0
                )));
            }
            found.iter().map(|s| (s.start_line, s.end_line)).collect()
        }
        None => {
            let start = spec.start_line.max(1);
            let end = match spec.end_line {
                // A little more than the default is better than a call for a few lines.
                0 if total <= start + DEFAULT_LINES * 3 / 2 => total,
                0 => start + DEFAULT_LINES - 1,
                end => end,
            };
            vec![(start, end.max(start))]
        }
    };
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
        out.push_str(&format!(
            "==> {file} {start}-{last}/{total} #{hash}{more}\n{body}"
        ));
    }
    remember(&hash, &raw);
    Ok(out)
}

/// Reads every piece. One that fails says why in its place and does not spoil the others.
/// Returns the text and how many failed.
pub fn read_many(repo: &Path, specs: &[ReadSpec]) -> (String, usize) {
    let mut budget = READ_BUDGET;
    let mut out = String::new();
    let mut failed = 0;
    for spec in specs {
        match read_one(repo, spec, &mut budget) {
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
            read_many(&repo, std::slice::from_ref(&known)).0,
            format!("==> a.rs #{hash} unchanged\n")
        );
        fs::write(repo.join("a.rs"), code.replace("1;", "2;")).expect("a.rs");
        let (text, _) = read_many(&repo, &[known]);
        assert!(
            text.contains("-        1;\n+        2;") && !text.contains("filler"),
            "{text}"
        );

        let long = "x".repeat(99);
        fs::write(repo.join("b.txt"), format!("{long}\n").repeat(400)).expect("b.txt");
        let (text, _) = read_many(
            &repo,
            &[spec(
                serde_json::json!({ "target": "b.txt", "endLine": 400 }),
            )],
        );
        assert!(
            text.starts_with("==> b.txt 1-280/400 #") && text.contains("go on with startLine=281")
        );
        let _ = fs::remove_dir_all(repo);
    }
}
