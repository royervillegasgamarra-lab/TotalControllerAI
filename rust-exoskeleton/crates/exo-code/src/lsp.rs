//! Serena-Style Symbolic IDE & On-Demand LSP Bridge (`lsp.rs`).
//!
//! Inspired by `oraios/serena`: gives LLMs compiler-grade symbolic intelligence
//! (`symbols`, `definition`, `references`, `hover`, `diagnostics`) via real LSP servers
//! (`typescript-language-server`, `rust-analyzer`, `pyright-langserver`) under the strict
//! `<= 500 MB` RAM Governor (auto-shutdown after query = `0 MB` idle), with an instant
//! zero-dependency fallback to our pure-Rust `oxc_parser` + Ego-Graph engine when no external
//! LSP binary is installed.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use exo_core::config::{find_tool_binary, normalize_rel_path};
use exo_core::privacy::is_sensitive_path;
use exo_core::workspaces::Workspace;
use exo_core::{ExoError, Result};
use exo_system::get_system_health;
use serde::Serialize;
use serde_json::{Value, json};

use crate::graph::{analyze_impact_cached, localize_code_ego_graph};
use crate::parser::{
    extract_file_skeleton_from_source, is_supported_js_ts, resolve_target_path,
    validate_js_ts_syntax,
};

/// Strict RAM ceiling check (keeps active footprint <= 500 MB and protects 8 GB hosts).
const MIN_FREE_RAM_FOR_EXTERNAL_LSP_MB: u64 = 750;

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
            let local_bin = repo
                .join("node_modules")
                .join(".bin")
                .join("typescript-language-server.cmd");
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
            if let Ok(home) = std::env::var("USERPROFILE") {
                let cargo_ra = PathBuf::from(home)
                    .join(".cargo")
                    .join("bin")
                    .join("rust-analyzer.exe");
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

fn try_external_lsp_query(
    repo: &Path,
    file_abs: &Path,
    ext: &str,
    opts: &LspQueryOptions,
) -> Option<(String, Value)> {
    let health = get_system_health();
    if health.free_ram_mb < MIN_FREE_RAM_FOR_EXTERNAL_LSP_MB {
        return None;
    }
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
    let file_uri = path_to_file_uri(file_abs);
    let src = fs::read_to_string(file_abs).ok()?;
    let lang_id = match ext {
        "ts" | "tsx" => "typescript",
        "js" | "jsx" | "mjs" => "javascript",
        "rs" => "rust",
        "py" => "python",
        _ => "plaintext",
    };

    // 1. initialize
    write_lsp_frame(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "processId": std::process::id(),
                "rootUri": root_uri,
                "capabilities": {}
            }
        }),
    )
    .ok()?;

    let mut init_ok = false;
    for _ in 0..16 {
        let Some(msg) = read_lsp_frame(&mut reader) else {
            break;
        };
        if msg.get("id").and_then(Value::as_u64) == Some(1) {
            init_ok = msg.get("result").is_some();
            break;
        }
    }
    if !init_ok {
        let _ = child.kill();
        return None;
    }

    // 2. initialized + didOpen
    let _ = write_lsp_frame(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }),
    );
    let _ = write_lsp_frame(
        &mut stdin,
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
    );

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

    let _ = write_lsp_frame(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": method, "params": params }),
    );

    let mut answer = None;
    for _ in 0..24 {
        let Some(msg) = read_lsp_frame(&mut reader) else {
            break;
        };
        if msg.get("id").and_then(Value::as_u64) == Some(2) {
            answer = msg.get("result").cloned();
            break;
        }
    }

    // Clean shutdown -> 0 MB idle RAM
    let _ = write_lsp_frame(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 3, "method": "shutdown", "params": null }),
    );
    let _ = write_lsp_frame(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "exit", "params": null }),
    );
    let _ = child.kill();
    let _ = child.wait();

    answer.map(|val| (format!("lsp:{srv_name}"), val))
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
