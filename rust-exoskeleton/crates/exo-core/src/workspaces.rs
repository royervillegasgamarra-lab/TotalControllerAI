use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::config::ControlPaths;
use crate::governance::PolicyTier;
use crate::{ExoError, Result, shelf};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceInvariants {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frozen_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frozen_files: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arch_script: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub readiness_script: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cbm_index_meta: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Workspace {
    pub id: String,
    pub path: String,
    pub kind: String,
    #[serde(default)]
    pub policy_tier: PolicyTier,
    #[serde(default)]
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invariants: Option<WorkspaceInvariants>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub registered_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceView {
    #[serde(flatten)]
    pub workspace: Workspace,
    pub exists: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredProject {
    pub id: String,
    pub path: String,
    pub kind: String,
}

fn default_workspaces(paths: &ControlPaths) -> Vec<Workspace> {
    vec![
        Workspace {
            id: "engine".to_string(),
            path: paths
                .control_root
                .join("rust-exoskeleton")
                .to_string_lossy()
                .to_string(),
            kind: "rust-workspace".to_string(),
            policy_tier: PolicyTier::GuardedTransactional,
            description: "TotalControllerAI native Rust System-2 motor".to_string(),
            invariants: None,
            registered_at: None,
        },
        Workspace {
            id: "home".to_string(),
            path: paths.user_home.to_string_lossy().to_string(),
            kind: "user-home".to_string(),
            policy_tier: PolicyTier::GuardedTransactional,
            description: "User profile root".to_string(),
            invariants: None,
            registered_at: None,
        },
        Workspace {
            id: "downloads".to_string(),
            path: paths
                .user_home
                .join("Downloads")
                .to_string_lossy()
                .to_string(),
            kind: "files".to_string(),
            policy_tier: PolicyTier::AutonomousSandbox,
            description: "Downloads folder".to_string(),
            invariants: None,
            registered_at: None,
        },
        Workspace {
            id: "desktop".to_string(),
            path: paths
                .user_home
                .join("Desktop")
                .to_string_lossy()
                .to_string(),
            kind: "files".to_string(),
            policy_tier: PolicyTier::GuardedTransactional,
            description: "Desktop folder".to_string(),
            invariants: None,
            registered_at: None,
        },
    ]
}

type WorkspaceStamp = (u64, u32, u64);

struct WorkspaceStoreCache {
    path: PathBuf,
    stamp: WorkspaceStamp,
    items: Vec<Workspace>,
    norm_paths: Vec<String>,
}

struct AdhocWorkspaceCacheEntry {
    cached_at: Instant,
    clean_path: String,
    norm_lower: String,
    /// The project that a worktree is of, whose rules are also the ones of the worktree.
    project: Option<String>,
    id: String,
    kind: String,
}

/// A worktree of a registered project: its rules, in another folder.
fn adopted(
    items: &[Workspace],
    norm_paths: &[String],
    project: Option<&str>,
    folder: &str,
) -> Option<Workspace> {
    let at = norm_paths
        .iter()
        .position(|n| Some(n.as_str()) == project)?;
    let mut found = items[at].clone();
    found.path = folder.to_string();
    found.policy_tier = found.policy_tier.effective_for_env();
    Some(found)
}

fn workspace_cache() -> &'static Mutex<Option<WorkspaceStoreCache>> {
    static CACHE: OnceLock<Mutex<Option<WorkspaceStoreCache>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn adhoc_cache() -> &'static Mutex<HashMap<String, AdhocWorkspaceCacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<String, AdhocWorkspaceCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn normalize_abs_lower(path: &Path) -> (String, String) {
    let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let raw = abs.to_string_lossy();
    let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string();
    let lower = clean.to_ascii_lowercase();
    (clean, lower)
}

fn store_stamp(path: &Path) -> Option<WorkspaceStamp> {
    let meta = fs::metadata(path).ok()?;
    let m = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some((m.as_secs(), m.subsec_nanos(), meta.len()))
}

fn load_store_with_norms(paths: &ControlPaths) -> Result<(Vec<Workspace>, Vec<String>)> {
    if let Some(stamp) = store_stamp(&paths.workspaces_file) {
        if let Ok(guard) = workspace_cache().lock()
            && let Some(cached) = guard.as_ref()
            && cached.path == paths.workspaces_file
            && cached.stamp == stamp
        {
            return Ok((cached.items.clone(), cached.norm_paths.clone()));
        }
        let items: Vec<Workspace> =
            shelf::read(&paths.workspaces_file)?.unwrap_or_else(|| default_workspaces(paths));
        let norm_paths: Vec<String> = items
            .iter()
            .map(|w| normalize_abs_lower(Path::new(&w.path)).1)
            .collect();
        if let Ok(mut guard) = workspace_cache().lock() {
            *guard = Some(WorkspaceStoreCache {
                path: paths.workspaces_file.clone(),
                stamp,
                items: items.clone(),
                norm_paths: norm_paths.clone(),
            });
        }
        return Ok((items, norm_paths));
    }

    fs::create_dir_all(&paths.memory_dir)?;
    let defaults = default_workspaces(paths);
    save_store(paths, &defaults)?;
    let norm_paths: Vec<String> = defaults
        .iter()
        .map(|w| normalize_abs_lower(Path::new(&w.path)).1)
        .collect();
    Ok((defaults, norm_paths))
}

fn load_store(paths: &ControlPaths) -> Result<Vec<Workspace>> {
    Ok(load_store_with_norms(paths)?.0)
}

fn save_store(paths: &ControlPaths, items: &[Workspace]) -> Result<()> {
    shelf::write(&paths.workspaces_file, items)?;
    let norm_paths: Vec<String> = items
        .iter()
        .map(|w| normalize_abs_lower(Path::new(&w.path)).1)
        .collect();
    if let Ok(mut guard) = workspace_cache().lock() {
        *guard = store_stamp(&paths.workspaces_file).map(|stamp| WorkspaceStoreCache {
            path: paths.workspaces_file.clone(),
            stamp,
            items: items.to_vec(),
            norm_paths,
        });
    }
    if let Ok(mut adhoc) = adhoc_cache().lock() {
        adhoc.clear();
    }
    Ok(())
}

pub fn detect_kind(dir: &Path) -> &'static str {
    if !dir.exists() {
        return "missing";
    }
    if dir.join("Cargo.toml").is_file() {
        return "rust-workspace";
    }
    if dir.join("package.json").is_file() {
        if dir.join("next.config.ts").is_file()
            || dir.join("next.config.mjs").is_file()
            || dir.join("next.config.js").is_file()
        {
            return "nextjs-ts";
        }
        return "node";
    }
    if dir.join("pyproject.toml").is_file() || dir.join("requirements.txt").is_file() {
        return "python";
    }
    if dir.join("go.mod").is_file() {
        return "go";
    }
    if dir.join("pom.xml").is_file() || dir.join("build.gradle").is_file() {
        return "java";
    }
    if dir.join("CMakeLists.txt").is_file() || dir.join("Makefile").is_file() {
        return "cpp";
    }
    if dir.join(".git").exists() {
        return "git";
    }
    "folder"
}

pub fn list_workspaces(paths: &ControlPaths) -> Result<Vec<WorkspaceView>> {
    let items = load_store(paths)?;
    Ok(items
        .into_iter()
        .map(|workspace| {
            let exists = Path::new(&workspace.path).exists();
            WorkspaceView { workspace, exists }
        })
        .collect())
}

fn is_env_readonly_path(norm_lower: &str) -> bool {
    let Ok(raw) = env::var("TOTALCONTROLLER_READONLY_PATHS") else {
        return false;
    };
    raw.split(';')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .any(|prefix| norm_lower == prefix || norm_lower.starts_with(&format!("{prefix}\\")))
}

/// The project that a folder is part of, the same one for the project and for its worktrees. What
/// an AI learns in its private copy is about the project.
pub fn main_folder(path: &Path) -> PathBuf {
    let found = path.ancestors().find_map(|root| {
        // In a worktree, `.git` is a file that says `gitdir: <project>/.git/worktrees/<name>`.
        let raw = fs::read_to_string(root.join(".git")).ok()?;
        let git = PathBuf::from(raw.strip_prefix("gitdir:")?.trim());
        let worktrees = git.parent()?;
        if !worktrees.ends_with(".git/worktrees") {
            return None;
        }
        let rest = path.strip_prefix(root).ok()?;
        Some(worktrees.parent()?.parent()?.join(rest))
    });
    found.unwrap_or_else(|| path.to_path_buf())
}

/// Name of a project to write down, whatever way its folder was written.
pub fn project_key(path: &Path) -> String {
    crate::place::norm(&crate::place::real(&main_folder(path)))
}

pub fn resolve_workspace(paths: &ControlPaths, name_or_path: Option<&str>) -> Result<Workspace> {
    let (items, norm_paths) = load_store_with_norms(paths)?;
    let Some(query) = name_or_path.map(str::trim).filter(|s| !s.is_empty()) else {
        let mut ws = items
            .into_iter()
            .next()
            .ok_or_else(|| ExoError::InvalidInput("No default workspace configured".to_string()))?;
        ws.policy_tier = ws.policy_tier.effective_for_env();
        return Ok(ws);
    };

    if let Some(mut found) = items
        .iter()
        .find(|w| w.id.eq_ignore_ascii_case(query))
        .cloned()
    {
        found.policy_tier = found.policy_tier.effective_for_env();
        return Ok(found);
    }

    // Fast path for repeated ad-hoc workspace queries (avoids canonicalize + 11x detect_kind stats)
    if let Ok(guard) = adhoc_cache().lock()
        && let Some(hit) = guard.get(query)
        && hit.cached_at.elapsed() < Duration::from_secs(5)
    {
        if let Some(idx) = norm_paths.iter().position(|n| n == &hit.norm_lower) {
            let mut found = items[idx].clone();
            found.policy_tier = found.policy_tier.effective_for_env();
            return Ok(found);
        }
        let project = hit.project.as_deref();
        if let Some(found) = adopted(&items, &norm_paths, project, &hit.clean_path) {
            return Ok(found);
        }
        let base_tier = if is_env_readonly_path(project.unwrap_or(&hit.norm_lower)) {
            PolicyTier::ReadOnlyCleanRoom
        } else {
            PolicyTier::GuardedTransactional
        };
        return Ok(Workspace {
            id: hit.id.clone(),
            path: hit.clean_path.clone(),
            kind: hit.kind.clone(),
            policy_tier: base_tier.effective_for_env(),
            description: "Ad-hoc path".to_string(),
            invariants: None,
            registered_at: None,
        });
    }

    let candidate = PathBuf::from(query);
    let (clean_path, norm) = normalize_abs_lower(&candidate);
    if let Some(idx) = norm_paths.iter().position(|n| n == &norm) {
        let mut found = items[idx].clone();
        found.policy_tier = found.policy_tier.effective_for_env();
        return Ok(found);
    }

    let abs = PathBuf::from(&clean_path);
    let main = main_folder(&abs);
    let project = (main != abs).then(|| normalize_abs_lower(&main).1);
    let id = main
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "adhoc".to_string());
    let kind = detect_kind(&abs).to_string();
    if let Ok(mut guard) = adhoc_cache().lock() {
        if guard.len() >= 16 {
            guard.clear();
        }
        guard.insert(
            query.to_string(),
            AdhocWorkspaceCacheEntry {
                cached_at: Instant::now(),
                clean_path: clean_path.clone(),
                norm_lower: norm.clone(),
                project: project.clone(),
                id: id.clone(),
                kind: kind.clone(),
            },
        );
    }
    if let Some(found) = adopted(&items, &norm_paths, project.as_deref(), &clean_path) {
        return Ok(found);
    }
    let base_tier = if is_env_readonly_path(project.as_deref().unwrap_or(&norm)) {
        PolicyTier::ReadOnlyCleanRoom
    } else {
        PolicyTier::GuardedTransactional
    };
    Ok(Workspace {
        id,
        path: clean_path,
        kind,
        policy_tier: base_tier.effective_for_env(),
        description: "Ad-hoc path".to_string(),
        invariants: None,
        registered_at: None,
    })
}

pub fn register_workspace(
    paths: &ControlPaths,
    id: &str,
    path: &str,
    kind: Option<&str>,
    description: Option<&str>,
    policy_tier: Option<PolicyTier>,
) -> Result<Workspace> {
    let id_clean = id.trim();
    let path_clean = path.trim();
    if id_clean.is_empty() || path_clean.is_empty() {
        return Err(ExoError::InvalidInput(
            "register_workspace requires non-empty id and path".to_string(),
        ));
    }
    let _own = shelf::hold(&paths.memory_dir)?;
    let mut items = load_store(paths)?;
    let existing_invariants = items
        .iter()
        .find(|w| w.id.eq_ignore_ascii_case(id_clean))
        .and_then(|w| w.invariants.clone());
    items.retain(|w| !w.id.eq_ignore_ascii_case(id_clean));

    let abs = PathBuf::from(path_clean);
    let entry = Workspace {
        id: id_clean.to_string(),
        path: abs.to_string_lossy().to_string(),
        kind: kind
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| detect_kind(&abs).to_string()),
        policy_tier: policy_tier.unwrap_or_default(),
        description: description.unwrap_or_default().to_string(),
        invariants: existing_invariants,
        registered_at: Some(Utc::now().to_rfc3339()),
    };
    items.push(entry.clone());
    save_store(paths, &items)?;
    Ok(entry)
}

pub fn scan_for_projects(paths: &ControlPaths) -> Vec<DiscoveredProject> {
    let roots = [
        paths.user_home.join("Documents").join("GitHub"),
        paths.user_home.join("Documents"),
        paths.user_home.join("Desktop"),
        paths.user_home.join("Projects"),
        PathBuf::from(r"C:\"),
        PathBuf::from(r"D:\"),
    ];
    let mut discovered = Vec::new();
    let mut seen = HashSet::new();

    for root in roots {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || name.starts_with('$') {
                continue;
            }
            let full = entry.path();
            let key = full.to_string_lossy().to_ascii_lowercase();
            if seen.contains(&key) {
                continue;
            }
            if full.join(".git").exists()
                || full.join("package.json").is_file()
                || full.join("pyproject.toml").is_file()
                || full.join("Cargo.toml").is_file()
                || full.join("go.mod").is_file()
            {
                seen.insert(key);
                discovered.push(DiscoveredProject {
                    id: name,
                    path: full.to_string_lossy().to_string(),
                    kind: detect_kind(&full).to_string(),
                });
            }
        }
    }
    discovered
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspaces_register_and_resolve_roundtrip_with_policy_tiers() {
        let tmp = std::env::temp_dir().join(format!("tca_ws_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let paths = ControlPaths::from_root(tmp.clone());

        let initial = list_workspaces(&paths).expect("list defaults");
        assert!(initial.iter().any(|w| w.workspace.id == "engine"));
        assert!(initial.iter().any(|w| w.workspace.id == "home"));

        let added = register_workspace(
            &paths,
            "sample-cleanroom",
            &tmp.to_string_lossy(),
            Some("rust-workspace"),
            Some("Read-only clean room test"),
            Some(PolicyTier::ReadOnlyCleanRoom),
        )
        .expect("register");
        assert_eq!(added.id, "sample-cleanroom");
        assert_eq!(added.policy_tier, PolicyTier::ReadOnlyCleanRoom);

        let resolved = resolve_workspace(&paths, Some("sample-cleanroom")).expect("resolve");
        assert_eq!(resolved.kind, "rust-workspace");
        assert_eq!(resolved.policy_tier, PolicyTier::ReadOnlyCleanRoom);

        // Another folder, the same project: a worktree does not get around its rules.
        let tree = std::env::temp_dir().join(format!("tca_ws_tree_{}", std::process::id()));
        fs::create_dir_all(&tree).expect("tree");
        let git = tmp.join(".git/worktrees/agent-a");
        fs::write(tree.join(".git"), format!("gitdir: {}\n", git.display())).expect(".git");
        for _ in 0..2 {
            let own = resolve_workspace(&paths, Some(&tree.to_string_lossy())).expect("tree");
            assert_eq!(own.id, "sample-cleanroom");
            assert_eq!(own.policy_tier, PolicyTier::ReadOnlyCleanRoom);
            assert!(own.path.contains("tca_ws_tree"), "{}", own.path);
        }
        let _ = fs::remove_dir_all(&tree);
        let _ = fs::remove_dir_all(&tmp);
    }
}
