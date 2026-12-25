//! Deep Verification & Structural Analysis Oracles (`v5.1` / `v5.2`):
//! - Deterministic `SplitMix64` PRNG, adversarial boundary corpus, and binary-search counterexample shrinking.
//! - Ephemeral `%TEMP%\exo-sandbox-*` micro-runners with `ZERO_COST_ENV` and hard `5,000 ms` process kill watchdog.
//! - Pure-Rust `oxc_parser` AST structural complexity, core-purity auditing, TS-type erasure for zero-dep eval,
//!   and diff-scoped AST operator mutation testing (`<= 8` mutants) with RAII SHA-256 checkpoint restoration.

use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use exo_core::checkpoint::{create_checkpoint, restore_checkpoint};
use exo_core::config::{ControlPaths, find_tool_binary, normalize_rel_path};
use exo_core::git_info::{find_git_root, run_git};
use exo_core::privacy::{is_sensitive_path, redact_secrets};
use exo_core::proc::{clean_env, shell_invocation, terminate_process_tree};
use exo_core::results::{json_len, store_result};
use exo_core::task;
use exo_core::workspaces::Workspace;
use exo_core::{ExoError, Result};
use exo_system::HeavyTaskLock;
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    ArrowFunctionBody, BinaryOperator, ClassElement, Declaration, ExportDefaultDeclarationKind,
    Expression, FormalParameters, Function, LogicalOperator, Statement,
};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType, Span};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::condense::{classify, condense, diagnose, fit};
use crate::diagnostics::Diagnostic;
use crate::graph::{build_import_graph_cached, collect_transitive_tests, is_test_rel};
use crate::parser::{
    is_supported_js_ts, is_supported_python, is_supported_rust, validate_rust_syntax,
};

pub const DEFAULT_ORACLE_TIMEOUT_MS: u64 = 5_000;
pub const DEFAULT_FALSIFY_SEED: u64 = 0x5EED_2026_EC05_0005;

const IMPURE_IMPORT_PATTERNS: &[&str] = &[
    "fs",
    "node:fs",
    "fs/promises",
    "node:fs/promises",
    "child_process",
    "node:child_process",
    "net",
    "node:net",
    "http",
    "node:http",
    "https",
    "node:https",
    "dgram",
    "tls",
    "dns",
    "server-only",
    "next/headers",
    "next/navigation",
    "next/server",
    "@supabase/",
    "supabase",
    "prisma",
    "pg",
    "mysql",
    "redis",
    "axios",
];

const IMPURE_GLOBAL_IDENTIFIERS: &[&str] = &[
    "fetch",
    "XMLHttpRequest",
    "WebSocket",
    "window",
    "document",
    "localStorage",
    "sessionStorage",
    " indexedDB",
];

static SANDBOX_SEQ: AtomicU64 = AtomicU64::new(1);

/// Deterministic `SplitMix64` PRNG for reproducible property-based falsification across runs.
#[derive(Debug, Clone)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    pub fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 {
                DEFAULT_FALSIFY_SEED
            } else {
                seed
            },
        }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn next_i64_range(&mut self, lo: i64, hi: i64) -> i64 {
        if lo >= hi {
            return lo;
        }
        let span = (hi as i128 - lo as i128 + 1) as u128;
        let r = (self.next_u64() as u128) % span;
        (lo as i128 + r as i128) as i64
    }

    pub fn next_f64_symmetric(&mut self, scale: f64) -> f64 {
        let unit = ((self.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64));
        (unit * 2.0 - 1.0) * scale
    }
}

/// Deterministic binary-search counterexample shrinker toward `0.0`.
/// Given `failing_val` where `passes(failing_val) == false`, returns `(shrunk_value, steps)`.
pub fn shrink_numeric_counterexample<F>(failing_val: f64, passes: F) -> (f64, usize)
where
    F: Fn(f64) -> bool,
{
    let mut steps = 0usize;
    if !failing_val.is_finite() {
        for probe in [0.0, 1.0, -1.0] {
            steps += 1;
            if !passes(probe) {
                return (probe, steps);
            }
        }
        return (failing_val, steps);
    }

    steps += 1;
    if !passes(0.0) {
        return (0.0, steps);
    }

    let mut best = failing_val;
    let truncated = best.trunc();
    if truncated != best {
        steps += 1;
        if !passes(truncated) {
            best = truncated;
        }
    }

    // Binary search between 0.0 (passing) and `best` (failing).
    // Integer-valued counterexamples stay in the integer domain (minimal integer boundary).
    let integer_domain = best.fract() == 0.0;
    let mut lo = 0.0_f64;
    let mut hi = best;
    for _ in 0..64 {
        let mid_raw = (lo + hi) * 0.5;
        let mid = if integer_domain {
            if (hi - lo).abs() <= 1.0 {
                break;
            }
            mid_raw.trunc()
        } else {
            (mid_raw * 1000.0).round() / 1000.0
        };
        if (mid - hi).abs() < 1e-9 || (mid - lo).abs() < 1e-9 {
            break;
        }
        steps += 1;
        if !passes(mid) {
            best = mid;
            hi = mid;
        } else {
            lo = mid;
        }
    }
    (best, steps)
}

/// Auto-cleaned `%TEMP%\exo-sandbox-*` directory guaranteeing zero workspace pollution.
pub struct TempSandboxDir {
    pub path: PathBuf,
}

impl TempSandboxDir {
    pub fn create(tag: &str) -> Result<Self> {
        let seq = SANDBOX_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("exo-sandbox-{tag}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        Ok(Self { path: dir })
    }
}

impl Drop for TempSandboxDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[derive(Debug, Clone)]
pub struct TimedCmdOutput {
    pub ok: bool,
    pub timed_out: bool,
    pub exit_code: i32,
    pub ms: u64,
    pub stdout: String,
    pub stderr: String,
}

/// Executes a child command with `ZERO_COST_ENV`, stripped secret env vars, file-backed stdio
/// (immune to 64 KB pipe buffer deadlocks), and a hard process-tree kill watchdog after `timeout_ms`.
pub fn run_cmd_with_timeout(
    program: &Path,
    args: &[String],
    cwd: &Path,
    timeout_ms: u64,
) -> TimedCmdOutput {
    let started = Instant::now();
    if task::is_cancelled() {
        return TimedCmdOutput {
            ok: false,
            timed_out: false,
            exit_code: -1,
            ms: 0,
            stdout: String::new(),
            stderr: "Cancelled before it started".to_string(),
        };
    }
    let seq = SANDBOX_SEQ.fetch_add(1, Ordering::Relaxed);
    let out_path =
        std::env::temp_dir().join(format!("exo-cmd-out-{}-{seq}.log", std::process::id()));
    let err_path =
        std::env::temp_dir().join(format!("exo-cmd-err-{}-{seq}.log", std::process::id()));

    let Ok(out_file) = fs::File::create(&out_path) else {
        return TimedCmdOutput {
            ok: false,
            timed_out: false,
            exit_code: -1,
            ms: 0,
            stdout: String::new(),
            stderr: "Failed to allocate temporary stdout capture file".to_string(),
        };
    };
    let Ok(err_file) = fs::File::create(&err_path) else {
        let _ = fs::remove_file(&out_path);
        return TimedCmdOutput {
            ok: false,
            timed_out: false,
            exit_code: -1,
            ms: 0,
            stdout: String::new(),
            stderr: "Failed to allocate temporary stderr capture file".to_string(),
        };
    };

    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file));

    clean_env(&mut cmd);
    cmd.envs(exo_system::heavy_child_env());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            let _ = fs::remove_file(&out_path);
            let _ = fs::remove_file(&err_path);
            return TimedCmdOutput {
                ok: false,
                timed_out: false,
                exit_code: -1,
                ms: started.elapsed().as_millis() as u64,
                stdout: String::new(),
                stderr: err.to_string(),
            };
        }
    };

    let cap_ms = timeout_ms.max(50);
    let mut timed_out = false;
    let mut exit_code = -1;
    let mut ok = false;
    let mut cancelled = false;
    let mut live = task::has_listener().then(|| LiveOutput::open(&out_path, &err_path));

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                ok = status.success();
                exit_code = status.code().unwrap_or(-1);
                break;
            }
            Ok(None) => {
                cancelled = task::is_cancelled();
                if cancelled || started.elapsed().as_millis() as u64 >= cap_ms {
                    timed_out = !cancelled;
                    terminate_process_tree(&mut child);
                    break;
                }
                if let Some(live) = &mut live {
                    live.poll();
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                terminate_process_tree(&mut child);
                break;
            }
        }
    }

    let raw_out = fs::read(&out_path)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let raw_err = fs::read(&err_path)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let _ = fs::remove_file(&out_path);
    let _ = fs::remove_file(&err_path);

    TimedCmdOutput {
        ok: ok && !timed_out,
        timed_out,
        exit_code,
        ms: started.elapsed().as_millis() as u64,
        stdout: redact_secrets(&raw_out).trim().to_string(),
        stderr: if cancelled {
            format!("Cancelled: {}", redact_secrets(&raw_err).trim())
        } else {
            redact_secrets(&raw_err).trim().to_string()
        },
    }
}

/// Reads what a running command has written so far, to report compile and test progress.
struct LiveOutput {
    files: Vec<fs::File>,
    watcher: task::CargoWatcher,
    last: Instant,
}

impl LiveOutput {
    fn open(out: &Path, err: &Path) -> Self {
        Self {
            files: [err, out]
                .iter()
                .filter_map(|p| fs::File::open(p).ok())
                .collect(),
            watcher: task::CargoWatcher::default(),
            last: Instant::now(),
        }
    }

    fn poll(&mut self) {
        if self.last.elapsed() < Duration::from_millis(120) {
            return;
        }
        self.last = Instant::now();
        for file in &mut self.files {
            let mut fresh = Vec::new();
            if file.read_to_end(&mut fresh).is_ok()
                && let Some(event) = self.watcher.feed(&String::from_utf8_lossy(&fresh))
            {
                task::report(event.phase, event.label, event.progress);
            }
        }
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn resolve_node_exe() -> PathBuf {
    if let Some(found) = exo_core::config::find_tool_binary(
        &["TOTALCONTROLLER_NODE_BIN", "NODE_BIN"],
        &["node.exe", "node"],
    ) {
        return found;
    }
    if let Ok(home) = std::env::var("USERPROFILE") {
        let bundled = PathBuf::from(home)
            .join(".gemini")
            .join("antigravity")
            .join("bin")
            .join("node.exe");
        if bundled.is_file() {
            return bundled;
        }
    }
    PathBuf::from("node")
}

fn resolve_python_exe(repo: &Path) -> PathBuf {
    let venv_py = repo.join(".venv").join("Scripts").join("python.exe");
    if venv_py.is_file() {
        venv_py
    } else {
        PathBuf::from("python")
    }
}

/// As many compilers as the free memory allows.
pub(crate) fn cargo_jobs() -> [String; 2] {
    ["-j".to_string(), exo_system::build_jobs().to_string()]
}

fn resolve_cargo_exe() -> PathBuf {
    if let Ok(home) = std::env::var("USERPROFILE") {
        let p = PathBuf::from(home)
            .join(".cargo")
            .join("bin")
            .join("cargo.exe");
        if p.is_file() {
            return p;
        }
    }
    PathBuf::from("cargo")
}

// ============================================================================
// Pure-Rust `oxc_ast` Structural Complexity, Core Purity & Anti-Goodhart Score
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodeStructureMetrics {
    pub syntax_valid: bool,
    pub total_lines: usize,
    pub cyclomatic_complexity: usize,
    pub max_nesting_depth: usize,
    pub nested_ternary_count: usize,
    pub long_line_count: usize,
    pub impure_imports: Vec<String>,
    pub impure_globals: Vec<String>,
    pub is_pure_core: bool,
    /// Anti-Goodhart structural simplicity score (`0.0 ..= 15.0`)
    pub structural_score_15: f64,
}

#[derive(Default)]
struct JsAstMetricWalker {
    cyclomatic: usize,
    max_depth: usize,
    nested_ternaries: usize,
    impure_imports: BTreeSet<String>,
    impure_globals: BTreeSet<String>,
}

impl JsAstMetricWalker {
    fn record_depth(&mut self, depth: usize) {
        if depth > self.max_depth {
            self.max_depth = depth;
        }
    }

    fn check_import_spec(&mut self, spec: &str) {
        let s = spec.trim();
        let impure = IMPURE_IMPORT_PATTERNS.iter().any(|pat| {
            if pat.ends_with('/') {
                s.starts_with(pat)
            } else {
                s.eq_ignore_ascii_case(pat)
            }
        });
        if impure {
            self.impure_imports.insert(s.to_string());
        }
    }

    fn walk_statements(&mut self, stmts: &[Statement<'_>], depth: usize) {
        for stmt in stmts {
            self.walk_statement(stmt, depth);
        }
    }

    fn walk_function(&mut self, func: &Function<'_>, depth: usize) {
        for param in &func.params.items {
            if let Some(ref init) = param.initializer {
                self.walk_expr(init, depth, false);
            }
        }
        if let Some(ref body) = func.body {
            self.walk_statements(&body.statements, depth);
        }
    }

    fn walk_statement(&mut self, stmt: &Statement<'_>, depth: usize) {
        match stmt {
            Statement::ImportDeclaration(imp) => {
                if !imp.import_kind.is_type()
                    && let Some(spec) = imp.source.value.as_str()
                {
                    self.check_import_spec(spec);
                }
            }
            Statement::BlockStatement(b) => {
                self.walk_statements(&b.body, depth);
            }
            Statement::ExpressionStatement(es) => {
                self.walk_expr(&es.expression, depth, false);
            }
            Statement::ReturnStatement(ret) => {
                if let Some(ref arg) = ret.argument {
                    self.walk_expr(arg, depth, false);
                }
            }
            Statement::ThrowStatement(th) => {
                self.walk_expr(&th.argument, depth, false);
            }
            Statement::IfStatement(ifs) => {
                self.cyclomatic += 1;
                let next_d = depth + 1;
                self.record_depth(next_d);
                self.walk_expr(&ifs.test, next_d, false);
                self.walk_statement(&ifs.consequent, next_d);
                if let Some(ref alt) = ifs.alternate {
                    // `else if` stays at same logical depth rather than double-penalizing
                    let alt_d = if matches!(alt, Statement::IfStatement(_)) {
                        depth
                    } else {
                        next_d
                    };
                    self.walk_statement(alt, alt_d);
                }
            }
            Statement::ForStatement(fs_node) => {
                self.cyclomatic += 1;
                let next_d = depth + 1;
                self.record_depth(next_d);
                if let Some(ref init) = fs_node.init
                    && let Some(expr) = init.as_expression()
                {
                    self.walk_expr(expr, next_d, false);
                }
                if let Some(ref test) = fs_node.test {
                    self.walk_expr(test, next_d, false);
                }
                if let Some(ref upd) = fs_node.update {
                    self.walk_expr(upd, next_d, false);
                }
                self.walk_statement(&fs_node.body, next_d);
            }
            Statement::ForInStatement(fi) => {
                self.cyclomatic += 1;
                let next_d = depth + 1;
                self.record_depth(next_d);
                self.walk_expr(&fi.right, next_d, false);
                self.walk_statement(&fi.body, next_d);
            }
            Statement::ForOfStatement(fo) => {
                self.cyclomatic += 1;
                let next_d = depth + 1;
                self.record_depth(next_d);
                self.walk_expr(&fo.right, next_d, false);
                self.walk_statement(&fo.body, next_d);
            }
            Statement::WhileStatement(ws_node) => {
                self.cyclomatic += 1;
                let next_d = depth + 1;
                self.record_depth(next_d);
                self.walk_expr(&ws_node.test, next_d, false);
                self.walk_statement(&ws_node.body, next_d);
            }
            Statement::DoWhileStatement(dw) => {
                self.cyclomatic += 1;
                let next_d = depth + 1;
                self.record_depth(next_d);
                self.walk_statement(&dw.body, next_d);
                self.walk_expr(&dw.test, next_d, false);
            }
            Statement::SwitchStatement(sw) => {
                let next_d = depth + 1;
                self.record_depth(next_d);
                self.walk_expr(&sw.discriminant, next_d, false);
                for case in &sw.cases {
                    if let Some(ref t) = case.test {
                        self.cyclomatic += 1;
                        self.walk_expr(t, next_d, false);
                    }
                    self.walk_statements(&case.consequent, next_d);
                }
            }
            Statement::TryStatement(tr) => {
                let next_d = depth + 1;
                self.record_depth(next_d);
                self.walk_statements(&tr.block.body, next_d);
                if let Some(ref h) = tr.handler {
                    self.cyclomatic += 1;
                    self.walk_statements(&h.body.body, next_d);
                }
                if let Some(ref fin) = tr.finalizer {
                    self.walk_statements(&fin.body, next_d);
                }
            }
            Statement::LabeledStatement(lb) => {
                self.walk_statement(&lb.body, depth);
            }
            Statement::ExportDeclaration(exp) => {
                self.walk_declaration(&exp.declaration, depth);
            }
            Statement::ExportDefaultDeclaration(exp) => match &exp.declaration {
                ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                    self.walk_function(f, depth);
                }
                ExportDefaultDeclarationKind::ClassDeclaration(c) => {
                    for el in &c.body.body {
                        if let ClassElement::MethodDefinition(m) = el {
                            self.walk_function(&m.value, depth);
                        }
                    }
                }
                other => {
                    if let Some(expr) = other.as_expression() {
                        self.walk_expr(expr, depth, false);
                    }
                }
            },
            _ => {
                if let Some(decl) = stmt.as_declaration() {
                    self.walk_declaration(decl, depth);
                }
            }
        }
    }

    fn walk_declaration(&mut self, decl: &Declaration<'_>, depth: usize) {
        match decl {
            Declaration::FunctionDeclaration(f) => self.walk_function(f, depth),
            Declaration::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    if let Some(ref init) = d.init {
                        self.walk_expr(init, depth, false);
                    }
                }
            }
            Declaration::ClassDeclaration(c) => {
                for el in &c.body.body {
                    if let ClassElement::MethodDefinition(m) = el {
                        self.walk_function(&m.value, depth);
                    }
                }
            }
            _ => {}
        }
    }

    fn walk_expr(&mut self, expr: &Expression<'_>, depth: usize, inside_ternary: bool) {
        match expr {
            Expression::Identifier(id) => {
                let name = id.name.as_str();
                if IMPURE_GLOBAL_IDENTIFIERS.iter().any(|g| g.trim() == name) {
                    self.impure_globals.insert(name.to_string());
                }
            }
            Expression::BinaryExpression(bin) => {
                self.walk_expr(&bin.left, depth, inside_ternary);
                self.walk_expr(&bin.right, depth, inside_ternary);
            }
            Expression::LogicalExpression(log) => {
                self.cyclomatic += 1;
                self.walk_expr(&log.left, depth, inside_ternary);
                self.walk_expr(&log.right, depth, inside_ternary);
            }
            Expression::ConditionalExpression(cond) => {
                self.cyclomatic += 1;
                let next_d = depth + 1;
                self.record_depth(next_d);
                if inside_ternary {
                    self.nested_ternaries += 1;
                }
                self.walk_expr(&cond.test, next_d, true);
                self.walk_expr(&cond.consequent, next_d, true);
                self.walk_expr(&cond.alternate, next_d, true);
            }
            Expression::UnaryExpression(un) => {
                self.walk_expr(&un.argument, depth, inside_ternary);
            }
            Expression::ParenthesizedExpression(p) => {
                self.walk_expr(&p.expression, depth, inside_ternary);
            }
            Expression::CallExpression(call) => {
                self.walk_expr(&call.callee, depth, inside_ternary);
                for arg in &call.arguments {
                    if let Some(e) = arg.as_expression() {
                        self.walk_expr(e, depth, inside_ternary);
                    }
                }
            }
            Expression::ArrowFunctionExpression(arrow) => match &arrow.body {
                ArrowFunctionBody::FunctionBody(fb) => {
                    self.walk_statements(&fb.statements, depth);
                }
                other => {
                    if let Some(e) = other.as_expression() {
                        self.walk_expr(e, depth, inside_ternary);
                    }
                }
            },
            Expression::FunctionExpression(f) => {
                self.walk_function(f, depth);
            }
            Expression::ArrayExpression(arr) => {
                for el in &arr.elements {
                    if let Some(e) = el.as_expression() {
                        self.walk_expr(e, depth, inside_ternary);
                    }
                }
            }
            Expression::ObjectExpression(obj) => {
                for prop in &obj.properties {
                    if let oxc_ast::ast::ObjectPropertyKind::ObjectProperty(p) = prop {
                        self.walk_expr(&p.value, depth, inside_ternary);
                    }
                }
            }
            Expression::AssignmentExpression(assign) => {
                self.walk_expr(&assign.right, depth, inside_ternary);
            }
            Expression::AwaitExpression(aw) => {
                self.walk_expr(&aw.argument, depth, inside_ternary);
            }
            Expression::TSAsExpression(ts_as) => {
                self.walk_expr(&ts_as.expression, depth, inside_ternary);
            }
            Expression::TSSatisfiesExpression(ts_sat) => {
                self.walk_expr(&ts_sat.expression, depth, inside_ternary);
            }
            Expression::TSNonNullExpression(ts_nn) => {
                self.walk_expr(&ts_nn.expression, depth, inside_ternary);
            }
            _ => {}
        }
    }
}

fn score_anti_goodhart_simplicity(
    syntax_valid: bool,
    cyclomatic: usize,
    max_depth: usize,
    nested_ternaries: usize,
    long_lines: usize,
) -> f64 {
    if !syntax_valid {
        return 0.0;
    }
    let mut score = 15.0_f64;
    // Penalize excessive cyclomatic branching beyond 6
    if cyclomatic > 6 {
        score -= ((cyclomatic - 6) as f64) * 0.65;
    }
    // Penalize deep pyramid nesting beyond depth 2
    if max_depth > 2 {
        score -= ((max_depth - 2) as f64) * 1.35;
    }
    // Anti-Goodhart penalty: prevent gaming line count via unreadable nested ternaries or >140-char golfed lines!
    score -= (nested_ternaries as f64) * 2.25;
    score -= (long_lines as f64) * 1.75;
    round2(score.clamp(1.0, 15.0))
}

pub fn analyze_code_structure(path: &Path, source: &str) -> CodeStructureMetrics {
    let total_lines = source.lines().count().max(1);
    let long_line_count = source
        .lines()
        .filter(|l| {
            let t = l.trim();
            !t.starts_with("//")
                && !t.starts_with('#')
                && !t.starts_with('*')
                && l.chars().count() > 140
        })
        .count();

    if is_supported_js_ts(path) {
        let allocator = Allocator::default();
        let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::ts());
        let parsed = Parser::new(&allocator, source, source_type).parse();
        let syntax_valid = parsed.diagnostics.is_empty();
        let mut walker = JsAstMetricWalker {
            cyclomatic: 1,
            ..Default::default()
        };
        walker.walk_statements(&parsed.program.body, 0);
        let impure_imports: Vec<String> = walker.impure_imports.into_iter().collect();
        let impure_globals: Vec<String> = walker.impure_globals.into_iter().collect();
        let is_pure_core = impure_imports.is_empty() && impure_globals.is_empty();
        let structural_score_15 = score_anti_goodhart_simplicity(
            syntax_valid,
            walker.cyclomatic,
            walker.max_depth,
            walker.nested_ternaries,
            long_line_count,
        );
        return CodeStructureMetrics {
            syntax_valid,
            total_lines,
            cyclomatic_complexity: walker.cyclomatic,
            max_nesting_depth: walker.max_depth,
            nested_ternary_count: walker.nested_ternaries,
            long_line_count,
            impure_imports,
            impure_globals,
            is_pure_core,
            structural_score_15,
        };
    }

    // Lightweight structural analyzer for Python & Rust
    let mut cyclomatic = 1usize;
    let mut max_indent_levels = 0usize;
    let mut impure_imports = BTreeSet::new();
    for line in source.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("//") {
            continue;
        }
        let leading_spaces = line.len() - line.trim_start().len();
        let indent_level = leading_spaces / 4;
        if indent_level > max_indent_levels {
            max_indent_levels = indent_level;
        }
        for kw in [
            "if ", "elif ", "for ", "while ", "match ", "except ", " && ", " || ",
        ] {
            if trimmed.starts_with(kw) || trimmed.contains(kw) {
                cyclomatic += 1;
            }
        }
        for io_mod in [
            "import subprocess",
            "import socket",
            "import requests",
            "import httpx",
            "std::process::Command",
            "std::net::",
        ] {
            if trimmed.contains(io_mod) {
                impure_imports.insert(io_mod.to_string());
            }
        }
    }
    let max_depth = max_indent_levels.saturating_sub(1);
    let impure_vec: Vec<String> = impure_imports.into_iter().collect();
    let is_pure_core = impure_vec.is_empty();
    let structural_score_15 =
        score_anti_goodhart_simplicity(true, cyclomatic, max_depth, 0, long_line_count);

    CodeStructureMetrics {
        syntax_valid: true,
        total_lines,
        cyclomatic_complexity: cyclomatic,
        max_nesting_depth: max_depth,
        nested_ternary_count: 0,
        long_line_count,
        impure_imports: impure_vec,
        impure_globals: Vec::new(),
        is_pure_core,
        structural_score_15,
    }
}

// ============================================================================
// Pure-Rust `oxc_parser` TypeScript Type Eraser for Zero-Dep Sandbox Eval
// ============================================================================

struct TypeEraseCollector {
    ranges: Vec<(usize, usize)>,
}

impl TypeEraseCollector {
    fn blank(&mut self, span: Span) {
        let s = span.start as usize;
        let e = span.end as usize;
        if s < e {
            self.ranges.push((s, e));
        }
    }

    fn blank_range(&mut self, start: u32, end: u32) {
        let s = start as usize;
        let e = end as usize;
        if s < e {
            self.ranges.push((s, e));
        }
    }

    fn walk_params(&mut self, params: &FormalParameters<'_>) {
        for p in &params.items {
            if let Some(ref ta) = p.type_annotation {
                // Blank from pattern end through type annotation end (covers both `: T` and `?: T`)
                self.blank_range(p.pattern.span().end, ta.span.end);
            } else if p.optional && p.initializer.is_none() {
                self.blank_range(p.pattern.span().end, p.span.end);
            }
            if let Some(ref init) = p.initializer {
                self.walk_expr(init);
            }
        }
        if let Some(ref rest) = params.rest
            && let Some(ref ta) = rest.type_annotation
        {
            self.blank(ta.span);
        }
    }

    fn walk_func(&mut self, f: &Function<'_>) {
        if f.declare || f.body.is_none() {
            self.blank(f.span);
            return;
        }
        if let Some(ref tp) = f.type_parameters {
            self.blank(tp.span);
        }
        self.walk_params(&f.params);
        if let Some(ref ret) = f.return_type {
            self.blank(ret.span);
        }
        if let Some(ref body) = f.body {
            self.walk_stmts(&body.statements);
        }
    }

    fn walk_stmts(&mut self, stmts: &[Statement<'_>]) {
        for s in stmts {
            self.walk_stmt(s);
        }
    }

    fn walk_stmt(&mut self, stmt: &Statement<'_>) {
        match stmt {
            Statement::ImportDeclaration(imp) => {
                if imp.import_kind.is_type() {
                    self.blank(imp.span);
                }
            }
            Statement::TSInterfaceDeclaration(d) => self.blank(d.span),
            Statement::TSTypeAliasDeclaration(d) => self.blank(d.span),
            Statement::ExportDeclaration(exp) => match &exp.declaration {
                Declaration::TSInterfaceDeclaration(_) | Declaration::TSTypeAliasDeclaration(_) => {
                    self.blank(exp.span);
                }
                other => self.walk_decl(other),
            },
            Statement::ExportNamedDeclaration(exp) => {
                if exp.export_kind.is_type() {
                    self.blank(exp.span);
                }
            }
            Statement::BlockStatement(b) => self.walk_stmts(&b.body),
            Statement::ExpressionStatement(es) => self.walk_expr(&es.expression),
            Statement::ReturnStatement(r) => {
                if let Some(ref arg) = r.argument {
                    self.walk_expr(arg);
                }
            }
            Statement::ThrowStatement(t) => self.walk_expr(&t.argument),
            Statement::IfStatement(ifs) => {
                self.walk_expr(&ifs.test);
                self.walk_stmt(&ifs.consequent);
                if let Some(ref alt) = ifs.alternate {
                    self.walk_stmt(alt);
                }
            }
            Statement::ForStatement(fs_node) => {
                if let Some(ref init) = fs_node.init {
                    match init {
                        oxc_ast::ast::ForStatementInit::VariableDeclaration(vd) => {
                            for d in &vd.declarations {
                                if let Some(ref ta) = d.type_annotation {
                                    self.blank(ta.span);
                                }
                                if let Some(ref i) = d.init {
                                    self.walk_expr(i);
                                }
                            }
                        }
                        other => {
                            if let Some(e) = other.as_expression() {
                                self.walk_expr(e);
                            }
                        }
                    }
                }
                if let Some(ref t) = fs_node.test {
                    self.walk_expr(t);
                }
                if let Some(ref u) = fs_node.update {
                    self.walk_expr(u);
                }
                self.walk_stmt(&fs_node.body);
            }
            Statement::ForOfStatement(fo) => {
                self.walk_expr(&fo.right);
                self.walk_stmt(&fo.body);
            }
            Statement::ForInStatement(fi) => {
                self.walk_expr(&fi.right);
                self.walk_stmt(&fi.body);
            }
            Statement::WhileStatement(w) => {
                self.walk_expr(&w.test);
                self.walk_stmt(&w.body);
            }
            Statement::DoWhileStatement(dw) => {
                self.walk_stmt(&dw.body);
                self.walk_expr(&dw.test);
            }
            Statement::SwitchStatement(sw) => {
                self.walk_expr(&sw.discriminant);
                for c in &sw.cases {
                    if let Some(ref t) = c.test {
                        self.walk_expr(t);
                    }
                    self.walk_stmts(&c.consequent);
                }
            }
            Statement::TryStatement(tr) => {
                self.walk_stmts(&tr.block.body);
                if let Some(ref h) = tr.handler {
                    self.walk_stmts(&h.body.body);
                }
                if let Some(ref fin) = tr.finalizer {
                    self.walk_stmts(&fin.body);
                }
            }
            _ => {
                if let Some(decl) = stmt.as_declaration() {
                    self.walk_decl(decl);
                }
            }
        }
    }

    fn walk_decl(&mut self, decl: &Declaration<'_>) {
        match decl {
            Declaration::FunctionDeclaration(f) => self.walk_func(f),
            Declaration::VariableDeclaration(vd) => {
                if vd.declare {
                    self.blank(vd.span);
                    return;
                }
                for d in &vd.declarations {
                    if let Some(ref ta) = d.type_annotation {
                        self.blank_range(d.id.span().end, ta.span.end);
                    }
                    if let Some(ref init) = d.init {
                        self.walk_expr(init);
                    }
                }
            }
            Declaration::ClassDeclaration(c) => {
                if let Some(ref tp) = c.type_parameters {
                    self.blank(tp.span);
                }
                for imp in &c.implements {
                    self.blank(imp.span);
                }
                for el in &c.body.body {
                    if let ClassElement::MethodDefinition(m) = el {
                        self.walk_func(&m.value);
                    }
                }
            }
            Declaration::TSInterfaceDeclaration(d) => self.blank(d.span),
            Declaration::TSTypeAliasDeclaration(d) => self.blank(d.span),
            _ => {}
        }
    }

    fn walk_expr(&mut self, expr: &Expression<'_>) {
        match expr {
            Expression::TSAsExpression(ts_as) => {
                self.walk_expr(&ts_as.expression);
                self.blank_range(ts_as.expression.span().end, ts_as.span.end);
            }
            Expression::TSSatisfiesExpression(ts_sat) => {
                self.walk_expr(&ts_sat.expression);
                self.blank_range(ts_sat.expression.span().end, ts_sat.span.end);
            }
            Expression::TSNonNullExpression(ts_nn) => {
                self.walk_expr(&ts_nn.expression);
                self.blank_range(ts_nn.expression.span().end, ts_nn.span.end);
            }
            Expression::BinaryExpression(b) => {
                self.walk_expr(&b.left);
                self.walk_expr(&b.right);
            }
            Expression::LogicalExpression(l) => {
                self.walk_expr(&l.left);
                self.walk_expr(&l.right);
            }
            Expression::ConditionalExpression(c) => {
                self.walk_expr(&c.test);
                self.walk_expr(&c.consequent);
                self.walk_expr(&c.alternate);
            }
            Expression::UnaryExpression(u) => self.walk_expr(&u.argument),
            Expression::ParenthesizedExpression(p) => self.walk_expr(&p.expression),
            Expression::CallExpression(call) => {
                self.walk_expr(&call.callee);
                if let Some(ref ta) = call.type_arguments {
                    self.blank(ta.span);
                }
                for a in &call.arguments {
                    if let Some(e) = a.as_expression() {
                        self.walk_expr(e);
                    }
                }
            }
            Expression::ArrowFunctionExpression(arrow) => {
                if let Some(ref tp) = arrow.type_parameters {
                    self.blank(tp.span);
                }
                self.walk_params(&arrow.params);
                if let Some(ref ret) = arrow.return_type {
                    self.blank(ret.span);
                }
                match &arrow.body {
                    ArrowFunctionBody::FunctionBody(fb) => self.walk_stmts(&fb.statements),
                    other => {
                        if let Some(e) = other.as_expression() {
                            self.walk_expr(e);
                        }
                    }
                }
            }
            Expression::FunctionExpression(f) => self.walk_func(f),
            Expression::ArrayExpression(arr) => {
                for el in &arr.elements {
                    if let Some(e) = el.as_expression() {
                        self.walk_expr(e);
                    }
                }
            }
            Expression::ObjectExpression(obj) => {
                for prop in &obj.properties {
                    if let oxc_ast::ast::ObjectPropertyKind::ObjectProperty(p) = prop {
                        self.walk_expr(&p.value);
                    }
                }
            }
            Expression::AssignmentExpression(a) => self.walk_expr(&a.right),
            Expression::AwaitExpression(aw) => self.walk_expr(&aw.argument),
            _ => {}
        }
    }
}

/// Blanks TypeScript-only AST spans into whitespace (preserving exact line breaks) so pure `.ts`
/// modules execute natively as `.mjs` in isolated `%TEMP%` Node micro-runners (`< 0.5 ms`).
pub fn strip_ts_types_for_eval(path: &Path, source: &str) -> String {
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::ts());
    let parsed = Parser::new(&allocator, source, source_type).parse();
    let mut collector = TypeEraseCollector { ranges: Vec::new() };
    collector.walk_stmts(&parsed.program.body);

    let mut bytes = source.as_bytes().to_vec();
    for (s, e) in collector.ranges {
        let end = e.min(bytes.len());
        for b in bytes.iter_mut().take(end).skip(s) {
            if *b != b'\n' && *b != b'\r' {
                *b = b' ';
            }
        }
    }
    String::from_utf8_lossy(&bytes).to_string()
}

// ============================================================================
// Hito B Oracle 1: Property-Based & Adversarial Falsification (`falsify`)
// ============================================================================

#[derive(Debug, Clone)]
pub struct FalsifyOracleOptions {
    pub files: Vec<String>,
    pub target_expr: Option<String>,
    pub seed: u64,
    pub sample_count: usize,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FalsifyReport {
    pub falsified: bool,
    pub runner: String,
    pub seed: u64,
    pub cases_tested: usize,
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_symbol_or_expr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_counterexample: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimal_counterexample: Option<Value>,
    pub shrink_steps: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_detail: Option<String>,
}

fn generate_adversarial_corpus(seed: u64, sample_count: usize) -> Vec<Value> {
    let cap = sample_count.clamp(8, 256);
    let mut items: Vec<Value> = vec![
        json!(0),
        json!(-1),
        json!(1),
        json!(10),
        json!(-10),
        json!(0.000_001),
        json!(-0.000_001),
        json!(9_007_199_254_740_991_i64),
        json!(-9_007_199_254_740_991_i64),
        json!("__EXO_NAN__"),
        json!("__EXO_INF__"),
        json!("__EXO_NINF__"),
    ];
    let mut rng = SplitMix64::new(seed);
    while items.len() < cap {
        let mode = rng.next_u64() % 4;
        let v = match mode {
            0 => json!(rng.next_i64_range(-1_000, 1_000)),
            1 => json!(rng.next_i64_range(-1_000_000_000, 1_000_000_000)),
            2 => json!(round2(rng.next_f64_symmetric(10_000.0))),
            _ => json!(round2(rng.next_f64_symmetric(1.0))),
        };
        items.push(v);
    }
    items.truncate(cap);
    items
}

pub fn run_falsify_oracle(
    workspace: &Workspace,
    opts: &FalsifyOracleOptions,
) -> Result<FalsifyReport> {
    let started = Instant::now();
    let repo = Path::new(&workspace.path);
    let seed = if opts.seed == 0 {
        DEFAULT_FALSIFY_SEED
    } else {
        opts.seed
    };
    let timeout_ms = if opts.timeout_ms == 0 {
        DEFAULT_ORACLE_TIMEOUT_MS
    } else {
        opts.timeout_ms
    };
    let _turn = HeavyTaskLock::acquire_patiently()?;
    let corpus = generate_adversarial_corpus(seed, opts.sample_count);
    let corpus_json = serde_json::to_string(&corpus)?;

    let first_file = opts
        .files
        .first()
        .map(|f| normalize_rel_path(Path::new(f.trim())))
        .filter(|f| !f.is_empty());

    // Python isolated falsification (`python -I -B` in `%TEMP%` -> zero writes to repo)
    if workspace.kind.starts_with("python")
        || first_file
            .as_deref()
            .is_some_and(|f| is_supported_python(Path::new(f)))
    {
        let sandbox = TempSandboxDir::create("falsify-py")?;
        let expr = opts
            .target_expr
            .clone()
            .unwrap_or_else(|| "isinstance(x, (int, float))".to_string());
        let repo_src = repo.join("src");
        let py_path_inject = if repo_src.is_dir() {
            repo_src.to_string_lossy().replace('\\', "\\\\")
        } else {
            repo.to_string_lossy().replace('\\', "\\\\")
        };

        let script = format!(
            r#"import json, math, sys
sys.path.insert(0, "{py_path_inject}")
raw_inputs = json.loads(r'''{corpus_json}''')
def decode(v):
    if v == "__EXO_NAN__": return float("nan")
    if v == "__EXO_INF__": return float("inf")
    if v == "__EXO_NINF__": return float("-inf")
    return v

def check(x):
    try:
        res = eval({expr_json}, {{"math": math, "__builtins__": __builtins__}}, {{"x": x}})
        return bool(res)
    except Exception:
        return False

tested = 0
for raw in raw_inputs:
    x = decode(raw)
    tested += 1
    if not check(x):
        shrunk = x
        steps = 0
        if isinstance(x, (int, float)) and math.isfinite(x):
            if not check(0):
                shrunk = 0; steps = 1
            else:
                lo, hi = 0.0, float(x)
                int_dom = float(x).is_integer()
                for _ in range(64):
                    if int_dom and abs(hi - lo) <= 1: break
                    mid = int((lo + hi) / 2) if int_dom else round((lo + hi) / 2.0, 4)
                    if mid == hi or mid == lo: break
                    steps += 1
                    if not check(mid): shrunk = mid; hi = mid
                    else: lo = mid
        fmt = lambda v: str(v) if isinstance(v, float) and not math.isfinite(v) else v
        print(json.dumps({{"falsified": True, "casesTested": tested, "raw": fmt(x), "minimal": fmt(shrunk), "shrinkSteps": steps}}))
        sys.exit(0)

print(json.dumps({{"falsified": False, "casesTested": tested, "shrinkSteps": 0}}))
"#,
            expr_json = serde_json::to_string(&expr)?
        );
        let script_path = sandbox.path.join("falsify_probe.py");
        fs::write(&script_path, script)?;
        let py_bin = resolve_python_exe(repo);
        let out = run_cmd_with_timeout(
            &py_bin,
            &["-B".to_string(), script_path.to_string_lossy().to_string()],
            &sandbox.path,
            timeout_ms,
        );
        if out.timed_out {
            return Ok(FalsifyReport {
                falsified: true,
                runner: "python-sandbox".to_string(),
                seed,
                cases_tested: 0,
                elapsed_ms: started.elapsed().as_millis() as u64,
                target_symbol_or_expr: Some(expr),
                raw_counterexample: None,
                minimal_counterexample: None,
                shrink_steps: 0,
                failure_detail: Some(format!(
                    "Python falsify runner timed out after {timeout_ms} ms"
                )),
            });
        }
        let parsed: Value = serde_json::from_str(out.stdout.lines().last().unwrap_or("{}"))
            .unwrap_or_else(|_| json!({ "falsified": !out.ok, "detail": out.stderr }));
        let falsified = parsed
            .get("falsified")
            .and_then(Value::as_bool)
            .unwrap_or(!out.ok);
        return Ok(FalsifyReport {
            falsified,
            runner: "python-sandbox".to_string(),
            seed,
            cases_tested: parsed
                .get("casesTested")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            elapsed_ms: started.elapsed().as_millis() as u64,
            target_symbol_or_expr: Some(expr),
            raw_counterexample: parsed.get("raw").cloned(),
            minimal_counterexample: parsed.get("minimal").cloned(),
            shrink_steps: parsed
                .get("shrinkSteps")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            failure_detail: falsified.then(|| {
                if !out.stderr.is_empty() {
                    out.stderr
                } else {
                    "Invariant falsified on generated boundary input".to_string()
                }
            }),
        });
    }

    // Rust workspace falsification via targeted `cargo test --lib` filter
    if workspace.kind.starts_with("rust")
        || first_file
            .as_deref()
            .is_some_and(|f| is_supported_rust(Path::new(f)))
    {
        let cargo_bin = resolve_cargo_exe();
        let mut args = vec!["test".to_string(), "--lib".to_string()];
        args.extend(cargo_jobs());
        if let Some(ref filter) = opts.target_expr
            && !filter.trim().is_empty()
        {
            args.push(filter.trim().to_string());
        }
        let out = run_cmd_with_timeout(&cargo_bin, &args, repo, timeout_ms.max(15_000));
        return Ok(FalsifyReport {
            falsified: !out.ok,
            runner: "cargo-test-lib".to_string(),
            seed,
            cases_tested: 1,
            elapsed_ms: started.elapsed().as_millis() as u64,
            target_symbol_or_expr: opts.target_expr.clone(),
            raw_counterexample: None,
            minimal_counterexample: None,
            shrink_steps: 0,
            failure_detail: (!out.ok).then(|| {
                format!("{}\n{}", out.stdout, out.stderr)
                    .chars()
                    .take(600)
                    .collect()
            }),
        });
    }

    // JS / TS isolated falsification in `%TEMP%\exo-sandbox-falsify-js-*`
    let sandbox = TempSandboxDir::create("falsify-js")?;
    let mut module_import_stmt = String::new();
    let mut auto_fn_detect = "const targetFn = null;".to_string();

    if let Some(ref rel) = first_file {
        let abs = repo.join(rel);
        if is_sensitive_path(&abs) {
            return Err(ExoError::PrivacyBlocked(format!(
                "Refusing to run falsify on sensitive file: {rel}"
            )));
        }
        if !abs.is_file() {
            return Err(ExoError::NotFound(format!("Target file not found: {rel}")));
        }
        let raw_src = fs::read_to_string(&abs)?;
        let stripped_mjs = strip_ts_types_for_eval(&abs, &raw_src);
        fs::write(sandbox.path.join("subject.mjs"), stripped_mjs)?;
        module_import_stmt =
            "import * as mod from './subject.mjs';\nObject.assign(globalThis, mod);".to_string();
        auto_fn_detect =
            "const targetFn = Object.values(mod).find((v) => typeof v === 'function') ?? null;"
                .to_string();
    }

    let expr_opt_json = serde_json::to_string(&opts.target_expr)?;
    let runner_mjs = format!(
        r#"{module_import_stmt}
{auto_fn_detect}
const rawInputs = {corpus_json};
const customExpr = {expr_opt_json};

function decode(v) {{
  if (v === "__EXO_NAN__") return Number.NaN;
  if (v === "__EXO_INF__") return Number.POSITIVE_INFINITY;
  if (v === "__EXO_NINF__") return Number.NEGATIVE_INFINITY;
  return v;
}}

function encode(v) {{
  if (typeof v === "number" && Number.isNaN(v)) return "NaN";
  if (v === Number.POSITIVE_INFINITY) return "Infinity";
  if (v === Number.NEGATIVE_INFINITY) return "-Infinity";
  if (Object.is(v, -0)) return "-0";
  return v;
}}

const predFn = customExpr
  ? new Function("x", "mod", `return Boolean(${{customExpr}});`)
  : null;

function check(x) {{
  try {{
    if (predFn) {{
      return predFn(x, typeof mod !== "undefined" ? mod : {{}});
    }}
    if (targetFn) {{
      const out = targetFn(x);
      if (typeof out === "number" && Number.isFinite(x) && Number.isNaN(out)) {{
        return {{ ok: false, reason: "Function returned NaN for finite numeric input" }};
      }}
      return true;
    }}
    return true;
  }} catch (err) {{
    return {{ ok: false, reason: String(err?.message || err) }};
  }}
}}

function passes(x) {{
  const r = check(x);
  return r === true || (typeof r === "object" && r !== null && r.ok !== false);
}}

let tested = 0;
for (const raw of rawInputs) {{
  const x = decode(raw);
  tested += 1;
  const verdict = check(x);
  const ok = verdict === true || (typeof verdict === "object" && verdict !== null && verdict.ok !== false);
  if (!ok) {{
    let best = x;
    let steps = 0;
    if (typeof x === "number") {{
      if (!Number.isFinite(x)) {{
        for (const p of [0, 1, -1]) {{
          steps += 1;
          if (!passes(p)) {{ best = p; break; }}
        }}
      }} else {{
        steps += 1;
        if (!passes(0)) {{
          best = 0;
        }} else {{
          const trunc = Math.trunc(best);
          if (trunc !== best) {{
            steps += 1;
            if (!passes(trunc)) best = trunc;
          }}
          let lo = 0;
          let hi = best;
          const intDomain = Number.isInteger(best);
          for (let i = 0; i < 64; i++) {{
            if (intDomain && Math.abs(hi - lo) <= 1) break;
            const midRaw = (lo + hi) * 0.5;
            const mid = intDomain
              ? Math.trunc(midRaw)
              : Math.round(midRaw * 1000) / 1000;
            if (Math.abs(mid - hi) < 1e-9 || Math.abs(mid - lo) < 1e-9) break;
            steps += 1;
            if (!passes(mid)) {{ best = mid; hi = mid; }}
            else {{ lo = mid; }}
          }}
        }}
      }}
    }}
    const finalVerdict = check(best);
    const reason = typeof finalVerdict === "object" && finalVerdict?.reason
      ? finalVerdict.reason
      : "Predicate evaluated to false";
    console.log(JSON.stringify({{
      falsified: true,
      casesTested: tested,
      raw: encode(x),
      minimal: encode(best),
      shrinkSteps: steps,
      reason
    }}));
    process.exit(0);
  }}
}}

console.log(JSON.stringify({{ falsified: false, casesTested: tested, shrinkSteps: 0 }}));
"#
    );

    let runner_path = sandbox.path.join("runner.mjs");
    fs::write(&runner_path, runner_mjs)?;
    let node_bin = resolve_node_exe();
    let out = run_cmd_with_timeout(
        &node_bin,
        &[runner_path.to_string_lossy().to_string()],
        &sandbox.path,
        timeout_ms,
    );

    if out.timed_out {
        return Ok(FalsifyReport {
            falsified: true,
            runner: "node-sandbox".to_string(),
            seed,
            cases_tested: 0,
            elapsed_ms: started.elapsed().as_millis() as u64,
            target_symbol_or_expr: opts.target_expr.clone().or(first_file),
            raw_counterexample: None,
            minimal_counterexample: None,
            shrink_steps: 0,
            failure_detail: Some(format!(
                "Node falsify micro-runner timed out after {timeout_ms} ms (possible infinite loop)"
            )),
        });
    }

    let last_line = out.stdout.lines().last().unwrap_or("{}");
    let parsed: Value = serde_json::from_str(last_line).unwrap_or_else(|_| {
        json!({
            "falsified": !out.ok,
            "casesTested": 0,
            "reason": if out.stderr.is_empty() { out.stdout.clone() } else { out.stderr.clone() }
        })
    });
    let falsified = parsed
        .get("falsified")
        .and_then(Value::as_bool)
        .unwrap_or(!out.ok);

    Ok(FalsifyReport {
        falsified,
        runner: "node-sandbox".to_string(),
        seed,
        cases_tested: parsed
            .get("casesTested")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize,
        elapsed_ms: started.elapsed().as_millis() as u64,
        target_symbol_or_expr: opts.target_expr.clone().or(first_file),
        raw_counterexample: parsed.get("raw").cloned(),
        minimal_counterexample: parsed.get("minimal").cloned(),
        shrink_steps: parsed
            .get("shrinkSteps")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize,
        failure_detail: falsified.then(|| {
            parsed
                .get("reason")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .unwrap_or_else(|| out.stderr.chars().take(400).collect())
        }),
    })
}

// ============================================================================
// Hito B Oracle 2: Statistical Micro-Benchmarking (`bench` -> p50 / p95 / CV%)
// ============================================================================

#[derive(Debug, Clone)]
pub struct BenchOracleOptions {
    pub files: Vec<String>,
    pub target_expr: Option<String>,
    pub iterations: usize,
    pub warmup: usize,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchStats {
    pub samples: usize,
    pub min_us: f64,
    pub p50_us: f64,
    pub p95_us: f64,
    pub max_us: f64,
    pub mean_us: f64,
    pub cv_pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchReport {
    pub ok: bool,
    pub runner: String,
    pub warmup_iterations: usize,
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_symbol_or_expr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stats: Option<BenchStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub fn compute_latency_percentiles(samples_us: &[f64]) -> Option<BenchStats> {
    if samples_us.is_empty() {
        return None;
    }
    let mut sorted: Vec<f64> = samples_us
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .collect();
    if sorted.is_empty() {
        return None;
    }
    sorted.sort_by(|a, b| a.total_cmp(b));
    let n = sorted.len();
    let min_us = round2(sorted[0]);
    let max_us = round2(sorted[n - 1]);
    let p50_idx = ((n - 1) * 50) / 100;
    let p95_idx = ((n - 1) * 95) / 100;
    let p50_us = round2(sorted[p50_idx]);
    let p95_us = round2(sorted[p95_idx]);
    let mean = sorted.iter().sum::<f64>() / (n as f64);
    let variance = sorted
        .iter()
        .map(|x| {
            let d = *x - mean;
            d * d
        })
        .sum::<f64>()
        / (n as f64);
    let stddev = variance.sqrt();
    let cv_pct = if mean > 1e-9 {
        round2((stddev / mean) * 100.0)
    } else {
        0.0
    };
    Some(BenchStats {
        samples: n,
        min_us,
        p50_us,
        p95_us,
        max_us,
        mean_us: round2(mean),
        cv_pct,
    })
}

pub fn run_bench_oracle(workspace: &Workspace, opts: &BenchOracleOptions) -> Result<BenchReport> {
    let started = Instant::now();
    let repo = Path::new(&workspace.path);
    // Also so that nothing else moves the times that are measured.
    let _turn = HeavyTaskLock::acquire_patiently()?;
    let iterations = opts.iterations.clamp(10, 5_000);
    let warmup = opts.warmup.clamp(5, 500);
    let timeout_ms = if opts.timeout_ms == 0 {
        DEFAULT_ORACLE_TIMEOUT_MS
    } else {
        opts.timeout_ms
    };
    let first_file = opts
        .files
        .first()
        .map(|f| normalize_rel_path(Path::new(f.trim())))
        .filter(|f| !f.is_empty());

    // Python micro-benchmark runner (`time.perf_counter_ns()`)
    if workspace.kind.starts_with("python")
        || first_file
            .as_deref()
            .is_some_and(|f| is_supported_python(Path::new(f)))
    {
        let sandbox = TempSandboxDir::create("bench-py")?;
        let expr = opts
            .target_expr
            .clone()
            .unwrap_or_else(|| "sum(range(64))".to_string());
        let repo_src = repo.join("src");
        let py_path_inject = if repo_src.is_dir() {
            repo_src.to_string_lossy().replace('\\', "\\\\")
        } else {
            repo.to_string_lossy().replace('\\', "\\\\")
        };
        let script = format!(
            r#"import json, sys, time
sys.path.insert(0, "{py_path_inject}")
code_obj = compile({expr_json}, "<bench>", "eval")
ns = {{}}
for _ in range({warmup}):
    eval(code_obj, ns, ns)
samples = []
for _ in range({iterations}):
    t0 = time.perf_counter_ns()
    eval(code_obj, ns, ns)
    samples.append((time.perf_counter_ns() - t0) / 1000.0)
print(json.dumps({{"samplesUs": samples}}))
"#,
            expr_json = serde_json::to_string(&expr)?
        );
        let script_path = sandbox.path.join("bench_probe.py");
        fs::write(&script_path, script)?;
        let py_bin = resolve_python_exe(repo);
        let out = run_cmd_with_timeout(
            &py_bin,
            &["-B".to_string(), script_path.to_string_lossy().to_string()],
            &sandbox.path,
            timeout_ms,
        );
        if !out.ok {
            return Ok(BenchReport {
                ok: false,
                runner: "python-sandbox".to_string(),
                warmup_iterations: warmup,
                elapsed_ms: started.elapsed().as_millis() as u64,
                target_symbol_or_expr: Some(expr),
                stats: None,
                error: Some(if out.timed_out {
                    format!("Benchmark timed out after {timeout_ms} ms")
                } else {
                    out.stderr
                }),
            });
        }
        let parsed: Value =
            serde_json::from_str(out.stdout.lines().last().unwrap_or("{}")).unwrap_or_default();
        let samples: Vec<f64> = parsed
            .get("samplesUs")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_f64).collect())
            .unwrap_or_default();
        let stats = compute_latency_percentiles(&samples);
        return Ok(BenchReport {
            ok: stats.is_some(),
            runner: "python-sandbox".to_string(),
            warmup_iterations: warmup,
            elapsed_ms: started.elapsed().as_millis() as u64,
            target_symbol_or_expr: Some(expr),
            stats,
            error: None,
        });
    }

    // JS / TS high-resolution micro-benchmark runner (`process.hrtime.bigint()`)
    let sandbox = TempSandboxDir::create("bench-js")?;
    let mut module_import_stmt = String::new();
    let mut default_call = "const benchFn = () => 0;".to_string();

    if let Some(ref rel) = first_file {
        let abs = repo.join(rel);
        if is_sensitive_path(&abs) {
            return Err(ExoError::PrivacyBlocked(format!(
                "Refusing to benchmark sensitive file: {rel}"
            )));
        }
        if !abs.is_file() {
            return Err(ExoError::NotFound(format!("Target file not found: {rel}")));
        }
        let raw_src = fs::read_to_string(&abs)?;
        let stripped_mjs = strip_ts_types_for_eval(&abs, &raw_src);
        fs::write(sandbox.path.join("subject.mjs"), stripped_mjs)?;
        module_import_stmt =
            "import * as mod from './subject.mjs';\nObject.assign(globalThis, mod);".to_string();
        default_call =
            "const firstFn = Object.values(mod).find((v) => typeof v === 'function');\nconst benchFn = firstFn ? () => firstFn(42) : () => 0;".to_string();
    }

    let expr_json = serde_json::to_string(&opts.target_expr)?;
    let runner_mjs = format!(
        r#"{module_import_stmt}
{default_call}
const customExpr = {expr_json};
const fn = customExpr ? new Function(`return (${{customExpr}});`) : benchFn;

for (let i = 0; i < {warmup}; i++) {{
  fn();
}}
const samplesUs = new Array({iterations});
for (let i = 0; i < {iterations}; i++) {{
  const t0 = process.hrtime.bigint();
  fn();
  const dtNs = Number(process.hrtime.bigint() - t0);
  samplesUs[i] = dtNs / 1000.0;
}}
console.log(JSON.stringify({{ samplesUs }}));
"#
    );

    let runner_path = sandbox.path.join("bench.mjs");
    fs::write(&runner_path, runner_mjs)?;
    let node_bin = resolve_node_exe();
    let out = run_cmd_with_timeout(
        &node_bin,
        &[runner_path.to_string_lossy().to_string()],
        &sandbox.path,
        timeout_ms,
    );

    if !out.ok {
        return Ok(BenchReport {
            ok: false,
            runner: "node-sandbox".to_string(),
            warmup_iterations: warmup,
            elapsed_ms: started.elapsed().as_millis() as u64,
            target_symbol_or_expr: opts.target_expr.clone().or(first_file),
            stats: None,
            error: Some(if out.timed_out {
                format!("Node benchmark timed out after {timeout_ms} ms")
            } else {
                out.stderr
            }),
        });
    }

    let parsed: Value =
        serde_json::from_str(out.stdout.lines().last().unwrap_or("{}")).unwrap_or_default();
    let samples: Vec<f64> = parsed
        .get("samplesUs")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_f64).collect())
        .unwrap_or_default();
    let stats = compute_latency_percentiles(&samples);

    Ok(BenchReport {
        ok: stats.is_some(),
        runner: "node-sandbox".to_string(),
        warmup_iterations: warmup,
        elapsed_ms: started.elapsed().as_millis() as u64,
        target_symbol_or_expr: opts.target_expr.clone().or(first_file),
        stats,
        error: None,
    })
}

// ============================================================================
// Hito C Oracle 3: Diff-Scoped `oxc_ast` Operator Mutation Testing (`mutate`)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AstMutantCandidate {
    pub id: String,
    pub line: usize,
    pub original_op: String,
    pub mutated_op: String,
    #[serde(skip)]
    pub mutated_source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MutantOutcome {
    pub id: String,
    pub file: String,
    pub line: usize,
    pub original_op: String,
    pub mutated_op: String,
    /// `"killed" | "survived" | "timed_out"`
    pub status: String,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MutationReport {
    pub ok: bool,
    pub target_file: String,
    pub diff_scoped: bool,
    pub total_mutants: usize,
    pub killed: usize,
    pub survived: usize,
    pub timed_out: usize,
    pub mutation_score_pct: f64,
    pub baseline_restored: bool,
    pub elapsed_ms: u64,
    pub test_suites: Vec<String>,
    pub mutants: Vec<MutantOutcome>,
}

#[derive(Debug, Clone)]
pub struct MutationOracleOptions {
    pub files: Vec<String>,
    pub tests: Vec<String>,
    pub max_mutants: usize,
    pub timeout_ms: u64,
}

struct LineOffsets {
    starts: Vec<usize>,
}

impl LineOffsets {
    fn new(source: &str) -> Self {
        let mut starts = vec![0];
        for (i, b) in source.bytes().enumerate() {
            if b == b'\n' {
                starts.push(i + 1);
            }
        }
        Self { starts }
    }

    fn line_of(&self, byte_pos: u32) -> usize {
        let p = byte_pos as usize;
        match self.starts.binary_search(&p) {
            Ok(idx) => idx + 1,
            Err(idx) => idx.max(1),
        }
    }
}

fn find_operator_token_outside_comments(
    source: &str,
    gap_start: usize,
    gap_end: usize,
    op_str: &str,
) -> Option<(usize, usize)> {
    if gap_start >= gap_end || gap_end > source.len() || op_str.is_empty() {
        return None;
    }
    let slice = &source[gap_start..gap_end];
    let bytes = slice.as_bytes();
    let op_bytes = op_str.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if i + op_bytes.len() <= bytes.len() && &bytes[i..i + op_bytes.len()] == op_bytes {
            let abs_start = gap_start + i;
            let abs_end = abs_start + op_bytes.len();
            return Some((abs_start, abs_end));
        }
        i += 1;
    }
    None
}

struct AstMutantCollector<'a> {
    source: &'a str,
    lines: LineOffsets,
    allowed_lines: Option<&'a BTreeSet<usize>>,
    max_mutants: usize,
    raw_edits: Vec<(usize, usize, usize, &'static str, &'static str)>,
}

impl<'a> AstMutantCollector<'a> {
    fn line_allowed(&self, line: usize) -> bool {
        self.allowed_lines.is_none_or(|set| set.contains(&line))
    }

    fn push_edit(
        &mut self,
        start: usize,
        end: usize,
        line: usize,
        orig: &'static str,
        mutated: &'static str,
    ) {
        if self.raw_edits.len() < self.max_mutants && self.line_allowed(line) {
            self.raw_edits.push((start, end, line, orig, mutated));
        }
    }

    fn walk_stmts(&mut self, stmts: &[Statement<'_>]) {
        for s in stmts {
            if self.raw_edits.len() >= self.max_mutants {
                return;
            }
            self.walk_stmt(s);
        }
    }

    fn walk_func(&mut self, f: &Function<'_>) {
        if let Some(ref body) = f.body {
            self.walk_stmts(&body.statements);
        }
    }

    fn walk_stmt(&mut self, stmt: &Statement<'_>) {
        if self.raw_edits.len() >= self.max_mutants {
            return;
        }
        match stmt {
            Statement::BlockStatement(b) => self.walk_stmts(&b.body),
            Statement::ExpressionStatement(es) => self.walk_expr(&es.expression),
            Statement::ReturnStatement(r) => {
                if let Some(ref arg) = r.argument {
                    self.walk_expr(arg);
                }
            }
            Statement::IfStatement(ifs) => {
                self.walk_expr(&ifs.test);
                self.walk_stmt(&ifs.consequent);
                if let Some(ref alt) = ifs.alternate {
                    self.walk_stmt(alt);
                }
            }
            Statement::ForStatement(fs_node) => {
                if let Some(ref t) = fs_node.test {
                    self.walk_expr(t);
                }
                if let Some(ref u) = fs_node.update {
                    self.walk_expr(u);
                }
                self.walk_stmt(&fs_node.body);
            }
            Statement::WhileStatement(w) => {
                self.walk_expr(&w.test);
                self.walk_stmt(&w.body);
            }
            Statement::DoWhileStatement(dw) => {
                self.walk_stmt(&dw.body);
                self.walk_expr(&dw.test);
            }
            Statement::SwitchStatement(sw) => {
                self.walk_expr(&sw.discriminant);
                for c in &sw.cases {
                    if let Some(ref t) = c.test {
                        self.walk_expr(t);
                    }
                    self.walk_stmts(&c.consequent);
                }
            }
            Statement::TryStatement(tr) => {
                self.walk_stmts(&tr.block.body);
                if let Some(ref h) = tr.handler {
                    self.walk_stmts(&h.body.body);
                }
            }
            Statement::ExportDeclaration(exp) => self.walk_decl(&exp.declaration),
            Statement::ExportDefaultDeclaration(exp) => {
                if let ExportDefaultDeclarationKind::FunctionDeclaration(f) = &exp.declaration {
                    self.walk_func(f);
                } else if let Some(e) = exp.declaration.as_expression() {
                    self.walk_expr(e);
                }
            }
            _ => {
                if let Some(decl) = stmt.as_declaration() {
                    self.walk_decl(decl);
                }
            }
        }
    }

    fn walk_decl(&mut self, decl: &Declaration<'_>) {
        match decl {
            Declaration::FunctionDeclaration(f) => self.walk_func(f),
            Declaration::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    if let Some(ref init) = d.init {
                        self.walk_expr(init);
                    }
                }
            }
            Declaration::ClassDeclaration(c) => {
                for el in &c.body.body {
                    if let ClassElement::MethodDefinition(m) = el {
                        self.walk_func(&m.value);
                    }
                }
            }
            _ => {}
        }
    }

    fn walk_expr(&mut self, expr: &Expression<'_>) {
        if self.raw_edits.len() >= self.max_mutants {
            return;
        }
        match expr {
            Expression::BinaryExpression(bin) => {
                let replacement = match bin.operator {
                    BinaryOperator::GreaterThan => Some((">", ">=")),
                    BinaryOperator::GreaterEqualThan => Some((">=", ">")),
                    BinaryOperator::LessThan => Some(("<", "<=")),
                    BinaryOperator::LessEqualThan => Some(("<=", "<")),
                    BinaryOperator::StrictEquality => Some(("===", "!==")),
                    BinaryOperator::StrictInequality => Some(("!==", "===")),
                    BinaryOperator::Equality => Some(("==", "!=")),
                    BinaryOperator::Inequality => Some(("!=", "==")),
                    BinaryOperator::Addition => Some(("+", "-")),
                    BinaryOperator::Subtraction => Some(("-", "+")),
                    BinaryOperator::Multiplication => Some(("*", "/")),
                    _ => None,
                };
                if let Some((orig, mutated)) = replacement
                    && let Some((s, e)) = find_operator_token_outside_comments(
                        self.source,
                        bin.left.span().end as usize,
                        bin.right.span().start as usize,
                        orig,
                    )
                {
                    let line = self.lines.line_of(s as u32);
                    self.push_edit(s, e, line, orig, mutated);
                }
                self.walk_expr(&bin.left);
                self.walk_expr(&bin.right);
            }
            Expression::LogicalExpression(log) => {
                let replacement = match log.operator {
                    LogicalOperator::And => Some(("&&", "||")),
                    LogicalOperator::Or => Some(("||", "&&")),
                    LogicalOperator::Coalesce => None,
                };
                if let Some((orig, mutated)) = replacement
                    && let Some((s, e)) = find_operator_token_outside_comments(
                        self.source,
                        log.left.span().end as usize,
                        log.right.span().start as usize,
                        orig,
                    )
                {
                    let line = self.lines.line_of(s as u32);
                    self.push_edit(s, e, line, orig, mutated);
                }
                self.walk_expr(&log.left);
                self.walk_expr(&log.right);
            }
            Expression::BooleanLiteral(bl) => {
                let s = bl.span.start as usize;
                let e = bl.span.end as usize;
                let line = self.lines.line_of(bl.span.start);
                if bl.value {
                    self.push_edit(s, e, line, "true", "false");
                } else {
                    self.push_edit(s, e, line, "false", "true");
                }
            }
            Expression::ConditionalExpression(c) => {
                self.walk_expr(&c.test);
                self.walk_expr(&c.consequent);
                self.walk_expr(&c.alternate);
            }
            Expression::UnaryExpression(u) => self.walk_expr(&u.argument),
            Expression::ParenthesizedExpression(p) => self.walk_expr(&p.expression),
            Expression::CallExpression(call) => {
                self.walk_expr(&call.callee);
                for a in &call.arguments {
                    if let Some(e) = a.as_expression() {
                        self.walk_expr(e);
                    }
                }
            }
            Expression::ArrowFunctionExpression(arrow) => match &arrow.body {
                ArrowFunctionBody::FunctionBody(fb) => self.walk_stmts(&fb.statements),
                other => {
                    if let Some(e) = other.as_expression() {
                        self.walk_expr(e);
                    }
                }
            },
            Expression::FunctionExpression(f) => self.walk_func(f),
            Expression::AssignmentExpression(a) => self.walk_expr(&a.right),
            Expression::TSAsExpression(t) => self.walk_expr(&t.expression),
            Expression::TSSatisfiesExpression(t) => self.walk_expr(&t.expression),
            Expression::TSNonNullExpression(t) => self.walk_expr(&t.expression),
            _ => {}
        }
    }
}

/// Generates up to `max_mutants` (`<= 8`) syntax-verified `oxc_ast` operator/boolean mutants,
/// strictly ignoring comments, string literals, and TypeScript type annotations.
pub fn collect_js_ts_ast_mutants(
    path: &Path,
    source: &str,
    allowed_lines: Option<&BTreeSet<usize>>,
    max_mutants: usize,
) -> Vec<AstMutantCandidate> {
    if !is_supported_js_ts(path) {
        return Vec::new();
    }
    let cap = max_mutants.clamp(1, 8);
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::ts());
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if !parsed.diagnostics.is_empty() {
        return Vec::new();
    }

    let mut collector = AstMutantCollector {
        source,
        lines: LineOffsets::new(source),
        allowed_lines,
        max_mutants: cap,
        raw_edits: Vec::new(),
    };
    collector.walk_stmts(&parsed.program.body);

    let mut out = Vec::with_capacity(collector.raw_edits.len());
    for (idx, (start, end, line, orig, mutated)) in collector.raw_edits.into_iter().enumerate() {
        let mut candidate_src = String::with_capacity(source.len() + 4);
        candidate_src.push_str(&source[..start]);
        candidate_src.push_str(mutated);
        candidate_src.push_str(&source[end..]);

        // Double-verify mutant syntax with `oxc_parser`
        let check_alloc = Allocator::default();
        let check_parsed = Parser::new(&check_alloc, &candidate_src, source_type).parse();
        if check_parsed.diagnostics.is_empty() {
            out.push(AstMutantCandidate {
                id: format!("m{}", idx + 1),
                line,
                original_op: orig.to_string(),
                mutated_op: mutated.to_string(),
                mutated_source: candidate_src,
            });
        }
    }
    out
}

fn collect_git_changed_lines(repo: &Path, rel_file: &str) -> Option<BTreeSet<usize>> {
    find_git_root(repo)?;
    let diff = run_git(repo, &["diff", "--unified=0", "--", rel_file])?;
    let mut lines = BTreeSet::new();
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("@@ ")
            && let Some((_, plus_part)) = rest.split_once('+')
        {
            let range_tok = plus_part.split_whitespace().next().unwrap_or("");
            let (start_s, count_s) = range_tok.split_once(',').unwrap_or((range_tok, "1"));
            if let (Ok(start), Ok(count)) = (start_s.parse::<usize>(), count_s.parse::<usize>()) {
                for l in start..start.saturating_add(count) {
                    lines.insert(l);
                }
            }
        }
    }
    (!lines.is_empty()).then_some(lines)
}

struct RestoreCheckpointOnDrop<'a> {
    paths: &'a ControlPaths,
    checkpoint_id: String,
}

impl Drop for RestoreCheckpointOnDrop<'_> {
    fn drop(&mut self) {
        let _ = restore_checkpoint(self.paths, &self.checkpoint_id);
    }
}

fn is_frozen_file(workspace: &Workspace, rel: &str) -> bool {
    let norm = rel.replace('\\', "/");
    workspace.invariants.as_ref().is_some_and(|inv| {
        inv.frozen_files
            .iter()
            .any(|f| f.replace('\\', "/").eq_ignore_ascii_case(&norm))
    })
}

/// Generates up to `max_mutants` (`<= 8`) syntax-verified Rust operator mutants
/// (`==`<->`!=`, `<`<->`<=`, `>`<->`>=`, `+`<->`-`, `&&`<->`||`), ignoring comments,
/// strings, raw strings, char literals, `#[cfg(test)]` blocks, `use` lines, and arrows.
pub fn collect_rust_ast_mutants(
    source: &str,
    allowed_lines: Option<&BTreeSet<usize>>,
    max_mutants: usize,
) -> Vec<AstMutantCandidate> {
    let cap = max_mutants.clamp(1, 8);
    let bytes = source.as_bytes();
    let len = bytes.len();
    let lines = LineOffsets::new(source);

    // Never mutate unit-test assertions inside `#[cfg(test)]`
    let test_mod_start = source.find("#[cfg(test)]").unwrap_or(len);

    let mut raw_edits: Vec<(usize, usize, usize, &'static str, &'static str)> = Vec::new();
    let mut i = 0usize;
    let mut block_comment_depth = 0usize;
    let mut line_start_idx = 0usize;

    while i < test_mod_start && raw_edits.len() < cap * 2 {
        let b = bytes[i];
        if b == b'\n' {
            line_start_idx = i + 1;
            i += 1;
            continue;
        }
        if block_comment_depth > 0 {
            if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                block_comment_depth += 1;
                i += 2;
            } else if b == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                block_comment_depth -= 1;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            block_comment_depth = 1;
            i += 2;
            continue;
        }
        let line_prefix = source[line_start_idx..i].trim_start();
        if line_prefix.starts_with("use ")
            || line_prefix.starts_with("pub use ")
            || line_prefix.starts_with('#')
        {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        let raw_start = if b == b'r' {
            Some(i + 1)
        } else if b == b'b' && i + 1 < len && bytes[i + 1] == b'r' {
            Some(i + 2)
        } else {
            None
        };
        if let Some(mut j) = raw_start {
            let mut hashes = 0usize;
            while j < len && bytes[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < len && bytes[j] == b'"' {
                j += 1;
                while j < len {
                    if bytes[j] == b'"' {
                        let mut h = 0usize;
                        while h < hashes && j + 1 + h < len && bytes[j + 1 + h] == b'#' {
                            h += 1;
                        }
                        if h == hashes {
                            j += 1 + hashes;
                            break;
                        }
                    }
                    j += 1;
                }
                i = j;
                continue;
            }
        }
        if b == b'"' {
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if b == b'\'' {
            if i + 1 < len && bytes[i + 1] == b'\\' {
                let mut j = i + 2;
                while j < len && bytes[j] != b'\'' && bytes[j] != b'\n' && j - i <= 12 {
                    j += 1;
                }
                if j < len && bytes[j] == b'\'' {
                    i = j + 1;
                    continue;
                }
            } else if i + 2 < len && bytes[i + 2] == b'\'' && bytes[i + 1] != b'\n' {
                i += 3;
                continue;
            }
            i += 1;
            continue;
        }

        let prev_b = if i > 0 { bytes[i - 1] } else { b' ' };
        let next_b = if i + 1 < len { bytes[i + 1] } else { b' ' };
        let next2_b = if i + 2 < len { bytes[i + 2] } else { b' ' };

        let candidate: Option<(usize, &'static str, &'static str)> = match (b, next_b) {
            (b'=', b'=') if prev_b != b'=' && next2_b != b'=' => Some((2, "==", "!=")),
            (b'!', b'=') => Some((2, "!=", "==")),
            (b'<', b'=') if prev_b != b'<' => Some((2, "<=", "<")),
            (b'>', b'=') if prev_b != b'>' => Some((2, ">=", ">")),
            (b'&', b'&') => Some((2, "&&", "||")),
            (b'|', b'|') => Some((2, "||", "&&")),
            (b'<', b' ') if prev_b == b' ' => Some((1, "<", "<=")),
            (b'>', b' ') if prev_b == b' ' => Some((1, ">", ">=")),
            (b'+', b' ') if prev_b == b' ' => Some((1, "+", "-")),
            (b'-', b' ') if prev_b == b' ' => Some((1, "-", "+")),
            _ => None,
        };

        if let Some((op_len, orig, mutated)) = candidate {
            let line = lines.line_of(i as u32);
            let allowed = allowed_lines.is_none_or(|set| set.contains(&line));
            if allowed {
                raw_edits.push((i, i + op_len, line, orig, mutated));
            }
            i += op_len;
            continue;
        }
        i += 1;
    }

    let mut out = Vec::with_capacity(cap);
    for (start, end, line, orig, mutated) in raw_edits {
        if out.len() >= cap {
            break;
        }
        let mut candidate_src = String::with_capacity(source.len() + 4);
        candidate_src.push_str(&source[..start]);
        candidate_src.push_str(mutated);
        candidate_src.push_str(&source[end..]);
        if validate_rust_syntax(&candidate_src).valid {
            out.push(AstMutantCandidate {
                id: format!("m{}", out.len() + 1),
                line,
                original_op: orig.to_string(),
                mutated_op: mutated.to_string(),
                mutated_source: candidate_src,
            });
        }
    }
    out
}

fn find_enclosing_cargo_root(start_dir: &Path, fallback: &Path) -> PathBuf {
    let mut cur = Some(start_dir);
    while let Some(d) = cur {
        if d.join("Cargo.toml").is_file() {
            if let Some(parent) = d.parent()
                && parent.join("Cargo.toml").is_file()
            {
                cur = Some(parent);
                continue;
            }
            return d.to_path_buf();
        }
        cur = d.parent();
    }
    fallback.to_path_buf()
}

pub fn run_mutation_oracle(
    paths: &ControlPaths,
    workspace: &Workspace,
    opts: &MutationOracleOptions,
) -> Result<MutationReport> {
    let started = Instant::now();
    workspace
        .policy_tier
        .ensure_mutable(&workspace.id, "tca_code_verify(mutate)", false)?;

    let target_rel = opts
        .files
        .first()
        .map(|f| normalize_rel_path(Path::new(f.trim())))
        .filter(|f| !f.is_empty())
        .ok_or_else(|| {
            ExoError::InvalidInput(
                "tca_code_verify(profile='mutate') requires at least 1 target JS/TS/Rust file in 'files'"
                    .to_string(),
            )
        })?;

    if is_frozen_file(workspace, &target_rel) {
        return Err(ExoError::ConstitutionalBlocked(format!(
            "Refusing to mutate frozen constitutional file: {target_rel}"
        )));
    }

    let repo = Path::new(&workspace.path);
    let repo_canon = fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    let target_abs = repo_canon.join(&target_rel);
    if is_sensitive_path(&target_abs) {
        return Err(ExoError::PrivacyBlocked(format!(
            "Refusing to mutate sensitive file: {target_rel}"
        )));
    }
    if !target_abs.is_file() {
        return Err(ExoError::NotFound(format!(
            "Mutation target file not found: {target_rel}"
        )));
    }

    let _turn = HeavyTaskLock::acquire_patiently()?;

    let is_rust = is_supported_rust(&target_abs);
    let timeout_ms = if opts.timeout_ms == 0 {
        DEFAULT_ORACLE_TIMEOUT_MS
    } else {
        opts.timeout_ms
    };

    let (test_prog, test_args, test_cwd, test_suites) = if is_rust {
        let cargo_root =
            find_enclosing_cargo_root(target_abs.parent().unwrap_or(&repo_canon), &repo_canon);
        let filter = opts
            .tests
            .first()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let mut args = vec!["test".to_string()];
        args.extend(cargo_jobs());
        let suites = if let Some(ref f) = filter {
            args.push(f.clone());
            vec![format!("cargo test {f}")]
        } else {
            vec!["cargo test --workspace".to_string()]
        };
        (
            find_tool_binary(&["CARGO"], &["cargo.exe", "cargo"])
                .unwrap_or_else(|| PathBuf::from("cargo")),
            args,
            cargo_root,
            suites,
        )
    } else {
        let mut suites: Vec<String> = opts
            .tests
            .iter()
            .map(|t| normalize_rel_path(Path::new(t.trim())))
            .filter(|t| !t.is_empty())
            .collect();
        if suites.is_empty() {
            let g = build_import_graph_cached(&repo_canon, Some(&paths.ast_cache_dir));
            if is_test_rel(&target_rel) {
                suites.push(target_rel.clone());
            } else {
                let (direct, trans) = collect_transitive_tests(&g, &target_rel);
                suites.extend(direct.into_iter().chain(trans.into_iter().take(3)));
            }
        }
        if suites.is_empty() {
            return Err(ExoError::InvalidInput(format!(
                "No test suites found or inferred for '{target_rel}'; pass 'tests' explicitly"
            )));
        }
        let node_bin = resolve_node_exe();
        let vitest_mjs = repo_canon
            .join("node_modules")
            .join("vitest")
            .join("vitest.mjs");
        let args = if vitest_mjs.is_file() {
            let mut a = vec![vitest_mjs.to_string_lossy().to_string(), "run".to_string()];
            a.extend(suites.iter().cloned());
            a
        } else {
            let mut a = vec!["--test".to_string()];
            a.extend(suites.iter().cloned());
            a
        };
        (node_bin, args, repo_canon.clone(), suites)
    };

    let baseline_timeout = if is_rust {
        timeout_ms.max(45_000) * 2
    } else {
        timeout_ms * 3
    };
    let baseline_run = run_cmd_with_timeout(&test_prog, &test_args, &test_cwd, baseline_timeout);
    if !baseline_run.ok {
        return Err(ExoError::InvalidInput(format!(
            "Baseline test suite failed before mutation testing: {}",
            if baseline_run.stderr.is_empty() {
                baseline_run.stdout.chars().take(300).collect::<String>()
            } else {
                baseline_run.stderr.chars().take(300).collect::<String>()
            }
        )));
    }

    let original_src = fs::read_to_string(&target_abs)?;
    let changed_lines = collect_git_changed_lines(&repo_canon, &target_rel);
    let diff_scoped = changed_lines.is_some();
    let mut candidates = if is_rust {
        collect_rust_ast_mutants(
            &original_src,
            changed_lines.as_ref(),
            opts.max_mutants.clamp(1, 8),
        )
    } else {
        collect_js_ts_ast_mutants(
            &target_abs,
            &original_src,
            changed_lines.as_ref(),
            opts.max_mutants.clamp(1, 8),
        )
    };
    if candidates.is_empty() && diff_scoped {
        candidates = if is_rust {
            collect_rust_ast_mutants(&original_src, None, opts.max_mutants.clamp(1, 8))
        } else {
            collect_js_ts_ast_mutants(
                &target_abs,
                &original_src,
                None,
                opts.max_mutants.clamp(1, 8),
            )
        };
    }

    let cp = create_checkpoint(
        paths,
        &repo_canon,
        "mutation-oracle-baseline",
        std::slice::from_ref(&target_rel),
    )?;
    let guard = RestoreCheckpointOnDrop {
        paths,
        checkpoint_id: cp.id.clone(),
    };

    let mutant_timeout = if is_rust {
        timeout_ms.max(30_000)
    } else {
        timeout_ms
    };
    let mut killed = 0usize;
    let mut survived = 0usize;
    let mut timed_out = 0usize;
    let mut outcomes = Vec::with_capacity(candidates.len());

    for mutant in candidates {
        fs::write(&target_abs, &mutant.mutated_source)?;
        let run = run_cmd_with_timeout(&test_prog, &test_args, &test_cwd, mutant_timeout);
        let status = if run.timed_out {
            timed_out += 1;
            "timed_out"
        } else if !run.ok {
            killed += 1;
            "killed"
        } else {
            survived += 1;
            "survived"
        };
        outcomes.push(MutantOutcome {
            id: mutant.id,
            file: target_rel.clone(),
            line: mutant.line,
            original_op: mutant.original_op,
            mutated_op: mutant.mutated_op,
            status: status.to_string(),
            elapsed_ms: run.ms,
        });
    }

    let restore_rep = restore_checkpoint(paths, &guard.checkpoint_id)?;
    drop(guard);

    let total_mutants = outcomes.len();
    let detected = killed + timed_out;
    let mutation_score_pct = if total_mutants == 0 {
        100.0
    } else {
        round2((detected as f64 / total_mutants as f64) * 100.0)
    };

    Ok(MutationReport {
        ok: survived == 0,
        target_file: target_rel,
        diff_scoped,
        total_mutants,
        killed,
        survived,
        timed_out,
        mutation_score_pct,
        baseline_restored: restore_rep.restored.len() == 1,
        elapsed_ms: started.elapsed().as_millis() as u64,
        test_suites,
        mutants: outcomes,
    })
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandExecReport {
    pub ok: bool,
    pub timed_out: bool,
    pub exit_code: i32,
    pub elapsed_ms: u64,
    pub cwd: String,
    pub shell: String,
    /// The middle of `stdout` or `stderr` was dropped; both ends are always kept.
    pub output_truncated: bool,
    /// What was removed because it only reported success.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub condensed: Option<String>,
    /// Where to read the full output (`domain: "result"`), present when any of it is missing here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_count: Option<usize>,
    /// Located failures of a known command whose output had to be cut.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<Diagnostic>,
    /// JSON bytes of output left out of this report.
    #[serde(skip)]
    pub omitted_bytes: usize,
    pub stdout: String,
    pub stderr: String,
}

/// Room for the output of a command, as JSON, inside the default reply budget.
const EXEC_TEXT_BYTES: usize = 4_600;
const EXEC_DIAGNOSTIC_BYTES: usize = 2_400;

/// Universal governed local command execution (`powershell` or `cmd`) inside ANY workspace or path
/// on the machine, protected by `PolicyTier`, hard `child.kill()` timeout (`<= 60s`), `ZERO_COST_ENV`,
/// stripped secret env vars, and automatic secret redaction on `stdout`/`stderr`.
pub fn run_governed_command(
    paths: &ControlPaths,
    workspace: &Workspace,
    command_str: &str,
    shell: Option<&str>,
    timeout_ms: u64,
) -> Result<CommandExecReport> {
    let cmd_clean = command_str.trim();
    if cmd_clean.is_empty() {
        return Err(ExoError::InvalidInput(
            "exec requires a non-empty 'command' string".to_string(),
        ));
    }
    workspace
        .policy_tier
        .ensure_mutable(&workspace.id, "exo_sys_and_memory(exec)", false)?;

    let cwd = Path::new(&workspace.path);
    if !cwd.is_dir() {
        return Err(ExoError::NotFound(format!(
            "Execution working directory does not exist: {}",
            cwd.display()
        )));
    }

    let cap_ms = if timeout_ms == 0 {
        15_000
    } else {
        timeout_ms.clamp(1_000, 60_000)
    };
    let (program, args, shell_name) = shell_invocation(cmd_clean, shell);
    // A build is a build, whoever starts it.
    let _turn = cmd_clean
        .contains("cargo ")
        .then(HeavyTaskLock::acquire_patiently)
        .transpose()?;
    let out = run_cmd_with_timeout(&program, &args, cwd, cap_ms);
    let mut report = CommandExecReport {
        ok: out.ok,
        timed_out: out.timed_out,
        exit_code: out.exit_code,
        elapsed_ms: out.ms,
        cwd: cwd.to_string_lossy().to_string(),
        shell: shell_name,
        output_truncated: false,
        condensed: None,
        result_id: None,
        error_count: None,
        diagnostics: Vec::new(),
        omitted_bytes: 0,
        stdout: out.stdout,
        stderr: out.stderr,
    };
    shorten_output(paths, cmd_clean, &mut report);
    Ok(report)
}

/// Leaves out what the model does not need, but only once the full text is stored.
fn shorten_output(paths: &ControlPaths, command: &str, report: &mut CommandExecReport) {
    let size = |r: &CommandExecReport| json_len(&r.stdout) + json_len(&r.stderr);
    let full_size = size(report);
    let kind = classify(command);
    let failures = match kind {
        Some(kind) if !report.ok => diagnose(kind, &report.stdout, &report.stderr),
        _ => Vec::new(),
    };
    // A failure no parser understood is never filtered.
    let condensed = kind
        .filter(|_| report.ok || !failures.is_empty())
        .and_then(|kind| condense(kind, &report.stdout, &report.stderr))
        // Output that fits is only touched for a real gain.
        .filter(|c| {
            full_size > EXEC_TEXT_BYTES
                || (json_len(&c.stdout) + json_len(&c.stderr)) * 5 <= full_size * 4
        });
    if condensed.is_none() && full_size <= EXEC_TEXT_BYTES {
        return;
    }

    let full = match (report.stdout.is_empty(), report.stderr.is_empty()) {
        (_, true) => report.stdout.clone(),
        (true, false) => report.stderr.clone(),
        _ => format!("{}\n[stderr]\n{}", report.stdout, report.stderr),
    };
    report.result_id = store_result(paths, &full).ok();
    if let Some(short) = condensed.filter(|_| report.result_id.is_some()) {
        report.stdout = short.stdout;
        report.stderr = short.stderr;
        report.condensed = Some(short.note);
    }

    if size(report) > EXEC_TEXT_BYTES {
        let mut room = EXEC_TEXT_BYTES;
        if !failures.is_empty() {
            report.error_count = Some(failures.len());
            let mut used = 0;
            for failure in failures {
                used += serde_json::to_string(&failure).map_or(0, |raw| raw.len() + 1);
                if used > EXEC_DIAGNOSTIC_BYTES {
                    break;
                }
                room = EXEC_TEXT_BYTES - used;
                report.diagnostics.push(failure);
            }
        }
        let (out_len, err_len) = (json_len(&report.stdout), json_len(&report.stderr));
        let err_room = err_len.min((room / 3).max(room.saturating_sub(out_len)));
        let (stdout, out_cut) = fit(&report.stdout, room - err_room);
        let (stderr, err_cut) = fit(&report.stderr, err_room);
        report.output_truncated = out_cut || err_cut;
        report.stdout = stdout;
        report.stderr = stderr;
    }
    report.omitted_bytes = full_size.saturating_sub(size(report));
}
