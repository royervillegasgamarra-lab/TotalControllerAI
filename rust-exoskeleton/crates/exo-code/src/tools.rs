use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use exo_core::checkpoint::{create_checkpoint, rollback_transaction};
use exo_core::config::{ControlPaths, discover_external_tools, normalize_rel_path};
use exo_core::git_info::run_git;
use exo_core::governance::compute_intent_digest;
use exo_core::privacy::{is_sensitive_path, redact_secrets};
use exo_core::proc::output_with_deadline;
use exo_core::task;
use exo_core::workspaces::Workspace;
use exo_core::{ExoError, Result};
use exo_system::HeavyTaskLock;
use regex_automata::meta::Regex;
use regex_automata::util::syntax;
use regex_syntax::escape;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::parser::{
    SKIP_DIR_NAMES, is_supported_js_ts, is_supported_json, is_supported_rust, resolve_target_path,
    validate_js_ts_syntax, validate_json_syntax, validate_rust_syntax,
};

/// Generous: it only exists so that a stuck search cannot hold a lane forever.
const TOOL_DEADLINE: Duration = Duration::from_secs(60);
const CBM_DEADLINE: Duration = Duration::from_secs(300);

const READONLY_CBM_TOOLS: &[&str] = &[
    "list_projects",
    "index_status",
    "check_index_coverage",
    "get_architecture",
    "get_graph_schema",
    "search_graph",
    "search_code",
    "query_graph",
    "trace_path",
    "get_code_snippet",
];

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchMatch {
    pub file: String,
    pub line: usize,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchReport {
    pub engine: String,
    pub pattern: String,
    pub regex_supported: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    pub total_matches: usize,
    pub truncated: bool,
    pub matches: Vec<SearchMatch>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AstMatchItem {
    pub file: String,
    pub start_line: usize,
    pub end_line: usize,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replacement: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AstRewriteReport {
    pub engine: String,
    pub mode: &'static str,
    pub applied: bool,
    pub pattern: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rewrite: Option<String>,
    pub intent_digest: String,
    pub match_count: usize,
    pub touched_files: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_id: Option<String>,
    pub matches: Vec<AstMatchItem>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CbmQueryReport {
    pub engine: String,
    pub workspace: String,
    pub tool: String,
    pub index_freshness: &'static str,
    /// Why the answer is from the engine and not from the index.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instead: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub indexed_sha: Option<String>,
    pub data: Value,
}

#[derive(Debug, Deserialize)]
struct RawAstMatch {
    text: String,
    range: RawAstRange,
    file: String,
    #[serde(default)]
    replacement: Option<String>,
    #[serde(default)]
    language: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawAstRange {
    start: RawAstPos,
    end: RawAstPos,
}

#[derive(Debug, Deserialize)]
struct RawAstPos {
    line: usize,
}

fn ensure_within_repo(repo: &Path, target: &Path) -> Result<()> {
    let repo_canon = fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    let target_canon = fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    if !target_canon.starts_with(&repo_canon) {
        return Err(ExoError::PrivacyBlocked(format!(
            "Target escapes workspace root: {}",
            target.display()
        )));
    }
    if is_sensitive_path(&target_canon) {
        return Err(ExoError::PrivacyBlocked(format!(
            "Refusing to access sensitive path: {}",
            target.display()
        )));
    }
    Ok(())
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

fn simple_glob_matches(file_name: &str, rel_path: &str, glob_pattern: &str) -> bool {
    let g = glob_pattern.trim();
    if g.is_empty() {
        return true;
    }
    let target = if g.contains('/') || g.contains('\\') {
        rel_path
    } else {
        file_name
    };
    let g_norm = g.replace('\\', "/");
    if let Some(ext) = g_norm.strip_prefix("*.") {
        return target
            .to_ascii_lowercase()
            .ends_with(&format!(".{}", ext.to_ascii_lowercase()));
    }
    if !g_norm.contains('*') {
        return target
            .to_ascii_lowercase()
            .contains(&g_norm.to_ascii_lowercase());
    }
    let parts: Vec<&str> = g_norm.split('*').filter(|p| !p.is_empty()).collect();
    let lower_target = target.to_ascii_lowercase();
    let mut cursor = 0usize;
    for part in parts {
        let lp = part.to_ascii_lowercase();
        let Some(pos) = lower_target[cursor..].find(&lp) else {
            return false;
        };
        cursor += pos + lp.len();
    }
    true
}

/// More matches than this per file are generated code or data.
const MAX_PER_FILE: usize = 1_000;

/// Smart case, as ripgrep: a pattern in lower case ignores it.
fn compile(pattern: &str) -> std::result::Result<Regex, String> {
    let ignore_case = !pattern.chars().any(char::is_uppercase);
    Regex::builder()
        .syntax(syntax::Config::new().case_insensitive(ignore_case))
        .build(pattern)
        .map_err(|e| e.to_string())
}

/// Search without ripgrep. A pattern that is not a valid expression is searched as it is.
pub fn code_search_native_rust(
    repo: &Path,
    target_abs: &Path,
    query: &str,
    glob: Option<&str>,
    cap: usize,
) -> Result<SearchReport> {
    let repo_canon = fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    let mut warning = None;
    let regex = match compile(query) {
        Ok(regex) => regex,
        Err(why) => {
            warning = Some(format!("Searched literally, not a valid expression: {why}"));
            compile(&escape(query)).map_err(ExoError::InvalidInput)?
        }
    };
    let glob_filter = glob.map(str::trim).filter(|s| !s.is_empty());

    let mut matches = Vec::new();
    let mut total_matches = 0usize;

    let walker = ignore::WalkBuilder::new(target_abs)
        .hidden(false)
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                return !SKIP_DIR_NAMES
                    .iter()
                    .any(|skip| name.eq_ignore_ascii_case(skip));
            }
            !is_sensitive_path(entry.path())
        })
        .build();

    for entry in walker.flatten() {
        let path = entry.path();
        if !path.is_file() || is_sensitive_path(path) {
            continue;
        }
        let file_canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let rel = file_canon
            .strip_prefix(&repo_canon)
            .or_else(|_| path.strip_prefix(repo))
            .map(normalize_rel_path)
            .unwrap_or_else(|_| normalize_rel_path(path));

        if let Some(g) = glob_filter {
            let fname = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if !simple_glob_matches(&fname, &rel, g) {
                continue;
            }
        }

        // Skip very large files (> 2 MB) or binary files (4 KB null-byte sniff)
        let Ok(meta) = fs::metadata(path) else {
            continue;
        };
        if meta.len() > 2 * 1024 * 1024 {
            continue;
        }
        let Ok(raw_bytes) = fs::read(path) else {
            continue;
        };
        let sniff_len = raw_bytes.len().min(4096);
        if raw_bytes[..sniff_len].contains(&0) {
            continue;
        }
        let Ok(content) = std::str::from_utf8(&raw_bytes) else {
            continue;
        };

        let mut per_file_hits = 0usize;
        for (idx, line) in content.lines().enumerate() {
            if regex.is_match(line) {
                total_matches += 1;
                per_file_hits += 1;
                if matches.len() < cap {
                    let clean_text = redact_secrets(line.trim());
                    let clipped: String = clean_text.chars().take(240).collect();
                    matches.push(SearchMatch {
                        file: rel.clone(),
                        line: idx + 1,
                        text: clipped,
                    });
                }
                if per_file_hits >= MAX_PER_FILE {
                    break;
                }
            }
        }
    }

    Ok(SearchReport {
        engine: "tca-native-rust-search".to_string(),
        pattern: query.to_string(),
        regex_supported: true,
        warning,
        total_matches,
        truncated: total_matches > matches.len(),
        matches,
    })
}

/// Matches kept for paging; the total counts all of them.
pub const MAX_COLLECTED: usize = 5_000;

/// Writes matches from `offset` on, grouped by file, while they fit in `budget`. With `context`,
/// the lines around each one too. Returns the text and where to go on.
pub fn render_matches(
    repo: &Path,
    matches: &[SearchMatch],
    offset: usize,
    limit: usize,
    context: usize,
    budget: usize,
) -> (String, Option<usize>) {
    let mut out = String::new();
    let mut file = "";
    let mut lines: Vec<String> = Vec::new();
    // Last line written of the current file, so that contexts do not repeat it.
    let mut written = 0;
    let end = offset.saturating_add(limit).min(matches.len());
    let mut at = offset.min(end);
    while at < end {
        let hit = &matches[at];
        let mut entry = String::new();
        if hit.file != file {
            entry.push_str(&format!("{}\n", hit.file));
            written = 0;
            if context > 0 {
                let raw = fs::read_to_string(resolve_target_path(repo, &hit.file));
                lines = redact_secrets(&raw.unwrap_or_default())
                    .lines()
                    .map(str::to_string)
                    .collect();
            }
        }
        let mut last = written.max(hit.line);
        if context == 0 {
            entry.push_str(&format!("  {}: {}\n", hit.line, hit.text));
        } else {
            let from = hit.line.saturating_sub(context).max(written + 1).max(1);
            if from > written + 1 && written > 0 {
                entry.push_str("  --\n");
            }
            last = written.max((hit.line + context).min(lines.len()));
            for n in from..=last {
                let line: String = lines[n - 1].chars().take(240).collect();
                let mark = if n == hit.line { ':' } else { '-' };
                entry.push_str(&format!("  {n}{mark} {line}\n"));
            }
        }
        if !out.is_empty() && out.len() + entry.len() > budget {
            break;
        }
        out.push_str(&entry);
        file = &hit.file;
        written = last;
        at += 1;
    }
    (out, (at < matches.len()).then_some(at))
}

pub fn code_search(
    repo: &Path,
    pattern: &str,
    sub_path: Option<&str>,
    glob: Option<&str>,
    max_matches: usize,
) -> Result<SearchReport> {
    let query = pattern.trim();
    if query.is_empty() {
        return Err(ExoError::InvalidInput(
            "code_search requires a non-empty pattern".to_string(),
        ));
    }

    let target_abs = match sub_path.map(str::trim).filter(|s| !s.is_empty()) {
        Some(sub) => resolve_target_path(repo, sub),
        None => repo.to_path_buf(),
    };
    ensure_within_repo(repo, &target_abs)?;
    if !target_abs.exists() {
        return Err(ExoError::NotFound(format!(
            "Search target not found: {}",
            target_abs.display()
        )));
    }

    let cap = max_matches.clamp(1, MAX_COLLECTED);
    let tools = discover_external_tools();
    let Some(rg_bin) = tools.ripgrep else {
        return code_search_native_rust(repo, &target_abs, query, glob, cap);
    };

    let mut cmd = Command::new(&rg_bin);
    cmd.arg("--json")
        .arg("--max-count")
        .arg(MAX_PER_FILE.to_string())
        .arg("--glob")
        .arg("!node_modules/**")
        .arg("--glob")
        .arg("!.next/**")
        .arg("--glob")
        .arg("!.git/**")
        .arg("--glob")
        .arg("!target/**")
        .arg("--glob")
        .arg("!.venv/**")
        .arg("--glob")
        .arg("!checkpoints/**")
        .arg("--glob")
        .arg("!captures/**")
        .arg("--glob")
        .arg("!.env")
        .arg("--glob")
        .arg("!.env.*")
        .arg("--glob")
        .arg("!*.pem")
        .arg("--glob")
        .arg("!*.key")
        .arg("--glob")
        .arg("!mcp_oauth_tokens.json");

    if let Some(g) = glob.map(str::trim).filter(|s| !s.is_empty()) {
        cmd.arg("--glob").arg(g);
    }

    cmd.arg("--").arg(query).arg(&target_abs);

    let output = output_with_deadline(&mut cmd, TOOL_DEADLINE)?;
    task::check()?;
    // ripgrep uses 1 for "no matches".
    let code = output.exit_code.unwrap_or(2);
    if code != 0 && code != 1 {
        let stderr = redact_secrets(&String::from_utf8_lossy(&output.stderr));
        return Err(ExoError::InvalidInput(format!(
            "ripgrep failed (exit {code}): {}",
            stderr.trim()
        )));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let repo_canon = fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    let mut matches = Vec::new();
    let mut total_matches = 0usize;

    for line in stdout.lines() {
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if val.get("type").and_then(Value::as_str) != Some("match") {
            continue;
        }
        let Some(data) = val.get("data") else {
            continue;
        };
        let raw_file = data
            .get("path")
            .and_then(|p| p.get("text"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let file_path = Path::new(raw_file);
        if is_sensitive_path(file_path) {
            continue;
        }
        let file_canon = fs::canonicalize(file_path).unwrap_or_else(|_| file_path.to_path_buf());
        let rel = file_canon
            .strip_prefix(&repo_canon)
            .or_else(|_| file_path.strip_prefix(repo))
            .map(normalize_rel_path)
            .unwrap_or_else(|_| normalize_rel_path(file_path));

        let line_no = data.get("line_number").and_then(Value::as_u64).unwrap_or(0) as usize;
        let line_text = data
            .get("lines")
            .and_then(|l| l.get("text"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim_end_matches(&['\r', '\n'][..]);

        total_matches += 1;
        if matches.len() < cap {
            let safe_snippet: String = redact_secrets(line_text).trim().chars().take(180).collect();
            matches.push(SearchMatch {
                file: rel,
                line: line_no,
                text: safe_snippet,
            });
        }
    }

    Ok(SearchReport {
        engine: "ripgrep".to_string(),
        pattern: query.to_string(),
        regex_supported: true,
        warning: None,
        total_matches,
        truncated: total_matches > matches.len(),
        matches,
    })
}

pub fn code_ast_rewrite(
    paths: &ControlPaths,
    workspace: &Workspace,
    pattern: &str,
    rewrite: Option<&str>,
    lang: Option<&str>,
    sub_path: Option<&str>,
    dry_run: bool,
) -> Result<AstRewriteReport> {
    let pat = pattern.trim();
    if pat.is_empty() {
        return Err(ExoError::InvalidInput(
            "code_ast_rewrite requires a non-empty pattern".to_string(),
        ));
    }

    if !dry_run && rewrite.is_some() {
        workspace
            .policy_tier
            .ensure_mutable(&workspace.id, "tca_code_ast_rewrite", false)?;
    }

    let tools = discover_external_tools();
    let sg_bin = tools.ast_grep.ok_or_else(|| {
        ExoError::NotFound("ast-grep not found in PATH or TOTALCONTROLLER_AST_GREP_BIN".to_string())
    })?;

    let repo = Path::new(&workspace.path);
    let target_abs = match sub_path.map(str::trim).filter(|s| !s.is_empty()) {
        Some(sub) => resolve_target_path(repo, sub),
        None => repo.to_path_buf(),
    };
    ensure_within_repo(repo, &target_abs)?;
    if !target_abs.exists() {
        return Err(ExoError::NotFound(format!(
            "AST target not found: {}",
            target_abs.display()
        )));
    }

    let intent_digest = compute_intent_digest(
        "code.ast_rewrite",
        &format!(
            "{}:{}:{}:{}",
            workspace.id,
            pat,
            rewrite.unwrap_or(""),
            sub_path.unwrap_or("")
        ),
    );

    let mut preview_cmd = Command::new(&sg_bin);
    preview_cmd.arg("run").arg("-p").arg(pat);
    if let Some(fix) = rewrite {
        preview_cmd.arg("-r").arg(fix);
    }
    if let Some(l) = lang.map(str::trim).filter(|s| !s.is_empty()) {
        preview_cmd.arg("-l").arg(l);
    }
    preview_cmd.arg("--json=compact").arg(&target_abs);

    let preview_out = output_with_deadline(&mut preview_cmd, TOOL_DEADLINE)?;
    task::check()?;
    if !preview_out.success {
        let stderr = redact_secrets(&String::from_utf8_lossy(&preview_out.stderr));
        return Err(ExoError::InvalidInput(format!(
            "ast-grep failed: {}",
            stderr.trim()
        )));
    }

    let stdout = String::from_utf8_lossy(&preview_out.stdout);
    let raw_matches: Vec<RawAstMatch> = if stdout.trim().is_empty() {
        Vec::new()
    } else {
        serde_json::from_str(stdout.trim())?
    };

    let repo_canon = fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    let mut items = Vec::new();
    let mut touched_set: BTreeSet<String> = BTreeSet::new();

    for m in raw_matches {
        let fpath = PathBuf::from(&m.file);
        if is_sensitive_path(&fpath) {
            continue;
        }
        let fcanon = fs::canonicalize(&fpath).unwrap_or(fpath);
        let rel = fcanon
            .strip_prefix(&repo_canon)
            .map(normalize_rel_path)
            .unwrap_or_else(|_| normalize_rel_path(&fcanon));
        touched_set.insert(rel.clone());
        if items.len() < 80 {
            items.push(AstMatchItem {
                file: rel,
                start_line: m.range.start.line + 1,
                end_line: m.range.end.line + 1,
                text: redact_secrets(&m.text).chars().take(180).collect(),
                replacement: m
                    .replacement
                    .as_deref()
                    .map(|r| redact_secrets(r).chars().take(180).collect()),
                language: m.language,
            });
        }
    }

    let touched_files: Vec<String> = touched_set.into_iter().collect();
    let match_count = items.len();

    if dry_run || rewrite.is_none() || touched_files.is_empty() {
        return Ok(AstRewriteReport {
            engine: "ast-grep".to_string(),
            mode: "dry-run",
            applied: false,
            pattern: pat.to_string(),
            rewrite: rewrite.map(ToString::to_string),
            intent_digest,
            match_count,
            touched_files,
            checkpoint_id: None,
            matches: items,
        });
    }

    for rel in &touched_files {
        if is_frozen_rel(workspace, rel) {
            return Err(ExoError::ConstitutionalBlocked(format!(
                "Refusing AST rewrite on frozen file: {rel}"
            )));
        }
    }

    let fix = rewrite.unwrap_or_default();
    let manifest = create_checkpoint(paths, &repo_canon, "ast-rewrite", &touched_files)?;
    let cp_id = manifest.id.clone();

    let mut apply_cmd = Command::new(&sg_bin);
    apply_cmd.arg("run").arg("-p").arg(pat).arg("-r").arg(fix);
    if let Some(l) = lang.map(str::trim).filter(|s| !s.is_empty()) {
        apply_cmd.arg("-l").arg(l);
    }
    apply_cmd.arg("-U");
    for rel in &touched_files {
        apply_cmd.arg(repo_canon.join(rel));
    }

    let apply_out = apply_cmd.output();
    match apply_out {
        Ok(res) if res.status.success() => {
            for rel in &touched_files {
                let abs = repo_canon.join(rel);
                if let Ok(updated_src) = fs::read_to_string(&abs) {
                    let check = if is_supported_js_ts(&abs) {
                        Some(validate_js_ts_syntax(&abs, &updated_src))
                    } else if is_supported_rust(&abs) {
                        Some(validate_rust_syntax(&updated_src))
                    } else if is_supported_json(&abs) {
                        Some(validate_json_syntax(&updated_src))
                    } else {
                        None
                    };
                    if let Some(v) = check
                        && !v.valid
                    {
                        rollback_transaction(paths, &cp_id)?;
                        return Err(ExoError::InvalidInput(format!(
                            "AST rewrite broke syntax in {rel} (rolled back checkpoint {cp_id}): {}",
                            v.errors.join("; ")
                        )));
                    }
                }
            }
            Ok(AstRewriteReport {
                engine: "ast-grep".to_string(),
                mode: "applied",
                applied: true,
                pattern: pat.to_string(),
                rewrite: Some(fix.to_string()),
                intent_digest,
                match_count,
                touched_files,
                checkpoint_id: Some(cp_id),
                matches: items,
            })
        }
        Ok(res) => {
            rollback_transaction(paths, &cp_id)?;
            let stderr = redact_secrets(&String::from_utf8_lossy(&res.stderr));
            Err(ExoError::InvalidInput(format!(
                "ast-grep apply failed (rolled back): {}",
                stderr.trim()
            )))
        }
        Err(err) => {
            rollback_transaction(paths, &cp_id)?;
            Err(ExoError::Io(err))
        }
    }
}

/// Read-only constitutional bridge to `codebase-memory-mcp` enforcing `INDEX_FRESHNESS_LAW`
/// and disallowing mutating or background-indexing RPCs.
pub fn query_codebase_memory(
    workspace: &Workspace,
    cache_dir: Option<&Path>,
    tool_name: &str,
    json_args: Option<&Value>,
) -> Result<CbmQueryReport> {
    let tool = tool_name.trim();
    if !READONLY_CBM_TOOLS.contains(&tool) {
        return Err(ExoError::ConstitutionalBlocked(format!(
            "CBM tool '{tool}' is outside the Read-Only allowlist: {:?}",
            READONLY_CBM_TOOLS
        )));
    }

    match ask_codebase_memory(workspace, tool, json_args) {
        Err(ExoError::Cancelled) => Err(ExoError::Cancelled),
        // Not installed, or it does not work today: the engine knows the same project by itself.
        Err(why) => crate::cbm::answer(workspace, cache_dir, tool, json_args, &why.to_string()),
        found => found,
    }
}

fn ask_codebase_memory(
    workspace: &Workspace,
    tool: &str,
    json_args: Option<&Value>,
) -> Result<CbmQueryReport> {
    let tools = discover_external_tools();
    let cbm_bin = tools
        .codebase_memory_mcp
        .ok_or_else(|| ExoError::NotFound("codebase-memory-mcp is not installed".to_string()))?;

    let repo = Path::new(&workspace.path);
    let head_sha = run_git(repo, &["rev-parse", "HEAD"]);
    let meta_path = workspace
        .invariants
        .as_ref()
        .and_then(|inv| inv.cbm_index_meta.as_ref())
        .map(PathBuf::from)
        .or(tools.cbm_index_meta);

    let indexed_sha = meta_path
        .as_ref()
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| {
            v.get("indexed_sha")
                .or_else(|| v.get("head_sha"))
                .and_then(Value::as_str)
                .map(ToString::to_string)
        });

    let index_freshness = match (&head_sha, &indexed_sha) {
        (Some(h), Some(idx)) if h.eq_ignore_ascii_case(idx) => "FRESH",
        (Some(_), Some(_)) => "CBM_INDEX_STALE",
        _ => "DERIVED_UNVERIFIED",
    };

    let _heavy_guard = HeavyTaskLock::acquire(std::time::Duration::from_secs(30))?;

    let args_str = json_args
        .map(|v| serde_json::to_string(v).unwrap_or_else(|_| "{}".to_string()))
        .unwrap_or_else(|| "{}".to_string());

    let cbm_cache_dir = std::env::var("TOTALCONTROLLER_CBM_CACHE_DIR").unwrap_or_else(|_| {
        std::env::temp_dir()
            .join("tca-cbm-cache")
            .to_string_lossy()
            .to_string()
    });

    let output = output_with_deadline(
        Command::new(&cbm_bin)
            .args(["cli", "--json", tool, &args_str])
            .env("CBM_ALLOWED_ROOT", &workspace.path)
            .env("CBM_CACHE_DIR", &cbm_cache_dir)
            .env("CBM_DIAGNOSTICS", "false"),
        CBM_DEADLINE,
    )?;
    task::check()?;

    let stdout_clean = redact_secrets(&String::from_utf8_lossy(&output.stdout));
    if !output.success {
        let stderr_clean = redact_secrets(&String::from_utf8_lossy(&output.stderr));
        return Err(ExoError::InvalidInput(format!(
            "codebase-memory-mcp failed: {} {}",
            stdout_clean.trim(),
            stderr_clean.trim()
        )));
    }

    let parsed = serde_json::from_str::<Value>(stdout_clean.trim())
        .unwrap_or_else(|_| json!({ "rawOutput": stdout_clean.trim() }));

    Ok(CbmQueryReport {
        engine: "codebase-memory-mcp".to_string(),
        workspace: workspace.id.clone(),
        tool: tool.to_string(),
        index_freshness,
        instead: None,
        head_sha,
        indexed_sha,
        data: parsed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expressions_paging_and_context() {
        let repo = std::env::temp_dir().join(format!("tca_search_{}", std::process::id()));
        let _ = fs::remove_dir_all(&repo);
        fs::create_dir_all(&repo).expect("dir");
        fs::write(
            repo.join("a.txt"),
            "one\nfn  foo()\nthree\nfour\nfn bar()\n",
        )
        .expect("a");
        let find = |q: &str| code_search_native_rust(&repo, &repo, q, None, 100).expect("search");
        let found = find(r"fn\s+\w+");
        assert_eq!(found.total_matches, 2);
        // Not an expression: searched as written, and said so.
        assert_eq!(find("foo(").total_matches, 1);
        assert!(find("foo(").warning.is_some());

        let (text, next) = render_matches(&repo, &found.matches, 0, 1, 0, 9_000);
        assert_eq!((text.as_str(), next), ("a.txt\n  2: fn  foo()\n", Some(1)));
        let (text, next) = render_matches(&repo, &found.matches, 0, 9, 1, 9_000);
        assert_eq!(
            text,
            "a.txt\n  1- one\n  2: fn  foo()\n  3- three\n  4- four\n  5: fn bar()\n"
        );
        assert_eq!(next, None);
        let _ = fs::remove_dir_all(&repo);
    }
}
