//! End-to-end regressions over the JSON-RPC surface: what an agent reads back must be true.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use exo_core::config::ControlPaths;
use exo_core::git_info::sha256_file;
use serde_json::{Value, json};

use crate::mcp_server::process_mcp_message;

struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    paths: ControlPaths,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("tca_reg_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let repo = root.join("repo");
        fs::create_dir_all(&repo).expect("repo");
        let paths = ControlPaths::from_root(root.join("ctrl"));
        Self { root, repo, paths }
    }

    /// Crate whose test suite always fails: 40 passing tests, one failing assertion.
    fn failing_crate(tag: &str) -> Self {
        let fx = Self::new(tag);
        fs::create_dir_all(fx.repo.join("src")).expect("src");
        fs::write(
            fx.repo.join("Cargo.toml"),
            format!(
                "[package]\nname = \"fx_{tag}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n"
            ),
        )
        .expect("manifest");
        let mut src = String::from(
            "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n",
        );
        for i in 0..40 {
            src.push_str(&format!(
                "    #[test]\n    fn passing_case_number_{i:02}() {{\n        assert_eq!(add({i}, 0), {i});\n    }}\n"
            ));
        }
        src.push_str(
            "    #[test]\n    fn zz_needle() {\n        assert_eq!(add(1, 1), 3, \"NEEDLE_PANIC\");\n    }\n}\n",
        );
        fs::write(fx.repo.join("src/lib.rs"), src).expect("lib");
        fx
    }

    fn call(&self, name: &str, mut args: Value) -> (bool, Value) {
        args["ws"] = json!(self.repo.to_string_lossy());
        let reply = process_mcp_message(
            &self.paths,
            &json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": name, "arguments": args }
            }),
        )
        .expect("reply");
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .expect("text content");
        (
            reply["result"]["isError"].as_bool().expect("isError"),
            serde_json::from_str(text).expect("content is valid JSON"),
        )
    }

    /// Every path (directories included) with its hash, ignoring build output.
    fn tree(&self) -> BTreeMap<String, String> {
        fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
            for entry in fs::read_dir(dir).expect("read_dir").flatten() {
                let p = entry.path();
                let rel = p
                    .strip_prefix(base)
                    .expect("rel")
                    .to_string_lossy()
                    .replace('\\', "/");
                if rel == "target" {
                    continue;
                }
                if p.is_dir() {
                    out.insert(rel, "dir".to_string());
                    walk(base, &p, out);
                } else {
                    out.insert(rel, sha256_file(&p).expect("sha"));
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&self.repo, &self.repo, &mut out);
        out
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn batch(ops: Value) -> Value {
    json!({ "ops": ops, "rollbackOnVerifyFail": true })
}

#[test]
fn failed_batch_restores_an_identical_tree() {
    let fx = Fixture::failing_crate("rollback");
    let edit =
        json!({ "path": "src/lib.rs", "oldText": "    a + b\n", "newText": "    a + b + 0\n" });
    let create = json!({
        "path": "src/deep/nested/new.rs", "oldText": "", "newText": "pub fn x() {}\n",
        "createIfMissing": true
    });
    let before = fx.tree();
    for ops in [
        json!([create.clone()]),
        json!([edit.clone()]),
        json!([edit, create]),
    ] {
        let (is_error, rep) = fx.call("tca_batch", batch(ops.clone()));
        assert_eq!(rep["ok"], false, "{ops}");
        assert_eq!(rep["rolledBack"], true, "{ops}");
        assert!(is_error, "a failed batch must be flagged: {ops}");
        assert_eq!(fx.tree(), before, "tree differs after {ops}");
    }
}

#[test]
fn failing_cargo_test_reports_name_location_and_message() {
    let fx = Fixture::failing_crate("diag");
    let (is_error, rep) = fx.call(
        "tca_code_verify",
        json!({ "files": ["src/lib.rs"], "skipFormat": true, "skipLint": true }),
    );
    assert!(is_error);
    let step = rep["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .find(|s| s["step"] == "cargo-test")
        .expect("cargo-test step");
    let diag = &step["diagnostics"][0];
    assert_eq!(diag["test"], "tests::zz_needle", "{step}");
    assert_eq!(diag["file"], "src/lib.rs");
    assert!(diag["line"].as_u64().expect("line") > 100);
    let msg = diag["message"].as_str().expect("message");
    assert!(msg.contains("NEEDLE_PANIC") && msg.contains("left: 2") && msg.contains("right: 3"));
}

#[test]
fn compile_error_reports_code_location_and_full_message() {
    let fx = Fixture::failing_crate("compile");
    fs::write(
        fx.repo.join("src/lib.rs"),
        "pub fn a() -> u32 {\n    \"NEEDLE\"\n}\n",
    )
    .expect("write");
    for (skip_lint, wanted) in [(true, "cargo-test"), (false, "cargo-clippy")] {
        let (_, rep) = fx.call(
            "tca_code_verify",
            json!({ "files": ["src/lib.rs"], "skipFormat": true, "skipLint": skip_lint }),
        );
        let steps = rep["steps"].as_array().expect("steps");
        let step = steps.iter().find(|s| s["step"] == wanted).expect("step");
        let diags = step["diagnostics"].as_array().expect("diagnostics");
        assert_eq!(diags.len(), 1, "{step}");
        assert_eq!(diags[0]["code"], "E0308");
        assert_eq!(diags[0]["line"], 2);
        let msg = diags[0]["message"].as_str().expect("message");
        assert!(msg.contains("expected `u32`, found `&str`"), "{msg}");
    }
}

#[test]
fn long_exec_output_keeps_exit_code_and_tail() {
    let fx = Fixture::new("exec");
    #[cfg(windows)]
    let (shell, cmd) = (
        "cmd",
        "(for /L %i in (1,1,900) do @echo \"line\" \\%i\\ filler) & echo NEEDLE_AT_END & exit 3",
    );
    #[cfg(not(windows))]
    let (shell, cmd) = (
        "sh",
        "for i in $(seq 900); do echo \"line $i filler\"; done; echo NEEDLE_AT_END; exit 3",
    );
    let (is_error, rep) = fx.call(
        "tca_sys_and_memory",
        json!({ "domain": "exec", "shell": shell, "command": cmd }),
    );
    assert_eq!(rep["exitCode"], 3, "{rep}");
    assert_eq!(rep["ok"], false);
    assert!(is_error);
    let out = rep["stdout"].as_str().expect("stdout");
    assert!(out.trim_end().ends_with("NEEDLE_AT_END"), "{out}");
    assert!(out.contains("bytes omitted"), "{out}");
}

#[test]
fn read_only_server_blocks_every_name_and_alias_of_a_mutating_tool() {
    let mut fx = Fixture::new("readonly");
    fs::write(fx.repo.join("a.txt"), "original\n").expect("write");
    fx.paths.read_only = true;
    let before = fx.tree();
    let create =
        json!([{ "path": "b.txt", "oldText": "", "newText": "x", "createIfMissing": true }]);
    for tool in crate::catalog::build_tool_catalog() {
        let suffix = tool.name.strip_prefix("tca_").expect("tca_ prefix");
        for name in [format!("tca_{suffix}"), format!("exo_{suffix}")] {
            let args = match suffix {
                "sys_and_memory" => json!({ "domain": "exec", "command": "echo x> b.txt" }),
                "code_edit_tx" => json!({ "ops": create, "apply": true }),
                "batch" => json!({ "ops": create }),
                "code_ast_rewrite" => json!({ "pattern": "a", "rewrite": "b", "apply": true }),
                "code_verify" => json!({ "fix": true }),
                "solve" => json!({ "candidates": [{ "id": "a", "ops": create }] }),
                "checkpoint" => json!({ "action": "restore", "id": "x" }),
                "screen_act" => json!({ "mode": "drive", "action": "hotkey", "keys": "f24" }),
                "3d_studio" => json!({ "mode": "sculpt", "script": "x" }),
                "browser" => json!({ "op": "eval", "script": "1" }),
                _ => continue, // plain reads
            };
            let (is_error, rep) = fx.call(&name, args);
            assert!(is_error, "{name}: {rep}");
            let error = rep["error"].as_str().unwrap_or_default();
            assert!(error.contains("read-only"), "{name}: {rep}");
        }
    }
    assert_eq!(fx.tree(), before);
    let (is_error, _) = fx.call("exo_code_map", json!({ "target": ".", "mode": "tree" }));
    assert!(!is_error, "reads keep working");
}

#[test]
fn clean_room_workspace_refuses_checkpoint_restore() {
    let fx = Fixture::new("cleanroom");
    fs::write(fx.repo.join("a.txt"), "one\n").expect("write");
    let (_, cp) = fx.call(
        "tca_checkpoint",
        json!({ "action": "create", "files": ["a.txt"] }),
    );
    let id = cp["id"].as_str().expect("id").to_string();
    fs::write(fx.repo.join("a.txt"), "two\n").expect("write");
    exo_core::workspaces::register_workspace(
        &fx.paths,
        "locked",
        &fx.repo.to_string_lossy(),
        None,
        None,
        Some(exo_core::governance::PolicyTier::ReadOnlyCleanRoom),
    )
    .expect("register");
    let (is_error, rep) = fx.call("tca_checkpoint", json!({ "action": "restore", "id": id }));
    assert!(is_error, "{rep}");
    assert_eq!(
        fs::read_to_string(fx.repo.join("a.txt")).expect("read"),
        "two\n"
    );
}
