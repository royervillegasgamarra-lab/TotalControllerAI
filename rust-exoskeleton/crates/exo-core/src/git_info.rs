use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::workspaces::WorkspaceInvariants;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoGitSnapshot {
    pub is_git_repo: bool,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub head_sha: Option<String>,
    pub changed_files: Vec<String>,
    pub frozen_files_intact: Option<bool>,
    pub env_local_sha256: Option<String>,
}

pub fn sha256_file(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    Some(format!("{digest:x}"))
}

pub fn run_git(repo: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Single-shot git status & branch/OID parser (`git status --porcelain=v2 --branch`)
/// reducing 3 separate `git` process spawns down to 1 on Windows.
pub fn parse_porcelain_v2_branch(raw: &str) -> (Option<String>, Option<String>, Vec<String>) {
    let mut branch = None;
    let mut head_sha = None;
    let mut changed = Vec::new();

    for line in raw.lines() {
        if let Some(oid) = line.strip_prefix("# branch.oid ") {
            let trimmed = oid.trim();
            if trimmed != "(initial)" && !trimmed.is_empty() {
                head_sha = Some(trimmed.to_string());
            }
        } else if let Some(br) = line.strip_prefix("# branch.head ") {
            let trimmed = br.trim();
            if !trimmed.is_empty() {
                branch = Some(trimmed.to_string());
            }
        } else if line.starts_with("1 ") || line.starts_with("2 ") {
            // Porcelain v2 tracked entry: path is after last space (or tab for rename)
            let path_part = if line.starts_with("2 ") {
                line.split('\t').next().unwrap_or(line)
            } else {
                line
            };
            // Field 9+ in `1 XY sub mH mI mW hH hI path`
            let mut fields = path_part.splitn(9, ' ');
            if let Some(p) = fields.nth(8) {
                let clean = p.trim().trim_matches('"').replace('\\', "/");
                if !clean.is_empty() {
                    changed.push(clean);
                }
            }
        } else if let Some(untracked) = line.strip_prefix("? ") {
            let clean = untracked.trim().trim_matches('"').replace('\\', "/");
            if !clean.is_empty() {
                changed.push(clean);
            }
        }
    }

    (branch, head_sha, changed)
}

/// Walks parent directories starting at `path` to locate the enclosing Git repository root
/// (supports nested workspaces such as monorepo packages or `rust-exoskeleton/`).
pub fn find_git_root(path: &Path) -> Option<PathBuf> {
    let start = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    for ancestor in start.ancestors() {
        if ancestor.join(".git").exists() {
            return Some(ancestor.to_path_buf());
        }
    }
    None
}

pub fn inspect_git_repo(repo: &Path, invariants: Option<&WorkspaceInvariants>) -> RepoGitSnapshot {
    let env_local_sha256 = sha256_file(&repo.join(".env.local"));
    if find_git_root(repo).is_none() {
        return RepoGitSnapshot {
            is_git_repo: false,
            branch: None,
            head: None,
            head_sha: None,
            changed_files: Vec::new(),
            frozen_files_intact: None,
            env_local_sha256,
        };
    }

    let (branch, head_sha, changed_files) =
        if let Some(raw) = run_git(repo, &["status", "--porcelain=v2", "--branch"]) {
            parse_porcelain_v2_branch(&raw)
        } else {
            (None, None, Vec::new())
        };

    let head = match (&branch, &head_sha) {
        (Some(b), Some(sha)) => Some(format!("{} ({})", b, &sha[..sha.len().min(7)])),
        (_, Some(sha)) => Some(sha[..sha.len().min(7)].to_string()),
        _ => None,
    };

    let frozen_files_intact = invariants.and_then(|inv| {
        let commit = inv.frozen_commit.as_deref()?;
        if inv.frozen_files.is_empty() {
            return None;
        }
        let mut args: Vec<&str> = vec!["diff", "--exit-code", commit, "--"];
        for f in &inv.frozen_files {
            args.push(f.as_str());
        }
        let status = Command::new("git")
            .args(&args)
            .current_dir(repo)
            .status()
            .ok()?;
        Some(status.success())
    });

    RepoGitSnapshot {
        is_git_repo: true,
        branch,
        head,
        head_sha,
        changed_files,
        frozen_files_intact,
        env_local_sha256,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_porcelain_v2_single_shot_output() {
        let sample = "\
# branch.oid d4841f0053cf5f9a3cb9d88e9c28df250f2107b7
# branch.head main
1 .M N... 100644 100644 100644 abcdef1 abcdef2 src/modules/app.ts
? src/new file.ts
";
        let (branch, sha, changed) = parse_porcelain_v2_branch(sample);
        assert_eq!(branch.as_deref(), Some("main"));
        assert_eq!(
            sha.as_deref(),
            Some("d4841f0053cf5f9a3cb9d88e9c28df250f2107b7")
        );
        assert_eq!(changed, vec!["src/modules/app.ts", "src/new file.ts"]);
    }

    #[test]
    fn finds_git_root_from_nested_subdirectory() {
        let base = std::env::temp_dir().join(format!("tca-git-root-test-{}", std::process::id()));
        let nested = base.join("packages").join("nested-crate");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join(".git")).expect("create .git");
        fs::create_dir_all(&nested).expect("create nested");

        let found = find_git_root(&nested).expect("should find enclosing .git");
        let expected = fs::canonicalize(&base).unwrap_or(base.clone());
        assert_eq!(found, expected);

        let _ = fs::remove_dir_all(&base);
    }
}
