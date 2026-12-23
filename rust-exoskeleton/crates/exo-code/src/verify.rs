use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use exo_core::config::{ControlPaths, normalize_rel_path};
use exo_core::git_info::{run_git, sha256_file};
use exo_core::privacy::redact_secrets;
use exo_core::workspaces::Workspace;
use exo_system::{HeavyTaskLock, RamAdmissionMode, check_ram_admission};
use serde::Serialize;
use serde_json::Value;

use crate::graph::{
    build_import_graph_cached, collect_transitive_tests, detect_boundary_violations, is_test_rel,
};
use crate::oracles::{
    BenchOracleOptions, DEFAULT_FALSIFY_SEED, DEFAULT_ORACLE_TIMEOUT_MS, FalsifyOracleOptions,
    MutationOracleOptions, run_bench_oracle, run_falsify_oracle, run_mutation_oracle,
};
use crate::parser::is_supported_js_ts;

const ZERO_COST_ENV: &[(&str, &str)] = &[
    ("AI_GENERATION_ENABLED", "false"),
    ("AI_KILL_SWITCH", "true"),
    ("SCIENTIFIC_SOURCES_ENABLED", "false"),
    ("PDF_WORKER_ENABLED", "false"),
    ("COREPACK_ENABLE_NETWORK", "0"),
    ("npm_config_offline", "true"),
];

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
    pub ast_cache_dir: Option<PathBuf>,
    pub control_paths: Option<ControlPaths>,
    pub seed: Option<u64>,
    pub target_expr: Option<String>,
    pub iterations: Option<usize>,
    pub max_mutants: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TscDiagnostic {
    pub file: String,
    pub line: usize,
    pub col: usize,
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyStepResult {
    pub step: String,
    pub ok: bool,
    pub exit_code: i32,
    pub ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files_checked: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Vec<TscDiagnostic>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suites: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyReport {
    pub workspace: String,
    pub profile: String,
    pub kind: String,
    pub repo: String,
    pub ok: bool,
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

struct CmdRun {
    ok: bool,
    exit_code: i32,
    ms: u64,
    stdout: String,
    stderr: String,
}

fn run_step_cmd(program: &Path, args: &[String], cwd: &Path) -> CmdRun {
    let started = Instant::now();
    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(cwd);
    for (k, v) in ZERO_COST_ENV {
        cmd.env(k, v);
    }
    if let Ok(user_profile) = std::env::var("USERPROFILE") {
        let cargo_bin = Path::new(&user_profile).join(".cargo").join("bin");
        if cargo_bin.is_dir()
            && let Ok(existing_path) = std::env::var("PATH")
        {
            cmd.env("PATH", format!("{};{}", cargo_bin.display(), existing_path));
        }
    }
    match cmd.output() {
        Ok(out) => CmdRun {
            ok: out.status.success(),
            exit_code: out.status.code().unwrap_or(-1),
            ms: started.elapsed().as_millis() as u64,
            stdout: redact_secrets(&String::from_utf8_lossy(&out.stdout))
                .trim()
                .to_string(),
            stderr: redact_secrets(&String::from_utf8_lossy(&out.stderr))
                .trim()
                .to_string(),
        },
        Err(err) => CmdRun {
            ok: false,
            exit_code: -1,
            ms: started.elapsed().as_millis() as u64,
            stdout: String::new(),
            stderr: err.to_string(),
        },
    }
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

fn resolve_repo_bin(repo: &Path, rel_bin: &str) -> Option<PathBuf> {
    let full = repo.join("node_modules").join(rel_bin);
    full.is_file().then_some(full)
}

fn parse_tsc_diagnostics(output: &str) -> Vec<TscDiagnostic> {
    let mut out = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        let Some((head, rest)) = trimmed.split_once("): error ") else {
            continue;
        };
        let Some((file_part, pos_part)) = head.rsplit_once('(') else {
            continue;
        };
        let Some((line_s, col_s)) = pos_part.split_once(',') else {
            continue;
        };
        let Some((code_s, msg_s)) = rest.split_once(": ") else {
            continue;
        };
        let (Ok(line_n), Ok(col_n)) = (line_s.parse::<usize>(), col_s.parse::<usize>()) else {
            continue;
        };
        out.push(TscDiagnostic {
            file: file_part.replace('\\', "/"),
            line: line_n,
            col: col_n,
            code: code_s.trim().to_string(),
            message: msg_s.trim().to_string(),
        });
    }
    out
}

fn collect_changed_files(repo: &Path) -> Vec<String> {
    if !repo.join(".git").exists() {
        return Vec::new();
    }
    run_git(repo, &["status", "--porcelain"])
        .map(|raw| {
            raw.lines()
                .filter(|line| line.len() >= 4)
                .map(|line| line[3..].trim().trim_matches('"').replace('\\', "/"))
                .filter(|rel| repo.join(rel).is_file())
                .collect()
        })
        .unwrap_or_default()
}

fn run_python_verify(
    workspace: &Workspace,
    repo: &Path,
    opts: &VerifyOptions,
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
        steps.push(VerifyStepResult {
            step: "python-architecture".to_string(),
            ok: r.ok,
            exit_code: r.exit_code,
            ms: r.ms,
            files_checked: None,
            error_count: None,
            diagnostics: None,
            suites: None,
            summary: (!tail.is_empty()).then_some(tail),
            detail: (!r.ok).then(|| {
                format!("{}\n{}", r.stdout, r.stderr)
                    .chars()
                    .take(1000)
                    .collect()
            }),
        });
    }

    let venv_ruff = repo.join(".venv").join("Scripts").join("ruff.exe");
    if !opts.skip_lint && venv_ruff.is_file() {
        let r = run_step_cmd(&venv_ruff, &["check".to_string(), ".".to_string()], repo);
        steps.push(VerifyStepResult {
            step: "ruff".to_string(),
            ok: r.ok,
            exit_code: r.exit_code,
            ms: r.ms,
            files_checked: None,
            error_count: None,
            diagnostics: None,
            suites: None,
            summary: None,
            detail: (!r.ok).then(|| r.stdout.chars().take(1000).collect()),
        });
    }

    if !opts.skip_tsc && !degraded_for_ram && repo.join("src").is_dir() {
        let r = run_step_cmd(
            &py_bin,
            &["-m".to_string(), "mypy".to_string(), "src".to_string()],
            repo,
        );
        steps.push(VerifyStepResult {
            step: "mypy".to_string(),
            ok: r.ok,
            exit_code: r.exit_code,
            ms: r.ms,
            files_checked: None,
            error_count: None,
            diagnostics: None,
            suites: None,
            summary: None,
            detail: (!r.ok).then(|| r.stdout.chars().take(1000).collect()),
        });
    }

    if !opts.tests.is_empty() && !degraded_for_ram {
        let mut args = vec!["-m".to_string(), "pytest".to_string(), "-q".to_string()];
        args.extend(opts.tests.iter().cloned());
        let r = run_step_cmd(&py_bin, &args, repo);
        steps.push(VerifyStepResult {
            step: "pytest".to_string(),
            ok: r.ok,
            exit_code: r.exit_code,
            ms: r.ms,
            files_checked: None,
            error_count: None,
            diagnostics: None,
            suites: Some(opts.tests.clone()),
            summary: None,
            detail: (!r.ok).then(|| r.stdout.chars().take(1000).collect()),
        });
    }
}

fn run_rust_verify(
    repo: &Path,
    opts: &VerifyOptions,
    degraded_for_ram: bool,
    steps: &mut Vec<VerifyStepResult>,
) {
    let cargo_bin = resolve_cargo_exe();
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
        let r = run_step_cmd(&cargo_bin, &args, repo);
        steps.push(VerifyStepResult {
            step: "cargo-fmt".to_string(),
            ok: r.ok,
            exit_code: r.exit_code,
            ms: r.ms,
            files_checked: None,
            error_count: None,
            diagnostics: None,
            suites: None,
            summary: None,
            detail: (!r.ok).then(|| {
                format!("{}\n{}", r.stdout, r.stderr)
                    .chars()
                    .take(800)
                    .collect()
            }),
        });
    }
    if !opts.skip_lint && !degraded_for_ram {
        let args = vec![
            "clippy".to_string(),
            "--workspace".to_string(),
            "--all-targets".to_string(),
            "--".to_string(),
            "-D".to_string(),
            "warnings".to_string(),
        ];
        let r = run_step_cmd(&cargo_bin, &args, repo);
        steps.push(VerifyStepResult {
            step: "cargo-clippy".to_string(),
            ok: r.ok,
            exit_code: r.exit_code,
            ms: r.ms,
            files_checked: None,
            error_count: None,
            diagnostics: None,
            suites: None,
            summary: None,
            detail: (!r.ok).then(|| r.stderr.chars().take(1200).collect()),
        });
    }
    if (opts.auto_tests || !opts.tests.is_empty()) && !degraded_for_ram {
        let args = vec!["test".to_string(), "--workspace".to_string()];
        let r = run_step_cmd(&cargo_bin, &args, repo);
        steps.push(VerifyStepResult {
            step: "cargo-test".to_string(),
            ok: r.ok,
            exit_code: r.exit_code,
            ms: r.ms,
            files_checked: None,
            error_count: None,
            diagnostics: None,
            suites: None,
            summary: None,
            detail: (!r.ok).then(|| r.stdout.chars().take(1200).collect()),
        });
    }
}

pub fn run_verify_pipeline(workspace: &Workspace, opts: &VerifyOptions) -> VerifyReport {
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
                        diagnostics: None,
                        suites: None,
                        summary: Some(vec![format!(
                            "tested={} seed={} falsified={}",
                            rep.cases_tested, rep.seed, rep.falsified
                        )]),
                        detail: rep.failure_detail,
                    });
                    pass
                }
                Err(err) => {
                    steps.push(VerifyStepResult {
                        step: "oracle-falsify".to_string(),
                        ok: false,
                        exit_code: -1,
                        ms: started_all.elapsed().as_millis() as u64,
                        files_checked: None,
                        error_count: Some(1),
                        diagnostics: None,
                        suites: None,
                        summary: None,
                        detail: Some(err.to_string()),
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
                        diagnostics: None,
                        suites: None,
                        summary,
                        detail: rep.error,
                    });
                    rep.ok
                }
                Err(err) => {
                    steps.push(VerifyStepResult {
                        step: "oracle-bench".to_string(),
                        ok: false,
                        exit_code: -1,
                        ms: started_all.elapsed().as_millis() as u64,
                        files_checked: None,
                        error_count: Some(1),
                        diagnostics: None,
                        suites: None,
                        summary: None,
                        detail: Some(err.to_string()),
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
                            diagnostics: None,
                            suites: Some(rep.test_suites.clone()),
                            summary: Some(vec![format!(
                                "score={}% killed={} survived={} timedOut={}",
                                rep.mutation_score_pct, rep.killed, rep.survived, rep.timed_out
                            )]),
                            detail: None,
                        });
                        rep.ok
                    }
                    Err(err) => {
                        steps.push(VerifyStepResult {
                            step: "oracle-mutate".to_string(),
                            ok: false,
                            exit_code: -1,
                            ms: started_all.elapsed().as_millis() as u64,
                            files_checked: None,
                            error_count: Some(1),
                            diagnostics: None,
                            suites: None,
                            summary: None,
                            detail: Some(err.to_string()),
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

    // 1. OS-wide Named Kernel Mutex (prevents concurrent OOM thrashing on 8 GB PC)
    let lock = HeavyTaskLock::acquire(60_000);
    let lock_wait_ms = lock.as_ref().map(|g| g.wait_ms).unwrap_or(0);

    // 2. Fast RAM Admission Check (< 1 ms)
    let ram = check_ram_admission(580);
    if ram.mode == RamAdmissionMode::BlockCriticalOom {
        return VerifyReport {
            workspace: workspace.id.clone(),
            profile: profile_str,
            kind: workspace.kind.clone(),
            repo: workspace.path.clone(),
            ok: false,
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
                files_checked: None,
                error_count: Some(1),
                diagnostics: None,
                suites: None,
                summary: None,
                detail: Some(format!(
                    "Critical RAM pressure ({} MB free < 380 MB); heavy verify blocked to prevent OS OOM",
                    ram.free_ram_mb
                )),
            }],
            oracle: None,
        };
    }

    let degraded_for_ram = ram.mode == RamAdmissionMode::DegradeLightweight;
    let is_git = repo.join(".git").exists();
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
        steps.push(VerifyStepResult {
            step: "frozen-files".to_string(),
            ok: r.ok,
            exit_code: r.exit_code,
            ms: r.ms,
            files_checked: Some(inv.frozen_files.len()),
            error_count: None,
            diagnostics: None,
            suites: None,
            summary: None,
            detail: (!r.ok).then(|| r.stdout.chars().take(600).collect()),
        });
    }

    // Shared Step B: Git whitespace / conflict marker check
    if is_git {
        let args = vec!["diff".to_string(), "--check".to_string()];
        let r = run_step_cmd(git_bin, &args, repo);
        steps.push(VerifyStepResult {
            step: "git-diff-check".to_string(),
            ok: r.ok,
            exit_code: r.exit_code,
            ms: r.ms,
            files_checked: None,
            error_count: None,
            diagnostics: None,
            suites: None,
            summary: None,
            detail: (!r.ok).then(|| r.stdout.chars().take(600).collect()),
        });
    }

    // Dispatch polymorphic engine verification
    if workspace.kind.starts_with("python") || repo.join("pyproject.toml").is_file() {
        run_python_verify(workspace, repo, opts, degraded_for_ram, &mut steps);
    } else if workspace.kind.starts_with("rust") || repo.join("Cargo.toml").is_file() {
        run_rust_verify(repo, opts, degraded_for_ram, &mut steps);
    } else {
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
                diagnostics: None,
                suites: None,
                summary: (!violations.is_empty()).then_some(violations),
                detail: None,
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
            let msg = if r.stderr.is_empty() {
                &r.stdout
            } else {
                &r.stderr
            };
            steps.push(VerifyStepResult {
                step: "prettier".to_string(),
                ok: r.ok,
                exit_code: r.exit_code,
                ms: r.ms,
                files_checked: Some(code_files.len()),
                error_count: None,
                diagnostics: None,
                suites: None,
                summary: None,
                detail: (!r.ok).then(|| msg.chars().take(800).collect()),
            });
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
            let msg = if r.stdout.is_empty() {
                &r.stderr
            } else {
                &r.stdout
            };
            steps.push(VerifyStepResult {
                step: "eslint".to_string(),
                ok: r.ok,
                exit_code: r.exit_code,
                ms: r.ms,
                files_checked: Some(code_files.len()),
                error_count: None,
                diagnostics: None,
                suites: None,
                summary: None,
                detail: (!r.ok).then(|| msg.chars().take(1200).collect()),
            });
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
            steps.push(VerifyStepResult {
                step: "architecture".to_string(),
                ok: r.ok,
                exit_code: r.exit_code,
                ms: r.ms,
                files_checked: None,
                error_count: None,
                diagnostics: None,
                suites: None,
                summary: Some(last_line),
                detail: (!r.ok).then(|| r.stderr.chars().take(1000).collect()),
            });
        }

        // TypeScript compiler check (`tsc --noEmit`), skipped automatically if RAM degraded
        if !opts.skip_tsc
            && !degraded_for_ram
            && repo.join("tsconfig.json").is_file()
            && let Some(tsc) = resolve_repo_bin(repo, "typescript/bin/tsc")
        {
            let args = vec![tsc.to_string_lossy().to_string(), "--noEmit".to_string()];
            let r = run_step_cmd(&node_bin, &args, repo);
            let combined = format!("{}\n{}", r.stdout, r.stderr);
            let diags = if r.ok {
                Vec::new()
            } else {
                parse_tsc_diagnostics(&combined)
            };
            let err_count = diags.len();
            steps.push(VerifyStepResult {
                step: "tsc".to_string(),
                ok: r.ok,
                exit_code: r.exit_code,
                ms: r.ms,
                files_checked: None,
                error_count: Some(err_count),
                diagnostics: (!r.ok).then(|| diags.into_iter().take(25).collect()),
                suites: None,
                summary: None,
                detail: None,
            });
        }

        // Targeted Vitest inferred from the single cached import graph
        let mut test_suites: Vec<String> = opts
            .tests
            .iter()
            .map(|t| normalize_rel_path(Path::new(t.trim())))
            .filter(|t| !t.is_empty())
            .collect();

        if test_suites.is_empty() && opts.auto_tests && !code_files.is_empty() {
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

        if !test_suites.is_empty()
            && !degraded_for_ram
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
            steps.push(VerifyStepResult {
                step: "vitest".to_string(),
                ok: r.ok,
                exit_code: r.exit_code,
                ms: r.ms,
                files_checked: None,
                error_count: None,
                diagnostics: None,
                suites: Some(test_suites),
                summary: Some(tail_lines),
                detail: None,
            });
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
            steps.push(VerifyStepResult {
                step: "readiness".to_string(),
                ok: r.ok,
                exit_code: r.exit_code,
                ms: r.ms,
                files_checked: None,
                error_count: None,
                diagnostics: None,
                suites: None,
                summary: Some(badges),
                detail: (!r.ok).then(|| r.stderr.chars().take(800).collect()),
            });
        }
    }

    drop(lock);
    let all_ok = steps.iter().all(|s| s.ok);
    VerifyReport {
        workspace: workspace.id.clone(),
        profile: profile_str,
        kind: workspace.kind.clone(),
        repo: workspace.path.clone(),
        ok: all_ok,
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
