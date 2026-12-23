//! Serena-Style Symbolic IDE & Persistent TTL LSP Bridge (`lsp.rs`).
//!
//! Inspired by `oraios/serena`: gives LLMs compiler-grade symbolic intelligence
//! (`symbols`, `definition`, `references`, `hover`, `diagnostics`) via real LSP servers
//! (`typescript-language-server`, `rust-analyzer`, `pyright-langserver`) cached per
//! `(workspace, lang)` with a 90 s idle TTL auto-shutdown (`0 MB` idle, zero artificial RAM blocks),
//! falling back instantly to our pure-Rust `oxc_parser` + Ego-Graph engine when no external
//! LSP binary is installed.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use exo_core::config::{find_tool_binary, normalize_rel_path};
use exo_core::privacy::is_sensitive_path;
use exo_core::workspaces::Workspace;
use exo_core::{ExoError, Result};
use serde::Serialize;
use serde_json::{Value, json};

use crate::graph::{analyze_impact_cached, localize_code_ego_graph};
use crate::parser::{
    extract_file_skeleton_from_source, is_supported_js_ts, resolve_target_path,
    validate_js_ts_syntax,
};

/// Idle TTL for cached persistent LSP daemons before automatic clean shutdown (`0 MB` idle).
pub const LSP_SESSION_IDLE_TTL_SECS: u64 = 90;
/// Maximum concurrent warm LSP daemons kept in RAM across workspaces/languages (LRU eviction).
const MAX_ACTIVE_LSP_SESSIONS: usize = 4;
/// Background reaper poll interval (seconds).
const LSP_REAPER_POLL_SECS: u64 = 15;

#[derive(Debug, Clone)]
pub struct LspQueryOptions {
    pub op: String,
    pub file: Option<String>,
    pub symbol: Option<String>,
    pub line: Option<u32>,
    pub character: Option<u32>,
    pub prefer_external_lsp: bool,
}

impl Default for LspQueryOptions {
    fn default() -> Self {
        Self {
            op: "symbols".to_string(),
            file: None,
            symbol: None,
            line: None,
            character: None,
            prefer_external_lsp: true,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LspQueryReport {
    pub ok: bool,
    pub op: String,
    pub engine: String,
    pub elapsed_ms: u64,
    pub result: Value,
}

fn path_to_file_uri(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw).replace('\\', "/");
    if clean.starts_with('/') {
        format!("file://{clean}")
    } else {
        format!("file:///{clean}")
    }
}

fn discover_lsp_server(repo: &Path, ext: &str) -> Option<(String, PathBuf, Vec<String>)> {
    match ext {
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => {
            let local_bin_name = if cfg!(windows) {
                "typescript-language-server.cmd"
            } else {
                "typescript-language-server"
            };
            let local_bin = repo.join("node_modules").join(".bin").join(local_bin_name);
            if local_bin.is_file() {
                return Some((
                    "typescript-language-server".to_string(),
                    local_bin,
                    vec!["--stdio".to_string()],
                ));
            }
            find_tool_binary(
                &["TOTALCONTROLLER_TS_LSP_BIN"],
                &[
                    "typescript-language-server.cmd",
                    "typescript-language-server.exe",
                    "typescript-language-server",
                ],
            )
            .map(|p| {
                (
                    "typescript-language-server".to_string(),
                    p,
                    vec!["--stdio".to_string()],
                )
            })
        }
        "rs" => {
            if let Ok(home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) {
                let ra_name = if cfg!(windows) {
                    "rust-analyzer.exe"
                } else {
                    "rust-analyzer"
                };
                let cargo_ra = PathBuf::from(home).join(".cargo").join("bin").join(ra_name);
                if cargo_ra.is_file() {
                    return Some(("rust-analyzer".to_string(), cargo_ra, Vec::new()));
                }
            }
            find_tool_binary(
                &["TOTALCONTROLLER_RUST_ANALYZER_BIN"],
                &["rust-analyzer.exe", "rust-analyzer"],
            )
            .map(|p| ("rust-analyzer".to_string(), p, Vec::new()))
        }
        "py" => find_tool_binary(
            &["TOTALCONTROLLER_PY_LSP_BIN"],
            &[
                "pyright-langserver.cmd",
                "pyright-langserver.exe",
                "pyright-langserver",
                "pylsp.exe",
                "pylsp",
            ],
        )
        .map(|p| {
            let name = p
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "pyright-langserver".to_string());
            let args = if name.contains("pyright") {
                vec!["--stdio".to_string()]
            } else {
                Vec::new()
            };
            (name, p, args)
        }),
        _ => None,
    }
}

fn write_lsp_frame<W: Write>(writer: &mut W, msg: &Value) -> std::io::Result<()> {
    let body = serde_json::to_string(msg).unwrap_or_else(|_| "{}".to_string());
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    writer.write_all(header.as_bytes())?;
    writer.write_all(body.as_bytes())?;
    writer.flush()
}

fn read_lsp_frame<R: BufRead>(reader: &mut R) -> Option<Value> {
    let mut content_length: usize = 0;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).ok()?;
        if n == 0 {
            return None;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("Content-Length:") {
            content_length = rest.trim().parse().unwrap_or(0);
        }
    }
    if content_length == 0 || content_length > 4 * 1024 * 1024 {
        return None;
    }
    let mut buf = vec![0u8; content_length];
    reader.read_exact(&mut buf).ok()?;
    serde_json::from_slice(&buf).ok()
}

struct CachedLspSession {
    srv_name: String,
    child: Child,
    stdin: ChildStdin,
    reader: BufReader<ChildStdout>,
    next_id: u64,
    opened_docs: HashMap<String, i32>,
    last_used: Instant,
}

impl CachedLspSession {
    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn shutdown(mut self) {
        let shutdown_id = self.next_id;
        let _ = write_lsp_frame(
            &mut self.stdin,
            &json!({ "jsonrpc": "2.0", "id": shutdown_id, "method": "shutdown", "params": null }),
        );
        let _ = write_lsp_frame(
            &mut self.stdin,
            &json!({ "jsonrpc": "2.0", "method": "exit", "params": null }),
        );
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

type LspPoolKey = (String, String);

fn lsp_pool() -> &'static Mutex<HashMap<LspPoolKey, CachedLspSession>> {
    static POOL: OnceLock<Mutex<HashMap<LspPoolKey, CachedLspSession>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lsp_idle_ttl() -> Duration {
    let secs = std::env::var("TOTALCONTROLLER_LSP_TTL_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|s| s.clamp(10, 600))
        .unwrap_or(LSP_SESSION_IDLE_TTL_SECS);
    Duration::from_secs(secs)
}

fn lang_group_for_ext(ext: &str) -> &'static str {
    match ext {
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => "ts",
        "rs" => "rs",
        "py" => "py",
        _ => "other",
    }
}

fn evict_stale_lsp_sessions(
    pool: &mut HashMap<LspPoolKey, CachedLspSession>,
    ttl: Duration,
) -> usize {
    let stale_keys: Vec<LspPoolKey> = pool
        .iter_mut()
        .filter_map(|(k, sess)| {
            if sess.last_used.elapsed() >= ttl || !sess.is_alive() {
                Some(k.clone())
            } else {
                None
            }
        })
        .collect();
    let count = stale_keys.len();
    for k in stale_keys {
        if let Some(sess) = pool.remove(&k) {
            sess.shutdown();
        }
    }
    count
}

fn ensure_lsp_reaper_started() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let _ = thread::Builder::new()
            .name("tca-lsp-reaper".to_string())
            .spawn(|| {
                loop {
                    thread::sleep(Duration::from_secs(LSP_REAPER_POLL_SECS));
                    let ttl = lsp_idle_ttl();
                    if let Ok(mut guard) = lsp_pool().lock()
                        && !guard.is_empty()
                    {
                        evict_stale_lsp_sessions(&mut guard, ttl);
                    }
                }
            });
    });
}

/// Cleanly terminates all warm cached LSP sessions (called on MCP server exit or low RAM).
pub fn shutdown_all_lsp_sessions() -> usize {
    let Ok(mut guard) = lsp_pool().lock() else {
        return 0;
    };
    let drained: Vec<CachedLspSession> = guard.drain().map(|(_, s)| s).collect();
    let count = drained.len();
    for sess in drained {
        sess.shutdown();
    }
    count
}

fn spawn_lsp_session(repo: &Path, ext: &str) -> Option<CachedLspSession> {
    let (srv_name, bin, args) = discover_lsp_server(repo, ext)?;
    let mut child = Command::new(&bin)
        .args(&args)
        .current_dir(repo)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let mut stdin = child.stdin.take()?;
    let stdout = child.stdout.take()?;
    let mut reader = BufReader::new(stdout);
    let root_uri = path_to_file_uri(repo);

    write_lsp_frame(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "processId": std::process::id(),
                "rootUri": root_uri,
                "capabilities": {
                    "textDocument": {
                        "synchronization": { "didSave": false, "willSave": false }
                    }
                }
            }
        }),
    )
    .ok()?;

    let mut init_ok = false;
    for _ in 0..32 {
        let Some(msg) = read_lsp_frame(&mut reader) else {
            break;
        };
        if msg.get("id").and_then(Value::as_u64) == Some(1) {
            init_ok = msg.get("result").is_some();
            break;
        }
        // Reply to any server-to-client request during init so servers never block
        if msg.get("method").is_some()
            && let Some(srv_req_id) = msg.get("id")
        {
            let _ = write_lsp_frame(
                &mut stdin,
                &json!({ "jsonrpc": "2.0", "id": srv_req_id, "result": null }),
            );
        }
    }
    if !init_ok {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }

    let _ = write_lsp_frame(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }),
    );

    Some(CachedLspSession {
        srv_name,
        child,
        stdin,
        reader,
        next_id: 2,
        opened_docs: HashMap::new(),
        last_used: Instant::now(),
    })
}

fn try_external_lsp_query(
    repo: &Path,
    file_abs: &Path,
    ext: &str,
    opts: &LspQueryOptions,
) -> Option<(String, Value)> {
    ensure_lsp_reaper_started();

    let repo_key = fs::canonicalize(repo)
        .unwrap_or_else(|_| repo.to_path_buf())
        .to_string_lossy()
        .to_ascii_lowercase();
    let pool_key: LspPoolKey = (repo_key, lang_group_for_ext(ext).to_string());
    let ttl = lsp_idle_ttl();

    let mut session = {
        let mut guard = lsp_pool().lock().ok()?;
        evict_stale_lsp_sessions(&mut guard, ttl);
        guard.remove(&pool_key)
    };

    let mut reused = false;
    if let Some(ref mut s) = session {
        if s.is_alive() {
            reused = true;
        } else if let Some(dead) = session.take() {
            dead.shutdown();
        }
    }
    let mut sess = match session {
        Some(s) => s,
        None => spawn_lsp_session(repo, ext)?,
    };

    let file_uri = path_to_file_uri(file_abs);
    let Ok(src) = fs::read_to_string(file_abs) else {
        sess.last_used = Instant::now();
        if let Ok(mut guard) = lsp_pool().lock() {
            guard.insert(pool_key, sess);
        }
        return None;
    };
    let lang_id = match ext {
        "ts" | "tsx" => "typescript",
        "js" | "jsx" | "mjs" => "javascript",
        "rs" => "rust",
        "py" => "python",
        _ => "plaintext",
    };

    let sync_ok = if let Some(ver) = sess.opened_docs.get_mut(&file_uri) {
        *ver = ver.saturating_add(1);
        write_lsp_frame(
            &mut sess.stdin,
            &json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didChange",
                "params": {
                    "textDocument": { "uri": file_uri, "version": *ver },
                    "contentChanges": [{ "text": src }]
                }
            }),
        )
        .is_ok()
    } else {
        sess.opened_docs.insert(file_uri.clone(), 1);
        write_lsp_frame(
            &mut sess.stdin,
            &json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {
                    "textDocument": {
                        "uri": file_uri,
                        "languageId": lang_id,
                        "version": 1,
                        "text": src
                    }
                }
            }),
        )
        .is_ok()
    };

    if !sync_ok {
        sess.shutdown();
        return None;
    }

    let line0 = opts.line.unwrap_or(1).saturating_sub(1);
    let char0 = opts.character.unwrap_or(0);
    let (method, params) = match opts.op.as_str() {
        "definition" => (
            "textDocument/definition",
            json!({ "textDocument": { "uri": file_uri }, "position": { "line": line0, "character": char0 } }),
        ),
        "references" => (
            "textDocument/references",
            json!({
                "textDocument": { "uri": file_uri },
                "position": { "line": line0, "character": char0 },
                "context": { "includeDeclaration": true }
            }),
        ),
        "hover" => (
            "textDocument/hover",
            json!({ "textDocument": { "uri": file_uri }, "position": { "line": line0, "character": char0 } }),
        ),
        _ => (
            "textDocument/documentSymbol",
            json!({ "textDocument": { "uri": file_uri } }),
        ),
    };

    let req_id = sess.next_id;
    sess.next_id = sess.next_id.saturating_add(1);
    if write_lsp_frame(
        &mut sess.stdin,
        &json!({ "jsonrpc": "2.0", "id": req_id, "method": method, "params": params }),
    )
    .is_err()
    {
        sess.shutdown();
        return None;
    }

    let mut answer = None;
    let mut pipe_alive = true;
    for _ in 0..48 {
        let Some(msg) = read_lsp_frame(&mut sess.reader) else {
            pipe_alive = false;
            break;
        };
        if msg.get("id").and_then(Value::as_u64) == Some(req_id) {
            answer = msg.get("result").cloned();
            break;
        }
        if msg.get("method").is_some()
            && let Some(srv_req_id) = msg.get("id")
        {
            let _ = write_lsp_frame(
                &mut sess.stdin,
                &json!({ "jsonrpc": "2.0", "id": srv_req_id, "result": null }),
            );
        }
    }

    let engine_label = if reused {
        format!("lsp:{}:warm", sess.srv_name)
    } else {
        format!("lsp:{}:cold", sess.srv_name)
    };

    if pipe_alive && sess.is_alive() {
        sess.last_used = Instant::now();
        if let Ok(mut guard) = lsp_pool().lock() {
            // Enforce max concurrent LSP daemons (LRU eviction by oldest `last_used`)
            while guard.len() >= MAX_ACTIVE_LSP_SESSIONS {
                let oldest_key = guard
                    .iter()
                    .min_by_key(|(_, s)| s.last_used)
                    .map(|(k, _)| k.clone());
                if let Some(k) = oldest_key
                    && let Some(evicted) = guard.remove(&k)
                {
                    evicted.shutdown();
                } else {
                    break;
                }
            }
            guard.insert(pool_key, sess);
        } else {
            sess.shutdown();
        }
    } else {
        sess.shutdown();
    }

    answer.map(|val| (engine_label, val))
}

/// Executes Serena-style symbolic code intelligence (`symbols`, `definition`, `references`, `hover`, `diagnostics`).
pub fn query_symbolic_lsp(
    workspace: &Workspace,
    opts: &LspQueryOptions,
    ast_cache_dir: Option<&Path>,
) -> Result<LspQueryReport> {
    let started = Instant::now();
    let repo = Path::new(&workspace.path);
    let op = opts.op.trim().to_ascii_lowercase();

    if let Some(ref f) = opts.file {
        let abs = resolve_target_path(repo, f);
        if is_sensitive_path(&abs) {
            return Err(ExoError::PrivacyBlocked(format!(
                "Refusing symbolic LSP inspection on sensitive file: {f}"
            )));
        }
        if !abs.is_file() {
            return Err(ExoError::NotFound(format!(
                "File not found for LSP query: {}",
                abs.display()
            )));
        }
        let ext = abs
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();

        if opts.prefer_external_lsp
            && matches!(
                op.as_str(),
                "definition" | "references" | "hover" | "symbols"
            )
            && let Some((engine, val)) = try_external_lsp_query(repo, &abs, &ext, opts)
        {
            return Ok(LspQueryReport {
                ok: true,
                op,
                engine,
                elapsed_ms: started.elapsed().as_millis() as u64,
                result: val,
            });
        }

        // Fast zero-dependency Pure-Rust AST + Ego-Graph fallback (< 5 ms!)
        let src = fs::read_to_string(&abs)?;
        let rel = abs
            .strip_prefix(repo)
            .map(normalize_rel_path)
            .unwrap_or_else(|_| normalize_rel_path(&abs));
        let sk = extract_file_skeleton_from_source(rel.clone(), &abs, &src);

        let result = match op.as_str() {
            "diagnostics" => {
                let diag_errors = if is_supported_js_ts(&abs) {
                    validate_js_ts_syntax(&abs, &src).errors
                } else {
                    Vec::new()
                };
                json!({
                    "file": rel,
                    "syntaxValid": sk.syntax_valid && diag_errors.is_empty(),
                    "errors": diag_errors,
                })
            }
            "references" => {
                let impact = analyze_impact_cached(repo, &rel, ast_cache_dir)?;
                json!({
                    "file": rel,
                    "symbol": opts.symbol,
                    "impact": impact,
                })
            }
            "definition" | "hover" => {
                let target_sym = opts
                    .symbol
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let matched = if let Some(sym) = target_sym {
                    sk.symbols
                        .iter()
                        .find(|s| s.name.eq_ignore_ascii_case(sym))
                        .cloned()
                } else if let Some(ln) = opts.line {
                    let l = ln as usize;
                    sk.symbols
                        .iter()
                        .find(|s| l >= s.start_line && l <= s.end_line)
                        .cloned()
                } else {
                    sk.symbols.first().cloned()
                };
                json!({
                    "file": rel,
                    "symbol": matched,
                    "allSymbolsCount": sk.symbols.len(),
                })
            }
            _ => json!({
                "file": rel,
                "extension": ext,
                "syntaxValid": sk.syntax_valid,
                "imports": sk.imports,
                "symbols": sk.symbols,
            }),
        };

        return Ok(LspQueryReport {
            ok: true,
            op,
            engine: "native-ast-fallback".to_string(),
            elapsed_ms: started.elapsed().as_millis() as u64,
            result,
        });
    }

    // Symbol-only workspace lookup (Serena `find_symbol` across entire repo via RAM Ego-Graph!)
    let sym = opts
        .symbol
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ExoError::InvalidInput("tca_code_lsp requires either 'file' or 'symbol'".to_string())
        })?;
    let ego = localize_code_ego_graph(repo, sym, 2, ast_cache_dir)?;
    Ok(LspQueryReport {
        ok: true,
        op,
        engine: "native-ego-graph".to_string(),
        elapsed_ms: started.elapsed().as_millis() as u64,
        result: serde_json::to_value(ego)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lsp_pool_helpers_classify_groups_and_respect_ttl_bounds() {
        assert_eq!(lang_group_for_ext("ts"), "ts");
        assert_eq!(lang_group_for_ext("tsx"), "ts");
        assert_eq!(lang_group_for_ext("rs"), "rs");
        assert_eq!(lang_group_for_ext("py"), "py");
        assert_eq!(lsp_idle_ttl().as_secs(), LSP_SESSION_IDLE_TTL_SECS);
        assert_eq!(shutdown_all_lsp_sessions(), 0);
    }
}
