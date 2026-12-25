//! Trying candidate changes on a copy of the project, away from the real one.
//!
//! The project itself is not touched until a candidate has won and a person has agreed. What
//! judges the candidates (tests, evaluators) is compared with the original after every run, and
//! what runs from outside the candidate is taken from the original.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

use exo_core::config::{ControlPaths, find_tool_binary, normalize_rel_path};
use exo_core::git_info::run_git;
use exo_core::privacy::is_sensitive_path;
use exo_core::proc::{clean_env, output_with_deadline};
use exo_core::task::{self, Phase};
use exo_core::workspaces::Workspace;
use exo_core::{ExoError, Result};
use exo_system::build_jobs;
use serde_json::Value;

use crate::verify::{VerifyOptions, run_verify_pipeline};

const MAX_COPY_BYTES: u64 = 600 * 1024 * 1024;
const MAX_COPY_FILES: usize = 40_000;
/// What git ignores is left out too; these, always.
const SKIP: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".venv",
    ".next",
    ".turbo",
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
];
const STAGE: Duration = Duration::from_secs(20 * 60);
const KEEP_BUILDS: Duration = Duration::from_secs(7 * 24 * 3600);

/// The two copies: what there is and what is tried.
pub struct Arena {
    dir: PathBuf,
    /// Top of the original: the repository, which may be above the workspace.
    top: PathBuf,
    inner: PathBuf,
    rust: bool,
}

/// How a copy did.
#[derive(Default, Clone)]
pub struct Run {
    pub ok: bool,
    /// Last stage reached.
    pub stage: &'static str,
    pub detail: String,
    pub ms: u64,
    pub exe: Option<PathBuf>,
}

impl Run {
    fn fail(stage: &'static str, detail: String) -> Self {
        let detail = detail.chars().take(600).collect();
        Self {
            stage,
            detail,
            ..Self::default()
        }
    }
}

impl Arena {
    pub fn new(paths: &ControlPaths, ws: &Workspace) -> Result<Self> {
        let real = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let repo = real(Path::new(&ws.path));
        let top = run_git(&repo, &["rev-parse", "--show-toplevel"])
            .map(|t| real(Path::new(t.trim())))
            .filter(|t| repo.starts_with(t))
            .unwrap_or_else(|| repo.clone());
        let inner = repo
            .strip_prefix(&top)
            .unwrap_or(Path::new(""))
            .to_path_buf();
        let all = paths.state_root.join("evolve");
        if let Ok(old) = fs::read_dir(&all) {
            for entry in old.flatten() {
                let stale = entry.metadata().and_then(|m| m.modified()).is_ok_and(|t| {
                    SystemTime::now()
                        .duration_since(t)
                        .is_ok_and(|d| d > KEEP_BUILDS)
                });
                if stale {
                    let _ = fs::remove_dir_all(entry.path());
                }
            }
        }
        let name = crate::diff::content_hash(&repo.to_string_lossy());
        let dir = all.join(&name[..name.len().min(12)]);
        let arena = Self {
            rust: repo.join("Cargo.toml").is_file(),
            dir,
            top,
            inner,
        };
        for side in ["base", "cand"] {
            let _ = fs::remove_dir_all(arena.dir.join(side));
        }
        task::report(Phase::Edit, "Preparando una copia", None);
        arena.copy()?;
        Ok(arena)
    }

    fn copy(&self) -> Result<()> {
        let skip = |name: &str| SKIP.iter().any(|s| name.eq_ignore_ascii_case(s));
        let own = fs::canonicalize(&self.dir).unwrap_or_else(|_| self.dir.clone());
        let walker = ignore::WalkBuilder::new(&self.top)
            .hidden(false)
            .filter_entry(move |e| {
                let dir = e.file_type().is_some_and(|t| t.is_dir());
                !(dir && (skip(&e.file_name().to_string_lossy()) || e.path() == own))
            })
            .build();
        let (mut bytes, mut files) = (0u64, 0usize);
        for entry in walker.flatten() {
            let path = entry.path();
            if !entry.file_type().is_some_and(|t| t.is_file()) || is_sensitive_path(path) {
                continue;
            }
            task::check()?;
            let rel = path.strip_prefix(&self.top).unwrap_or(path);
            bytes += entry.metadata().map_or(0, |m| m.len());
            files += 1;
            if bytes > MAX_COPY_BYTES || files > MAX_COPY_FILES {
                return Err(ExoError::InvalidInput(
                    "the project is too big to try changes on a copy (600 MB or 40,000 files without what git ignores)".to_string(),
                ));
            }
            for side in ["base", "cand"] {
                let to = self.dir.join(side).join(rel);
                if let Some(parent) = to.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(path, to)?;
            }
        }
        for side in ["base", "cand"] {
            fs::create_dir_all(self.repo(side))?;
            // Installed packages are shared, not copied.
            for (from, to) in [
                (self.top.clone(), self.dir.join(side)),
                (self.top.join(&self.inner), self.repo(side)),
            ] {
                let (from, to) = (from.join("node_modules"), to.join("node_modules"));
                if from.is_dir() && !to.exists() {
                    link_dir(&from, &to)?;
                }
                // How this computer builds; often ignored by git, and nothing builds without it.
                let config = Path::new(".cargo/config.toml");
                let (from, to) = (from.with_file_name(config), to.with_file_name(config));
                if from.is_file() && !to.exists() {
                    if let Some(parent) = to.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    fs::copy(from, to)?;
                }
            }
        }
        Ok(())
    }

    pub fn repo(&self, side: &str) -> PathBuf {
        self.dir.join(side).join(&self.inner)
    }

    pub fn workspace(&self, ws: &Workspace, side: &str) -> Workspace {
        Workspace {
            path: self.repo(side).to_string_lossy().to_string(),
            ..ws.clone()
        }
    }

    /// Leaves the candidate as the base again.
    pub fn reset(&self, touched: &[String]) -> Result<()> {
        let lock = "Cargo.lock".to_string();
        for rel in touched.iter().chain([&lock]) {
            let rel = normalize_rel_path(Path::new(rel));
            let (from, to) = (self.repo("base").join(&rel), self.repo("cand").join(&rel));
            if from.is_file() {
                if fs::read(&from).ok() != fs::read(&to).ok() {
                    fs::write(&to, fs::read(&from)?)?;
                }
            } else if to.is_file() {
                fs::remove_file(&to)?;
            }
        }
        Ok(())
    }

    /// Puts back what judges, after a candidate changed it while running.
    pub fn restore<'a>(&self, keys: impl Iterator<Item = &'a String>) -> Result<()> {
        let own: Vec<String> = keys
            .filter(|k| !Path::new(k).is_absolute())
            .cloned()
            .collect();
        self.reset(&own)
    }

    fn run(&self, program: &Path, args: &[&str], cwd: &Path, env: &[(&str, &Path)]) -> Result<Run> {
        let started = Instant::now();
        let mut cmd = Command::new(program);
        cmd.args(args).current_dir(cwd);
        clean_env(&mut cmd);
        cmd.env("CARGO_TARGET_DIR", self.dir.join("target"))
            // What it runs must not mix with the memory of the real one.
            .env("TOTALCONTROLLER_ROOT", self.dir.join("home"))
            .env("TOTALCONTROLLER_STATE_DIR", self.dir.join("home"))
            .env("TOTALCONTROLLER_ORB", "0")
            .env("TOTALCONTROLLER_CONFIRM", "deny");
        for (key, value) in env {
            cmd.env(key, value);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        let out = output_with_deadline(&mut cmd, STAGE)?;
        task::check()?;
        let text = |b: &[u8]| exo_core::privacy::redact_secrets(&String::from_utf8_lossy(b));
        let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
        let failed: Vec<&str> = stdout
            .lines()
            .chain(stderr.lines())
            .filter(|l| l.starts_with("error") || l.contains("FAILED") || l.contains("panicked at"))
            .take(8)
            .collect();
        let detail = if out.success {
            stdout
        } else if out.timed_out {
            "it did not finish in 20 minutes".to_string()
        } else if failed.is_empty() {
            let tail = stderr.trim_end();
            tail[tail.floor_char_boundary(tail.len().saturating_sub(500))..].to_string()
        } else {
            failed.join("\n")
        };
        Ok(Run {
            ok: out.success,
            detail,
            ms: started.elapsed().as_millis() as u64,
            ..Run::default()
        })
    }

    /// Compile, then tests. The first that fails ends it.
    pub fn check(
        &self,
        paths: &ControlPaths,
        ws: &Workspace,
        side: &str,
        label: &str,
    ) -> Result<Run> {
        let repo = self.repo(side);
        if !self.rust {
            task::report(Phase::Test, format!("{label}: tests"), None);
            let report = run_verify_pipeline(
                &self.workspace(ws, side),
                &VerifyOptions {
                    all_tests: true,
                    skip_format: true,
                    skip_lint: true,
                    check_types: true,
                    ast_cache_dir: Some(paths.ast_cache_dir.clone()),
                    control_paths: Some(paths.clone()),
                    ..VerifyOptions::default()
                },
            );
            task::check()?;
            if !report.ok {
                let steps = report.steps.iter().filter(|s| !s.ok);
                let brief: Vec<String> = steps
                    .map(|s| format!("{}: {}", s.step, s.failure_brief()))
                    .collect();
                return Ok(Run::fail("tests", brief.join(" | ")));
            }
            return Ok(Run {
                ok: true,
                stage: "tests",
                ms: report.total_ms,
                ..Run::default()
            });
        }
        let cargo = cargo();
        task::report(Phase::Compile, format!("{label}: compilando"), None);
        let jobs = build_jobs().to_string();
        let built = self.run(
            &cargo,
            &["test", "--workspace", "--no-run", "-j", &jobs],
            &repo,
            &[],
        )?;
        if !built.ok {
            return Ok(Run::fail("compile", built.detail));
        }
        let mut tested = self.tests(side, label)?;
        if !tested.ok {
            return Ok(Run::fail("tests", tested.detail));
        }
        tested.detail.clear();
        Ok(tested)
    }

    /// Only the tests, already compiled: what is measured.
    pub fn tests(&self, side: &str, label: &str) -> Result<Run> {
        task::report(Phase::Test, format!("{label}: tests"), None);
        let jobs = build_jobs().to_string();
        let args = ["test", "--workspace", "-j", &jobs];
        let run = self.run(&cargo(), &args, &self.repo(side), &[])?;
        Ok(Run {
            stage: "tests",
            ..run
        })
    }

    pub fn is_rust(&self) -> bool {
        self.rust
    }

    /// This engine built from that copy, if that is what the project makes.
    pub fn engine(&self, side: &str, label: &str) -> Result<Option<PathBuf>> {
        if !self.rust || self.evaluator("run-tasks.mjs").is_none() {
            return Ok(None);
        }
        task::report(Phase::Compile, format!("{label}: binario"), None);
        let jobs = build_jobs().to_string();
        let built = self.run(
            &cargo(),
            &["build", "--release", "-j", &jobs],
            &self.repo(side),
            &[],
        )?;
        let name = format!("totalcontrollerai{}", std::env::consts::EXE_SUFFIX);
        let exe = self.dir.join("target/release").join(name);
        if !built.ok || !exe.is_file() {
            return Ok(None);
        }
        // Both sides build to the same place.
        let own = self
            .dir
            .join(format!("{side}{}", std::env::consts::EXE_SUFFIX));
        fs::copy(exe, &own)?;
        Ok(Some(own))
    }

    /// An evaluator of the original, never the one of the candidate.
    fn evaluator(&self, name: &str) -> Option<PathBuf> {
        let path = self.top.join("benchmarks").join(name);
        path.is_file().then_some(path)
    }

    /// Short tasks done by both engines in turns: `{a: {passed, failed, bytes, ms}, b: …}`.
    pub fn tasks(&self, base: &Path, cand: &Path) -> Result<Option<Value>> {
        let (Some(script), Some(node)) = (self.evaluator("run-tasks.mjs"), node()) else {
            return Ok(None);
        };
        task::report(Phase::Test, "Comparando en tareas", None);
        let text = |p: &Path| p.to_string_lossy().trim_start_matches(r"\\?\").to_string();
        let args = [&text(&script), "--a", &text(base), "--b", &text(cand)];
        let run = self.run(&node, &args, &self.dir, &[])?;
        let report = run
            .detail
            .lines()
            .rev()
            .find_map(|l| serde_json::from_str(l).ok());
        report.map(Some).ok_or_else(|| {
            ExoError::InvalidInput(format!("the short tasks gave no result: {}", run.detail))
        })
    }

    /// The long suite. With an engine of its own it is the original's; if not, the copy, which is
    /// compared with the original before and after.
    pub fn outcome(&self, side: &str, engine: Option<&Path>) -> Result<Option<Run>> {
        let Some(original) = self.evaluator("run-outcome-tests.mjs") else {
            return Ok(None);
        };
        let node = node().unwrap_or_else(|| PathBuf::from("node"));
        task::report(Phase::Test, "Suite completa", None);
        let text = |p: &Path| p.to_string_lossy().trim_start_matches(r"\\?\").to_string();
        let run = match engine {
            Some(exe) => {
                let env = [("TOTALCONTROLLER_BIN", exe)];
                self.run(&node, &[&text(&original)], &self.dir, &env)?
            }
            None => {
                let own = self.dir.join(side);
                let script = own.join("benchmarks/run-outcome-tests.mjs");
                self.run(&node, &[&text(&script)], &own, &[])?
            }
        };
        Ok(Some(Run {
            stage: "outcome",
            ..run
        }))
    }
}

impl Drop for Arena {
    fn drop(&mut self) {
        // The builds stay: the next time starts warm.
        for side in ["base", "cand", "home"] {
            let _ = fs::remove_dir_all(self.dir.join(side));
        }
    }
}

fn cargo() -> PathBuf {
    find_tool_binary(&["CARGO"], &["cargo.exe", "cargo"]).unwrap_or_else(|| PathBuf::from("cargo"))
}

fn node() -> Option<PathBuf> {
    find_tool_binary(
        &["TOTALCONTROLLER_NODE_BIN", "NODE_BIN"],
        &["node.exe", "node"],
    )
}

#[cfg(windows)]
fn link_dir(from: &Path, to: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    let plain = |p: &Path| p.to_string_lossy().trim_start_matches(r"\\?\").to_string();
    let done = Command::new("cmd")
        .raw_arg(format!(
            "/c mklink /J \"{}\" \"{}\"",
            plain(to),
            plain(from)
        ))
        .creation_flags(0x0800_0000)
        .output()?;
    if !done.status.success() {
        return Err(ExoError::InvalidInput(
            "node_modules could not be shared with the copy".to_string(),
        ));
    }
    Ok(())
}

#[cfg(not(windows))]
fn link_dir(from: &Path, to: &Path) -> Result<()> {
    Ok(std::os::unix::fs::symlink(from, to)?)
}

/// `new` is faster only if its slowest run beats the fastest of `old`, by at least 5 %.
pub fn faster(old: &[u64], new: &[u64]) -> bool {
    let (Some(old), Some(new)) = (old.iter().min(), new.iter().max()) else {
        return false;
    };
    (*new as f64) <= (*old as f64) * 0.95
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noise_is_not_an_improvement() {
        assert!(faster(&[100, 110, 120], &[80, 90, 94]));
        assert!(!faster(&[100, 110, 120], &[70, 80, 99]));
        assert!(!faster(&[100], &[]));
    }
}
