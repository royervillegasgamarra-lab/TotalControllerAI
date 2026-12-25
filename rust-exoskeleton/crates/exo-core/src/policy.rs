//! What each tool call may do, decided on its canonical name and arguments.
//!
//! In read-only mode only calls listed here as reads go through. Anything unknown is refused, so a
//! new tool, alias or mode is closed until someone states that it is safe.

use serde_json::Value;

use crate::{ExoError, Result};

/// Maps the legacy `exo_*` names onto the `tca_*` ones, so every check sees a single name.
pub fn canonical_tool_name(name: &str) -> String {
    name.strip_prefix("exo_")
        .map_or_else(|| name.to_string(), |rest| format!("tca_{rest}"))
}

/// True when the call only observes: no project writes, no project code run, no input injected.
pub fn is_read_only_call(canonical_tool: &str, args: &Value) -> bool {
    let has = |key: &str, default: &str, allowed: &[&str]| {
        let raw = args.get(key).and_then(Value::as_str).unwrap_or(default);
        allowed.iter().any(|a| raw.eq_ignore_ascii_case(a))
    };
    match canonical_tool {
        "tca_orient" | "tca_code_localize" | "tca_code_map" | "tca_code_impact"
        | "tca_context_pack" | "tca_code_search" | "tca_code_cbm_query" | "tca_screen_observe" => {
            true
        }
        // Only a rename writes, and only when it is told to.
        "tca_code_lsp" => args.get("apply").is_none_or(|v| *v == Value::Bool(false)),
        "tca_loop" => has("action", "next", &["next", "status"]),
        "tca_solve" => has("mode", "tournament", &["ideate", "blueprint"]),
        "tca_checkpoint" => has("action", "list", &["list"]),
        "tca_screen_act" => has("mode", "dry-run", &["dry-run", "guide"]),
        // `inspect` starts Blender and can write renders and exports next to the scene.
        "tca_3d_studio" => has("mode", "sculpt", &["guide"]),
        "tca_browser" => has(
            "op",
            "tabs",
            &[
                "tabs",
                "dom-map",
                "text",
                "read",
                "wait",
                "console",
                "network",
                "screenshot",
            ],
        ),
        "tca_sys_and_memory" => has(
            "domain",
            "health",
            &[
                "health",
                "ports",
                "processes",
                "telemetry",
                "workspaces",
                "scan-projects",
                "memory-list",
                "episodes",
                "memory-search",
                "graph-query",
                "result",
                "job-list",
                "job-read",
                "file-list",
                "audit",
                "help",
            ],
        ),
        // Verification runs the project's tests and build scripts, and edits must never pass.
        _ => false,
    }
}

pub fn authorize(read_only: bool, canonical_tool: &str, args: &Value) -> Result<()> {
    if !read_only || is_read_only_call(canonical_tool, args) {
        return Ok(());
    }
    Err(ExoError::ConstitutionalBlocked(format!(
        "'{canonical_tool}' with these arguments can write or execute, and this server is running read-only"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unknown_and_mutating_calls_are_closed_by_default() {
        for (tool, args) in [
            ("exo_sys_and_memory", json!({ "domain": "exec" })),
            ("exo_code_edit_tx", json!({})),
            ("tca_batch", json!({})),
            ("tca_code_verify", json!({ "profile": "falsify" })),
            ("tca_code_verify", json!({})),
            ("tca_solve", json!({})),
            ("tca_solve", json!({ "mode": "blueprint " })),
            ("tca_checkpoint", json!({ "action": "restore" })),
            ("tca_screen_act", json!({ "mode": "live" })),
            ("tca_3d_studio", json!({ "mode": "inspect" })),
            ("tca_browser", json!({ "op": "eval" })),
            ("tca_code_lsp", json!({ "op": "rename", "apply": true })),
            ("tca_brand_new_tool", json!({})),
        ] {
            let name = canonical_tool_name(tool);
            assert!(authorize(true, &name, &args).is_err(), "{tool} {args}");
            assert!(authorize(false, &name, &args).is_ok());
        }
        for (tool, args) in [
            ("exo_orient", json!({})),
            ("tca_code_search", json!({ "pattern": "x" })),
            ("exo_sys_and_memory", json!({ "domain": "health" })),
            ("tca_solve", json!({ "mode": "ideate" })),
        ] {
            assert!(authorize(true, &canonical_tool_name(tool), &args).is_ok());
        }
    }
}
