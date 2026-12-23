//! Leaves an edited file as the project's formatter would, so that a missing space does not cost
//! another turn. Only files that were already formatted: the rest would fill the change with noise.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use exo_core::proc::run_with_input;

use crate::parser::{is_supported_js_ts, is_supported_rust};

const DEADLINE: Duration = Duration::from_secs(10);

/// Rust edition of the crate that owns the file.
fn edition(abs: &Path) -> String {
    for dir in abs.ancestors().skip(1) {
        let Ok(manifest) = fs::read_to_string(dir.join("Cargo.toml")) else {
            continue;
        };
        let value = manifest
            .lines()
            .filter_map(|l| l.trim().strip_prefix("edition"))
            .find_map(|l| l.split('"').nth(1).map(str::to_string));
        // `edition.workspace = true` has no quotes: the answer is further up.
        if let Some(value) = value {
            return value;
        }
    }
    "2021".to_string()
}

fn formatted(repo: &Path, abs: &Path, text: &str) -> Option<String> {
    let mut cmd;
    if is_supported_rust(abs) {
        cmd = Command::new("rustfmt");
        cmd.args(["--edition", &edition(abs)]);
    } else if is_supported_js_ts(abs) {
        let prettier = repo.join("node_modules/prettier/bin/prettier.cjs");
        if !prettier.is_file() {
            return None;
        }
        cmd = Command::new("node");
        cmd.arg(prettier).arg("--stdin-filepath").arg(abs);
    } else {
        return None;
    }
    cmd.current_dir(abs.parent().filter(|d| d.is_dir()).unwrap_or(repo));
    let out = run_with_input(&mut cmd, text, DEADLINE).ok()?;
    out.success
        .then(|| String::from_utf8(out.stdout).ok())
        .flatten()
        .map(|t| t.replace("\r\n", "\n"))
        .filter(|t| !t.is_empty())
}

/// The formatted text, when it differs and the previous version was formatted (or did not exist).
pub fn format_edit(repo: &Path, abs: &Path, before: Option<&str>, after: &str) -> Option<String> {
    let new = formatted(repo, abs, after).filter(|new| new != after)?;
    let was_formatted = before.is_none_or(|old| formatted(repo, abs, old).as_deref() == Some(old));
    was_formatted.then_some(new)
}
