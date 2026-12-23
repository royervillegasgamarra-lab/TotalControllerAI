use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};

use exo_core::checkpoint::{create_checkpoint, rollback_transaction};
use exo_core::config::{ControlPaths, normalize_rel_path};
use exo_core::governance::verify_intent_digest;
use exo_core::privacy::is_sensitive_path;
use exo_core::workspaces::Workspace;
use exo_core::{ExoError, Result};
use serde::{Deserialize, Serialize};

use crate::graph::{build_import_graph_cached, invalidate_ram_graph_cache, is_test_rel};
use crate::parser::{
    SyntaxValidation, extract_file_skeleton_from_source, is_supported_js_ts, is_supported_json,
    is_supported_rust, validate_js_ts_syntax, validate_json_syntax, validate_rust_syntax,
};

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileEditOp {
    pub path: String,
    #[serde(default)]
    pub old_text: String,
    pub new_text: String,
    #[serde(default = "default_expected")]
    pub expected_replacements: usize,
    #[serde(default)]
    pub create_if_missing: bool,
    /// Serena-style atomic symbolic replacement: locates symbol by AST `start_line..end_line`
    /// and replaces its body cleanly without needing fragile `oldText` matching.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol_name: Option<String>,
}

fn default_expected() -> usize {
    1
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EditedFileSummary {
    pub path: String,
    pub replacements: usize,
    pub match_strategy: &'static str,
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

/// Deterministic fuzzy line-trimmed anchor fallback when exact LF match fails due to minor
/// leading/trailing horizontal indentation differences from an LLM tool payload.
/// Succeeds ONLY when `expected == 1` and there is strictly 1 unique matching line window.
fn try_unique_trimmed_line_replace(
    haystack_lf: &str,
    needle_lf: &str,
    replacement_lf: &str,
) -> Option<String> {
    let h_lines: Vec<&str> = haystack_lf.split('\n').collect();
    let n_lines: Vec<&str> = needle_lf.split('\n').map(str::trim).collect();
    if n_lines.is_empty() || n_lines.iter().all(|l| l.is_empty()) || n_lines.len() > h_lines.len() {
        return None;
    }

    let win = n_lines.len();
    let mut hit_indices = Vec::new();
    for start in 0..=(h_lines.len() - win) {
        let matched = (0..win).all(|offset| h_lines[start + offset].trim() == n_lines[offset]);
        if matched {
            hit_indices.push(start);
            if hit_indices.len() > 1 {
                return None; // Ambiguous -> refuse fuzzy fallback
            }
        }
    }

    let idx = *hit_indices.first()?;
    let mut out_lines: Vec<&str> = Vec::with_capacity(h_lines.len() + 4);
    out_lines.extend_from_slice(&h_lines[..idx]);
    out_lines.push(replacement_lf);
    out_lines.extend_from_slice(&h_lines[(idx + win)..]);
    Some(out_lines.join("\n"))
}

fn validate_supported_syntax(abs: &Path, text: &str) -> (bool, SyntaxValidation) {
    if is_supported_js_ts(abs) {
        return (true, validate_js_ts_syntax(abs, text));
    }
    if is_supported_rust(abs) {
        return (true, validate_rust_syntax(text));
    }
    if is_supported_json(abs) {
        return (true, validate_json_syntax(text));
    }
    (
        false,
        SyntaxValidation {
            valid: true,
            error_count: 0,
            errors: Vec::new(),
        },
    )
}

/// `Cargo.lock` files that cargo may rewrite while verifying these edits; without them in the
/// checkpoint, undoing a `Cargo.toml` change would leave a stale lockfile behind.
fn cargo_lockfiles_for(repo: &Path, touched: &[String]) -> Vec<String> {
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

struct SymbolReplaceOutcome {
    next_lf: String,
    public_signature_changed: bool,
}

fn replace_symbol_body_lf(
    rel_str: &str,
    abs: &Path,
    current_lf: &str,
    symbol_name: &str,
    new_lf: &str,
) -> Result<SymbolReplaceOutcome> {
    let skeleton = extract_file_skeleton_from_source(rel_str.to_string(), abs, current_lf);
    let hits: Vec<_> = skeleton
        .symbols
        .iter()
        .filter(|s| s.name == symbol_name)
        .collect();
    if hits.is_empty() {
        return Err(ExoError::NotFound(format!(
            "Symbol '{symbol_name}' not found in {rel_str}"
        )));
    }
    if hits.len() > 1 {
        return Err(ExoError::InvalidInput(format!(
            "Ambiguous symbol '{symbol_name}' ({} matches in {rel_str}); use oldText instead",
            hits.len()
        )));
    }
    let sym = hits[0];
    let old_exported = sym.exported;
    let old_sig = sym.signature.clone();

    let lines: Vec<&str> = current_lf.split('\n').collect();
    let start_idx = sym.start_line.saturating_sub(1).min(lines.len());
    let end_idx = sym.end_line.min(lines.len());
    if start_idx >= end_idx {
        return Err(ExoError::InvalidInput(format!(
            "Invalid AST line span {}..{} for symbol '{symbol_name}' in {rel_str}",
            sym.start_line, sym.end_line
        )));
    }
    let mut out_lines: Vec<&str> = Vec::with_capacity(lines.len() + 8);
    out_lines.extend_from_slice(&lines[..start_idx]);
    out_lines.push(new_lf);
    out_lines.extend_from_slice(&lines[end_idx..]);
    let next_lf = out_lines.join("\n");

    let public_signature_changed = if old_exported {
        let updated_sk = extract_file_skeleton_from_source(rel_str.to_string(), abs, &next_lf);
        match updated_sk.symbols.iter().find(|s| s.name == symbol_name) {
            Some(new_sym) => !new_sym.exported || new_sym.signature != old_sig,
            None => true,
        }
    } else {
        false
    };

    Ok(SymbolReplaceOutcome {
        next_lf,
        public_signature_changed,
    })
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

    let canonical_payload = serde_json::to_string(ops)?;
    let intent_digest = verify_intent_digest(
        if dry_run {
            None
        } else {
            expected_intent_digest
        },
        "code.edit_tx",
        &canonical_payload,
    )?;

    let repo = Path::new(&workspace.path);
    let repo_canon = fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());

    let mut staged_lf_buffers: HashMap<String, String> = HashMap::new();
    let mut original_crlf: HashMap<String, bool> = HashMap::new();
    let mut staged_paths: HashMap<String, PathBuf> = HashMap::new();
    let mut per_file_counts: HashMap<String, usize> = HashMap::new();
    let mut per_file_strategy: HashMap<String, &'static str> = HashMap::new();
    let mut per_file_callers: HashMap<String, Vec<String>> = HashMap::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut touched_order: BTreeSet<String> = BTreeSet::new();

    for op in ops {
        if op.expected_replacements == 0 {
            return Err(ExoError::InvalidInput(format!(
                "expectedReplacements must be >= 1 for {}",
                op.path
            )));
        }

        let rel_path = Path::new(op.path.trim());
        if !is_safe_rel_path(rel_path) {
            return Err(ExoError::PrivacyBlocked(format!(
                "Unsafe relative path in edit_tx: {}",
                op.path
            )));
        }
        let rel_str = normalize_rel_path(rel_path);
        if rel_str.is_empty() {
            return Err(ExoError::InvalidInput(
                "Empty file path in edit_tx".to_string(),
            ));
        }

        let abs = repo_canon.join(rel_path);
        if is_sensitive_path(&abs) {
            return Err(ExoError::PrivacyBlocked(format!(
                "Refusing to edit sensitive file: {rel_str}"
            )));
        }
        if is_frozen_rel(workspace, &rel_str) {
            return Err(ExoError::ConstitutionalBlocked(format!(
                "Refusing to edit frozen file: {rel_str}"
            )));
        }

        // Universal file creation mode (`createIfMissing: true` or empty `oldText` on non-existent file)
        if !abs.is_file() && !staged_lf_buffers.contains_key(&rel_str) {
            if op.create_if_missing || op.old_text.is_empty() {
                let new_lf = normalize_lf(&op.new_text);
                original_crlf.insert(rel_str.clone(), false);
                staged_lf_buffers.insert(rel_str.clone(), new_lf);
                staged_paths.insert(rel_str.clone(), abs);
                *per_file_counts.entry(rel_str.clone()).or_insert(0) += 1;
                per_file_strategy.insert(rel_str.clone(), "created-new-file");
                touched_order.insert(rel_str);
                continue;
            }
            return Err(ExoError::NotFound(format!(
                "Target file not found (pass createIfMissing: true to create it): {rel_str}"
            )));
        }

        let symbol_target = op
            .symbol_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if op.old_text.is_empty() && symbol_target.is_none() {
            if op.create_if_missing {
                let new_lf = normalize_lf(&op.new_text);
                let uses_crlf = fs::read_to_string(&abs)
                    .map(|s| s.contains("\r\n"))
                    .unwrap_or(false);
                original_crlf.entry(rel_str.clone()).or_insert(uses_crlf);
                staged_lf_buffers.insert(rel_str.clone(), new_lf);
                staged_paths.insert(rel_str.clone(), abs);
                *per_file_counts.entry(rel_str.clone()).or_insert(0) += 1;
                per_file_strategy.insert(rel_str.clone(), "full-file-replace");
                touched_order.insert(rel_str);
                continue;
            }
            return Err(ExoError::InvalidInput(format!(
                "oldText cannot be empty when editing existing file {} (pass createIfMissing: true or symbolName)",
                op.path
            )));
        }

        let current_lf = if let Some(buf) = staged_lf_buffers.get(&rel_str) {
            buf.clone()
        } else {
            let raw_disk = fs::read_to_string(&abs)?;
            let uses_crlf = raw_disk.contains("\r\n");
            original_crlf.insert(rel_str.clone(), uses_crlf);
            normalize_lf(&raw_disk)
        };

        let new_lf = normalize_lf(&op.new_text);
        let (next_lf, matched_count, strategy) = if let Some(sym) = symbol_target {
            let outcome = replace_symbol_body_lf(&rel_str, &abs, &current_lf, sym, &new_lf)?;
            if outcome.public_signature_changed {
                let graph = build_import_graph_cached(&repo_canon, Some(&paths.ast_cache_dir));
                let callers: Vec<String> = graph
                    .reverse
                    .get(&rel_str)
                    .map(|s| s.iter().filter(|c| !is_test_rel(c)).cloned().collect())
                    .unwrap_or_default();
                if !callers.is_empty() {
                    warnings.push(format!(
                        "Public signature of '{sym}' in '{rel_str}' changed; directCallers ({}): {}",
                        callers.len(),
                        callers.join(", ")
                    ));
                    per_file_callers.insert(rel_str.clone(), callers);
                }
            }
            (outcome.next_lf, 1, "serena-symbol-body")
        } else {
            let old_lf = normalize_lf(&op.old_text);
            let found = current_lf.matches(&old_lf).count();

            if found == op.expected_replacements {
                (
                    current_lf.replace(&old_lf, &new_lf),
                    found,
                    "exact-lf-normalized",
                )
            } else if found == 0
                && op.expected_replacements == 1
                && let Some(fuzzy_replaced) =
                    try_unique_trimmed_line_replace(&current_lf, &old_lf, &new_lf)
            {
                (fuzzy_replaced, 1, "unique-trimmed-anchor")
            } else {
                return Err(ExoError::InvalidInput(format!(
                    "Match count mismatch in {rel_str}: expected {}, found {found}",
                    op.expected_replacements
                )));
            }
        };

        staged_lf_buffers.insert(rel_str.clone(), next_lf);
        staged_paths.insert(rel_str.clone(), abs);
        *per_file_counts.entry(rel_str.clone()).or_insert(0) += matched_count;
        per_file_strategy.insert(rel_str.clone(), strategy);
        touched_order.insert(rel_str);
    }

    // Materialize final buffers restoring original CRLF / LF per file and run pre-flight syntax checks
    let mut final_disk_buffers: HashMap<String, String> =
        HashMap::with_capacity(touched_order.len());
    let mut summaries = Vec::with_capacity(touched_order.len());

    for rel in &touched_order {
        let abs = &staged_paths[rel];
        let lf_content = &staged_lf_buffers[rel];
        let uses_crlf = original_crlf.get(rel).copied().unwrap_or(false);
        let final_text = if uses_crlf {
            lf_content.replace('\n', "\r\n")
        } else {
            lf_content.clone()
        };

        let (syntax_checked, check) = validate_supported_syntax(abs, &final_text);
        if syntax_checked && !check.valid {
            return Err(ExoError::InvalidInput(format!(
                "Pre-flight syntax error in {rel} (aborted before disk write): {}",
                check.errors.join("; ")
            )));
        }

        final_disk_buffers.insert(rel.clone(), final_text);
        summaries.push(EditedFileSummary {
            path: rel.clone(),
            replacements: per_file_counts[rel],
            match_strategy: per_file_strategy[rel],
            preserved_crlf: uses_crlf,
            syntax_checked,
            direct_callers: per_file_callers.remove(rel).unwrap_or_default(),
        });
    }

    let touched_vec: Vec<String> = touched_order.into_iter().collect();

    if dry_run {
        return Ok(EditTxReport {
            mode: "dry-run",
            applied: false,
            files_touched: touched_vec.len(),
            intent_digest,
            checkpoint_id: None,
            edits: summaries,
            warnings,
        });
    }

    // Created files go into the checkpoint too (as "did not exist"), so undoing it removes them.
    let mut checkpoint_files = touched_vec.clone();
    checkpoint_files.extend(cargo_lockfiles_for(&repo_canon, &touched_vec));
    let cp_id = create_checkpoint(paths, &repo_canon, label, &checkpoint_files)?.id;

    let abort = |reason: String| -> ExoError {
        match rollback_transaction(paths, &cp_id) {
            Ok(_) => ExoError::InvalidInput(format!("{reason} (rolled back)")),
            Err(err) => ExoError::IntegrityMismatch(format!(
                "{reason}; ROLLBACK FAILED, the workspace may hold partial edits: {err}"
            )),
        }
    };

    for rel in &touched_vec {
        let abs = &staged_paths[rel];
        let content = &final_disk_buffers[rel];
        if let Some(parent) = abs.parent()
            && let Err(err) = fs::create_dir_all(parent)
        {
            return Err(abort(format!("Cannot create directory for {rel}: {err}")));
        }
        if let Err(err) = fs::write(abs, content) {
            return Err(abort(format!("Cannot write {rel}: {err}")));
        }
        let on_disk = fs::read_to_string(abs).unwrap_or_default();
        let (syntax_checked, check) = validate_supported_syntax(abs, &on_disk);
        if syntax_checked && !check.valid {
            return Err(abort(format!(
                "Post-write syntax error in {rel}: {}",
                check.errors.join("; ")
            )));
        }
    }

    invalidate_ram_graph_cache(&repo_canon);

    Ok(EditTxReport {
        mode: "applied",
        applied: true,
        files_touched: touched_vec.len(),
        intent_digest,
        checkpoint_id: Some(cp_id),
        edits: summaries,
        warnings,
    })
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
