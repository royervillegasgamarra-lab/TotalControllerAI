use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use exo_core::config::{ControlPaths, normalize_rel_path};
use exo_core::git_info::{find_git_root, run_git, sha256_file};
use exo_core::privacy::elide_middle;
use exo_core::proc::strip_ansi;
use exo_core::results::store_result;
use exo_core::task::{self, Phase};
use exo_core::workspaces::Workspace;
use exo_system::{HeavyTaskLock, RamAdmissionMode, check_ram_admission};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::condense::fit;
use crate::diagnostics::{
    Diagnostic, parse_eslint, parse_libtest, parse_mypy, parse_node_tap, parse_pytest, parse_ruff,
    parse_rustc, parse_tsc, parse_vitest,
};
use crate::graph::{
    build_import_graph_cached, collect_transitive_tests, detect_boundary_violations, is_test_rel,
};
use crate::oracles::{
    BenchOracleOptions, DEFAULT_FALSIFY_SEED, DEFAULT_ORACLE_TIMEOUT_MS, FalsifyOracleOptions,
    MutationOracleOptions, cargo_jobs, run_bench_oracle, run_cmd_with_timeout, run_falsify_oracle,
    run_mutation_oracle,
};
use crate::parser::{SKIP_DIR_NAMES, is_supported_js_ts};

const DEFAULT_VERIFY_STEP_TIMEOUT_MS: u64 = 90_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VerifyProfile {
    #[default]
    Standard,
    Falsify,
    Mutate,
    Bench,
}

impl VerifyProfile {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("falsify" | "property") => Self::Falsify,
            Some("mutate" | "mutation") => Self::Mutate,
            Some("bench" | "benchmark") => Self::Bench,
            _ => Self::Standard,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Falsify => "falsify",
            Self::Mutate => "mutate",
            Self::Bench => "bench",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct VerifyOptions {
    pub profile: VerifyProfile,
    pub files: Vec<String>,
    pub tests: Vec<String>,
    pub auto_tests: bool,
    pub fix: bool,
    pub readiness: bool,
    pub skip_format: bool,
    pub skip_lint: bool,
    pub skip_arch: bool,
    pub skip_tsc: bool,
    /// Types without lint, where they are different commands.
    pub check_types: bool,
    /// Every test of the project instead of the ones the changes can affect.
    pub all_tests: bool,
    /// Whoever calls asked for the affected tests in words: `auto_tests` alone may be a default.
    pub tests_requested: bool,
    /// Does not run the tests when a cheaper check has already failed.
    pub stop_early: bool,
    pub ast_cache_dir: Option<PathBuf>,
    pub control_paths: Option<ControlPaths>,
    pub seed: Option<u64>,
    pub target_expr: Option<String>,
    pub iterations: Option<usize>,
    pub max_mutants: Option<usize>,
}

impl VerifyOptions {
    /// Whether tests were asked for, so that running none is a failure.
    pub fn wants_tests(&self) -> bool {
        self.tests_requested || self.all_tests || !self.tests.is_empty()
    }
}

/// Tests a run reported. Zero passed and zero failed means that nothing was tested.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestCount {
    pub passed: usize,
    pub failed: usize,
    pub ignored: usize,
}

impl TestCount {
    pub fn ran(self) -> usize {
        self.passed + self.failed
    }
}

fn count_libtest(out: &str) -> TestCount {
    let mut sum = TestCount::default();
    for suite in out.lines().filter(|l| l.starts_with("test result: ")) {
        let suite = count_words(suite);
        sum.passed += suite.passed;
        sum.failed += suite.failed;
        sum.ignored += suite.ignored;
    }
    // A suite that was stopped halfway has no summary, but its tests did run.
    let open = out.rfind("test result: ").map_or(out, |at| &out[at..]);
    for line in open.lines().filter(|l| l.starts_with("test ")) {
        match line.rsplit(" ... ").next() {
            Some("ok") => sum.passed += 1,
            Some("FAILED") => sum.failed += 1,
            Some(said) if said.starts_with("ignored") => sum.ignored += 1,
            _ => {}
        }
    }
    sum
}

/// `3 failed, 4 passed, 1 skipped in 0.1s` (pytest) or `Tests  3 failed | 4 passed (7)` (Vitest).
fn count_words(line: &str) -> TestCount {
    let words: Vec<&str> = line
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let mut sum = TestCount::default();
    for pair in words.windows(2) {
        let Ok(n) = pair[0].parse::<usize>() else {
            continue;
        };
        match pair[1] {
            "passed" => sum.passed += n,
            "failed" | "error" | "errors" => sum.failed += n,
            "skipped" | "ignored" | "todo" | "xfailed" => sum.ignored += n,
            _ => {}
        }
    }
    sum
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyStepResult {
    pub step: String,
    /// The project inside the workspace that this step checked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub ok: bool,
    pub exit_code: i32,
    pub ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files_checked: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Vec<Diagnostic>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suites: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tests: Option<TestCount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Where to read the full output of a failed step (`tca_sys_and_memory`, `domain: "result"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_id: Option<String>,
    /// That output until it is stored.
    #[serde(skip)]
    raw: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyReport {
    pub workspace: String,
    pub profile: String,
    pub kind: String,
    pub repo: String,
    pub ok: bool,
    /// `zero_tests_executed`: tests were asked for and none was run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    pub degraded_for_ram: bool,
    pub free_ram_mb: u64,
    pub lock_wait_ms: u64,
    pub total_ms: u64,
    pub env_local_sha256: Option<String>,
    pub target_files: Vec<String>,
    pub steps: Vec<VerifyStepResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oracle: Option<Value>,
}

impl VerifyReport {
    /// Whether some test was really run.
    pub fn tested(&self) -> bool {
        self.steps
            .iter()
            .any(|s| s.tests.is_some_and(|t| t.passed + t.failed > 0))
    }

    /// Tests of all the steps.
    pub fn count(&self) -> TestCount {
        let mut sum = TestCount::default();
        for t in self.steps.iter().filter_map(|s| s.tests) {
            sum.passed += t.passed;
            sum.failed += t.failed;
            sum.ignored += t.ignored;
        }
        sum
    }

    /// The first thing that went wrong, with its place.
    pub fn first_failure(&self) -> String {
        let Some(step) = self.steps.iter().find(|s| !s.ok) else {
            return "the check failed without saying why".to_string();
        };
        let found = step.diagnostics.as_deref().unwrap_or_default();
        match found.first() {
            Some(d) => {
                let place = match (&d.file, d.line) {
                    (Some(file), Some(line)) => format!(" {file}:{line}"),
                    (Some(file), None) => format!(" {file}"),
                    _ => String::new(),
                };
                let code = d.test.as_deref().or(d.code.as_deref()).unwrap_or("");
                format!("{}{place} {code}: {}", step.step, d.message)
            }
            None => format!("{}: {}", step.step, step.failure_brief()),
        }
    }

    /// Nothing failed; it is only that no test was run.
    pub fn only_lacks_tests(&self) -> bool {
        self.reason == Some(ZERO_TESTS)
            && self.steps.iter().all(|s| s.ok || s.step == TESTS_EXECUTED)
    }
}

struct CmdRun {
    ok: bool,
    exit_code: i32,
    ms: u64,
    stdout: String,
    stderr: String,
}

const STEP_TIMED_OUT: i32 = -124;
/// Raw output attached to a failed step when its diagnostics do not tell the whole story.
const MAX_DETAIL_BYTES: usize = 6_000;

impl CmdRun {
    fn combined(&self) -> String {
        format!("{}\n{}", self.stdout, self.stderr)
            .trim()
            .to_string()
    }
}

impl VerifyStepResult {
    /// Attaches what went wrong. Raw output is added only when no parser could locate every
    /// failure, so nothing is lost and nothing is sent twice.
    fn with_failure(mut self, run: &CmdRun, mut found: Vec<Diagnostic>) -> Self {
        if run.ok {
            return self;
        }
        if found.is_empty()
            || run.exit_code == STEP_TIMED_OUT
            || found.iter().any(|d| d.file.is_none())
        {
            self.detail = Some(fit(&run.combined(), MAX_DETAIL_BYTES).0);
        }
        self.raw = Some(run.combined()).filter(|raw| self.detail.as_ref() != Some(raw));
        if run.exit_code == STEP_TIMED_OUT {
            let first = run.stderr.lines().next().unwrap_or("Step timed out");
            found.insert(0, Diagnostic::new(first));
        }
        if !found.is_empty() {
            self.error_count = Some(found.len());
            self.diagnostics = Some(found);
        }
        self
    }

    /// Short reason for scoreboards: the first located failures, else whatever the step reported.
    pub fn failure_brief(&self) -> String {
        if let Some(found) = self.diagnostics.as_ref().filter(|d| !d.is_empty()) {
            let shown: Vec<String> = found.iter().take(3).map(Diagnostic::brief).collect();
            return shown.join("; ");
        }
        let text = self
            .detail
            .clone()
            .or_else(|| self.summary.as_ref().map(|s| s.join("; ")))
            .unwrap_or_else(|| "failed".to_string());
        elide_middle(&text, 600).0
    }
}

fn verify_step_timeout_ms() -> u64 {
    std::env::var("TOTALCONTROLLER_VERIFY_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|v| v.clamp(5_000, 600_000))
        .unwrap_or(DEFAULT_VERIFY_STEP_TIMEOUT_MS)
}

/// Phase and label of a checker, from the program and arguments that start it.
fn announce_step(program: &Path, args: &[String]) {
    let line = std::iter::once(task::short_name(&program.to_string_lossy()).to_string())
        .chain(args.iter().take(4).cloned())
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let has = |word: &str| line.contains(word);
    let (phase, label) = if has("cargo") && has(" test") {
        (Phase::Test, "cargo test")
    } else if has("clippy") {
        (Phase::Compile, "cargo clippy")
    } else if has("cargo") {
        (Phase::Compile, "Revisando formato")
    } else if has("vitest") {
        (Phase::Test, "Vitest")
    } else if has("pytest") {
        (Phase::Test, "pytest")
    } else if has("tsc") || has("mypy") {
        (Phase::Compile, "Comprobando tipos")
    } else if has("eslint") || has("ruff") || has("prettier") {
        (Phase::Compile, "Revisando estilo")
    } else {
        (Phase::Compile, "Comprobando reglas")
    };
    task::report(phase, label, None);
}

fn run_step_cmd_timeout(program: &Path, args: &[String], cwd: &Path, timeout_ms: u64) -> CmdRun {
    announce_step(program, args);
    let out = run_cmd_with_timeout(program, args, cwd, timeout_ms);
    let stderr = if out.timed_out {
        if out.stderr.is_empty() {
            format!("Step timed out after {timeout_ms} ms (process tree terminated)")
        } else {
            format!(
                "Step timed out after {timeout_ms} ms (process tree terminated): {}",
                out.stderr
            )
        }
    } else {
        out.stderr
    };
    CmdRun {
        ok: out.ok,
        exit_code: if out.timed_out {
            STEP_TIMED_OUT
        } else {
            out.exit_code
        },
        ms: out.ms,
        stdout: out.stdout,
        stderr,
    }
}

fn run_step_cmd(program: &Path, args: &[String], cwd: &Path) -> CmdRun {
    run_step_cmd_timeout(program, args, cwd, verify_step_timeout_ms())
}

pub(crate) fn resolve_node_exe() -> PathBuf {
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

pub(crate) fn resolve_python_exe(repo: &Path) -> PathBuf {
    let venv_py = repo.join(".venv").join("Scripts").join("python.exe");
    if venv_py.is_file() {
        venv_py
    } else {
        PathBuf::from("python")
    }
}

pub(crate) fn resolve_cargo_exe() -> PathBuf {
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

fn resolve_repo_bin(repo: &Path, rel_bin: &str) -> Option<PathBuf> {
    let full = repo.join("node_modules").join(rel_bin);
    full.is_file().then_some(full)
}

fn collect_changed_files(repo: &Path) -> Vec<String> {
    let Some(git_root) = find_git_root(repo) else {
        return Vec::new();
    };
    let repo_canon = fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    let sub_prefix = repo_canon
        .strip_prefix(&git_root)
        .ok()
        .map(normalize_rel_path)
        .filter(|s| !s.is_empty());

    run_git(repo, &["status", "--porcelain", "--", "."])
        .map(|raw| {
            raw.lines()
                .filter(|line| line.len() >= 4)
                .filter_map(|line| {
                    let raw_path = line[3..].trim().trim_matches('"').replace('\\', "/");
                    let path_after_rename = raw_path
                        .rsplit_once(" -> ")
                        .map(|(_, dst)| dst.trim().trim_matches('"'))
                        .unwrap_or(&raw_path);
                    let rel = if let Some(ref pfx) = sub_prefix {
                        path_after_rename
                            .strip_prefix(&format!("{pfx}/"))
                            .unwrap_or(path_after_rename)
                            .to_string()
                    } else {
                        path_after_rename.to_string()
                    };
                    repo.join(&rel).is_file().then_some(rel)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A cheaper check failed already, and the caller prefers to know it now.
fn stop_here(opts: &VerifyOptions, steps: &[VerifyStepResult]) -> bool {
    opts.stop_early && steps.iter().any(|s| !s.ok)
}

fn run_python_verify(
    workspace: &Workspace,
    repo: &Path,
    opts: &VerifyOptions,
    target_files: &[String],
    degraded_for_ram: bool,
    steps: &mut Vec<VerifyStepResult>,
) {
    let py_bin = resolve_python_exe(repo);
    if !opts.skip_arch
        && let Some(inv) = &workspace.invariants
        && let Some(arch_rel) = &inv.arch_script
        && repo.join(arch_rel).is_file()
    {
        let r = run_step_cmd(&py_bin, std::slice::from_ref(arch_rel), repo);
        let tail: Vec<String> = r
            .stdout
            .lines()
            .rev()
            .take(5)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(ToString::to_string)
            .collect();
        steps.push(
            VerifyStepResult {
                step: "python-architecture".to_string(),
                ok: r.ok,
                exit_code: r.exit_code,
                ms: r.ms,
                summary: (!tail.is_empty()).then_some(tail),
                ..Default::default()
            }
            .with_failure(&r, Vec::new()),
        );
    }

    let mut tests = opts.tests.clone();
    if tests.is_empty() && opts.auto_tests && !opts.all_tests {
        let graph = build_import_graph_cached(repo, opts.ast_cache_dir.as_deref());
        let mut found = BTreeSet::new();
        for file in target_files.iter().filter(|f| f.ends_with(".py")) {
            if is_test_rel(file) {
                found.insert(file.clone());
            } else {
                let (direct, transitive) = collect_transitive_tests(&graph, file);
                found.extend(direct.into_iter().chain(transitive));
            }
        }
        tests = found.into_iter().take(12).collect();
    }

    let venv_ruff = repo.join(".venv").join("Scripts").join("ruff.exe");
    if !opts.skip_lint && venv_ruff.is_file() {
        let r = run_step_cmd(&venv_ruff, &["check".to_string(), ".".to_string()], repo);
        steps.push(
            VerifyStepResult {
                step: "ruff".to_string(),
                ok: r.ok,
                exit_code: r.exit_code,
                ms: r.ms,
                ..Default::default()
            }
            .with_failure(&r, parse_ruff(&r.stdout)),
        );
    }

    if !opts.skip_tsc && !degraded_for_ram && repo.join("src").is_dir() {
        let r = run_step_cmd(
            &py_bin,
            &["-m".to_string(), "mypy".to_string(), "src".to_string()],
            repo,
        );
        steps.push(
            VerifyStepResult {
                step: "mypy".to_string(),
                ok: r.ok,
                exit_code: r.exit_code,
                ms: r.ms,
                ..Default::default()
            }
            .with_failure(&r, parse_mypy(&r.stdout)),
        );
    }

    if (!tests.is_empty() || opts.all_tests) && !degraded_for_ram && !stop_here(opts, steps) {
        let mut args = vec!["-m".to_string(), "pytest".to_string(), "-q".to_string()];
        // Compact tracebacks that still carry every location, whatever the project configures.
        args.extend(["--tb=short", "--color=no", "-rfE"].map(String::from));
        args.extend(tests.iter().cloned());
        let r = run_step_cmd(&py_bin, &args, repo);
        let summary = r.stdout.lines().rev().find(|l| l.contains(" in "));
        steps.push(
            VerifyStepResult {
                step: "pytest".to_string(),
                ok: r.ok,
                exit_code: r.exit_code,
                ms: r.ms,
                suites: (!tests.is_empty()).then_some(tests),
                tests: Some(count_words(summary.unwrap_or(""))),
                ..Default::default()
            }
            .with_failure(&r, parse_pytest(&r.stdout)),
        );
    }
}

/// Jest, or the runner that comes with Node, for projects without Vitest.
/// Without suites, all the tests of the project.
fn run_plain_js_tests(repo: &Path, node: &Path, suites: &[String]) -> Option<VerifyStepResult> {
    let named = |step: &str, r: &CmdRun, tests: TestCount| VerifyStepResult {
        step: step.to_string(),
        ok: r.ok,
        exit_code: r.exit_code,
        ms: r.ms,
        suites: (!suites.is_empty()).then(|| suites.to_vec()),
        tests: Some(tests),
        ..Default::default()
    };
    if let Some(jest) = resolve_repo_bin(repo, "jest/bin/jest.js") {
        let mut args = vec![jest.to_string_lossy().to_string(), "--colors=false".into()];
        args.extend(suites.iter().cloned());
        let r = run_step_cmd(node, &args, repo);
        let said = strip_ansi(&r.combined());
        let count = said.lines().rev().find(|l| l.starts_with("Tests:"));
        let step = named("jest", &r, count.map(count_words).unwrap_or_default());
        return Some(step.with_failure(&r, Vec::new()));
    }
    let own = suites.iter().filter(|s| uses_node_test(repo, s));
    let mut files: Vec<String> = own.cloned().collect();
    if suites.is_empty() {
        files = node_test_files(repo);
    }
    if files.is_empty() {
        return None;
    }
    let mut args = vec!["--test".to_string(), "--test-reporter=tap".to_string()];
    args.extend(files);
    let r = run_step_cmd(node, &args, repo);
    let total = |key: &str| {
        let mut lines = r.stdout.lines().rev();
        lines
            .find_map(|l| l.strip_prefix(key)?.trim().parse().ok())
            .unwrap_or(0)
    };
    let count = TestCount {
        passed: total("# pass "),
        failed: total("# fail "),
        ignored: total("# skipped "),
    };
    let step = named("node-test", &r, count);
    let mut found = parse_node_tap(&r.stdout);
    let real = fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    let real = real.to_string_lossy().replace('\\', "/");
    let real = real.trim_start_matches("//?/").to_lowercase();
    for file in found.iter_mut().filter_map(|d| d.file.as_mut()) {
        let own = fs::canonicalize(&*file)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| file.clone());
        let own = own.trim_start_matches("//?/");
        if own.to_lowercase().starts_with(&real) && own.is_char_boundary(real.len()) {
            *file = own[real.len()..].trim_start_matches('/').to_string();
        }
    }
    Some(step.with_failure(&r, found))
}

fn read_cargo_package_name(cargo_toml: &Path) -> Option<String> {
    let raw = fs::read_to_string(cargo_toml).ok()?;
    let mut in_package = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_package = trimmed == "[package]";
            continue;
        }
        if in_package
            && let Some(rest) = trimmed.strip_prefix("name")
            && let Some((_, val)) = rest.split_once('=')
        {
            let name = val.trim().trim_matches('"').trim_matches('\'');
            if !name.is_empty() {
                return Some(name.to_string());
            }
        }
    }
    None
}

fn infer_rust_crates(repo: &Path, files: &[String]) -> Vec<String> {
    let mut crates = BTreeSet::new();
    for rel in files {
        let norm = rel.replace('\\', "/");
        let abs = repo.join(&norm);
        let start = if abs.is_dir() {
            abs.as_path()
        } else {
            abs.parent().unwrap_or(repo)
        };
        for anc in start.ancestors() {
            if !anc.starts_with(repo) {
                break;
            }
            let manifest = anc.join("Cargo.toml");
            if manifest.is_file() {
                if let Some(pkg) = read_cargo_package_name(&manifest) {
                    crates.insert(pkg);
                }
                break;
            }
            if anc == repo {
                break;
            }
        }
    }
    crates.into_iter().collect()
}

fn run_rust_verify(
    repo: &Path,
    opts: &VerifyOptions,
    target_files: &[String],
    degraded_for_ram: bool,
    steps: &mut Vec<VerifyStepResult>,
) {
    let cargo_bin = resolve_cargo_exe();
    let step_timeout = verify_step_timeout_ms();

    // Separate crate names vs test filters in `opts.tests` (e.g. `exo-core`, `pkg:exo-code`, or `utf8`)
    let mut scoped_crates: BTreeSet<String> =
        infer_rust_crates(repo, target_files).into_iter().collect();
    let mut test_filters: Vec<String> = Vec::new();
    for item in &opts.tests {
        let clean = item.trim();
        if clean.is_empty() {
            continue;
        }
        if let Some(pkg) = clean
            .strip_prefix("pkg:")
            .or_else(|| clean.strip_prefix("-p:"))
        {
            let p = pkg.trim();
            if !p.is_empty() {
                scoped_crates.insert(p.to_string());
            }
        } else if repo.join("crates").join(clean).join("Cargo.toml").is_file() {
            scoped_crates.insert(clean.to_string());
        } else {
            test_filters.push(clean.to_string());
        }
    }
    if let Some(ref expr) = opts.target_expr {
        let clean = expr.trim();
        if !clean.is_empty() {
            test_filters.push(clean.to_string());
        }
    }
    let crate_list: Vec<String> = scoped_crates.into_iter().collect();

    if !opts.skip_format {
        let args = if opts.fix {
            vec!["fmt".to_string(), "--all".to_string()]
        } else {
            vec![
                "fmt".to_string(),
                "--all".to_string(),
                "--".to_string(),
                "--check".to_string(),
            ]
        };
        let r = run_step_cmd_timeout(&cargo_bin, &args, repo, step_timeout.min(30_000));
        steps.push(
            VerifyStepResult {
                step: "cargo-fmt".to_string(),
                ok: r.ok,
                exit_code: r.exit_code,
                ms: r.ms,
                ..Default::default()
            }
            .with_failure(&r, Vec::new()),
        );
    }
    if !opts.skip_lint && !degraded_for_ram {
        let mut args = vec!["clippy".to_string()];
        args.extend(cargo_jobs());
        if crate_list.is_empty() {
            args.push("--workspace".to_string());
        } else {
            for c in &crate_list {
                args.push("-p".to_string());
                args.push(c.clone());
            }
        }
        args.extend([
            "--all-targets".to_string(),
            "--".to_string(),
            "-D".to_string(),
            "warnings".to_string(),
        ]);
        let r = run_step_cmd_timeout(&cargo_bin, &args, repo, step_timeout);
        steps.push(
            VerifyStepResult {
                step: "cargo-clippy".to_string(),
                ok: r.ok,
                exit_code: r.exit_code,
                ms: r.ms,
                suites: (!crate_list.is_empty()).then(|| crate_list.clone()),
                ..Default::default()
            }
            .with_failure(&r, parse_rustc(&r.stderr)),
        );
    }
    if opts.skip_lint && opts.check_types && !degraded_for_ram {
        let mut args = vec!["check".to_string(), "--all-targets".to_string()];
        args.extend(cargo_jobs());
        if crate_list.is_empty() {
            args.push("--workspace".to_string());
        }
        for c in &crate_list {
            args.extend(["-p".to_string(), c.clone()]);
        }
        let r = run_step_cmd_timeout(&cargo_bin, &args, repo, step_timeout);
        steps.push(
            VerifyStepResult {
                step: "cargo-check".to_string(),
                ok: r.ok,
                exit_code: r.exit_code,
                ms: r.ms,
                ..Default::default()
            }
            .with_failure(&r, parse_rustc(&r.stderr)),
        );
    }
    if (opts.auto_tests || opts.all_tests || !opts.tests.is_empty() || opts.target_expr.is_some())
        && !degraded_for_ram
        && !stop_here(opts, steps)
    {
        // Without `--no-fail-fast` cargo stops at the first failing binary and hides the rest.
        let mut args = vec!["test".to_string(), "--no-fail-fast".to_string()];
        args.extend(cargo_jobs());
        if crate_list.is_empty() || opts.all_tests {
            args.push("--workspace".to_string());
        } else {
            for c in &crate_list {
                args.push("-p".to_string());
                args.push(c.clone());
            }
        }
        // cargo itself takes a single filter; libtest accepts all of them after `--`.
        if !test_filters.is_empty() {
            args.push("--".to_string());
            args.extend(test_filters.iter().cloned());
        }
        let r = run_step_cmd_timeout(&cargo_bin, &args, repo, step_timeout);
        let mut found = parse_libtest(&r.stdout);
        found.extend(parse_rustc(&r.stderr));
        let mut applied_suites = crate_list;
        applied_suites.extend(test_filters);
        steps.push(
            VerifyStepResult {
                step: "cargo-test".to_string(),
                ok: r.ok,
                exit_code: r.exit_code,
                ms: r.ms,
                suites: (!applied_suites.is_empty()).then_some(applied_suites),
                tests: Some(count_libtest(&r.stdout)),
                ..Default::default()
            }
            .with_failure(&r, found),
        );
    }
}

/// Tests were asked for and none was run.
pub const ZERO_TESTS: &str = "zero_tests_executed";
/// The step that says so.
const TESTS_EXECUTED: &str = "tests-executed";

/// What was asked for has to happen: a run that proves nothing is not a good one.
fn zero_tests(
    opts: &VerifyOptions,
    degraded_for_ram: bool,
    free_ram_mb: u64,
    steps: &mut Vec<VerifyStepResult>,
) -> Option<&'static str> {
    let mut sum = TestCount::default();
    for t in steps.iter().filter_map(|s| s.tests) {
        sum.passed += t.passed;
        sum.failed += t.failed;
        sum.ignored += t.ignored;
    }
    if !opts.wants_tests() || sum.ran() > 0 {
        return None;
    }
    // When something else failed, that is what has to be read first.
    if steps.iter().all(|s| s.ok) {
        let why = if degraded_for_ram {
            format!("only {free_ram_mb} MB of memory are free, so they were left out")
        } else if sum.ignored > 0 {
            format!("the {} that match are ignored", sum.ignored)
        } else if !opts.tests.is_empty() {
            format!("none matches {}", opts.tests.join(", "))
        } else if opts.all_tests {
            "the project has none".to_string()
        } else {
            "none covers the files that changed".to_string()
        };
        steps.push(VerifyStepResult {
            step: TESTS_EXECUTED.to_string(),
            ok: false,
            exit_code: -3,
            // No diagnostics: this is not a test that failed.
            detail: Some(format!(
                "{ZERO_TESTS}: no test ran, so nothing was proved; {why}"
            )),
            ..Default::default()
        });
    }
    Some(ZERO_TESTS)
}

/// A project inside a folder that is not one itself.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Part {
    /// From the root, with `/`.
    rel: String,
    rust: bool,
}

const MANIFESTS: [&str; 3] = ["Cargo.toml", "package.json", "pyproject.toml"];

/// The projects inside `repo`, up to three folders down, when `repo` has no manifest of its own.
/// What is inside one of them belongs to it.
fn sub_workspaces(repo: &Path, kind: &str) -> Vec<Part> {
    if kind.starts_with("python") || MANIFESTS.iter().any(|m| repo.join(m).is_file()) {
        return Vec::new();
    }
    let walker = ignore::WalkBuilder::new(repo)
        .max_depth(Some(4))
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            let test_data = ["fixtures", "testdata", "venv"];
            let skipped = SKIP_DIR_NAMES.iter().chain(&test_data);
            !entry.file_type().is_some_and(|t| t.is_dir())
                || entry.depth() == 0
                || !skipped
                    .into_iter()
                    .any(|skip| name.eq_ignore_ascii_case(skip))
        })
        .build();
    let mut dirs: Vec<PathBuf> = walker
        .flatten()
        .filter(|e| MANIFESTS.iter().any(|m| e.file_name() == *m) && e.path().is_file())
        .filter_map(|e| e.path().parent().map(Path::to_path_buf))
        .collect();
    dirs.sort();
    dirs.dedup();
    let mut found: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        // Sorted by component: the outer folder always comes first.
        if !found.iter().any(|outer| dir.starts_with(outer)) {
            found.push(dir);
        }
    }
    found
        .iter()
        .filter_map(|dir| {
            Some(Part {
                rel: normalize_rel_path(dir.strip_prefix(repo).ok()?),
                rust: dir.join("Cargo.toml").is_file() && !dir.join("pyproject.toml").is_file(),
            })
        })
        .collect()
}

/// `path` as seen from inside `part`.
fn inside<'a>(part: &Part, path: &'a str) -> Option<&'a str> {
    path.strip_prefix(part.rel.as_str())?.strip_prefix('/')
}

/// What `test`, a name or a path, is called inside `part`, if it can be there.
fn test_inside(repo: &Path, part: &Part, only: bool, test: &str) -> Option<String> {
    let path = normalize_rel_path(Path::new(test.trim()));
    if let Some(own) = inside(part, &path) {
        return Some(own.to_string());
    }
    if repo.join(&path).exists() {
        return None;
    }
    let here = repo.join(&part.rel).join(&path).exists();
    let is_file =
        path.contains('/') || is_supported_js_ts(Path::new(&path)) || path.ends_with(".py");
    // A name is a filter for cargo; the other runners take files.
    (here || only || (part.rust && !is_file)).then(|| test.trim().to_string())
}

struct Engines<'a> {
    workspace: &'a Workspace,
    opts: &'a VerifyOptions,
    degraded_for_ram: bool,
}

impl Engines<'_> {
    /// The checks of the project in `repo`, whatever it is written in.
    fn engine(
        &self,
        repo: &Path,
        kind: &str,
        opts: &VerifyOptions,
        target_files: &[String],
        steps: &mut Vec<VerifyStepResult>,
    ) {
        let low_ram = self.degraded_for_ram;
        if kind.starts_with("python") || repo.join("pyproject.toml").is_file() {
            run_python_verify(self.workspace, repo, opts, target_files, low_ram, steps);
        } else if kind.starts_with("rust") || repo.join("Cargo.toml").is_file() {
            run_rust_verify(repo, opts, target_files, low_ram, steps);
        } else {
            run_js_verify(self.workspace, repo, opts, target_files, low_ram, steps);
        }
    }

    /// The checks of the projects inside `repo` that what changed belongs to, or of all of them
    /// when nothing tells which.
    fn parts(
        &self,
        repo: &Path,
        parts: &[Part],
        target_files: &[String],
        steps: &mut Vec<VerifyStepResult>,
    ) {
        let opts = self.opts;
        let own_files = |part: &Part| -> Vec<String> {
            let own = target_files.iter().filter_map(|f| inside(part, f));
            own.map(ToString::to_string).collect()
        };
        let own_tests = |part: &Part| -> Vec<String> {
            let own = |t: &String| test_inside(repo, part, parts.len() == 1, t);
            opts.tests.iter().filter_map(own).collect()
        };
        let touched = parts.iter().any(|p| !own_files(p).is_empty());
        // Without a clue of where, the tests that were asked for may be anywhere.
        let anywhere = target_files.is_empty() || (!touched && opts.wants_tests());
        for part in parts {
            let (files, tests) = (own_files(part), own_tests(part));
            let mut own = VerifyOptions {
                files: files.clone(),
                tests,
                ..opts.clone()
            };
            if !opts.tests.is_empty() && own.tests.is_empty() {
                // They are somewhere else; here, only the rest of the checks.
                own.auto_tests = false;
                own.target_expr = None;
            }
            let has_tests = opts.all_tests || !own.tests.is_empty();
            if files.is_empty() && !anywhere && !has_tests {
                continue;
            }
            if files.is_empty() && !target_files.is_empty() {
                // Nothing changed here: its tests are enough.
                own.skip_format = true;
                own.skip_lint = true;
                own.skip_tsc = true;
                own.check_types = false;
            }
            let from = steps.len();
            self.engine(&repo.join(&part.rel), "", &own, &files, steps);
            for step in &mut steps[from..] {
                step.workspace = Some(part.rel.clone());
                for file in step.diagnostics.iter_mut().flatten() {
                    if let Some(file) = &mut file.file
                        && !Path::new(&*file).is_absolute()
                    {
                        *file = format!("{}/{file}", part.rel);
                    }
                }
            }
        }

        // What is in none of them: loose scripts, and the rules of the whole project.
        let loose = |f: &String| !parts.iter().any(|p| inside(p, f).is_some());
        let files: Vec<String> = target_files.iter().filter(|f| loose(f)).cloned().collect();
        let mut own = VerifyOptions {
            files: files.clone(),
            tests: opts.tests.clone(),
            all_tests: false,
            ..opts.clone()
        };
        let is_loose_file = |t: &String| {
            let path = normalize_rel_path(Path::new(t.trim()));
            loose(&path) && repo.join(path).is_file()
        };
        own.tests.retain(is_loose_file);
        own.auto_tests &= opts.tests.is_empty();
        if opts.all_tests {
            own.tests = node_test_files(repo).into_iter().filter(loose).collect();
        }
        run_js_verify(
            self.workspace,
            repo,
            &own,
            &files,
            self.degraded_for_ram,
            steps,
        );
    }
}

/// Files with tests for the runner that comes with Node.
fn node_test_files(repo: &Path) -> Vec<String> {
    crate::parser::walk_code_files(repo)
        .iter()
        .filter_map(|p| p.strip_prefix(repo).ok().map(normalize_rel_path))
        .filter(|rel| is_test_rel(rel) && uses_node_test(repo, rel))
        .take(200)
        .collect()
}

fn uses_node_test(repo: &Path, rel: &str) -> bool {
    fs::read_to_string(repo.join(rel)).is_ok_and(|t| t.contains("node:test"))
}

/// JavaScript and TypeScript, and what any folder may have: its architecture script.
fn run_js_verify(
    workspace: &Workspace,
    repo: &Path,
    opts: &VerifyOptions,
    target_files: &[String],
    degraded_for_ram: bool,
    steps: &mut Vec<VerifyStepResult>,
) {
    let node_bin = resolve_node_exe();
    let code_files: Vec<String> = target_files
        .iter()
        .filter(|f| is_supported_js_ts(Path::new(f)))
        .cloned()
        .collect();

    // Build cached AST graph AT MOST ONCE for both boundary validation & auto_tests!
    let cached_graph = if !code_files.is_empty() && (!opts.skip_arch || opts.auto_tests) {
        let t_graph = Instant::now();
        let g = build_import_graph_cached(repo, opts.ast_cache_dir.as_deref());
        let violations = detect_boundary_violations(&g, Some(&code_files));
        steps.push(VerifyStepResult {
            step: "client-server-boundary".to_string(),
            ok: violations.is_empty(),
            exit_code: if violations.is_empty() { 0 } else { 1 },
            ms: t_graph.elapsed().as_millis() as u64,
            files_checked: Some(code_files.len()),
            error_count: Some(violations.len()),
            summary: (!violations.is_empty()).then_some(violations),
            ..Default::default()
        });
        Some(g)
    } else {
        None
    };

    // Prettier check / write
    if !opts.skip_format
        && !code_files.is_empty()
        && let Some(prettier) = resolve_repo_bin(repo, "prettier/bin/prettier.cjs")
    {
        let mut args = vec![
            prettier.to_string_lossy().to_string(),
            "--ignore-unknown".to_string(),
            if opts.fix {
                "--write".to_string()
            } else {
                "--check".to_string()
            },
        ];
        args.extend(code_files.iter().cloned());
        let r = run_step_cmd(&node_bin, &args, repo);
        steps.push(
            VerifyStepResult {
                step: "prettier".to_string(),
                ok: r.ok,
                exit_code: r.exit_code,
                ms: r.ms,
                files_checked: Some(code_files.len()),
                ..Default::default()
            }
            .with_failure(&r, Vec::new()),
        );
    }

    // ESLint --max-warnings 0
    if !opts.skip_lint
        && !code_files.is_empty()
        && let Some(eslint) = resolve_repo_bin(repo, "eslint/bin/eslint.js")
    {
        let mut args = vec![
            eslint.to_string_lossy().to_string(),
            "--max-warnings".to_string(),
            "0".to_string(),
        ];
        args.extend(code_files.iter().cloned());
        let r = run_step_cmd(&node_bin, &args, repo);
        steps.push(
            VerifyStepResult {
                step: "eslint".to_string(),
                ok: r.ok,
                exit_code: r.exit_code,
                ms: r.ms,
                files_checked: Some(code_files.len()),
                ..Default::default()
            }
            .with_failure(&r, parse_eslint(&r.stdout)),
        );
    }

    // Architecture boundaries script
    if !opts.skip_arch
        && let Some(inv) = &workspace.invariants
        && let Some(arch_rel) = &inv.arch_script
        && repo.join(arch_rel).is_file()
    {
        let r = run_step_cmd(&node_bin, std::slice::from_ref(arch_rel), repo);
        let last_line = r
            .stdout
            .lines()
            .last()
            .map(|s| vec![s.to_string()])
            .unwrap_or_default();
        steps.push(
            VerifyStepResult {
                step: "architecture".to_string(),
                ok: r.ok,
                exit_code: r.exit_code,
                ms: r.ms,
                summary: Some(last_line),
                ..Default::default()
            }
            .with_failure(&r, Vec::new()),
        );
    }

    // TypeScript compiler check (`tsc --noEmit`), skipped automatically if RAM degraded
    if !opts.skip_tsc
        && !degraded_for_ram
        && repo.join("tsconfig.json").is_file()
        && let Some(tsc) = resolve_repo_bin(repo, "typescript/bin/tsc")
    {
        let args = vec![tsc.to_string_lossy().to_string(), "--noEmit".to_string()];
        let r = run_step_cmd(&node_bin, &args, repo);
        steps.push(
            VerifyStepResult {
                step: "tsc".to_string(),
                ok: r.ok,
                exit_code: r.exit_code,
                ms: r.ms,
                error_count: r.ok.then_some(0),
                ..Default::default()
            }
            .with_failure(&r, parse_tsc(&r.combined())),
        );
    }

    // Targeted Vitest inferred from the single cached import graph
    let mut test_suites: Vec<String> = opts
        .tests
        .iter()
        .map(|t| normalize_rel_path(Path::new(t.trim())))
        .filter(|t| !t.is_empty())
        .collect();

    if test_suites.is_empty() && opts.auto_tests && !opts.all_tests && !code_files.is_empty() {
        let mut inferred = BTreeSet::new();
        for f in &code_files {
            if is_test_rel(f) {
                inferred.insert(f.clone());
            } else if let Some(ref g) = cached_graph {
                let (direct, trans) = collect_transitive_tests(g, f);
                for t in direct.into_iter().chain(trans.into_iter().take(4)) {
                    inferred.insert(t);
                }
            }
        }
        test_suites = inferred.into_iter().take(12).collect();
    }

    if (!test_suites.is_empty() || opts.all_tests)
        && !degraded_for_ram
        && !stop_here(opts, steps)
        && resolve_repo_bin(repo, "vitest/vitest.mjs").is_none()
    {
        steps.extend(run_plain_js_tests(repo, &node_bin, &test_suites));
    } else if (!test_suites.is_empty() || opts.all_tests)
        && !degraded_for_ram
        && !stop_here(opts, steps)
        && let Some(vitest) = resolve_repo_bin(repo, "vitest/vitest.mjs")
    {
        let mut args = vec![vitest.to_string_lossy().to_string(), "run".to_string()];
        args.extend(test_suites.iter().cloned());
        let r = run_step_cmd(&node_bin, &args, repo);
        let raw = if r.stdout.is_empty() {
            &r.stderr
        } else {
            &r.stdout
        };
        let tail_lines: Vec<String> = raw
            .lines()
            .rev()
            .take(12)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(ToString::to_string)
            .collect();
        steps.push(
            VerifyStepResult {
                step: "vitest".to_string(),
                ok: r.ok,
                exit_code: r.exit_code,
                ms: r.ms,
                suites: (!test_suites.is_empty()).then_some(test_suites),
                tests: strip_ansi(raw)
                    .lines()
                    .rev()
                    .find(|l| l.trim_start().starts_with("Tests "))
                    .map(count_words),
                summary: Some(tail_lines),
                ..Default::default()
            }
            .with_failure(&r, parse_vitest(&r.combined())),
        );
    }

    if opts.readiness
        && !degraded_for_ram
        && let Some(inv) = &workspace.invariants
        && let Some(readiness_rel) = &inv.readiness_script
        && repo.join(readiness_rel).is_file()
    {
        let r = run_step_cmd(&node_bin, std::slice::from_ref(readiness_rel), repo);
        let badges: Vec<String> = r
            .stdout
            .lines()
            .filter(|l| l.contains("[PASS]") || l.contains("[FAIL]"))
            .map(|l| l.trim().to_string())
            .collect();
        steps.push(
            VerifyStepResult {
                step: "readiness".to_string(),
                ok: r.ok,
                exit_code: r.exit_code,
                ms: r.ms,
                summary: Some(badges),
                ..Default::default()
            }
            .with_failure(&r, Vec::new()),
        );
    }
}

pub fn run_verify_pipeline(workspace: &Workspace, opts: &VerifyOptions) -> VerifyReport {
    let mut report = run_verify_steps(workspace, opts);
    for step in &mut report.steps {
        if let (Some(raw), Some(paths)) = (step.raw.take(), &opts.control_paths) {
            step.result_id = store_result(paths, &raw).ok();
        }
    }
    report
}

fn run_verify_steps(workspace: &Workspace, opts: &VerifyOptions) -> VerifyReport {
    let started_all = Instant::now();
    let repo = Path::new(&workspace.path);
    let profile_str = opts.profile.as_str().to_string();

    // Fast dispatch for v5 deep verification profiles (`falsify`, `bench`, `mutate`)
    if opts.profile != VerifyProfile::Standard {
        let ram = check_ram_admission(580);
        let mut steps = Vec::new();
        let mut oracle_val = None;
        let ok = match opts.profile {
            VerifyProfile::Falsify => match run_falsify_oracle(
                workspace,
                &FalsifyOracleOptions {
                    files: opts.files.clone(),
                    target_expr: opts.target_expr.clone(),
                    seed: opts.seed.unwrap_or(DEFAULT_FALSIFY_SEED),
                    sample_count: opts.iterations.unwrap_or(64),
                    timeout_ms: DEFAULT_ORACLE_TIMEOUT_MS,
                },
            ) {
                Ok(rep) => {
                    let pass = !rep.falsified;
                    oracle_val = serde_json::to_value(&rep).ok();
                    steps.push(VerifyStepResult {
                        step: "oracle-falsify".to_string(),
                        ok: pass,
                        exit_code: if pass { 0 } else { 1 },
                        ms: rep.elapsed_ms,
                        files_checked: Some(opts.files.len()),
                        error_count: (!pass).then_some(1),
                        summary: Some(vec![format!(
                            "tested={} seed={} falsified={}",
                            rep.cases_tested, rep.seed, rep.falsified
                        )]),
                        detail: rep.failure_detail,
                        ..Default::default()
                    });
                    pass
                }
                Err(err) => {
                    steps.push(VerifyStepResult {
                        step: "oracle-falsify".to_string(),
                        ok: false,
                        exit_code: -1,
                        ms: started_all.elapsed().as_millis() as u64,
                        error_count: Some(1),
                        detail: Some(err.to_string()),
                        ..Default::default()
                    });
                    false
                }
            },
            VerifyProfile::Bench => match run_bench_oracle(
                workspace,
                &BenchOracleOptions {
                    files: opts.files.clone(),
                    target_expr: opts.target_expr.clone(),
                    iterations: opts.iterations.unwrap_or(200),
                    warmup: 30,
                    timeout_ms: DEFAULT_ORACLE_TIMEOUT_MS,
                },
            ) {
                Ok(rep) => {
                    oracle_val = serde_json::to_value(&rep).ok();
                    let summary = rep.stats.as_ref().map(|s| {
                        vec![format!(
                            "samples={} p50={}us p95={}us cv={}%",
                            s.samples, s.p50_us, s.p95_us, s.cv_pct
                        )]
                    });
                    steps.push(VerifyStepResult {
                        step: "oracle-bench".to_string(),
                        ok: rep.ok,
                        exit_code: if rep.ok { 0 } else { 1 },
                        ms: rep.elapsed_ms,
                        files_checked: Some(opts.files.len()),
                        error_count: (!rep.ok).then_some(1),
                        summary,
                        detail: rep.error,
                        ..Default::default()
                    });
                    rep.ok
                }
                Err(err) => {
                    steps.push(VerifyStepResult {
                        step: "oracle-bench".to_string(),
                        ok: false,
                        exit_code: -1,
                        ms: started_all.elapsed().as_millis() as u64,
                        error_count: Some(1),
                        detail: Some(err.to_string()),
                        ..Default::default()
                    });
                    false
                }
            },
            VerifyProfile::Mutate => {
                let paths = opts
                    .control_paths
                    .clone()
                    .unwrap_or_else(ControlPaths::from_env);
                let mut tests = opts.tests.clone();
                if tests.is_empty()
                    && let Some(ref filter) = opts.target_expr
                    && !filter.trim().is_empty()
                {
                    tests.push(filter.trim().to_string());
                }
                match run_mutation_oracle(
                    &paths,
                    workspace,
                    &MutationOracleOptions {
                        files: opts.files.clone(),
                        tests,
                        max_mutants: opts.max_mutants.unwrap_or(8),
                        timeout_ms: DEFAULT_ORACLE_TIMEOUT_MS,
                    },
                ) {
                    Ok(rep) => {
                        oracle_val = serde_json::to_value(&rep).ok();
                        steps.push(VerifyStepResult {
                            step: "oracle-mutate".to_string(),
                            ok: rep.ok,
                            exit_code: if rep.ok { 0 } else { 1 },
                            ms: rep.elapsed_ms,
                            files_checked: Some(1),
                            error_count: (rep.survived > 0).then_some(rep.survived),
                            suites: Some(rep.test_suites.clone()),
                            summary: Some(vec![format!(
                                "score={}% killed={} survived={} timedOut={}",
                                rep.mutation_score_pct, rep.killed, rep.survived, rep.timed_out
                            )]),
                            ..Default::default()
                        });
                        rep.ok
                    }
                    Err(err) => {
                        steps.push(VerifyStepResult {
                            step: "oracle-mutate".to_string(),
                            ok: false,
                            exit_code: -1,
                            ms: started_all.elapsed().as_millis() as u64,
                            error_count: Some(1),
                            detail: Some(err.to_string()),
                            ..Default::default()
                        });
                        false
                    }
                }
            }
            VerifyProfile::Standard => true,
        };
        return VerifyReport {
            workspace: workspace.id.clone(),
            profile: profile_str,
            kind: workspace.kind.clone(),
            repo: workspace.path.clone(),
            ok,
            reason: None,
            degraded_for_ram: ram.mode != RamAdmissionMode::AdmitFull,
            free_ram_mb: ram.free_ram_mb,
            lock_wait_ms: 0,
            total_ms: started_all.elapsed().as_millis() as u64,
            env_local_sha256: sha256_file(&repo.join(".env.local")),
            target_files: opts.files.clone(),
            steps,
            oracle: oracle_val,
        };
    }

    // 1. The turn among all the sessions. Without it nothing is run: two builds at once are what
    // the queue is for.
    let lock = match HeavyTaskLock::acquire_patiently() {
        Ok(lock) => lock,
        Err(err) => {
            return VerifyReport {
                workspace: workspace.id.clone(),
                profile: profile_str,
                kind: workspace.kind.clone(),
                repo: workspace.path.clone(),
                ok: false,
                reason: opts.wants_tests().then_some(ZERO_TESTS),
                degraded_for_ram: false,
                free_ram_mb: check_ram_admission(0).free_ram_mb,
                lock_wait_ms: started_all.elapsed().as_millis() as u64,
                total_ms: started_all.elapsed().as_millis() as u64,
                env_local_sha256: sha256_file(&repo.join(".env.local")),
                target_files: opts.files.clone(),
                steps: vec![VerifyStepResult {
                    step: "ram-admission-queue".to_string(),
                    ok: false,
                    exit_code: -2,
                    ms: started_all.elapsed().as_millis() as u64,
                    error_count: Some(1),
                    detail: Some(err.to_string()),
                    ..Default::default()
                }],
                oracle: None,
            };
        }
    };
    let lock_wait_ms = lock.wait_ms;

    // 2. Fast RAM Admission Check (< 1 ms)
    let ram = check_ram_admission(580);
    if ram.mode == RamAdmissionMode::BlockCriticalOom {
        return VerifyReport {
            workspace: workspace.id.clone(),
            profile: profile_str,
            kind: workspace.kind.clone(),
            repo: workspace.path.clone(),
            ok: false,
            reason: opts.wants_tests().then_some(ZERO_TESTS),
            degraded_for_ram: true,
            free_ram_mb: ram.free_ram_mb,
            lock_wait_ms,
            total_ms: started_all.elapsed().as_millis() as u64,
            env_local_sha256: sha256_file(&repo.join(".env.local")),
            target_files: opts.files.clone(),
            steps: vec![VerifyStepResult {
                step: "ram-admission-gate".to_string(),
                ok: false,
                exit_code: -2,
                ms: 1,
                error_count: Some(1),
                detail: Some(format!(
                    "Critical RAM pressure ({} MB free < 380 MB); heavy verify blocked to prevent OS OOM",
                    ram.free_ram_mb
                )),
                ..Default::default()
            }],
            oracle: None,
        };
    }

    let degraded_for_ram = ram.mode == RamAdmissionMode::DegradeLightweight;
    let is_git = find_git_root(repo).is_some();
    let git_bin = Path::new("git");

    let target_files: Vec<String> = if !opts.files.is_empty() {
        opts.files
            .iter()
            .map(|f| normalize_rel_path(Path::new(f.trim())))
            .filter(|f| !f.is_empty())
            .collect()
    } else if is_git {
        collect_changed_files(repo)
    } else {
        Vec::new()
    };

    let mut steps = Vec::new();

    // Shared Step A: Frozen files invariant
    if is_git
        && let Some(inv) = &workspace.invariants
        && let Some(commit) = &inv.frozen_commit
        && !inv.frozen_files.is_empty()
    {
        let mut args = vec![
            "diff".to_string(),
            "--exit-code".to_string(),
            commit.clone(),
            "--".to_string(),
        ];
        args.extend(inv.frozen_files.iter().cloned());
        let r = run_step_cmd(git_bin, &args, repo);
        steps.push(
            VerifyStepResult {
                step: "frozen-files".to_string(),
                ok: r.ok,
                exit_code: r.exit_code,
                ms: r.ms,
                files_checked: Some(inv.frozen_files.len()),
                ..Default::default()
            }
            .with_failure(&r, Vec::new()),
        );
    }

    // Shared Step B: Git whitespace / conflict marker check
    if is_git {
        let args = vec!["diff".to_string(), "--check".to_string()];
        let r = run_step_cmd(git_bin, &args, repo);
        steps.push(
            VerifyStepResult {
                step: "git-diff-check".to_string(),
                ok: r.ok,
                exit_code: r.exit_code,
                ms: r.ms,
                ..Default::default()
            }
            .with_failure(&r, Vec::new()),
        );
    }

    let parts = sub_workspaces(repo, &workspace.kind);
    let run = Engines {
        workspace,
        opts,
        degraded_for_ram,
    };
    if parts.is_empty() {
        run.engine(repo, &workspace.kind, opts, &target_files, &mut steps);
    } else {
        run.parts(repo, &parts, &target_files, &mut steps);
    }
    let reason = zero_tests(opts, degraded_for_ram, ram.free_ram_mb, &mut steps);

    drop(lock);
    let all_ok = steps.iter().all(|s| s.ok);
    VerifyReport {
        workspace: workspace.id.clone(),
        profile: profile_str,
        kind: workspace.kind.clone(),
        repo: workspace.path.clone(),
        ok: all_ok,
        reason,
        degraded_for_ram,
        free_ram_mb: ram.free_ram_mb,
        lock_wait_ms,
        total_ms: started_all.elapsed().as_millis() as u64,
        env_local_sha256: sha256_file(&repo.join(".env.local")),
        target_files,
        steps,
        oracle: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use exo_core::workspaces::resolve_workspace;

    /// A folder that is not a project, with files inside.
    fn folder(tag: &str, files: &[(&str, &str)]) -> (Workspace, PathBuf) {
        let root = std::env::temp_dir().join(format!("tca_verify_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let repo = root.join("repo");
        for (rel, text) in files {
            let path = repo.join(rel);
            fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            fs::write(path, text).expect("file");
        }
        let paths = ControlPaths::from_root(root.join("control"));
        let ws = resolve_workspace(&paths, Some(&repo.to_string_lossy())).expect("ws");
        (ws, root)
    }

    const MANIFEST: &str =
        "[package]\nname = \"inner\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n";
    const LIB: &str = "pub fn one() -> u8 {\n    1\n}\n\n#[test]\nfn one_is_one() {\n    assert_eq!(one(), 1);\n}\n";

    fn only_tests() -> VerifyOptions {
        VerifyOptions {
            skip_format: true,
            skip_lint: true,
            skip_tsc: true,
            skip_arch: true,
            ..VerifyOptions::default()
        }
    }

    #[test]
    fn projects_are_found_only_below_a_folder_that_is_not_one() {
        let (ws, root) = folder(
            "find",
            &[
                ("engine/Cargo.toml", MANIFEST),
                ("engine/crates/a/Cargo.toml", MANIFEST),
                ("engine-ui/package.json", "{}"),
                ("apps/web/package.json", "{}"),
                ("apps/web/node_modules/x/package.json", "{}"),
                ("a/b/c/d/package.json", "{}"),
                ("tests/fixtures/x/Cargo.toml", MANIFEST),
            ],
        );
        let repo = Path::new(&ws.path);
        let names = |found: Vec<Part>| -> Vec<(String, bool)> {
            found.into_iter().map(|p| (p.rel, p.rust)).collect()
        };
        let wanted = [("apps/web", false), ("engine", true), ("engine-ui", false)];
        assert_eq!(
            names(sub_workspaces(repo, "folder")),
            wanted.map(|(rel, rust)| (rel.to_string(), rust))
        );
        fs::write(repo.join("package.json"), "{}").expect("manifest");
        assert!(sub_workspaces(repo, "node").is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_test_goes_to_the_project_that_can_have_it() {
        let (ws, root) = folder(
            "names",
            &[
                ("engine/Cargo.toml", MANIFEST),
                ("web/package.json", "{}"),
                ("web/src/a.test.ts", ""),
            ],
        );
        let repo = Path::new(&ws.path);
        let parts = sub_workspaces(repo, "folder");
        let ask = |test: &str| -> Vec<Option<String>> {
            let own = |p| test_inside(repo, p, false, test);
            parts.iter().map(own).collect()
        };
        let some = |t: &str| Some(t.to_string());
        assert_eq!(ask("one_is_one"), [some("one_is_one"), None]);
        assert_eq!(ask("web/src/a.test.ts"), [None, some("src/a.test.ts")]);
        assert_eq!(ask("src/a.test.ts"), [None, some("src/a.test.ts")]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_tests_of_an_inner_project_run_and_its_failures_have_the_whole_path() {
        let (ws, root) = folder(
            "inner",
            &[("engine/Cargo.toml", MANIFEST), ("engine/src/lib.rs", LIB)],
        );
        let all = VerifyOptions {
            all_tests: true,
            ..only_tests()
        };
        let report = run_verify_pipeline(&ws, &all);
        assert!(report.ok && report.tested(), "{report:?}");
        assert_eq!(report.reason, None);
        let step = report
            .steps
            .iter()
            .find(|s| s.step == "cargo-test")
            .expect("step");
        assert_eq!(step.workspace.as_deref(), Some("engine"));
        assert_eq!(step.tests.map(|t| t.passed), Some(1));

        let lib = Path::new(&ws.path).join("engine/src/lib.rs");
        fs::write(lib, LIB.replace("    1\n", "    2\n")).expect("break");
        let report = run_verify_pipeline(&ws, &all);
        let found = report.steps.iter().find_map(|s| s.diagnostics.as_ref());
        assert!(!report.ok && report.reason.is_none(), "{report:?}");
        assert_eq!(
            found.and_then(|d| d[0].file.as_deref()),
            Some("engine/src/lib.rs"),
            "{report:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn tests_are_counted_even_when_the_suite_was_stopped() {
        let whole = "test a ... ok\ntest b ... FAILED\n\ntest result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.1s\n";
        let count = |out: &str| {
            let t = count_libtest(out);
            (t.passed, t.failed, t.ignored)
        };
        assert_eq!(count(whole), (1, 1, 0));
        let cut = format!("{whole}\nrunning 3 tests\ntest c ... ok\ntest d ... ignored, slow\n");
        assert_eq!(count(&cut), (2, 1, 1));
        assert_eq!(count("test c ... ok\n"), (1, 0, 0));
        assert_eq!(count(""), (0, 0, 0));
    }

    #[test]
    fn asking_for_tests_and_running_none_is_a_failure() {
        let (ws, root) = folder(
            "zero",
            &[("engine/Cargo.toml", MANIFEST), ("engine/src/lib.rs", LIB)],
        );
        let named = VerifyOptions {
            tests: vec!["no_such_test".to_string()],
            ..only_tests()
        };
        let report = run_verify_pipeline(&ws, &named);
        assert!(!report.ok, "{report:?}");
        assert_eq!(report.reason, Some("zero_tests_executed"));
        assert!(report.only_lacks_tests());
        let last = report.steps.last().expect("step");
        assert!(last.diagnostics.is_none());
        assert!(last.failure_brief().contains("no_such_test"), "{last:?}");

        // A folder with nothing to run, asked in each of the three ways, and not asked.
        let (empty, other) = folder("empty", &[("notes.md", "x")]);
        for opts in [
            VerifyOptions {
                all_tests: true,
                ..only_tests()
            },
            VerifyOptions {
                auto_tests: true,
                tests_requested: true,
                ..only_tests()
            },
            VerifyOptions {
                tests: vec!["a.test.js".to_string()],
                ..only_tests()
            },
        ] {
            let report = run_verify_pipeline(&empty, &opts);
            assert_eq!(
                (report.ok, report.reason),
                (false, Some(ZERO_TESTS)),
                "{opts:?}"
            );
        }
        let auto = VerifyOptions {
            auto_tests: true,
            ..only_tests()
        };
        assert!(run_verify_pipeline(&empty, &auto).ok);

        // Tests left out for lack of memory were not run either.
        let mut steps = Vec::new();
        assert_eq!(zero_tests(&named, true, 400, &mut steps), Some(ZERO_TESTS));
        assert!(steps[0].failure_brief().contains("400 MB"), "{steps:?}");
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&other);
    }
}
