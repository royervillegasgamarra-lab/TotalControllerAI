use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::config::{
    ControlPaths, MAX_CHECKPOINTS_BYTES, MAX_CHECKPOINTS_COUNT, normalize_rel_path,
};
use crate::git_info::{run_git, sha256_file};
use crate::privacy::is_sensitive_path;
use crate::{ExoError, Result};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointFileEntry {
    pub path: String,
    pub existed: bool,
    pub sha256: Option<String>,
    /// Requested by the caller, as opposed to swept in because git reported it dirty.
    #[serde(default)]
    pub explicit: bool,
    /// Parent directories that did not exist yet, deepest first (removed on restore if empty).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_dirs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointManifest {
    pub id: String,
    pub label: String,
    pub created_at: String,
    pub base_dir: String,
    pub head_sha: Option<String>,
    pub branch: Option<String>,
    pub skipped_sensitive: Vec<String>,
    pub files: Vec<CheckpointFileEntry>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointSummary {
    pub id: String,
    pub created_at: String,
    pub base_dir: String,
    pub file_count: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreReport {
    pub id: String,
    pub base_dir: String,
    pub restored: Vec<String>,
    pub removed: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PruneReport {
    pub deleted_ids: Vec<String>,
    pub deleted_count: usize,
    pub freed_bytes: u64,
    pub remaining_count: usize,
    pub remaining_bytes: u64,
}

fn sanitize_label(label: &str) -> String {
    let s: String = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .take(40)
        .collect();
    if s.is_empty() { "snap".to_string() } else { s }
}

fn is_safe_relative(rel: &Path) -> bool {
    !rel.is_absolute()
        && rel.components().all(|c| {
            !matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
}

fn dir_size_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(meta) = entry.metadata() {
            if meta.is_dir() {
                total = total.saturating_add(dir_size_bytes(&p));
            } else {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

/// Enforces O(1) disk quota on `checkpoints/`: deletes oldest checkpoint directories first
/// until BOTH count (`<= max_count`) AND total disk footprint (`<= max_bytes`) are within quota.
pub fn prune_checkpoints(
    paths: &ControlPaths,
    max_count: usize,
    max_bytes: u64,
) -> Result<PruneReport> {
    if !paths.checkpoints_dir.exists() {
        return Ok(PruneReport {
            deleted_ids: Vec::new(),
            deleted_count: 0,
            freed_bytes: 0,
            remaining_count: 0,
            remaining_bytes: 0,
        });
    }

    struct CpEntry {
        id: String,
        path: PathBuf,
        created_sort: String,
        mtime_nanos: u128,
        bytes: u64,
    }

    let mut entries = Vec::new();
    for entry in fs::read_dir(&paths.checkpoints_dir)?.flatten() {
        let p = entry.path();
        if !p.is_dir() {
            continue;
        }
        let id = entry.file_name().to_string_lossy().to_string();
        let manifest_path = p.join("manifest.json");
        let created_sort = fs::read_to_string(&manifest_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<CheckpointManifest>(&raw).ok())
            .map(|m| m.created_at)
            .unwrap_or_else(|| id.clone());
        let mtime_nanos = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let bytes = dir_size_bytes(&p);
        entries.push(CpEntry {
            id,
            path: p,
            created_sort,
            mtime_nanos,
            bytes,
        });
    }

    // Oldest first: primary sort by ISO-8601 `created_at` (with sub-second precision), then mtime, then id
    entries.sort_by(|a, b| {
        a.created_sort
            .cmp(&b.created_sort)
            .then_with(|| a.mtime_nanos.cmp(&b.mtime_nanos))
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut remaining_count = entries.len();
    let mut remaining_bytes: u64 = entries.iter().map(|e| e.bytes).sum();
    let mut deleted_ids = Vec::new();
    let mut freed_bytes = 0u64;

    for cp in entries {
        // The newest checkpoint is the only way back from the edit in progress: never drop it.
        if remaining_count <= 1 || (remaining_count <= max_count && remaining_bytes <= max_bytes) {
            break;
        }
        if fs::remove_dir_all(&cp.path).is_ok() {
            remaining_count = remaining_count.saturating_sub(1);
            remaining_bytes = remaining_bytes.saturating_sub(cp.bytes);
            freed_bytes = freed_bytes.saturating_add(cp.bytes);
            deleted_ids.push(cp.id);
        }
    }

    let deleted_count = deleted_ids.len();
    Ok(PruneReport {
        deleted_ids,
        deleted_count,
        freed_bytes,
        remaining_count,
        remaining_bytes,
    })
}

pub fn create_checkpoint(
    paths: &ControlPaths,
    base_dir: &Path,
    label: &str,
    explicit_files: &[String],
) -> Result<CheckpointManifest> {
    fs::create_dir_all(&paths.checkpoints_dir)?;
    let abs_base = fs::canonicalize(base_dir).unwrap_or_else(|_| base_dir.to_path_buf());
    let now = Utc::now();
    let stamp = now.format("%Y-%m-%dT%H-%M-%S").to_string();
    let safe_label = sanitize_label(label);
    let mut id = format!("{stamp}_{safe_label}");
    let mut cp_dir = paths.checkpoints_dir.join(&id);
    if cp_dir.exists() {
        for seq in 1u32..10_000 {
            let cand = format!("{stamp}-{seq:04}_{safe_label}");
            let cand_dir = paths.checkpoints_dir.join(&cand);
            if !cand_dir.exists() {
                id = cand;
                cp_dir = cand_dir;
                break;
            }
        }
    }
    let files_dir = cp_dir.join("files");
    fs::create_dir_all(&files_dir)?;

    let mut targets = BTreeSet::new();
    let mut explicit = BTreeSet::new();
    if let Some(status_raw) = run_git(&abs_base, &["status", "--porcelain"]) {
        for line in status_raw.lines() {
            if line.len() >= 4 {
                let rel = line[3..].trim().trim_matches('"').replace('\\', "/");
                if !rel.is_empty() {
                    targets.insert(rel);
                }
            }
        }
    }

    for raw in explicit_files {
        let p = Path::new(raw);
        let rel = if p.is_absolute() {
            match p.strip_prefix(&abs_base) {
                Ok(r) => r.to_path_buf(),
                Err(_) => continue,
            }
        } else {
            p.to_path_buf()
        };
        if is_safe_relative(&rel) {
            let norm = normalize_rel_path(&rel);
            if !norm.is_empty() {
                explicit.insert(norm.clone());
                targets.insert(norm);
            }
        }
    }

    let mut manifest_files = Vec::new();
    let mut skipped_sensitive = Vec::new();

    for rel in targets {
        let abs = abs_base.join(&rel);
        if is_sensitive_path(&abs) {
            skipped_sensitive.push(rel);
            continue;
        }
        let existed = abs.is_file();
        let sha256 = if existed {
            let dest = files_dir.join(&rel);
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&abs, &dest)?;
            sha256_file(&abs)
        } else {
            None
        };
        let missing_dirs = if existed {
            Vec::new()
        } else {
            Path::new(&rel)
                .ancestors()
                .skip(1)
                .filter(|d| !d.as_os_str().is_empty())
                .take_while(|d| !abs_base.join(d).exists())
                .map(normalize_rel_path)
                .collect()
        };
        manifest_files.push(CheckpointFileEntry {
            explicit: explicit.contains(&rel),
            path: rel,
            existed,
            sha256,
            missing_dirs,
        });
    }

    let manifest = CheckpointManifest {
        id: id.clone(),
        label: safe_label,
        created_at: now.to_rfc3339(),
        base_dir: abs_base.to_string_lossy().to_string(),
        head_sha: run_git(&abs_base, &["rev-parse", "HEAD"]),
        branch: run_git(&abs_base, &["rev-parse", "--abbrev-ref", "HEAD"]),
        skipped_sensitive,
        files: manifest_files,
    };

    let manifest_raw = serde_json::to_string_pretty(&manifest)?;
    fs::write(cp_dir.join("manifest.json"), manifest_raw)?;

    // Enforce O(1) bounded disk quota automatically on every checkpoint creation
    let _ = prune_checkpoints(paths, MAX_CHECKPOINTS_COUNT, MAX_CHECKPOINTS_BYTES);

    Ok(manifest)
}

/// Those of every project.
pub fn list_checkpoints(paths: &ControlPaths) -> Result<Vec<CheckpointSummary>> {
    if !paths.checkpoints_dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(&paths.checkpoints_dir)?.flatten() {
        let manifest_path = entry.path().join("manifest.json");
        if !manifest_path.is_file() {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(&manifest_path)
            && let Ok(m) = serde_json::from_str::<CheckpointManifest>(&raw)
        {
            out.push(CheckpointSummary {
                id: m.id,
                created_at: m.created_at,
                base_dir: m.base_dir,
                file_count: m.files.len(),
            });
        }
    }
    out.sort_by(|a, b| b.id.cmp(&a.id));
    Ok(out)
}

/// The same folder gives the same key however its path is written.
fn project_key(path: &Path) -> String {
    let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let raw = abs.to_string_lossy();
    let key = raw.strip_prefix(r"\\?\").unwrap_or(&raw).replace('\\', "/");
    let key = key.trim_end_matches('/');
    if cfg!(windows) {
        key.to_lowercase()
    } else {
        key.to_string()
    }
}

/// Only the checkpoints of one project, never those of another or of a folder inside it.
pub fn list_checkpoints_of(paths: &ControlPaths, project: &Path) -> Result<Vec<CheckpointSummary>> {
    let wanted = project_key(project);
    let mut found = list_checkpoints(paths)?;
    found.retain(|c| project_key(Path::new(&c.base_dir)) == wanted);
    Ok(found)
}

pub fn load_checkpoint_manifest(paths: &ControlPaths, id: &str) -> Result<CheckpointManifest> {
    let mut parts = Path::new(id).components();
    if !matches!(
        (parts.next(), parts.next()),
        (Some(Component::Normal(_)), None)
    ) {
        return Err(ExoError::InvalidInput(format!(
            "Invalid checkpoint id: '{id}'"
        )));
    }
    let manifest_path = paths.checkpoints_dir.join(id).join("manifest.json");
    if !manifest_path.is_file() {
        return Err(ExoError::NotFound(format!("Checkpoint not found: {id}")));
    }
    Ok(serde_json::from_str(&fs::read_to_string(&manifest_path)?)?)
}

/// Restores every file recorded in the checkpoint, including those that were merely git-dirty.
pub fn restore_checkpoint(paths: &ControlPaths, id: &str) -> Result<RestoreReport> {
    restore_entries(paths, id, false)
}

/// Undoes one transaction: restores only the files its caller named, so unrelated files that
/// changed in the meantime are left alone.
pub fn rollback_transaction(paths: &ControlPaths, id: &str) -> Result<RestoreReport> {
    restore_entries(paths, id, true)
}

fn restore_entries(paths: &ControlPaths, id: &str, only_explicit: bool) -> Result<RestoreReport> {
    let mut manifest = load_checkpoint_manifest(paths, id)?;
    if only_explicit {
        manifest.files.retain(|f| f.explicit);
    }
    let cp_dir = paths.checkpoints_dir.join(id);
    let base_dir = PathBuf::from(&manifest.base_dir);
    let base_lower = base_dir.to_string_lossy().to_ascii_lowercase();
    let base_norm = base_lower.strip_prefix(r"\\?\").unwrap_or(&base_lower);
    if let Ok(raw_ro) = std::env::var("TOTALCONTROLLER_READONLY_PATHS")
        && raw_ro
            .split(';')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .any(|p| base_norm == p || base_norm.starts_with(&format!("{p}\\")))
    {
        return Err(ExoError::ConstitutionalBlocked(format!(
            "Refusing checkpoint restore onto ReadOnlyCleanRoom workspace: {}",
            manifest.base_dir
        )));
    }
    // Validate everything before touching the tree, so a bad backup cannot leave it half restored.
    for entry in &manifest.files {
        let rel_path = Path::new(&entry.path);
        if !is_safe_relative(rel_path) {
            return Err(ExoError::PrivacyBlocked(format!(
                "Unsafe path in checkpoint manifest: {}",
                entry.path
            )));
        }
        let dest = base_dir.join(rel_path);
        if is_sensitive_path(&dest) {
            return Err(ExoError::PrivacyBlocked(format!(
                "Refusing to restore sensitive path: {}",
                entry.path
            )));
        }
        if entry.existed {
            let src = cp_dir.join("files").join(rel_path);
            if let Some(expected_sha) = &entry.sha256 {
                let actual = sha256_file(&src);
                if actual.as_deref() != Some(expected_sha.as_str()) {
                    return Err(ExoError::IntegrityMismatch(format!(
                        "SHA-256 mismatch for backup file {}",
                        entry.path
                    )));
                }
            }
        }
    }

    // One locked file must not stop the others from being restored: collect failures and report.
    let mut restored = Vec::new();
    let mut removed = Vec::new();
    let mut failures = Vec::new();
    for entry in &manifest.files {
        let dest = base_dir.join(&entry.path);
        if entry.existed {
            let src = cp_dir.join("files").join(&entry.path);
            if entry.sha256.is_some() && sha256_file(&dest) == entry.sha256 {
                restored.push(entry.path.clone());
                continue;
            }
            // Not `fs::copy`: on Windows it also brings back the old date, and compilers that
            // look at dates would go on using what they built from the undone version.
            let outcome = dest
                .parent()
                .map_or(Ok(()), fs::create_dir_all)
                .and_then(|()| fs::write(&dest, fs::read(&src)?));
            match outcome {
                Err(err) => failures.push(format!("{}: {err}", entry.path)),
                Ok(_) if entry.sha256.is_some() && sha256_file(&dest) != entry.sha256 => {
                    failures.push(format!("{}: content differs after restore", entry.path));
                }
                Ok(_) => restored.push(entry.path.clone()),
            }
        } else if dest.is_file() {
            match fs::remove_file(&dest) {
                Ok(()) => removed.push(entry.path.clone()),
                Err(err) => failures.push(format!("{}: {err}", entry.path)),
            }
        }
    }
    for dir in manifest.files.iter().flat_map(|f| &f.missing_dirs) {
        if is_safe_relative(Path::new(dir)) {
            // Fails when the directory holds something else, which must then stay.
            let _ = fs::remove_dir(base_dir.join(dir));
        }
    }
    if !failures.is_empty() {
        return Err(ExoError::IntegrityMismatch(format!(
            "Checkpoint {id} was only partly restored: {}",
            failures.join("; ")
        )));
    }

    Ok(RestoreReport {
        id: manifest.id,
        base_dir: manifest.base_dir,
        restored,
        removed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_project_lists_only_its_own_checkpoints() {
        let tmp = std::env::temp_dir().join(format!("tca_cp_ws_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let paths = ControlPaths::from_root(tmp.join("control"));
        // One name is the start of the other, and one folder is inside the other.
        let (app, app2, inner) = (tmp.join("App"), tmp.join("App2"), tmp.join("App/inner"));
        for dir in [&app, &app2, &inner] {
            fs::create_dir_all(dir).expect("dir");
            fs::write(dir.join("a.txt"), "x").expect("file");
            create_checkpoint(&paths, dir, "snap", &["a.txt".to_string()]).expect("create");
        }
        assert_eq!(list_checkpoints(&paths).expect("all").len(), 3);
        for dir in [&app, &app2, &inner] {
            let own = list_checkpoints_of(&paths, dir).expect("own");
            assert_eq!(own.len(), 1, "{}", dir.display());
            assert_eq!(project_key(Path::new(&own[0].base_dir)), project_key(dir));
        }
        // The same project, written in other ways.
        let slash = PathBuf::from(format!("{}/", app.to_string_lossy().replace('\\', "/")));
        assert_eq!(list_checkpoints_of(&paths, &slash).expect("slash").len(), 1);
        if cfg!(windows) {
            let upper = PathBuf::from(app.to_string_lossy().to_uppercase());
            assert_eq!(list_checkpoints_of(&paths, &upper).expect("upper").len(), 1);
        }
        assert!(list_checkpoints_of(&paths, &tmp).expect("other").is_empty());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn checkpoint_create_verify_sha_and_restore_skips_secrets() {
        let tmp = std::env::temp_dir().join(format!("exo_cp_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let control = tmp.join("control");
        let work = tmp.join("work");
        fs::create_dir_all(&work).expect("work dir");

        let paths = ControlPaths::from_root(control);
        let target = work.join("hello.txt");
        let secret = work.join(".env.local");
        fs::write(&target, "original-content").expect("write target");
        fs::write(&secret, "API_KEY=supersecret").expect("write secret");

        let manifest = create_checkpoint(
            &paths,
            &work,
            "phase1-test",
            &[
                "hello.txt".to_string(),
                ".env.local".to_string(),
                "future.txt".to_string(),
            ],
        )
        .expect("create checkpoint");

        assert_eq!(manifest.skipped_sensitive, vec![".env.local".to_string()]);
        assert_eq!(manifest.files.len(), 2);

        fs::write(&target, "mutated-content").expect("mutate");
        fs::write(work.join("future.txt"), "temp-new-file").expect("new file");

        let report = restore_checkpoint(&paths, &manifest.id).expect("restore");
        assert_eq!(report.restored, vec!["hello.txt".to_string()]);
        assert_eq!(report.removed, vec!["future.txt".to_string()]);
        assert_eq!(
            fs::read_to_string(&target).expect("read"),
            "original-content"
        );
        assert!(!work.join("future.txt").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn checkpoint_prune_enforces_both_count_and_byte_caps_oldest_first() {
        let tmp = std::env::temp_dir().join(format!("tca_cp_prune_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let control = tmp.join("control");
        let work = tmp.join("work");
        fs::create_dir_all(&work).expect("work dir");

        let paths = ControlPaths::from_root(control);
        let blob = "x".repeat(4096);
        fs::write(work.join("data.txt"), &blob).expect("write data");

        // Create 30 checkpoints rapidly: auto-prune must cap count at MAX_CHECKPOINTS_COUNT (25)
        let mut ids = Vec::new();
        for i in 0..30 {
            let m = create_checkpoint(
                &paths,
                &work,
                &format!("snap-{i:02}"),
                &["data.txt".to_string()],
            )
            .expect("create cp");
            ids.push(m.id);
        }
        let listed = list_checkpoints(&paths).expect("list");
        assert_eq!(listed.len(), MAX_CHECKPOINTS_COUNT);
        // Oldest 5 were deleted; newest 5 remain
        assert!(!listed.iter().any(|c| c.id == ids[0]));
        assert!(listed.iter().any(|c| c.id == *ids.last().expect("last")));

        // Enforce strict byte cap (e.g. 12 KB -> only ~2 checkpoints of ~4.5 KB fit)
        let report =
            prune_checkpoints(&paths, MAX_CHECKPOINTS_COUNT, 12 * 1024).expect("byte prune");
        assert!(report.deleted_count > 0);
        assert!(report.remaining_bytes <= 12 * 1024);
        assert!(report.remaining_count <= 3);

        let _ = fs::remove_dir_all(&tmp);
    }
}
