//! Serena-Style Symbolic IDE & Persistent TTL LSP Bridge (`lsp.rs`).
//!
//! Inspired by `oraios/serena`: gives LLMs compiler-grade symbolic intelligence
//! (`symbols`, `definition`, `references`, `hover`, `diagnostics`) via real LSP servers
//! (`typescript-language-server`, `rust-analyzer`, `pyright-langserver`) cached per
//! `(workspace, lang)` with a 90 s idle TTL auto-shutdown (`0 MB` idle, zero artificial RAM blocks),
//! falling back instantly to our pure-Rust `oxc_parser` + Ego-Graph engine when no external
//! LSP binary is installed.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Condvar, Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use exo_core::config::{find_tool_binary, normalize_rel_path};
use exo_core::privacy::{elide_middle, is_sensitive_path, redact_secrets};
use exo_core::proc::{env_deadline, output_with_deadline, terminate_process_tree};
use exo_core::workspaces::Workspace;
use exo_core::workspaces::main_folder;
use exo_core::{ExoError, Result, task};
use exo_system::HeavyTaskLock;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::diff::content_hash;
use crate::edit_tx::{FileEditOp, check_syntax};
use crate::graph::{analyze_impact_cached, localize_code_ego_graph};
use crate::parser::{
    FileSymbol, extract_file_skeleton_from_source, find_symbols, resolve_target_path,
};

/// Idle TTL for cached persistent LSP daemons before automatic clean shutdown (`0 MB` idle).
pub const LSP_SESSION_IDLE_TTL_SECS: u64 = 90;
/// Maximum concurrent warm LSP daemons kept in RAM across workspaces/languages (LRU eviction).
const MAX_ACTIVE_LSP_SESSIONS: usize = 4;
/// Background reaper poll interval (seconds).
const LSP_REAPER_POLL_SECS: u64 = 15;
/// Default deadline for one LSP exchange (`TOTALCONTROLLER_LSP_TIMEOUT_MS` overrides it).
const LSP_REQUEST_DEADLINE_MS: u64 = 8_000;
/// How long a server that failed is skipped before it gets another chance.
const LSP_BROKEN_RETRY: Duration = Duration::from_secs(600);
/// With this much free, a server is kept for longer and may do more.
const AMPLE_RAM_MB: u64 = 4_096;
/// Until its first answer a server reads the project and the standard library, so it is given
/// this many times the deadline.
const FIRST_ANSWER_TIMES: u32 = 3;
/// With less than this free, a server that nobody is asking is closed before its time.
const TIGHT_RAM_MB: u64 = 300;
/// A server that is reading a project is stopped when only this is left: the computer would crawl,
/// and the index of the engine answers too.
const LEAST_RAM_MB: u64 = 120;
const MEMORY_LOOKS: Duration = Duration::from_millis(500);
const LSP_AMPLE_TTL_SECS: u64 = 600;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LspQueryOptions {
    pub op: String,
    pub file: Option<String>,
    pub symbol: Option<String>,
    pub line: Option<u32>,
    pub character: Option<u32>,
    pub prefer_external_lsp: bool,
    /// New name, for `rename`.
    pub new_name: Option<String>,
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
            new_name: None,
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
    /// Why the external language server did not answer, when the native engine had to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lsp_unavailable: Option<String>,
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
        "rs" => rust_analyzer(repo).map(|p| ("rust-analyzer".to_string(), p, Vec::new())),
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

/// The one that the user chose, the one of the toolchain of the project, or any other. What is in
/// `.cargo/bin` next to rustup is only a door to the second one, that opens to nothing when the
/// component is not installed.
fn rust_analyzer(repo: &Path) -> Option<PathBuf> {
    if let Ok(chosen) = std::env::var("TOTALCONTROLLER_RUST_ANALYZER_BIN") {
        let chosen = PathBuf::from(chosen.trim());
        if chosen.is_file() {
            return Some(chosen);
        }
    }
    let mut ask = Command::new("rustup");
    ask.args(["which", "rust-analyzer"])
        .current_dir(repo)
        // To look for it must not download a toolchain.
        .env("RUSTUP_AUTO_INSTALL", "0");
    let rustup = output_with_deadline(&mut ask, Duration::from_secs(5));
    if let Ok(out) = &rustup
        && out.success
    {
        let path = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        if path.is_file() {
            return Some(path);
        }
    }
    find_tool_binary(&[], &["rust-analyzer.exe", "rust-analyzer"]).filter(|found| {
        let folder = found.parent().unwrap_or(found);
        !["rustup.exe", "rustup"]
            .iter()
            .any(|r| folder.join(r).is_file())
    })
}

/// What rust-analyzer may do. Running the build scripts and macros of the project is what lets it
/// see generated code, and it is a build: only with memory to spare.
fn rust_options() -> Value {
    let ample = exo_core::admission::free_ram_mb() >= AMPLE_RAM_MB;
    json!({
        // The checks are ours, and two builds at once would wait for each other.
        "checkOnSave": false,
        "cargo": { "targetDir": true, "buildScripts": { "enable": ample } },
        "procMacro": { "enable": ample },
        "cachePriming": { "enable": ample },
        // Fewer things at once is less memory at the worst moment. Null is its own choice.
        "numThreads": if ample { Value::Null } else { json!(2) },
        "lru": { "capacity": if ample { Value::Null } else { json!(64) } },
    })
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

/// Why a question ended without an answer.
enum LspWait {
    Deadline,
    Closed,
    /// It is still reading the project. Not a fault: the next call will find it further on.
    Indexing,
    Refused(String),
    /// Nearly nothing was left while it read the project.
    Memory(u64),
}

/// A file as the server was told it is.
struct OpenDoc {
    path: PathBuf,
    version: i32,
    hash: String,
}

/// A running server. Its pipes belong to two threads, so neither a server that never answers nor
/// one that stops reading can block a tool call beyond its deadline.
struct CachedLspSession {
    srv_name: String,
    child: Child,
    outbox: Sender<Value>,
    inbox: Receiver<Value>,
    next_id: u64,
    opened_docs: HashMap<String, OpenDoc>,
    last_used: Instant,
    /// Requests in a row that hit the deadline.
    timeouts: u32,
    /// Work it has announced and not finished, such as indexing.
    busy: HashSet<String>,
    /// Whether it says that it has read all it had to. Only rust-analyzer says it, and it is the
    /// one thing to believe: its works come one after another, with nothing announced in between.
    quiescent: Option<bool>,
    /// Whether it has answered something since it started or was given a folder.
    has_answered: bool,
    /// When the memory was last looked at, and whether it was short then.
    memory: (Instant, bool),
    /// Last diagnostics it published for each file.
    published: HashMap<String, Value>,
    /// Folders it has open: the project and its worktrees.
    folders: HashSet<String>,
    /// What it is told when it asks for its settings.
    settings: Value,
}

impl CachedLspSession {
    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn send(&self, msg: Value) -> bool {
        self.outbox.send(msg).is_ok()
    }

    /// Takes the next message until `deadline`, attending to what is not a response.
    fn next_response(&mut self, deadline: Instant) -> std::result::Result<Option<Value>, LspWait> {
        if !self.has_answered && self.memory.0.elapsed() >= MEMORY_LOOKS {
            let free = exo_core::admission::free_ram_mb();
            let is_short = free < LEAST_RAM_MB;
            // Once may be a moment of another program.
            if is_short && self.memory.1 {
                return Err(LspWait::Memory(free));
            }
            self.memory = (Instant::now(), is_short);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        // In short waits, so that a cancelled call does not stay here.
        let msg = match self
            .inbox
            .recv_timeout(left.min(Duration::from_millis(100)))
        {
            Ok(msg) => msg,
            Err(RecvTimeoutError::Timeout) if left.is_zero() || task::is_cancelled() => {
                return Err(LspWait::Deadline);
            }
            Err(RecvTimeoutError::Timeout) => return Ok(None),
            Err(RecvTimeoutError::Disconnected) => return Err(LspWait::Closed),
        };
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            return Ok(Some(msg));
        };
        let params = &msg["params"];
        match method {
            "$/progress" => {
                let token = params["token"].to_string();
                match params["value"]["kind"].as_str() {
                    Some("begin") => {
                        self.busy.insert(token);
                    }
                    Some("end") => {
                        self.busy.remove(&token);
                    }
                    _ => {}
                }
            }
            "experimental/serverStatus" => self.quiescent = params["quiescent"].as_bool(),
            "textDocument/publishDiagnostics" => {
                if let Some(uri) = params["uri"].as_str() {
                    self.published
                        .insert(uri_key(uri), params["diagnostics"].clone());
                }
            }
            _ => {}
        }
        if let Some(id) = msg.get("id") {
            // One answer per requested item.
            let result = match (method, params["items"].as_array()) {
                ("workspace/configuration", Some(items)) => items
                    .iter()
                    .map(|i| match i["section"].as_str() {
                        Some("rust-analyzer") => self.settings.clone(),
                        _ => Value::Null,
                    })
                    .collect(),
                _ => Value::Null,
            };
            self.send(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
        }
        Ok(None)
    }

    fn wait_response(&mut self, id: u64, deadline: Instant) -> std::result::Result<Value, LspWait> {
        loop {
            if let Some(msg) = self.next_response(deadline)?
                && msg.get("id").and_then(Value::as_u64) == Some(id)
            {
                return Ok(msg);
            }
        }
    }

    fn ask(
        &mut self,
        method: &str,
        params: &Value,
        deadline: Instant,
    ) -> std::result::Result<Value, LspWait> {
        loop {
            let id = self.next_id;
            self.next_id += 1;
            self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
            let msg = self.wait_response(id, deadline).inspect_err(|_| {
                self.send(json!({
                    "jsonrpc": "2.0", "method": "$/cancelRequest", "params": { "id": id }
                }));
            })?;
            match msg.get("error") {
                None => return Ok(msg.get("result").cloned().unwrap_or(Value::Null)),
                // Something changed while it was answering: the same question is good again.
                Some(e) if matches!(e["code"].as_i64(), Some(-32801 | -32802)) => {
                    if Instant::now() + Duration::from_millis(200) >= deadline {
                        return Err(LspWait::Indexing);
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                Some(e) => {
                    return Err(LspWait::Refused(
                        e["message"].as_str().unwrap_or("unknown error").to_string(),
                    ));
                }
            }
        }
    }

    /// Tells it how the open files are now. It believes this before the disk, so one that was
    /// edited after an older question would be answered as it was; and saying that a file changed
    /// when it did not throws away what the server had worked out.
    fn sync_docs(&mut self, uri: &str, path: &Path, lang: &str, text: String) {
        if !self.opened_docs.contains_key(uri) {
            let doc = json!({ "uri": uri, "languageId": lang, "version": 1, "text": text });
            self.send(json!({
                "jsonrpc": "2.0", "method": "textDocument/didOpen", "params": { "textDocument": doc }
            }));
            let doc = OpenDoc {
                path: path.to_path_buf(),
                version: 1,
                hash: content_hash(&text),
            };
            self.opened_docs.insert(uri.to_string(), doc);
        }
        let outbox = &self.outbox;
        self.opened_docs.retain(|uri, doc| {
            let Ok(text) = fs::read_to_string(&doc.path) else {
                let _ = outbox.send(json!({
                    "jsonrpc": "2.0", "method": "textDocument/didClose",
                    "params": { "textDocument": { "uri": uri } }
                }));
                return false;
            };
            let hash = content_hash(&text);
            if hash != doc.hash {
                doc.version += 1;
                doc.hash = hash;
                let _ = outbox.send(json!({
                    "jsonrpc": "2.0", "method": "textDocument/didChange",
                    "params": {
                        "textDocument": { "uri": uri, "version": doc.version },
                        "contentChanges": [{ "text": text }]
                    }
                }));
            }
            true
        });
    }

    /// Lets a server finish what it has announced. `settle` is the time given to a new one to
    /// announce something.
    fn wait_ready(
        &mut self,
        settle: Duration,
        deadline: Instant,
    ) -> std::result::Result<(), LspWait> {
        // One that says when it is ready has to say it again after a change.
        let before = self.quiescent.filter(|_| !settle.is_zero());
        if before.is_some() {
            self.quiescent = None;
        }
        let quiet = Instant::now() + if before.is_some() { settle * 6 } else { settle };
        loop {
            let ready = match self.quiescent {
                Some(ready) => ready,
                None => self.busy.is_empty() && Instant::now() >= quiet,
            };
            if ready {
                return Ok(());
            }
            match self.next_response(deadline) {
                Err(LspWait::Deadline) => return Err(LspWait::Indexing),
                other => other?,
            };
        }
    }

    fn diagnostics(&mut self, uri: &str, deadline: Instant) -> std::result::Result<Value, LspWait> {
        let key = uri_key(uri);
        let mut quiet: Option<Instant> = None;
        loop {
            let seen = self.published.get(&key).cloned();
            match self.next_response(deadline) {
                Err(LspWait::Deadline) if seen.is_some() => return Ok(seen.unwrap_or_default()),
                other => other?,
            };
            if self.published.get(&key) != seen.as_ref() {
                // Servers publish in rounds, the syntax first and then the types.
                quiet = Some(Instant::now() + Duration::from_millis(700));
            }
            let at_work = self.quiescent.map_or(!self.busy.is_empty(), |ready| !ready);
            if quiet.is_some_and(|q| Instant::now() >= q) && !at_work {
                return Ok(self.published.get(&key).cloned().unwrap_or_default());
            }
        }
    }

    fn run(
        &mut self,
        opts: &LspQueryOptions,
        uri: &str,
        deadline: Instant,
    ) -> std::result::Result<Value, LspWait> {
        let position = json!({
            "line": opts.line.unwrap_or(1).saturating_sub(1),
            "character": opts.character.unwrap_or(0),
        });
        let mut params = json!({ "textDocument": { "uri": uri }, "position": position });
        match opts.op.trim().to_ascii_lowercase().as_str() {
            op @ ("definition" | "hover") => {
                self.ask(&format!("textDocument/{op}"), &params, deadline)
            }
            "implementations" => self.ask("textDocument/implementation", &params, deadline),
            "references" => {
                params["context"] = json!({ "includeDeclaration": true });
                self.ask("textDocument/references", &params, deadline)
            }
            "rename" => {
                params["newName"] = json!(opts.new_name);
                self.ask("textDocument/rename", &params, deadline)
            }
            "calls" => {
                let found = self.ask("textDocument/prepareCallHierarchy", &params, deadline)?;
                let Some(item) = found.get(0) else {
                    return Ok(Value::Null);
                };
                let item = json!({ "item": item });
                Ok(json!({
                    "callers": self.ask("callHierarchy/incomingCalls", &item, deadline)?,
                    "calls": self.ask("callHierarchy/outgoingCalls", &item, deadline)?,
                }))
            }
            "diagnostics" => self.diagnostics(uri, deadline),
            _ => {
                let params = json!({ "textDocument": { "uri": uri } });
                self.ask("textDocument/documentSymbol", &params, deadline)
            }
        }
    }

    fn shutdown(mut self) {
        let shutdown_id = self.next_id;
        self.send(
            json!({ "jsonrpc": "2.0", "id": shutdown_id, "method": "shutdown", "params": null }),
        );
        self.send(json!({ "jsonrpc": "2.0", "method": "exit", "params": null }));
        // npm installs servers as `.cmd` shims: the real server is a grandchild.
        terminate_process_tree(&mut self.child);
    }
}

/// Servers that failed, with the reason and the moment, so later queries skip them at once.
fn broken_servers() -> &'static Mutex<HashMap<LspPoolKey, (String, Instant)>> {
    static BROKEN: OnceLock<Mutex<HashMap<LspPoolKey, (String, Instant)>>> = OnceLock::new();
    BROKEN.get_or_init(|| Mutex::new(HashMap::new()))
}

fn known_broken(key: &LspPoolKey) -> Option<String> {
    let mut guard = broken_servers().lock().ok()?;
    let (reason, at) = guard.get(key)?;
    if at.elapsed() < LSP_BROKEN_RETRY {
        return Some(reason.clone());
    }
    guard.remove(key);
    None
}

fn mark_broken(key: &LspPoolKey, reason: &str) {
    if let Ok(mut guard) = broken_servers().lock() {
        guard.insert(key.clone(), (reason.to_string(), Instant::now()));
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
        .unwrap_or_else(|| {
            if exo_core::admission::free_ram_mb() >= AMPLE_RAM_MB {
                LSP_AMPLE_TTL_SECS
            } else {
                LSP_SESSION_IDLE_TTL_SECS
            }
        });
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
                    let ttl = if exo_core::admission::free_ram_mb() < TIGHT_RAM_MB {
                        Duration::from_secs(LSP_REAPER_POLL_SECS)
                    } else {
                        lsp_idle_ttl()
                    };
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

fn spawn_lsp_session(
    repo: &Path,
    ext: &str,
    deadline: Duration,
) -> std::result::Result<CachedLspSession, String> {
    let (srv_name, bin, args) = discover_lsp_server(repo, ext)
        .ok_or_else(|| format!("no language server installed for .{ext}"))?;
    let mut child = Command::new(&bin)
        .args(&args)
        .current_dir(repo)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{srv_name} did not start: {e}"))?;

    let (outbox, to_server) = channel::<Value>();
    let (from_server, inbox) = channel::<Value>();
    if let Some(mut stdin) = child.stdin.take() {
        thread::spawn(move || {
            while let Ok(msg) = to_server.recv() {
                if write_lsp_frame(&mut stdin, &msg).is_err() {
                    break;
                }
            }
        });
    }
    if let Some(stdout) = child.stdout.take() {
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Some(msg) = read_lsp_frame(&mut reader) {
                if from_server.send(msg).is_err() {
                    break;
                }
            }
        });
    }
    let mut session = CachedLspSession {
        srv_name,
        child,
        outbox,
        inbox,
        next_id: 2,
        opened_docs: HashMap::new(),
        last_used: Instant::now(),
        timeouts: 0,
        busy: HashSet::new(),
        quiescent: None,
        has_answered: false,
        memory: (Instant::now(), false),
        published: HashMap::new(),
        folders: HashSet::from([folder_uri(repo)]),
        settings: if lang_group_for_ext(ext) == "rs" {
            rust_options()
        } else {
            Value::Null
        },
    };
    session.send(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "processId": std::process::id(),
            "rootUri": path_to_file_uri(repo),
            "workspaceFolders": [{ "uri": path_to_file_uri(repo), "name": "project" }],
            "initializationOptions": session.settings,
            "capabilities": {
                "experimental": { "serverStatusNotification": true },
                "window": { "workDoneProgress": true },
                "workspace": { "configuration": true, "workspaceFolders": true, "workspaceEdit": { "documentChanges": true } },
                "textDocument": {
                    "synchronization": { "didSave": false, "willSave": false },
                    "publishDiagnostics": { "versionSupport": false },
                    "rename": { "prepareSupport": false },
                    "implementation": { "linkSupport": false },
                    "callHierarchy": {}
                }
            }
        }
    }));
    let failure = match session.wait_response(1, Instant::now() + deadline) {
        Ok(msg) if msg.get("result").is_some() => None,
        Ok(_) => Some("rejected initialize".to_string()),
        Err(LspWait::Closed) => Some("exited during startup".to_string()),
        Err(_) => Some(format!(
            "did not answer initialize within {} ms",
            deadline.as_millis()
        )),
    };
    if let Some(why) = failure {
        let reason = format!("{} {why}", session.srv_name);
        session.shutdown();
        return Err(reason);
    }
    session.send(json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }));
    Ok(session)
}

fn folder_uri(repo: &Path) -> String {
    uri_key(&path_to_file_uri(repo))
}

/// The use of the server of a project, for one question at a time: a second one would find it
/// taken and would start another server.
struct Using(LspPoolKey);

static IN_USE: Mutex<Vec<LspPoolKey>> = Mutex::new(Vec::new());
static FREED: Condvar = Condvar::new();

impl Using {
    fn wait(key: &LspPoolKey, limit: Duration) -> Option<Self> {
        let started = Instant::now();
        let mut busy = IN_USE.lock().unwrap_or_else(PoisonError::into_inner);
        while busy.contains(key) {
            if started.elapsed() >= limit || task::is_cancelled() {
                return None;
            }
            busy = FREED
                .wait_timeout(busy, Duration::from_millis(100))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        busy.push(key.clone());
        Some(Self(key.clone()))
    }
}

impl Drop for Using {
    fn drop(&mut self) {
        let mut busy = IN_USE.lock().unwrap_or_else(PoisonError::into_inner);
        busy.retain(|k| *k != self.0);
        FREED.notify_all();
    }
}

fn return_to_pool(key: LspPoolKey, mut sess: CachedLspSession) {
    sess.last_used = Instant::now();
    let Ok(mut guard) = lsp_pool().lock() else {
        sess.shutdown();
        return;
    };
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
    guard.insert(key, sess);
}

/// Asks the external server, or explains why it could not answer. Never takes longer than one
/// startup plus one request deadline, and a server that failed is skipped afterwards.
pub(crate) fn try_external_lsp_query(
    repo: &Path,
    file_abs: &Path,
    ext: &str,
    opts: &LspQueryOptions,
    deadline: Duration,
) -> std::result::Result<(String, Value), String> {
    let group = lang_group_for_ext(ext);
    if group == "other" {
        return Err(format!("no language server supported for .{ext}"));
    }
    // rust-analyzer can have several folders open, so the worktrees of a project share one.
    let home = if group == "rs" {
        main_folder(repo)
    } else {
        repo.to_path_buf()
    };
    let repo_key = fs::canonicalize(&home)
        .unwrap_or(home)
        .to_string_lossy()
        .to_ascii_lowercase();
    let pool_key: LspPoolKey = (repo_key, group.to_string());
    // Only this folder was too much: the server still answers about the others.
    let too_much: LspPoolKey = (folder_uri(repo), "memory".to_string());
    if let Some(reason) = known_broken(&pool_key).or_else(|| known_broken(&too_much)) {
        return Err(reason);
    }
    let src = fs::read_to_string(file_abs).map_err(|e| e.to_string())?;
    ensure_lsp_reaper_started();
    let _using = Using::wait(&pool_key, deadline * (FIRST_ANSWER_TIMES + 1))
        .ok_or("the language server is busy with another question; ask again in a while")?;
    // It may have been found broken while this one waited.
    if let Some(reason) = known_broken(&pool_key) {
        return Err(reason);
    }

    let pooled = {
        let mut guard = lsp_pool().lock().map_err(|e| e.to_string())?;
        evict_stale_lsp_sessions(&mut guard, lsp_idle_ttl());
        guard.remove(&pool_key)
    };
    let reused = pooled.is_some();
    // Both would want the memory that there is for one.
    let is_new = pooled
        .as_ref()
        .is_none_or(|s| !s.folders.contains(&folder_uri(repo)));
    if is_new
        && group == "rs"
        && exo_core::admission::free_ram_mb() < AMPLE_RAM_MB
        && !HeavyTaskLock::is_currently_free()
    {
        if let Some(sess) = pooled {
            return_to_pool(pool_key, sess);
        }
        return Err(
            "a build is using the memory that rust-analyzer needs to start; ask again when it ends"
                .to_string(),
        );
    }
    let mut sess = match pooled {
        Some(s) => s,
        None => spawn_lsp_session(repo, ext, deadline).inspect_err(|reason| {
            mark_broken(&pool_key, reason);
        })?,
    };

    let mut settling = !reused && sess.srv_name == "rust-analyzer";
    if sess.folders.insert(folder_uri(repo)) {
        let added = json!([{ "uri": path_to_file_uri(repo), "name": "worktree" }]);
        sess.send(json!({
            "jsonrpc": "2.0",
            "method": "workspace/didChangeWorkspaceFolders",
            "params": { "event": { "added": added, "removed": [] } }
        }));
        settling = true;
        sess.has_answered = false;
    }

    let file_uri = path_to_file_uri(file_abs);
    let lang_id = match ext {
        "ts" => "typescript",
        "tsx" => "typescriptreact",
        "jsx" => "javascriptreact",
        "js" | "mjs" | "cjs" => "javascript",
        "rs" => "rust",
        "py" => "python",
        _ => "plaintext",
    };
    sess.sync_docs(&file_uri, file_abs, lang_id, src);

    let engine = format!(
        "lsp:{}:{}",
        sess.srv_name,
        if reused { "warm" } else { "cold" }
    );
    let is_first = sess.srv_name == "rust-analyzer" && !sess.has_answered;
    let limit = if is_first {
        deadline * FIRST_ANSWER_TIMES
    } else {
        deadline
    };
    let until = Instant::now() + limit;
    // Before it has read the project, rust-analyzer answers "nothing" as if it were the truth.
    let settle = if settling {
        Duration::from_millis(1_500)
    } else {
        Duration::ZERO
    };
    let answer = sess
        .wait_ready(settle, until)
        .and_then(|()| sess.run(opts, &file_uri, until))
        .and_then(|found| {
            // The list has the declaration that was asked about, so an empty one is of a server
            // that has not read that file yet, and not of something that nobody uses.
            let is_empty = found.is_null() || found.as_array().is_some_and(Vec::is_empty);
            let is_ready = sess.quiescent == Some(true);
            match opts.op.as_str() {
                "references" if is_empty && is_ready => Err(LspWait::Refused(
                    "that file is not part of any crate it knows".to_string(),
                )),
                "references" if is_empty => Err(LspWait::Indexing),
                op if is_empty && is_first && !is_ready && op != "diagnostics" => {
                    Err(LspWait::Indexing)
                }
                _ => Ok(found),
            }
        });
    let srv = sess.srv_name.clone();
    match answer {
        Ok(result) => {
            sess.timeouts = 0;
            sess.has_answered = true;
            return_to_pool(pool_key, sess);
            Ok((engine, result))
        }
        Err(LspWait::Refused(why)) => {
            sess.timeouts = 0;
            return_to_pool(pool_key, sess);
            Err(format!("{srv} answered with an error: {why}"))
        }
        Err(LspWait::Indexing) => {
            return_to_pool(pool_key, sess);
            Err(format!(
                "{srv} is still indexing the project; ask again in a while"
            ))
        }
        Err(LspWait::Memory(free)) => {
            let reason = format!("{srv} was stopped because only {free} MB of memory were left");
            mark_broken(&too_much, &reason);
            sess.shutdown();
            Err(reason)
        }
        Err(LspWait::Closed) => {
            // A crash says nothing about the next start, which has its own startup check.
            sess.shutdown();
            Err(format!("{srv} exited while answering"))
        }
        Err(LspWait::Deadline) => {
            let op = &opts.op;
            let reason = format!("{srv} did not answer {op} within {} ms", limit.as_millis());
            sess.timeouts += 1;
            // One slow answer may be indexing; two in a row are treated as a hung server.
            if sess.timeouts >= 2 {
                mark_broken(&pool_key, &reason);
                sess.shutdown();
            } else {
                return_to_pool(pool_key, sess);
            }
            Err(reason)
        }
    }
}

/// The same file, whatever way each server has of writing it.
fn uri_key(uri: &str) -> String {
    uri_to_path(uri)
        .to_string_lossy()
        .replace('\\', "/")
        .to_lowercase()
}

fn uri_to_path(uri: &str) -> PathBuf {
    let raw = uri.strip_prefix("file://").unwrap_or(uri);
    let mut bytes = Vec::with_capacity(raw.len());
    let mut rest = raw.as_bytes();
    while let Some((&b, tail)) = rest.split_first() {
        let hex = tail
            .get(..2)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (b, hex) {
            (b'%', Some(value)) => {
                bytes.push(value);
                rest = &tail[2..];
            }
            _ => {
                bytes.push(b);
                rest = tail;
            }
        }
    }
    let path = String::from_utf8_lossy(&bytes).into_owned();
    // `/C:/x` is `C:/x`.
    let is_drive = path.as_bytes().get(2) == Some(&b':');
    PathBuf::from(path.strip_prefix('/').filter(|_| is_drive).unwrap_or(&path))
}

const MAX_PLACES: usize = 60;

/// Writes places as `file:line: code`, reading each file once.
struct Places<'a> {
    repo: &'a Path,
    files: HashMap<PathBuf, Vec<String>>,
}

impl<'a> Places<'a> {
    fn new(repo: &'a Path) -> Self {
        Self {
            repo,
            files: HashMap::new(),
        }
    }

    fn rel(&self, path: &Path) -> String {
        path.strip_prefix(self.repo)
            .map_or_else(|_| normalize_rel_path(path), normalize_rel_path)
    }

    fn show(&mut self, place: &Value) -> Option<String> {
        let uri = place["uri"]
            .as_str()
            .or_else(|| place["targetUri"].as_str())?;
        let range = place
            .get("selectionRange")
            .or_else(|| place.get("targetSelectionRange"))
            .or_else(|| place.get("range"))?;
        let line = range["start"]["line"].as_u64()? as usize;
        let path = uri_to_path(uri);
        let lines = self.files.entry(path.clone()).or_insert_with(|| {
            if is_sensitive_path(&path) {
                return Vec::new();
            }
            let raw = fs::read_to_string(&path).unwrap_or_default();
            redact_secrets(&raw).lines().map(str::to_string).collect()
        });
        let code: String = lines
            .get(line)
            .map(|l| l.trim().chars().take(160).collect())
            .unwrap_or_default();
        Some(format!("{}:{}: {code}", self.rel(&path), line + 1))
    }

    fn list(&mut self, found: &Value) -> Value {
        let all: Vec<&Value> = match found {
            Value::Array(items) => items.iter().collect(),
            Value::Null => Vec::new(),
            one => vec![one],
        };
        let shown: Vec<String> = all
            .iter()
            .take(MAX_PLACES)
            .filter_map(|p| self.show(p))
            .collect();
        json!({ "total": all.len(), "places": shown })
    }
}

/// The answer of a server in the fewest words.
fn compact(repo: &Path, op: &str, raw: Value) -> Value {
    let mut places = Places::new(repo);
    match op {
        "definition" | "references" | "implementations" => places.list(&raw),
        "calls" => {
            let side = |places: &mut Places, list: &Value, end: &str| {
                let items: Vec<Value> = list
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|c| c[end].clone())
                    .collect();
                places.list(&Value::Array(items))
            };
            json!({
                "callers": side(&mut places, &raw["callers"], "from"),
                "calls": side(&mut places, &raw["calls"], "to"),
            })
        }
        "hover" => {
            let text = |v: &Value| v["value"].as_str().or(v.as_str()).map(str::to_string);
            let contents = &raw["contents"];
            let text = match contents {
                Value::Array(parts) => parts.iter().filter_map(text).collect::<Vec<_>>().join("\n"),
                one => text(one).unwrap_or_default(),
            };
            json!({ "text": elide_middle(&text, 3_000).0 })
        }
        "diagnostics" => {
            let list = raw.as_array().map(Vec::as_slice).unwrap_or_default();
            let of = |severity: u64| {
                let found: Vec<String> = list
                    .iter()
                    .filter(|d| d["severity"].as_u64().unwrap_or(1) == severity)
                    .map(|d| {
                        let code = match &d["code"] {
                            Value::Null => String::new(),
                            Value::String(code) => format!(" [{code}]"),
                            code => format!(" [{code}]"),
                        };
                        format!(
                            "{}:{}{code} {}",
                            d["range"]["start"]["line"].as_u64().unwrap_or(0) + 1,
                            d["range"]["start"]["character"].as_u64().unwrap_or(0) + 1,
                            d["message"].as_str().unwrap_or("")
                        )
                    })
                    .collect();
                found
            };
            json!({ "errors": of(1), "warnings": of(2) })
        }
        _ => raw,
    }
}

/// Byte of a position counted in UTF-16 units, as the protocol does.
fn offset_of(text: &str, position: &Value) -> Option<usize> {
    let line = position["line"].as_u64()? as usize;
    let wanted = position["character"].as_u64()? as usize;
    let start: usize = text.split_inclusive('\n').take(line).map(str::len).sum();
    let mut units = 0;
    for (at, c) in text[start..].char_indices() {
        if units >= wanted || c == '\n' {
            return Some(start + at);
        }
        units += c.len_utf16();
    }
    Some(text.len())
}

/// Turns the changes of a rename into operations of the transactional editor.
pub fn workspace_edit_ops(repo: &Path, edit: &Value) -> Result<Vec<FileEditOp>> {
    let mut by_file: Vec<(PathBuf, Vec<Value>)> = Vec::new();
    let mut add = |uri: &str, edits: &Value| {
        let list = edits.as_array().cloned().unwrap_or_default();
        by_file.push((uri_to_path(uri), list));
    };
    for (uri, edits) in edit["changes"].as_object().into_iter().flatten() {
        add(uri, edits);
    }
    for change in edit["documentChanges"].as_array().into_iter().flatten() {
        let Some(uri) = change["textDocument"]["uri"].as_str() else {
            return Err(ExoError::InvalidInput(
                "This rename also creates or moves files, which is not supported".to_string(),
            ));
        };
        add(uri, &change["edits"]);
    }
    let canonical = fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    let mut ops = Vec::new();
    for (path, edits) in by_file {
        let real = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        let rel = real.strip_prefix(&canonical).map_err(|_| {
            ExoError::ConstitutionalBlocked(format!(
                "The rename would change a file outside the project: {}",
                path.display()
            ))
        })?;
        let raw = fs::read_to_string(&real)?;
        let mut spans = Vec::new();
        for e in &edits {
            let from = offset_of(&raw, &e["range"]["start"]);
            let to = offset_of(&raw, &e["range"]["end"]);
            let (Some(from), Some(to), Some(new)) = (from, to, e["newText"].as_str()) else {
                return Err(ExoError::InvalidInput("Unreadable rename edit".to_string()));
            };
            spans.push((from, to, new));
        }
        // From the end, so that the positions of the rest stay valid.
        spans.sort_by_key(|(from, ..)| std::cmp::Reverse(*from));
        let mut text = raw.clone();
        for (from, to, new) in spans {
            text.replace_range(from..to.max(from), new);
        }
        ops.push(FileEditOp {
            path: normalize_rel_path(rel),
            new_text: text,
            create_if_missing: true,
            base_hash: Some(content_hash(&raw)),
            ..FileEditOp::default()
        });
    }
    Ok(ops)
}

/// Line and column (from 0) of the first appearance of a name, as a whole word.
fn position_of(source: &str, name: &str, from: usize, lines: usize) -> Option<(u32, u32)> {
    let name = name.split([':', '.']).next_back()?.split('<').next()?;
    if name.is_empty() {
        return None;
    }
    source
        .lines()
        .enumerate()
        .skip(from.saturating_sub(1))
        .take(lines)
        .find_map(|(at, line)| {
            let byte = line.match_indices(name).map(|(b, _)| b).find(|&b| {
                let word = |c: char| c.is_alphanumeric() || c == '_';
                !line[..b].ends_with(word) && !line[b + name.len()..].starts_with(word)
            })?;
            let column = line[..byte].encode_utf16().count();
            Some((at as u32 + 1, column as u32))
        })
}

/// Answers with the language server when there is one, and with the native index otherwise.
/// `engine` says which one it was: only the first knows about types and scopes.
pub fn query_symbolic_lsp(
    workspace: &Workspace,
    opts: &LspQueryOptions,
    ast_cache_dir: Option<&Path>,
) -> Result<LspQueryReport> {
    let started = Instant::now();
    let repo = Path::new(&workspace.path);
    let op = match opts.op.trim().to_ascii_lowercase().as_str() {
        "implementation" => "implementations".to_string(),
        "callers" | "callhierarchy" => "calls".to_string(),
        op => op.to_string(),
    };
    let symbol = opts
        .symbol
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if op == "rename" && opts.new_name.as_deref().is_none_or(|n| n.trim().is_empty()) {
        return Err(ExoError::InvalidInput("rename needs 'newName'".to_string()));
    }

    // Without a file, the one that defines the symbol, when there is only one.
    let mut file = opts.file.clone();
    if file.is_none() {
        let Some(name) = symbol else {
            return Err(ExoError::InvalidInput(
                "tca_code_lsp requires either 'file' or 'symbol'".to_string(),
            ));
        };
        let member = name.rsplit([':', '.']).next().unwrap_or(name);
        let ego = localize_code_ego_graph(repo, member, 1, ast_cache_dir)?;
        let exact: HashSet<&str> = ego
            .definitions
            .iter()
            .filter(|d| d.symbol.name == member)
            .map(|d| d.file.as_str())
            .collect();
        match exact.into_iter().collect::<Vec<_>>()[..] {
            [only] if op != "symbols" => file = Some(only.to_string()),
            _ => {
                return Ok(LspQueryReport {
                    ok: true,
                    op,
                    engine: "native-index".to_string(),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    lsp_unavailable: None,
                    result: ego.compact(name),
                });
            }
        }
    }
    let file = file.unwrap_or_default();
    let abs = resolve_target_path(repo, &file);
    if is_sensitive_path(&abs) {
        return Err(ExoError::PrivacyBlocked(format!(
            "Refusing symbolic LSP inspection on sensitive file: {file}"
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
    let src = fs::read_to_string(&abs)?;
    let rel = abs
        .strip_prefix(repo)
        .map_or_else(|_| normalize_rel_path(&abs), normalize_rel_path);
    let sk = extract_file_skeleton_from_source(rel.clone(), &abs, &src);
    let matched = match (symbol, opts.line) {
        (Some(name), _) => find_symbols(&sk, name).first().copied().or_else(|| {
            sk.symbols
                .iter()
                .find(|s| s.name.eq_ignore_ascii_case(name))
        }),
        (None, Some(line)) => sk
            .symbols
            .iter()
            .filter(|s| (s.start_line..=s.end_line).contains(&(line as usize)))
            .max_by_key(|s| s.start_line),
        (None, None) => sk.symbols.first(),
    };

    // The server is asked about a place, so a name is first looked up here.
    let mut asked = opts.clone();
    asked.op = op.clone();
    if asked.line.is_none()
        && let Some((line, column)) = match (matched, symbol) {
            (Some(found), _) => position_of(&src, &found.name, found.start_line, 8),
            // Fields and local names are not in the index: their first appearance will do.
            (None, Some(name)) => position_of(&src, name, 1, usize::MAX),
            (None, None) => None,
        }
    {
        asked.line = Some(line);
        asked.character = Some(column);
    }
    let mut lsp_unavailable = None;
    let useful = op == "diagnostics" || (op != "symbols" && asked.line.is_some());
    if opts.prefer_external_lsp && useful {
        let deadline = env_deadline("TOTALCONTROLLER_LSP_TIMEOUT_MS", LSP_REQUEST_DEADLINE_MS);
        match crate::lsp_host::ask(repo, &abs, &ext, &asked, deadline) {
            Ok((engine, raw)) => {
                return Ok(LspQueryReport {
                    ok: true,
                    result: compact(repo, &op, raw),
                    op,
                    engine,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    lsp_unavailable: None,
                });
            }
            Err(reason) => lsp_unavailable = Some(reason),
        }
    }
    if matches!(op.as_str(), "rename" | "implementations" | "calls") {
        // Guessing here would change or show unrelated code with the same name.
        return Err(ExoError::NotFound(format!(
            "'{op}' needs a language server: {}. Alternatives: tca_code_ast_rewrite to rename by structure, op 'references' to see the uses",
            lsp_unavailable.unwrap_or_else(|| "it is disabled for this call".to_string())
        )));
    }

    let result = match op.as_str() {
        "diagnostics" => {
            let check = check_syntax(&abs, &src);
            json!({
                "file": rel,
                "scope": "syntax only; use tca_code_verify for types",
                "syntaxValid": check.as_ref().is_none_or(|c| c.valid),
                "errors": check.map(|c| c.errors).unwrap_or_default(),
            })
        }
        "references" => match matched.map(|s| s.name.clone()).filter(|_| symbol.is_some()) {
            // By name: another symbol called the same also shows up.
            Some(name) => json!({
                "symbol": name,
                "byName": analyze_impact_cached(repo, &name, ast_cache_dir)?,
            }),
            None => json!({
                "file": rel,
                "symbol": opts.symbol,
                "impact": analyze_impact_cached(repo, &rel, ast_cache_dir)?,
            }),
        },
        "definition" | "hover" => json!({
            "file": rel,
            "symbol": matched,
            "allSymbolsCount": sk.symbols.len(),
        }),
        _ => json!({
            "file": rel,
            "syntaxValid": sk.syntax_valid,
            "imports": sk.imports,
            "symbols": sk.symbols.iter().map(FileSymbol::brief).collect::<Vec<_>>(),
        }),
    };
    Ok(LspQueryReport {
        ok: true,
        op,
        engine: "native-ast-fallback".to_string(),
        elapsed_ms: started.elapsed().as_millis() as u64,
        lsp_unavailable,
        result,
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
        let ttl = lsp_idle_ttl().as_secs();
        assert!([LSP_SESSION_IDLE_TTL_SECS, LSP_AMPLE_TTL_SECS].contains(&ttl));
    }

    /// Repo whose local `typescript-language-server` runs the given Node script.
    fn repo_with_server(tag: &str, server_js: &str) -> (PathBuf, PathBuf) {
        let repo = std::env::temp_dir().join(format!("tca_lsp_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&repo);
        let bin = repo.join("node_modules").join(".bin");
        fs::create_dir_all(&bin).expect("bin dir");
        fs::write(bin.join("server.cjs"), server_js).expect("server");
        #[cfg(windows)]
        fs::write(
            bin.join("typescript-language-server.cmd"),
            "@node \"%~dp0server.cjs\"\r\n",
        )
        .expect("shim");
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let shim = bin.join("typescript-language-server");
            fs::write(
                &shim,
                "#!/bin/sh\nexec node \"$(dirname \"$0\")/server.cjs\"\n",
            )
            .expect("shim");
            fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        let file = repo.join("a.ts");
        // Larger than a pipe buffer: a server that never reads must not block the writer.
        fs::write(&file, "export const a = 1;\n".repeat(20_000)).expect("source");
        (repo, file)
    }

    #[test]
    fn a_name_is_enough_to_ask_and_to_rename() {
        // Knows one symbol, at line 3 column 6, and is busy for a while after starting.
        let js = REPLYING.replace("ON_MESSAGE(msg)", r#"answer(msg)"#)
            + r#"
const answer = (msg) => {
  const uri = msg.params?.textDocument?.uri;
  const at = msg.params?.position;
  const here = { uri: uri?.replace("file:///", "file:///").replace(":", "%3A").replace("file%3A", "file:"), range: { start: { line: 2, character: 6 }, end: { line: 2, character: 7 } } };
  if (msg.method === "initialized") { send({ jsonrpc: "2.0", method: "$/progress", params: { token: 1, value: { kind: "begin" } } }); setTimeout(() => send({ jsonrpc: "2.0", method: "$/progress", params: { token: 1, value: { kind: "end" } } }), 300); }
  if (msg.method === "textDocument/didOpen") send({ jsonrpc: "2.0", method: "textDocument/publishDiagnostics", params: { uri: here.uri, diagnostics: [{ range: here.range, code: 2322, severity: 1, message: "bad type" }] } });
  if (msg.id === undefined || !msg.method) return;
  let result = {};
  if (at) result = at.line === 2 && at.character === 6 ? [here] : [];
  if (msg.method === "textDocument/rename") result = { changes: { [here.uri]: [{ range: here.range, newText: msg.params.newName }] } };
  send({ jsonrpc: "2.0", id: msg.id, result });
};
"#;
        let (repo, file) = repo_with_server("rename", &js);
        fs::write(&file, "// á\n\nconst b = 1;\nexport const c = b;\n").expect("source");
        let ws = Workspace {
            path: repo.to_string_lossy().to_string(),
            ..exo_core::workspaces::resolve_workspace(
                &exo_core::config::ControlPaths::from_root(repo.join("control")),
                Some(&repo.to_string_lossy()),
            )
            .expect("workspace")
        };
        let ask = |op: &str| {
            let opts = LspQueryOptions {
                op: op.to_string(),
                file: Some("a.ts".to_string()),
                symbol: Some("b".to_string()),
                new_name: Some("total".to_string()),
                ..LspQueryOptions::default()
            };
            query_symbolic_lsp(&ws, &opts, None).expect("answer")
        };
        let found = ask("references");
        assert_eq!(found.lsp_unavailable, None);
        assert_eq!(
            found.result,
            json!({ "total": 1, "places": ["a.ts:3: const b = 1;"] })
        );
        assert_eq!(
            ask("diagnostics").result["errors"],
            json!(["3:7 [2322] bad type"])
        );
        let ops = workspace_edit_ops(&repo, &ask("rename").result).expect("ops");
        assert_eq!(ops[0].path, "a.ts");
        assert_eq!(
            ops[0].new_text,
            "// á\n\nconst total = 1;\nexport const c = b;\n"
        );
        shutdown_all_lsp_sessions();
        let _ = fs::remove_dir_all(&repo);
    }

    const REPLYING: &str = r#"
let buf = Buffer.alloc(0);
const send = (m) => { const b = JSON.stringify(m); process.stdout.write(`Content-Length: ${Buffer.byteLength(b)}\r\n\r\n${b}`); };
process.stdin.on("data", (d) => {
  buf = Buffer.concat([buf, d]);
  for (;;) {
    const at = buf.indexOf("\r\n\r\n");
    if (at < 0) return;
    const len = Number(/Content-Length: (\d+)/.exec(buf.subarray(0, at).toString())[1]);
    if (buf.length < at + 4 + len) return;
    const msg = JSON.parse(buf.subarray(at + 4, at + 4 + len).toString());
    buf = buf.subarray(at + 4 + len);
    ON_MESSAGE(msg);
  }
});
"#;

    fn query(repo: &Path, file: &Path, ms: u64) -> (std::result::Result<Value, String>, Duration) {
        let started = Instant::now();
        let out = try_external_lsp_query(
            repo,
            file,
            "ts",
            &LspQueryOptions::default(),
            Duration::from_millis(ms),
        );
        (out.map(|(_, v)| v), started.elapsed())
    }

    #[test]
    fn hung_server_fails_within_the_deadline_and_is_then_skipped() {
        let (repo, file) = repo_with_server("hung", "setInterval(() => {}, 1000);");
        let (first, took) = query(&repo, &file, 1_000);
        let reason = first.expect_err("a silent server cannot answer");
        assert!(reason.contains("did not answer initialize"), "{reason}");
        assert!(took < Duration::from_secs(6), "took {took:?}");

        let (second, took) = query(&repo, &file, 1_000);
        assert_eq!(second.expect_err("still broken"), reason);
        assert!(took < Duration::from_millis(10), "took {took:?}");
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn server_that_stops_reading_after_startup_cannot_block_the_call() {
        let js = REPLYING.replace(
            "ON_MESSAGE(msg)",
            "if (msg.id === 1) { send({ jsonrpc: '2.0', id: 1, result: {} }); process.stdin.pause(); setInterval(() => {}, 1000); }",
        );
        let (repo, file) = repo_with_server("deaf", &js);
        for _ in 0..2 {
            let (out, took) = query(&repo, &file, 2_500);
            let reason = out.expect_err("no answer");
            assert!(reason.contains("did not answer symbols within"), "{reason}");
            assert!(took < Duration::from_secs(8), "took {took:?}");
        }
        let (_, took) = query(&repo, &file, 2_500);
        assert!(took < Duration::from_millis(10), "took {took:?}");
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn working_server_answers_and_stays_warm() {
        let js = REPLYING.replace(
            "ON_MESSAGE(msg)",
            "if (msg.id !== undefined && msg.method) { for (let i = 0; i < 80; i++) send({ jsonrpc: '2.0', method: '$/progress', params: {} }); send({ jsonrpc: '2.0', id: msg.id, result: [msg.method] }); }",
        );
        let (repo, file) = repo_with_server("good", &js);
        for _ in 0..2 {
            let (out, _) = query(&repo, &file, 10_000);
            assert_eq!(out, Ok(json!(["textDocument/documentSymbol"])));
        }
        let key = (
            fs::canonicalize(&repo)
                .expect("repo")
                .to_string_lossy()
                .to_ascii_lowercase(),
            "ts".to_string(),
        );
        let sess = lsp_pool().lock().expect("pool").remove(&key);
        sess.expect("session kept warm").shutdown();
        let _ = fs::remove_dir_all(&repo);
    }
}
