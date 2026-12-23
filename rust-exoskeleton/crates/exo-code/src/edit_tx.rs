//! Transactional edits: everything is decided and checked in memory, then written behind a
//! checkpoint, and either the whole of it stays or nothing does.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use exo_core::checkpoint::{create_checkpoint, rollback_transaction};
use exo_core::config::{ControlPaths, normalize_rel_path};
use exo_core::governance::verify_intent_digest;
use exo_core::privacy::{is_sensitive_path, redact_secrets, redacted_line_written_back};
use exo_core::proc::run_with_input;
use exo_core::results::{load_result, store_result};
use exo_core::workspaces::Workspace;
use exo_core::{ExoError, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::diff::{changed_range, content_hash};
use crate::format::format_edit;
use crate::graph::{build_import_graph_cached, invalidate_ram_graph_cache, is_test_rel};
use crate::parser::{
    SyntaxValidation, extract_file_skeleton_from_source, find_symbols, is_supported_js_ts,
    is_supported_json, is_supported_python, is_supported_rust, validate_js_ts_syntax,
    validate_json_syntax, validate_rust_syntax,
};
use crate::patch::parse_patch;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FileEditOp {
    #[serde(alias = "file", alias = "filePath", alias = "file_path")]
    pub path: String,
    #[serde(alias = "old_string", alias = "oldString", alias = "find")]
    pub old_text: String,
    #[serde(alias = "new_string", alias = "newString", alias = "content")]
    pub new_text: String,
    pub expected_replacements: usize,
    pub create_if_missing: bool,
    /// Replaces a whole symbol (`name` or `Type::name`) found in the syntax tree.
    #[serde(alias = "symbol", skip_serializing_if = "Option::is_none")]
    pub symbol_name: Option<String>,
    /// With a symbol: `before` or `after` insert next to it instead of replacing it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<String>,
    /// A line that comes before the text to change, to tell repeated texts apart. Without
    /// `old_text`, the new text goes right after that line.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    /// Version the edit was written for, as returned by a read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_hash: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub delete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub move_to: Option<String>,
    /// `old_text` stands for whole lines, as in a patch.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub whole_lines: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub must_be_new: bool,
}

impl Default for FileEditOp {
    fn default() -> Self {
        Self {
            path: String::new(),
            old_text: String::new(),
            new_text: String::new(),
            expected_replacements: 1,
            create_if_missing: false,
            symbol_name: None,
            position: None,
            after: None,
            base_hash: None,
            delete: false,
            move_to: None,
            whole_lines: false,
            must_be_new: false,
        }
    }
}

const OP_FIELDS: &str = "path, oldText, newText, symbolName, after, position, createIfMissing, expectedReplacements, baseHash, delete, moveTo";

fn parse_op(at: usize, value: &Value) -> Result<FileEditOp> {
    let invalid =
        |why: &str| ExoError::InvalidInput(format!("ops[{at}]: {why}. Fields: {OP_FIELDS}"));
    let op: FileEditOp =
        serde_json::from_value(value.clone()).map_err(|e| invalid(&e.to_string()))?;
    if op.path.trim().is_empty() {
        return Err(invalid("missing 'path'"));
    }
    // Leaving the new text out must not be read as "delete the old one".
    let has_new = ["newText", "new_string", "newString", "content"]
        .iter()
        .any(|k| value.get(k).is_some());
    if !has_new && !op.delete && op.move_to.is_none() {
        return Err(invalid("missing 'newText'"));
    }
    Ok(op)
}

/// The edits of a call: `ops`, a `patch`, or a failed edit (`patchId`) whose operations are
/// corrected by `ops` entries with an `index`.
pub fn ops_from_args(paths: &ControlPaths, args: &Value) -> Result<Vec<FileEditOp>> {
    let given = match args.get("ops").or_else(|| args.get("edit")) {
        Some(Value::Array(list)) => list.clone(),
        Some(_) => return Err(ExoError::InvalidInput("'ops' must be a list".to_string())),
        None => Vec::new(),
    };
    let mut values: Vec<Value> = Vec::new();
    if let Some(id) = args.get("patchId").and_then(Value::as_str) {
        values = serde_json::from_str(&load_result(paths, id)?)?;
    }
    if let Some(patch) = args.get("patch").and_then(Value::as_str) {
        for op in parse_patch(patch)? {
            values.push(serde_json::to_value(op)?);
        }
    }
    for fix in given {
        let Some(index) = fix.get("index").and_then(Value::as_u64) else {
            values.push(fix);
            continue;
        };
        let total = values.len();
        let (Some(old), Value::Object(fields)) = (values.get_mut(index as usize), fix) else {
            return Err(ExoError::InvalidInput(format!(
                "ops index {index} does not exist: that edit has {total} operations"
            )));
        };
        for (key, value) in fields {
            if key != "index" {
                old[key] = value;
            }
        }
    }
    if values.is_empty() {
        return Err(ExoError::InvalidInput(
            "Nothing to edit: pass 'ops', 'patch' or 'patchId'".to_string(),
        ));
    }
    values
        .iter()
        .enumerate()
        .map(|(at, v)| parse_op(at, v))
        .collect()
}

/// Keeps the operations of a failed edit so that they can be corrected without sending them
/// again. Not when they hold a secret.
pub fn keep_failed_ops(paths: &ControlPaths, ops: &[FileEditOp]) -> Option<String> {
    let text = serde_json::to_string(ops).ok()?;
    (redact_secrets(&text) == text)
        .then(|| store_result(paths, &text).ok())
        .flatten()
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EditedFileSummary {
    pub path: String,
    /// Version left on disk, to use as `baseHash` or `knownHash`. Absent for a deleted file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    /// Lines that changed, in the new version.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lines: Option<String>,
    pub replacements: usize,
    pub match_strategy: &'static str,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub preserved_crlf: bool,
    pub syntax_checked: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub direct_callers: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EditTxReport {
    pub mode: &'static str,
    pub applied: bool,
    pub files_touched: usize,
    pub intent_digest: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_id: Option<String>,
    pub edits: Vec<EditedFileSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

fn is_safe_rel_path(rel: &Path) -> bool {
    !rel.is_absolute()
        && rel.components().all(|c| {
            !matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
}

fn is_frozen_rel(workspace: &Workspace, rel: &str) -> bool {
    let norm = rel.replace('\\', "/");
    workspace
        .invariants
        .as_ref()
        .map(|inv| {
            inv.frozen_files
                .iter()
                .any(|f| f.replace('\\', "/").eq_ignore_ascii_case(&norm))
        })
        .unwrap_or(false)
}

fn normalize_lf(s: &str) -> String {
    if s.contains("\r\n") {
        s.replace("\r\n", "\n")
    } else {
        s.to_string()
    }
}

fn indent_of(line: &str) -> &str {
    &line[..line.len() - line.trim_start().len()]
}

/// Start of every place where `needle` appears as whole lines, comparing them as `same` says.
fn line_matches(hay: &[&str], needle: &[&str], same: fn(&str, &str) -> bool) -> Vec<usize> {
    if needle.is_empty() || needle.len() > hay.len() {
        return Vec::new();
    }
    (0..=hay.len() - needle.len())
        .filter(|&at| hay[at..].iter().zip(needle).all(|(a, b)| same(a, b)))
        .collect()
}

/// Moves `text` to the indentation of the place found, when it was written with another one.
fn reindent(text: &str, written: &str, found: &str) -> String {
    let (from, to) = (indent_of(written), indent_of(found));
    if from == to {
        return text.to_string();
    }
    let shifted: Vec<String> = text
        .split('\n')
        .map(|line| {
            if line.trim().is_empty() {
                line.to_string()
            } else if let Some(rest) = line.strip_prefix(from) {
                format!("{to}{rest}")
            } else {
                line.to_string()
            }
        })
        .collect();
    shifted.join("\n")
}

/// The only place that matches when the differences in blanks are ignored, first at the end of the
/// lines and then at both ends.
fn replace_ignoring_blanks(
    hay: &str,
    old: &str,
    new: &str,
    from: usize,
) -> Option<(String, &'static str)> {
    let had_newline = old.ends_with('\n');
    let old = old.strip_suffix('\n').unwrap_or(old);
    let hay_lines: Vec<&str> = hay.split('\n').collect();
    let old_lines: Vec<&str> = old.split('\n').collect();
    if old.trim().is_empty() {
        return None;
    }
    let trim_end: fn(&str, &str) -> bool = |a, b| a.trim_end() == b.trim_end();
    let trim: fn(&str, &str) -> bool = |a, b| a.trim() == b.trim();
    for (same, name) in [
        (trim_end, "trailing-blanks"),
        (trim, "unique-trimmed-anchor"),
    ] {
        let found = line_matches(&hay_lines[from..], &old_lines, same);
        // Ambiguous is worse than not found.
        let at = match found[..] {
            [] => continue,
            [at] => at + from,
            _ if from > 0 => found[0] + from,
            _ => return None,
        };
        let first = old_lines.iter().position(|l| !l.trim().is_empty())?;
        let new = reindent(new, old_lines[first], hay_lines[at + first]);
        let mut out: Vec<&str> = hay_lines[..at].to_vec();
        let body = if had_newline {
            new.strip_suffix('\n').unwrap_or(&new)
        } else {
            &new
        };
        if !new.is_empty() {
            out.push(body);
        }
        out.extend(&hay_lines[at + old_lines.len()..]);
        return Some((out.join("\n"), name));
    }
    None
}

/// What the file has instead of the text that was not found, so that the next attempt is right
/// without reading it again.
fn closest_text(hay: &str, old: &str) -> String {
    let hay_lines: Vec<&str> = hay.split('\n').collect();
    let old_lines: Vec<&str> = old.trim_matches('\n').split('\n').map(str::trim).collect();
    let best = (0..hay_lines.len())
        .map(|at| {
            let equal = old_lines
                .iter()
                .zip(&hay_lines[at..])
                .filter(|(a, b)| !a.is_empty() && **a == b.trim())
                .count();
            (equal, std::cmp::Reverse(at))
        })
        .max();
    match best {
        Some((equal, std::cmp::Reverse(at))) if equal > 0 => {
            let end = (at + old_lines.len().min(24)).min(hay_lines.len());
            let shown = redact_secrets(&hay_lines[at..end].join("\n"));
            format!(". Closest text, lines {}-{end}:\n{shown}", at + 1)
        }
        _ => ". No line of it is in the file".to_string(),
    }
}

/// Line where the search starts: the one after the only line that is, or begins with, `anchor`.
fn find_anchor(hay: &str, anchor: &str, rel: &str) -> Result<usize> {
    let wanted = anchor.trim();
    let lines = || hay.split('\n').enumerate();
    let exact: Vec<usize> = lines()
        .filter(|(_, l)| l.trim() == wanted)
        .map(|(i, _)| i)
        .collect();
    let found = if exact.is_empty() {
        lines()
            .filter(|(_, l)| l.trim().starts_with(wanted))
            .map(|(i, _)| i)
            .collect()
    } else {
        exact
    };
    match found[..] {
        [at] => Ok(at + 1),
        [] => Err(ExoError::InvalidInput(format!(
            "The line '{wanted}' is not in {rel}"
        ))),
        _ => Err(ExoError::InvalidInput(format!(
            "The line '{wanted}' is {} times in {rel}, at {}; use a unique one",
            found.len(),
            line_list(&found)
        ))),
    }
}

fn line_list(found: &[usize]) -> String {
    let shown: Vec<String> = found.iter().take(8).map(|l| (l + 1).to_string()).collect();
    format!("lines {}", shown.join(", "))
}

fn replace_text(rel: &str, hay: &str, op: &FileEditOp) -> Result<(String, usize, &'static str)> {
    let (old, new) = (normalize_lf(&op.old_text), normalize_lf(&op.new_text));
    let from = match op.after.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
        Some(anchor) => find_anchor(hay, anchor, rel)?,
        None => 0,
    };
    // Byte where line `from` starts.
    let start: usize = hay.split_inclusive('\n').take(from).map(str::len).sum();
    if old.is_empty() {
        let mut out = hay.to_string();
        let at = if from > 0 { start } else { hay.len() };
        if at > 0 && !out[..at].ends_with('\n') {
            out.insert(at, '\n');
            out.insert_str(at + 1, &new);
        } else {
            out.insert_str(at, &format!("{}\n", new.strip_suffix('\n').unwrap_or(&new)));
        }
        return Ok((out, 1, "inserted"));
    }
    let region = &hay[start..];
    let is_line_start = |at: usize| at == 0 || region.as_bytes()[at - 1] == b'\n';
    let is_line_end = |at: usize| at == region.len() || region.as_bytes()[at] == b'\n';
    let found: Vec<usize> = region
        .match_indices(&old)
        .map(|(at, _)| at)
        .filter(|&at| !op.whole_lines || (is_line_start(at) && is_line_end(at + old.len())))
        .collect();
    let wanted = if from > 0 && op.expected_replacements == 1 {
        found.len().min(1)
    } else {
        found.len()
    };
    if wanted == op.expected_replacements {
        let mut out = String::with_capacity(hay.len() + new.len());
        out.push_str(&hay[..start]);
        let mut last = 0;
        for &at in &found[..wanted] {
            out.push_str(&region[last..at]);
            out.push_str(&new);
            last = at + old.len();
        }
        out.push_str(&region[last..]);
        return Ok((out, wanted, "exact"));
    }
    if found.is_empty()
        && op.expected_replacements == 1
        && let Some((out, name)) = replace_ignoring_blanks(hay, &old, &new, from)
    {
        return Ok((out, 1, name));
    }
    let hint = if found.is_empty() {
        closest_text(hay, &old)
    } else {
        let lines: Vec<usize> = found
            .iter()
            .map(|at| hay[..start + at].matches('\n').count())
            .collect();
        format!(
            " at {}; add surrounding lines, or 'after' with a unique line that comes before",
            line_list(&lines)
        )
    };
    Err(ExoError::InvalidInput(format!(
        "Match count mismatch in {rel}: expected {}, found {}{hint}",
        op.expected_replacements,
        found.len()
    )))
}

/// Syntax errors of `text`, or `None` when nothing here can check that kind of file.
pub(crate) fn check_syntax(abs: &Path, text: &str) -> Option<SyntaxValidation> {
    if is_supported_js_ts(abs) {
        Some(validate_js_ts_syntax(abs, text))
    } else if is_supported_rust(abs) {
        Some(validate_rust_syntax(text))
    } else if is_supported_json(abs) {
        Some(validate_json_syntax(text))
    } else if is_supported_python(abs) {
        check_python_syntax(text)
    } else {
        None
    }
}

/// Asks the installed Python to parse the text; it is never run.
fn check_python_syntax(text: &str) -> Option<SyntaxValidation> {
    const PARSE: &str = "import sys,ast\ntry:\n ast.parse(sys.stdin.buffer.read())\nexcept SyntaxError as e:\n print(f'{e.msg} at line {e.lineno}')";
    let out = run_with_input(
        Command::new("python").args(["-I", "-X", "utf8", "-c", PARSE]),
        text,
        Duration::from_secs(5),
    );
    let out = out.ok().filter(|o| o.success)?;
    let error = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let errors: Vec<String> = Some(error).filter(|e| !e.is_empty()).into_iter().collect();
    Some(SyntaxValidation {
        valid: errors.is_empty(),
        error_count: errors.len(),
        errors,
    })
}

/// `Cargo.lock` files that cargo may rewrite while verifying these edits; without them in the
/// checkpoint, undoing a `Cargo.toml` change would leave a stale lockfile behind.
pub fn cargo_lockfiles_for(repo: &Path, touched: &[String]) -> Vec<String> {
    let mut locks = BTreeSet::new();
    for rel in touched {
        let path = Path::new(rel);
        let is_rust = path.extension().is_some_and(|e| e == "rs")
            || path.file_name().is_some_and(|n| n == "Cargo.toml");
        if is_rust {
            for dir in path.ancestors().skip(1) {
                if repo.join(dir).join("Cargo.toml").is_file() {
                    locks.insert(normalize_rel_path(&dir.join("Cargo.lock")));
                }
            }
        }
    }
    locks.into_iter().collect()
}

/// Replaces, or inserts next to, the only symbol with that name. The flag tells whether the
/// signature others may depend on is different now.
fn edit_symbol(
    rel: &str,
    abs: &Path,
    text: &str,
    name: &str,
    position: Option<&str>,
    new: &str,
) -> Result<(String, bool)> {
    let skeleton = extract_file_skeleton_from_source(rel.to_string(), abs, text);
    let hits = find_symbols(&skeleton, name);
    let [sym] = hits[..] else {
        return Err(if hits.is_empty() {
            let known: Vec<&str> = skeleton.symbols.iter().map(|s| s.name.as_str()).collect();
            ExoError::NotFound(format!(
                "Symbol '{name}' not found in {rel}. It has: {}",
                exo_core::privacy::elide_middle(&known.join(", "), 600).0
            ))
        } else {
            let at: Vec<usize> = hits.iter().map(|s| s.start_line - 1).collect();
            ExoError::InvalidInput(format!(
                "Ambiguous symbol '{name}' ({} matches in {rel}, {}); use 'Type::{name}' or oldText",
                hits.len(),
                line_list(&at)
            ))
        });
    };
    let lines: Vec<&str> = text.split('\n').collect();
    let end = sym.end_line.min(lines.len());
    let mut start = sym.start_line.saturating_sub(1).min(end);
    // Its attributes and documentation go with it when the new text brings its own.
    let decorates = |line: &str| {
        let line = line.trim_start();
        ["///", "#[", "@", "/**", "* ", "*/"]
            .iter()
            .any(|p| line.starts_with(p))
    };
    let brings_own = new
        .lines()
        .find(|l| !l.trim().is_empty())
        .is_some_and(decorates);
    if brings_own || position == Some("before") {
        while start > 0 && decorates(lines[start - 1]) {
            start -= 1;
        }
    }
    let new = new.strip_suffix('\n').unwrap_or(new);
    let (head, tail) = match position {
        None | Some("replace") => (start, end),
        Some("before") => (start, start),
        Some("after") => (end, end),
        Some(other) => {
            return Err(ExoError::InvalidInput(format!(
                "Unknown position '{other}': use replace, before or after"
            )));
        }
    };
    let next = [&lines[..head], &[new], &lines[tail..]].concat().join("\n");
    let replaced = head != tail;
    let signature_changed = replaced && sym.exported && {
        let after = extract_file_skeleton_from_source(rel.to_string(), abs, &next);
        find_symbols(&after, name)
            .first()
            .is_none_or(|s| !s.exported || s.signature != sym.signature)
    };
    Ok((next, signature_changed))
}

/// A file as the transaction will leave it. `None` stands for "does not exist".
struct Staged {
    abs: PathBuf,
    original: Option<String>,
    text: Option<String>,
    crlf: bool,
    count: usize,
    strategy: &'static str,
    callers: Vec<String>,
}

impl Staged {
    fn final_text(&self) -> Option<String> {
        let text = self.text.as_ref()?;
        Some(if self.crlf {
            text.replace('\n', "\r\n")
        } else {
            text.clone()
        })
    }
}

struct Transaction<'a> {
    paths: &'a ControlPaths,
    workspace: &'a Workspace,
    repo: PathBuf,
    files: BTreeMap<String, Staged>,
    warnings: Vec<String>,
}

impl Transaction<'_> {
    /// Checks that the path may be edited and loads the file the first time.
    fn open(&mut self, path: &str) -> Result<(String, &mut Staged)> {
        let rel_path = Path::new(path.trim());
        if !is_safe_rel_path(rel_path) {
            return Err(ExoError::PrivacyBlocked(format!(
                "Unsafe relative path in edit_tx: {path}"
            )));
        }
        let rel = normalize_rel_path(rel_path);
        if rel.is_empty() {
            return Err(ExoError::InvalidInput(
                "Empty file path in edit_tx".to_string(),
            ));
        }
        let abs = self.repo.join(rel_path);
        if is_sensitive_path(&abs) {
            return Err(ExoError::PrivacyBlocked(format!(
                "Refusing to edit sensitive file: {rel}"
            )));
        }
        if is_frozen_rel(self.workspace, &rel) {
            return Err(ExoError::ConstitutionalBlocked(format!(
                "Refusing to edit frozen file: {rel}"
            )));
        }
        if !self.files.contains_key(&rel) {
            let original = if abs.is_file() {
                Some(fs::read_to_string(&abs)?)
            } else {
                None
            };
            self.files.insert(
                rel.clone(),
                Staged {
                    crlf: original.as_ref().is_some_and(|t| t.contains("\r\n")),
                    text: original.as_deref().map(normalize_lf),
                    original,
                    abs,
                    count: 0,
                    strategy: "",
                    callers: Vec::new(),
                },
            );
        }
        let file = self.files.get_mut(&rel).expect("inserted above");
        Ok((rel, file))
    }

    fn apply(&mut self, op: &FileEditOp) -> Result<()> {
        if op.expected_replacements == 0 {
            return Err(ExoError::InvalidInput(format!(
                "expectedReplacements must be >= 1 for {}",
                op.path
            )));
        }
        let (rel, file) = self.open(&op.path)?;
        if let Some(base) = op.base_hash.as_deref().map(str::trim)
            && let Some(original) = &file.original
        {
            let now = content_hash(original);
            if now != base {
                return Err(ExoError::IntegrityMismatch(format!(
                    "{rel} is not the version you read (it was {base}, now {now}); read it again"
                )));
            }
        }
        if op.delete {
            if file.text.take().is_none() {
                return Err(ExoError::NotFound(format!("Nothing to delete: {rel}")));
            }
            file.count += 1;
            file.strategy = "deleted";
            return Ok(());
        }
        let symbol = op
            .symbol_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(current) = file.text.clone() else {
            if op.move_to.is_some() || symbol.is_some() || op.after.is_some() {
                return Err(ExoError::NotFound(format!("Target file not found: {rel}")));
            }
            if !op.create_if_missing && !op.old_text.is_empty() {
                return Err(ExoError::NotFound(format!(
                    "Target file not found (pass createIfMissing: true to create it): {rel}"
                )));
            }
            file.text = Some(normalize_lf(&op.new_text));
            file.count += 1;
            file.strategy = "created-new-file";
            return Ok(());
        };
        if op.must_be_new {
            return Err(ExoError::InvalidInput(format!("{rel} already exists")));
        }

        let mut signature_changed = false;
        let (next, count, strategy) = if let Some(name) = symbol {
            let new = normalize_lf(&op.new_text);
            let position = op.position.as_deref();
            let (next, changed) = edit_symbol(&rel, &file.abs, &current, name, position, &new)?;
            signature_changed = changed;
            (next, 1, "serena-symbol-body")
        } else if op.old_text.is_empty() && op.after.is_none() && !op.whole_lines {
            if op.move_to.is_some() && op.new_text.is_empty() {
                (current, 0, "moved")
            } else if op.create_if_missing {
                (normalize_lf(&op.new_text), 1, "full-file-replace")
            } else {
                return Err(ExoError::InvalidInput(format!(
                    "oldText cannot be empty when editing existing file {rel} (pass createIfMissing: true, symbolName or after)"
                )));
            }
        } else {
            replace_text(&rel, &current, op)?
        };
        file.text = Some(next);
        file.count += count;
        file.strategy = strategy;

        if let Some(target) = &op.move_to {
            let (text, crlf) = (file.text.take(), file.crlf);
            file.strategy = "moved";
            let (target_rel, target) = self.open(target)?;
            if target.text.is_some() {
                return Err(ExoError::InvalidInput(format!(
                    "Cannot move {rel}: {target_rel} already exists"
                )));
            }
            target.text = text;
            target.crlf = crlf;
            target.count += 1;
            target.strategy = "moved-here";
        }
        if signature_changed {
            let graph = build_import_graph_cached(&self.repo, Some(&self.paths.ast_cache_dir));
            let callers: Vec<String> = graph
                .reverse
                .get(&rel)
                .map(|s| s.iter().filter(|c| !is_test_rel(c)).cloned().collect())
                .unwrap_or_default();
            if !callers.is_empty() {
                self.warnings.push(format!(
                    "Public signature of '{}' in '{rel}' changed; directCallers ({}): {}",
                    symbol.unwrap_or_default(),
                    callers.len(),
                    callers.join(", ")
                ));
                if let Some(file) = self.files.get_mut(&rel) {
                    file.callers = callers;
                }
            }
        }
        Ok(())
    }

    /// Checks the final text of a file and describes the change.
    fn inspect(&mut self, rel: &str) -> Result<EditedFileSummary> {
        let file = &self.files[rel];
        let text = file.final_text();
        let mut warning = None;
        let mut syntax_checked = false;
        if let Some(text) = &text {
            if let Some(original) = &file.original
                && let Some(line) = redacted_line_written_back(original, text)
            {
                return Err(ExoError::PrivacyBlocked(format!(
                    "Edit refused: it would overwrite the secret on line {line} of {rel} with the text shown in its place. Leave that line out of the edit."
                )));
            }
            if let Some(check) = check_syntax(&file.abs, text) {
                syntax_checked = true;
                let was_broken = !check.valid
                    && file
                        .original
                        .as_ref()
                        .and_then(|o| check_syntax(&file.abs, o))
                        .is_some_and(|o| !o.valid);
                let errors = check.errors.join("; ");
                if was_broken {
                    // Refusing would make it impossible to repair it step by step.
                    warning = Some(format!(
                        "{rel} already had syntax errors and still does: {errors}"
                    ));
                } else if !check.valid {
                    return Err(ExoError::InvalidInput(format!(
                        "Pre-flight syntax error in {rel} (aborted before disk write): {errors}"
                    )));
                }
            }
        }
        self.warnings.extend(warning);
        Ok(EditedFileSummary {
            path: rel.to_string(),
            hash: text.as_deref().map(content_hash),
            lines: text
                .as_deref()
                .and_then(|new| changed_range(file.original.as_deref()?, new))
                .map(|(a, b)| format!("{a}-{b}")),
            replacements: file.count,
            match_strategy: file.strategy,
            preserved_crlf: file.crlf,
            syntax_checked,
            direct_callers: file.callers.clone(),
        })
    }

    /// Writes one file and reads it back.
    fn write(&self, rel: &str) -> std::result::Result<(), String> {
        let file = &self.files[rel];
        let on_disk = || fs::read_to_string(&file.abs).ok();
        if on_disk() != file.original {
            return Err(format!("{rel} changed on disk while it was being edited"));
        }
        let Some(text) = file.final_text() else {
            return fs::remove_file(&file.abs).map_err(|e| format!("Cannot delete {rel}: {e}"));
        };
        if let Some(parent) = file.abs.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Cannot create directory for {rel}: {e}"))?;
        }
        fs::write(&file.abs, &text).map_err(|e| format!("Cannot write {rel}: {e}"))?;
        if on_disk().as_ref() != Some(&text) {
            return Err(format!("{rel} does not hold what was written"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct EditOptions<'a> {
    pub dry_run: bool,
    pub expected_intent_digest: Option<&'a str>,
    pub operator_override: bool,
    /// Leaves the edited files as the project's formatter would.
    pub format: bool,
}

pub fn apply_transactional_edits_with_governance(
    paths: &ControlPaths,
    workspace: &Workspace,
    label: &str,
    ops: &[FileEditOp],
    dry_run: bool,
    expected_intent_digest: Option<&str>,
    operator_override: bool,
) -> Result<EditTxReport> {
    let options = EditOptions {
        dry_run,
        expected_intent_digest,
        operator_override,
        format: false,
    };
    apply_edits(paths, workspace, label, ops, options)
}

pub fn apply_edits(
    paths: &ControlPaths,
    workspace: &Workspace,
    label: &str,
    ops: &[FileEditOp],
    options: EditOptions,
) -> Result<EditTxReport> {
    let EditOptions {
        dry_run,
        expected_intent_digest,
        operator_override,
        format,
    } = options;
    if ops.is_empty() {
        return Err(ExoError::InvalidInput(
            "apply_transactional_edits requires at least one edit operation".to_string(),
        ));
    }
    // Constitutional clean-room guard (ReadOnlyCleanRoom workspaces cannot be mutated)
    if !dry_run {
        workspace.policy_tier.ensure_mutable(
            &workspace.id,
            "tca_code_edit_tx",
            operator_override,
        )?;
    }
    let intent_digest = verify_intent_digest(
        expected_intent_digest.filter(|_| !dry_run),
        "code.edit_tx",
        &serde_json::to_string(ops)?,
    )?;

    let repo = Path::new(&workspace.path);
    let mut tx = Transaction {
        paths,
        workspace,
        repo: fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf()),
        files: BTreeMap::new(),
        warnings: Vec::new(),
    };
    for (at, op) in ops.iter().enumerate() {
        tx.apply(op).map_err(|err| match err {
            ExoError::InvalidInput(why) if ops.len() > 1 => {
                ExoError::InvalidInput(format!("ops[{at}]: {why}"))
            }
            other => other,
        })?;
    }
    // Created and deleted again by the same edit.
    tx.files
        .retain(|_, f| f.original.is_some() || f.text.is_some());
    if format {
        for file in tx.files.values_mut() {
            let before = file.original.as_deref().map(normalize_lf);
            if let Some(text) = &file.text
                && let Some(new) = format_edit(&tx.repo, &file.abs, before.as_deref(), text)
            {
                file.text = Some(new);
            }
        }
    }
    let touched: Vec<String> = tx.files.keys().cloned().collect();
    let edits = touched
        .iter()
        .map(|rel| tx.inspect(rel))
        .collect::<Result<Vec<_>>>()?;

    let mut report = EditTxReport {
        mode: "dry-run",
        applied: false,
        files_touched: touched.len(),
        intent_digest,
        checkpoint_id: None,
        edits,
        warnings: std::mem::take(&mut tx.warnings),
    };
    if dry_run {
        return Ok(report);
    }

    // Created files go into the checkpoint too (as "did not exist"), so undoing it removes them.
    let mut checkpoint_files = touched.clone();
    checkpoint_files.extend(cargo_lockfiles_for(&tx.repo, &touched));
    let cp_id = create_checkpoint(paths, &tx.repo, label, &checkpoint_files)?.id;
    for rel in &touched {
        if let Err(reason) = tx.write(rel) {
            return Err(match rollback_transaction(paths, &cp_id) {
                Ok(_) => ExoError::InvalidInput(format!("{reason} (rolled back)")),
                Err(err) => ExoError::IntegrityMismatch(format!(
                    "{reason}; ROLLBACK FAILED, the workspace may hold partial edits: {err}"
                )),
            });
        }
    }
    invalidate_ram_graph_cache(&tx.repo);
    report.mode = "applied";
    report.applied = true;
    report.checkpoint_id = Some(cp_id);
    Ok(report)
}

pub fn apply_transactional_edits(
    paths: &ControlPaths,
    workspace: &Workspace,
    label: &str,
    ops: &[FileEditOp],
    dry_run: bool,
) -> Result<EditTxReport> {
    apply_transactional_edits_with_governance(paths, workspace, label, ops, dry_run, None, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use exo_core::governance::PolicyTier;
    use serde_json::json;

    fn setup(tag: &str) -> (ControlPaths, Workspace, PathBuf) {
        let root = std::env::temp_dir().join(format!("tca_edit_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let work = root.join("work");
        fs::create_dir_all(&work).expect("work");
        let ws = Workspace {
            id: "edit".to_string(),
            path: work.to_string_lossy().to_string(),
            kind: "generic".to_string(),
            policy_tier: PolicyTier::GuardedTransactional,
            description: String::new(),
            invariants: None,
            registered_at: None,
        };
        (ControlPaths::from_root(root), ws, work)
    }

    fn edit(paths: &ControlPaths, ws: &Workspace, args: Value) -> Result<EditTxReport> {
        let ops = ops_from_args(paths, &args)?;
        apply_transactional_edits(paths, ws, "t", &ops, false)
    }

    #[test]
    fn symbols_anchors_versions_and_indentation() {
        let (paths, ws, work) = setup("sym");
        let code = "struct A;\nstruct B;\n\nimpl A {\n    /// Old.\n    fn go(&self) -> u8 {\n        1\n    }\n}\n\nimpl B {\n    fn go(&self) -> u8 {\n        1\n    }\n}\n";
        let file = work.join("a.rs");
        fs::write(&file, code).expect("write");
        let run = |ops: Value| edit(&paths, &ws, json!({ "ops": ops }));
        let read = || fs::read_to_string(&file).expect("read");

        let err = run(json!([{ "path": "a.rs", "symbolName": "go", "newText": "" }]));
        assert!(err.unwrap_err().to_string().contains("Type::go"));
        let rep = run(json!([{ "path": "a.rs", "symbolName": "A::go",
            "newText": "    /// New.\n    fn go(&self) -> u8 {\n        2\n    }" }]))
        .expect("symbol");
        assert_eq!(rep.edits[0].lines.as_deref(), Some("5-7"));
        assert!(!read().contains("Old.") && read().matches("New.").count() == 1);

        // The same text twice: refused with its lines, solved with `after`.
        let twice = json!([{ "path": "a.rs", "oldText": "    fn go(&self) -> u8 {", "newText": "    fn go(&self) -> u16 {" }]);
        let err = run(twice).unwrap_err().to_string();
        assert!(err.contains("found 2 at lines 6, 12"), "{err}");
        run(json!([{ "path": "a.rs", "after": "impl B {", "oldText": "fn go(&self) -> u8 {", "newText": "fn go(&self) -> u16 {" }]))
            .expect("after");
        assert!(read().contains("impl B {\n    fn go(&self) -> u16"));

        // Written without the indentation of the file, and against an old version.
        run(json!([{ "path": "a.rs", "oldText": "fn go(&self) -> u16 {\n    1\n}", "newText": "fn go(&self) -> u16 {\n    if true {\n        3\n    } else {\n        4\n    }\n}" }]))
            .expect("reindent");
        assert!(read().contains("    fn go(&self) -> u16 {\n        if true {\n            3\n"));
        let err = run(
            json!([{ "path": "a.rs", "baseHash": content_hash(code), "oldText": "struct A;", "newText": "" }]),
        );
        assert!(matches!(err, Err(ExoError::IntegrityMismatch(_))));

        // A miss shows what is there, and broken code never reaches the disk.
        let before = read();
        let err =
            run(json!([{ "path": "a.rs", "oldText": "struct A;\nstruct C;", "newText": "" }]));
        assert!(
            err.unwrap_err()
                .to_string()
                .contains("lines 1-2:\nstruct A;\nstruct B;")
        );
        let err = run(json!([{ "path": "a.rs", "oldText": "struct A;", "newText": "struct A" }]));
        assert!(err.unwrap_err().to_string().contains("at line 2"));
        assert_eq!(read(), before);
        assert!(run(json!([{ "path": "a.rs", "oldText": "struct A;" }])).is_err());
        let _ = fs::remove_dir_all(&paths.control_root);
    }

    #[test]
    fn patches_move_delete_undo_and_are_corrected_by_id() {
        let (paths, ws, work) = setup("patch");
        fs::write(work.join("a.txt"), "one\r\ntwo\r\nthree\r\n").expect("a");
        fs::write(work.join("old.txt"), "bye\n").expect("old");
        let patch = "*** Begin Patch\n*** Update File: a.txt\n*** Move to: b/c.txt\n@@ one\n-two\n+2\n+2.5\n*** Delete File: old.txt\n*** Add File: new.txt\n+hi\n*** End Patch";
        let rep = edit(&paths, &ws, json!({ "patch": patch })).expect("patch");
        assert_eq!(
            fs::read_to_string(work.join("b/c.txt")).expect("moved"),
            "one\r\n2\r\n2.5\r\nthree\r\n"
        );
        assert!(!work.join("a.txt").exists() && !work.join("old.txt").exists());
        rollback_transaction(&paths, &rep.checkpoint_id.expect("checkpoint")).expect("undo");
        assert_eq!(
            fs::read_to_string(work.join("old.txt")).expect("back"),
            "bye\n"
        );
        assert!(work.join("a.txt").exists());
        assert!(!work.join("b").exists() && !work.join("new.txt").exists());

        let wrong = json!({ "ops": [
            { "path": "a.txt", "oldText": "one", "newText": "ONE" },
            { "path": "a.txt", "oldText": "tow", "newText": "TWO" },
        ]});
        let ops = ops_from_args(&paths, &wrong).expect("ops");
        assert!(
            edit(&paths, &ws, wrong)
                .unwrap_err()
                .to_string()
                .contains("ops[1]")
        );
        let id = keep_failed_ops(&paths, &ops).expect("kept");
        edit(
            &paths,
            &ws,
            json!({ "patchId": id, "ops": [{ "index": 1, "oldText": "two" }] }),
        )
        .expect("corrected");
        assert_eq!(
            fs::read_to_string(work.join("a.txt")).expect("a"),
            "ONE\r\nTWO\r\nthree\r\n"
        );
        let _ = fs::remove_dir_all(&paths.control_root);
    }

    #[test]
    fn formats_only_what_was_formatted() {
        let (paths, ws, work) = setup("fmt");
        fs::write(work.join("tidy.rs"), "fn a() {}\n").expect("tidy");
        fs::write(work.join("messy.rs"), "fn a( ) { }\n").expect("messy");
        let args = json!({ "ops": [
            { "path": "tidy.rs", "oldText": "fn a() {}", "newText": "fn a( ){ b(1,2) }" },
            { "path": "messy.rs", "oldText": "{ }", "newText": "{ b(1,2) }" },
        ]});
        let ops = ops_from_args(&paths, &args).expect("ops");
        let options = EditOptions {
            format: true,
            ..EditOptions::default()
        };
        apply_edits(&paths, &ws, "fmt", &ops, options).expect("edit");
        let read = |f: &str| fs::read_to_string(work.join(f)).expect("read");
        assert_eq!(read("tidy.rs"), "fn a() {\n    b(1, 2)\n}\n");
        assert_eq!(read("messy.rs"), "fn a( ) { b(1,2) }\n");
        let _ = fs::remove_dir_all(&paths.control_root);
    }

    #[test]
    fn python_is_parsed_but_never_run() {
        if let Some(check) = check_python_syntax("def f(:\n  pass\n") {
            assert!(
                !check.valid && check.errors[0].contains("line 1"),
                "{check:?}"
            );
            assert!(check_python_syntax("raise SystemExit(3) # ñ\n").is_some_and(|c| c.valid));
        }
    }
}
