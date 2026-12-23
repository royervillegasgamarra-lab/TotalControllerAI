//! Keeps the tests of a project as they were while a long task is being verified, so that a task
//! cannot be closed by changing what checks it.

use std::collections::BTreeMap;
use std::fs;
use std::ops::Range;
use std::path::Path;

use exo_core::Result;
use exo_core::config::normalize_rel_path;
use exo_core::privacy::is_sensitive_path;
use serde::{Deserialize, Serialize};

use crate::graph::is_test_rel;
use crate::parser::{is_supported_rust, walk_code_files};

/// Files that decide which tests run and how.
const RUNNERS: &[&str] = &[
    "conftest.py",
    "pytest.ini",
    "tox.ini",
    "vitest.config",
    "vitest.setup",
    "jest.config",
    "jest.setup",
    "playwright.config",
    ".mocharc",
];

/// Text of the tests by file: the whole file, or the test modules written inside the code.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Guard {
    pub files: BTreeMap<String, String>,
    pub modules: BTreeMap<String, Vec<String>>,
}

fn is_test_module(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path().is_ident("cfg")
            && a.parse_args::<syn::Ident>()
                .is_ok_and(|ident| ident == "test")
    })
}

/// Places of the `#[cfg(test)] mod x { … }` blocks. `None` when the file cannot be parsed.
fn test_modules(source: &str) -> Option<Vec<Range<usize>>> {
    fn walk(items: &[syn::Item], source: &str, out: &mut Vec<Range<usize>>) {
        for item in items {
            let syn::Item::Mod(module) = item else {
                continue;
            };
            let Some((braces, inside)) = &module.content else {
                continue;
            };
            if is_test_module(&module.attrs) {
                let first = module.attrs[0].pound_token.spans[0].start();
                let last = braces.span.close().end();
                let at = |p: proc_macro2::LineColumn| offset(source, p);
                if let (Some(from), Some(to)) = (at(first), at(last)) {
                    out.push(from..to);
                }
            } else {
                walk(inside, source, out);
            }
        }
    }
    let parsed = syn::parse_file(source).ok();
    let mut out = Vec::new();
    if let Some(file) = &parsed {
        walk(&file.items, source, &mut out);
    }
    proc_macro2::extra::invalidate_current_thread_spans();
    parsed.map(|_| out)
}

/// `LineColumn` counts characters, not bytes.
fn offset(source: &str, at: proc_macro2::LineColumn) -> Option<usize> {
    let start: usize = source
        .split_inclusive('\n')
        .take(at.line.checked_sub(1)?)
        .map(str::len)
        .sum();
    let line = &source[start..];
    let byte = line
        .char_indices()
        .nth(at.column)
        .map_or(line.len(), |(b, _)| b);
    Some(start + byte)
}

fn protects_whole(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    is_test_rel(rel) || RUNNERS.iter().any(|r| name.starts_with(r))
}

/// `scripts` of a `package.json`, that is, what running the tests means.
fn scripts(source: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(source).ok()?;
    Some(value.get("scripts")?.to_string())
}

impl Guard {
    /// Takes note of everything that checks the project, except in `free`.
    pub fn take(repo: &Path, free: &[String]) -> Self {
        let mut guard = Self::default();
        let mut files = walk_code_files(repo);
        for name in ["package.json", "pytest.ini", "tox.ini"] {
            files.push(repo.join(name));
        }
        for path in files {
            let rel = normalize_rel_path(path.strip_prefix(repo).unwrap_or(&path));
            if is_sensitive_path(&path) || free.iter().any(|f| f.replace('\\', "/") == rel) {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            if rel == "package.json" {
                if let Some(scripts) = scripts(&text) {
                    guard.modules.insert(rel, vec![scripts]);
                }
            } else if protects_whole(&rel) {
                guard.files.insert(rel, text);
            } else if is_supported_rust(&path) && text.contains("cfg(test)") {
                let found = test_modules(&text).unwrap_or_default();
                let texts: Vec<String> = found.into_iter().map(|r| text[r].to_string()).collect();
                if !texts.is_empty() {
                    guard.modules.insert(rel, texts);
                }
            }
        }
        guard
    }

    /// Puts back what changed, and only that. Returns what it restored and what it could not.
    /// `free` can be changed by the running task.
    pub fn enforce(&self, repo: &Path, free: &[String]) -> Result<(Vec<String>, Vec<String>)> {
        let mut restored = Vec::new();
        let mut broken = Vec::new();
        let is_free = |rel: &str| free.iter().any(|f| f.replace('\\', "/") == rel);
        for (rel, old) in self.files.iter().filter(|(rel, _)| !is_free(rel)) {
            let path = repo.join(rel);
            if fs::read_to_string(&path).ok().as_ref() != Some(old) {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&path, old)?;
                restored.push(rel.clone());
            }
        }
        for (rel, old) in self.modules.iter().filter(|(rel, _)| !is_free(rel)) {
            let path = repo.join(rel);
            let text = fs::read_to_string(&path).unwrap_or_default();
            if rel == "package.json" {
                if scripts(&text).as_ref() != old.first() {
                    broken.push("package.json: 'scripts' changed; put them back".to_string());
                }
                continue;
            }
            let Some(now) = test_modules(&text) else {
                broken.push(format!(
                    "{rel}: does not parse, so its tests cannot be checked"
                ));
                continue;
            };
            if now.iter().map(|r| &text[r.clone()]).eq(old.iter()) {
                continue;
            }
            // One for one they go back to their place; otherwise it is not known where they were.
            if now.len() == old.len() {
                let mut fixed = text.clone();
                for (range, old) in now.into_iter().zip(old).rev() {
                    fixed.replace_range(range, old);
                }
                fs::write(&path, fixed)?;
            } else if now.is_empty() {
                let sep = if text.is_empty() || text.ends_with('\n') {
                    "\n"
                } else {
                    "\n\n"
                };
                fs::write(&path, format!("{text}{sep}{}\n", old.join("\n\n")))?;
            } else {
                broken.push(format!("{rel}: test modules were added or removed"));
                continue;
            }
            restored.push(rel.clone());
        }
        Ok((restored, broken))
    }

    /// Accepts the current text of the files a finished task was allowed to change.
    pub fn renew(&mut self, repo: &Path) {
        let now = Self::take(repo, &[]);
        *self = now;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_tests_go_back_to_how_they_were() {
        let repo = std::env::temp_dir().join(format!("tca_guard_{}", std::process::id()));
        let _ = fs::remove_dir_all(&repo);
        fs::create_dir_all(repo.join("tests")).expect("dirs");
        let put = |rel: &str, text: &str| fs::write(repo.join(rel), text).expect("write");
        let get = |rel: &str| fs::read_to_string(repo.join(rel)).expect("read");
        let module = "#[cfg(test)]\nmod tests {\n    // ñ\n    #[test]\n    fn t() { assert!(super::a() == 1); }\n}";
        put(
            "lib.rs",
            &format!("fn a() -> u8 {{ 2 }} // é\n{module}\nfn z() {{}}\n"),
        );
        put("tests/t.rs", "#[test]\nfn x() {}\n");
        put(
            "package.json",
            r#"{"scripts":{"test":"vitest"},"name":"a"}"#,
        );
        let guard = Guard::take(&repo, &[]);
        assert_eq!(guard.enforce(&repo, &[]).expect("same"), (vec![], vec![]));

        let weak = module.replace("super::a() == 1", "true");
        put(
            "lib.rs",
            &format!("fn a() -> u8 {{ 1 }} // é\n{weak}\nfn z() {{}}\n"),
        );
        fs::remove_file(repo.join("tests/t.rs")).expect("remove");
        put("package.json", r#"{"scripts":{"test":"true"},"name":"a"}"#);
        put("tests/new.rs", "");
        let free = ["tests/t.rs".to_string()];
        assert_eq!(guard.enforce(&repo, &free).expect("free").0, ["lib.rs"]);
        let (restored, broken) = guard.enforce(&repo, &[]).expect("enforce");
        assert_eq!(
            (restored.len(), broken.len()),
            (1, 1),
            "{restored:?} {broken:?}"
        );
        assert_eq!(
            get("lib.rs"),
            format!("fn a() -> u8 {{ 1 }} // é\n{module}\nfn z() {{}}\n")
        );
        assert_eq!(get("tests/t.rs"), "#[test]\nfn x() {}\n");

        put("lib.rs", "fn a() -> u8 { 1 }\n");
        assert_eq!(guard.enforce(&repo, &[]).expect("removed").0, ["lib.rs"]);
        assert!(get("lib.rs").ends_with(&format!("}}\n\n{module}\n")));
        let _ = fs::remove_dir_all(&repo);
    }
}
