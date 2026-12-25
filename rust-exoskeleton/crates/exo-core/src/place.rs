//! One way to write the place of a file, whoever wrote it, and what a name says of a file.

use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Keeps the length, so that what follows a folder can be cut from the original.
pub(crate) fn norm(path: &str) -> String {
    let path = path.replace('\\', "/");
    if cfg!(windows) {
        path.to_ascii_lowercase()
    } else {
        path
    }
}

fn plain(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let text = text.strip_prefix("//?/").unwrap_or(&text);
    text.trim_end_matches('/').to_string()
}

/// The same place always written the same way: links, short names of Windows (`PROGRA~1`) and
/// letter case are resolved in the part that exists. Otherwise a project would have two memories.
pub(crate) fn real(path: &Path) -> String {
    for ancestor in path.ancestors() {
        if let Ok(found) = fs::canonicalize(ancestor) {
            let rest = path.strip_prefix(ancestor).unwrap_or(Path::new(""));
            return plain(&found.join(rest));
        }
    }
    plain(path)
}

/// Written by a tool from another file: nobody needs to read what changed in it.
pub fn is_lockfile(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    matches!(
        name,
        "Cargo.lock"
            | "package-lock.json"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | "poetry.lock"
            | "uv.lock"
            | "go.sum"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_is_written_in_one_way_even_when_part_of_it_does_not_exist_yet() {
        let dir = std::env::temp_dir().join(format!("tca_place_{}", std::process::id()));
        fs::create_dir_all(&dir).expect("dir");
        let straight = real(&dir.join("src/new.rs"));
        let around = real(
            &dir.join("..")
                .join(dir.file_name().expect("name"))
                .join("src/new.rs"),
        );
        assert_eq!(norm(&straight), norm(&around));
        assert!(straight.ends_with("/src/new.rs") && !straight.contains('\\'));
        assert!(is_lockfile("web/package-lock.json") && !is_lockfile("src/lock.rs"));
        let _ = fs::remove_dir_all(dir);
    }
}
