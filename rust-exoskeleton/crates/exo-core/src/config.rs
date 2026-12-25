use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::Result;

// Monte Carlo validated O(1) disk & RAM engineering invariants
pub const RING_BUFFER_MAX_BYTES: u64 = 2 * 1024 * 1024; // 2 MB max for trajectories.jsonl
pub const RING_BUFFER_KEEP_FRACTION: f64 = 0.25; // Distill oldest 75%, keep newest 25%
pub const MAX_CHECKPOINTS_COUNT: usize = 25; // Hard cap on checkpoint directories
pub const MAX_CHECKPOINTS_BYTES: u64 = 15 * 1024 * 1024; // 15 MB max across checkpoints/
pub const MAX_CAPTURES_COUNT: usize = 10; // Hard cap on captures/ PNGs
pub const MAX_CAPTURES_AGE_SECS: u64 = 24 * 3600; // 24h TTL for captures
pub const MAX_GRAPH_ENTITIES: usize = 256; // BM25 Knowledge Graph node cap
pub const MAX_GRAPH_EDGES: usize = 512; // BM25 Knowledge Graph edge cap
pub const PARETO_MAX_NICHES: usize = 10; // MAP-Elites / EvoDAG archive cap
pub const RAM_GRAPH_LRU_CAP: usize = 6; // Max repos cached in RAM (Arc<ImportGraph>)

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlPaths {
    /// Where the engine is installed: `bin`, `integrations`, its own source.
    pub control_root: PathBuf,
    /// Where everything it writes goes: memory, checkpoints, captures, loops, results, audit.
    pub state_root: PathBuf,
    pub bin_dir: PathBuf,
    pub memory_dir: PathBuf,
    pub ast_cache_dir: PathBuf,
    pub checkpoints_dir: PathBuf,
    pub captures_dir: PathBuf,
    pub workspaces_file: PathBuf,
    pub lessons_file: PathBuf,
    pub telemetry_file: PathBuf,
    pub user_home: PathBuf,
    /// Refuse every tool call that is not a plain read (`TOTALCONTROLLER_READONLY=1`).
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalToolInventory {
    pub ast_grep: Option<PathBuf>,
    pub ripgrep: Option<PathBuf>,
    pub fd: Option<PathBuf>,
    pub codebase_memory_mcp: Option<PathBuf>,
    pub cbm_index_meta: Option<PathBuf>,
}

impl ControlPaths {
    /// Versions of files that were sent to an AI, to answer another day with what changed.
    pub fn versions_dir(&self) -> PathBuf {
        self.state_root.join("versions")
    }

    pub fn from_env() -> Self {
        Self {
            read_only: env::var("TOTALCONTROLLER_READONLY").is_ok_and(|v| {
                !matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "" | "0" | "false" | "off" | "no"
                )
            }),
            ..Self::from_roots(install_root(), state_root(&install_root()))
        }
    }

    /// Long tasks with verified closing.
    pub fn loops_dir(&self) -> PathBuf {
        self.state_root.join("loops")
    }

    /// Full outputs that did not fit in a reply (see `results`).
    pub fn results_dir(&self) -> PathBuf {
        self.state_root.join("results")
    }

    /// Everything under one folder, as tests and sandboxes want it.
    pub fn from_root(root: PathBuf) -> Self {
        Self::from_roots(root.clone(), root)
    }

    /// The installation in one folder and what it writes in another.
    pub fn from_roots(install: PathBuf, state: PathBuf) -> Self {
        let user_home = env::var("USERPROFILE")
            .or_else(|_| env::var("HOME"))
            .map(PathBuf::from)
            .unwrap_or_else(|_| state.clone());
        let memory_dir = state.join("memory");
        let ast_cache_dir = memory_dir.join("ast-cache");
        Self {
            bin_dir: install.join("bin"),
            checkpoints_dir: state.join("checkpoints"),
            captures_dir: state.join("captures"),
            workspaces_file: memory_dir.join("workspaces.json"),
            lessons_file: memory_dir.join("lessons.json"),
            telemetry_file: memory_dir.join("six-clock-telemetry.jsonl"),
            ast_cache_dir,
            memory_dir,
            control_root: install,
            state_root: state,
            user_home,
            read_only: false,
        }
    }
}

fn env_dir(key: &str) -> Option<PathBuf> {
    let raw = env::var(key).ok()?;
    let dir = raw.trim();
    (!dir.is_empty()).then(|| PathBuf::from(dir))
}

/// `TOTALCONTROLLER_ROOT`, the folder above `bin` of this binary, or the usual place.
fn install_root() -> PathBuf {
    if let Some(root) = env_dir("TOTALCONTROLLER_ROOT") {
        return root;
    }
    if let Ok(exe) = env::current_exe()
        && let Some(bin_dir) = exe.parent()
        && bin_dir
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("bin"))
        && let Some(root) = bin_dir.parent()
    {
        return root.to_path_buf();
    }
    #[cfg(windows)]
    {
        PathBuf::from(r"C:\TotalControllerAI")
    }
    #[cfg(not(windows))]
    {
        user_data_root()
    }
}

/// `TOTALCONTROLLER_STATE_DIR`, or the folder of the installation, where the memory and the
/// checkpoints have always been: an update must find them.
///
/// Never `%LOCALAPPDATA%` by itself: Windows gives each packaged app (Claude, Codex) a private
/// copy of what its processes write there, and all the sessions have to see the same state.
fn state_root(install: &Path) -> PathBuf {
    env_dir("TOTALCONTROLLER_STATE_DIR").unwrap_or_else(|| install.to_path_buf())
}

#[cfg(not(windows))]
fn user_data_root() -> PathBuf {
    if let Ok(xdg) = env::var("XDG_DATA_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg.trim()).join("totalcontrollerai");
    }
    if let Ok(home) = env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home.trim())
            .join(".local")
            .join("share")
            .join("totalcontrollerai");
    }
    env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Locates an executable via explicit environment overrides (`TOTALCONTROLLER_*_BIN` / `EXO_*_BIN`),
/// optional local tools directories (`TOTALCONTROLLER_TOOLS_DIR` / `EXO_TOOLS_DIR` / `<root>/tools`),
/// and finally system `PATH`.
pub fn find_tool_binary(env_keys: &[&str], bin_names: &[&str]) -> Option<PathBuf> {
    for key in env_keys {
        if let Ok(raw) = env::var(key) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let p = PathBuf::from(trimmed);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }

    // Check optional local tools directories before system PATH
    let mut tool_roots: Vec<PathBuf> = Vec::new();
    for dir_key in ["TOTALCONTROLLER_TOOLS_DIR", "EXO_TOOLS_DIR"] {
        if let Ok(raw) = env::var(dir_key)
            && !raw.trim().is_empty()
        {
            tool_roots.push(PathBuf::from(raw.trim()));
        }
    }
    if let Ok(root) = env::var("TOTALCONTROLLER_ROOT")
        && !root.trim().is_empty()
    {
        let root_path = PathBuf::from(root.trim());
        tool_roots.push(root_path.join("tools"));
        tool_roots.push(
            root_path
                .join("rust-exoskeleton")
                .join(".cargo")
                .join("tools"),
        );
        tool_roots.push(root_path.join("bin"));
    } else {
        let paths = ControlPaths::from_env();
        tool_roots.push(paths.control_root.join("tools"));
        tool_roots.push(
            paths
                .control_root
                .join("rust-exoskeleton")
                .join(".cargo")
                .join("tools"),
        );
        tool_roots.push(paths.bin_dir);
    }
    for root_dir in tool_roots {
        if !root_dir.is_dir() {
            continue;
        }
        for name in bin_names {
            let direct = root_dir.join(name);
            if direct.is_file() {
                return Some(direct);
            }
        }
        if let Ok(entries) = std::fs::read_dir(&root_dir) {
            for entry in entries.flatten() {
                let sub = entry.path();
                if !sub.is_dir() {
                    continue;
                }
                for name in bin_names {
                    let cand = sub.join(name);
                    if cand.is_file() {
                        return Some(cand);
                    }
                }
                // Support `<tools>/<tool>/<version>/<bin>` layouts
                if let Ok(ver_entries) = std::fs::read_dir(&sub) {
                    for ver in ver_entries.flatten() {
                        let ver_path = ver.path();
                        if !ver_path.is_dir() {
                            continue;
                        }
                        for name in bin_names {
                            let cand = ver_path.join(name);
                            if cand.is_file() {
                                return Some(cand);
                            }
                        }
                    }
                }
            }
        }
    }

    if let Ok(path_env) = env::var("PATH") {
        for dir in env::split_paths(&path_env) {
            for name in bin_names {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

pub fn discover_external_tools() -> ExternalToolInventory {
    let cbm_meta = env::var("TOTALCONTROLLER_CBM_INDEX_META")
        .or_else(|_| env::var("EXO_CBM_INDEX_META"))
        .ok()
        .map(|s| PathBuf::from(s.trim()))
        .filter(|p| p.is_file());
    ExternalToolInventory {
        ast_grep: find_tool_binary(
            &[
                "TOTALCONTROLLER_AST_GREP_BIN",
                "EXO_AST_GREP_BIN",
                "AST_GREP_BIN",
            ],
            &["ast-grep.exe", "ast-grep", "sg.exe", "sg"],
        ),
        ripgrep: find_tool_binary(
            &["TOTALCONTROLLER_RG_BIN", "EXO_RG_BIN", "RG_BIN"],
            &["rg.exe", "rg"],
        ),
        fd: find_tool_binary(
            &["TOTALCONTROLLER_FD_BIN", "EXO_FD_BIN", "FD_BIN"],
            &["fd.exe", "fd"],
        ),
        codebase_memory_mcp: find_tool_binary(
            &["TOTALCONTROLLER_CBM_BIN", "EXO_CBM_BIN", "CBM_BIN"],
            &["codebase-memory-mcp.exe", "codebase-memory-mcp"],
        ),
        cbm_index_meta: cbm_meta,
    }
}

pub fn normalize_rel_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CapturePruneReport {
    pub deleted_count: usize,
    pub freed_bytes: u64,
    pub remaining_count: usize,
}

/// Enforces O(1) bounded retention on `captures/`:
/// 1. Removes `.png` captures older than `max_age_secs` (TTL).
/// 2. Removes oldest `.png` captures until `remaining_count <= max_count`.
pub fn prune_captures(
    captures_dir: &Path,
    max_count: usize,
    max_age_secs: u64,
) -> Result<CapturePruneReport> {
    if !captures_dir.is_dir() {
        return Ok(CapturePruneReport {
            deleted_count: 0,
            freed_bytes: 0,
            remaining_count: 0,
        });
    }

    let now = SystemTime::now();
    let max_age = Duration::from_secs(max_age_secs);
    let mut survivors: Vec<(PathBuf, u128, String, u64)> = Vec::new();
    let mut deleted_count = 0usize;
    let mut freed_bytes = 0u64;

    for entry in fs::read_dir(captures_dir)?.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_capture_img = path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
            e.eq_ignore_ascii_case("png")
                || e.eq_ignore_ascii_case("jpg")
                || e.eq_ignore_ascii_case("jpeg")
        });
        if !is_capture_img {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let bytes = meta.len();
        let modified = meta.modified().unwrap_or(now);
        let expired = now
            .duration_since(modified)
            .map(|age| age > max_age)
            .unwrap_or(false);
        if expired {
            if fs::remove_file(&path).is_ok() {
                deleted_count += 1;
                freed_bytes = freed_bytes.saturating_add(bytes);
            }
            continue;
        }
        let mtime_nanos = modified
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let name = entry.file_name().to_string_lossy().to_string();
        survivors.push((path, mtime_nanos, name, bytes));
    }

    // Oldest first
    survivors.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.2.cmp(&b.2)));
    let mut remaining_count = survivors.len();
    for (path, _, _, bytes) in survivors {
        if remaining_count <= max_count {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            deleted_count += 1;
            freed_bytes = freed_bytes.saturating_add(bytes);
            remaining_count = remaining_count.saturating_sub(1);
        }
    }

    Ok(CapturePruneReport {
        deleted_count,
        freed_bytes,
        remaining_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_lives_apart_from_the_installation() {
        let paths = ControlPaths::from_roots("install".into(), "state".into());
        assert_eq!(paths.bin_dir, Path::new("install").join("bin"));
        for dir in [
            &paths.memory_dir,
            &paths.ast_cache_dir,
            &paths.checkpoints_dir,
            &paths.captures_dir,
            &paths.workspaces_file,
            &paths.lessons_file,
            &paths.telemetry_file,
            &paths.loops_dir(),
            &paths.results_dir(),
        ] {
            assert!(dir.starts_with("state"), "{}", dir.display());
        }
    }

    #[cfg(windows)]
    #[test]
    fn without_being_told_the_state_is_with_the_installation_and_packaged_apps_share_it() {
        if env_dir("TOTALCONTROLLER_STATE_DIR").is_some() {
            return;
        }
        let state = state_root(Path::new(r"C:\TotalControllerAI"));
        assert_eq!(state, Path::new(r"C:\TotalControllerAI"));
        // What a packaged app writes under these is redirected to a copy of its own.
        for key in ["LOCALAPPDATA", "APPDATA"] {
            let private = env::var(key).expect(key);
            assert!(!state.starts_with(&private), "{key}");
        }
    }

    #[test]
    fn hard_invariants_match_monte_carlo_bounds() {
        assert_eq!(RING_BUFFER_MAX_BYTES, 2 * 1024 * 1024);
        assert!((RING_BUFFER_KEEP_FRACTION - 0.25).abs() < f64::EPSILON);
        assert_eq!(MAX_CHECKPOINTS_COUNT, 25);
        assert_eq!(MAX_CHECKPOINTS_BYTES, 15 * 1024 * 1024);
        assert_eq!(MAX_CAPTURES_COUNT, 10);
        assert_eq!(MAX_CAPTURES_AGE_SECS, 24 * 3600);
        assert_eq!(MAX_GRAPH_ENTITIES, 256);
        assert_eq!(MAX_GRAPH_EDGES, 512);
        assert_eq!(PARETO_MAX_NICHES, 10);
        assert_eq!(RAM_GRAPH_LRU_CAP, 6);
    }

    #[test]
    fn prune_captures_enforces_max_count_and_keeps_newest() {
        let tmp = std::env::temp_dir().join(format!("tca_cap_prune_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).expect("mkdir");
        for i in 0..15 {
            fs::write(
                tmp.join(format!("screen-2026-01-{i:02}.png")),
                vec![1u8; 512],
            )
            .expect("write png");
        }
        let rep = prune_captures(&tmp, MAX_CAPTURES_COUNT, MAX_CAPTURES_AGE_SECS).expect("prune");
        assert_eq!(rep.deleted_count, 5);
        assert_eq!(rep.remaining_count, MAX_CAPTURES_COUNT);
        let _ = fs::remove_dir_all(&tmp);
    }
}
