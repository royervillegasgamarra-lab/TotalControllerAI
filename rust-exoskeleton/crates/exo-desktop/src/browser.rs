//! Zero-Cursor-Hijack Browser Automation via Chrome DevTools Protocol (`browser.rs`).
//!
//! Invokes `integrations/cdp-bridge.mjs` (Node.js built-in `fetch` + `WebSocket`, zero npm packages)
//! so LLMs can inspect DOM `#b1..#bN`, navigate, click, type, evaluate safe JS, and capture
//! background tab screenshots without moving the user's physical mouse cursor.

use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

use exo_core::config::{ControlPaths, find_tool_binary};
use exo_core::privacy::redact_secrets;
use exo_core::{ExoError, Result};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub struct BrowserOptions {
    pub op: String,
    pub port: u16,
    pub tab_id: Option<String>,
    pub url: Option<String>,
    pub target_ref: Option<String>,
    pub selector: Option<String>,
    pub text: Option<String>,
    pub value: Option<String>,
    pub script: Option<String>,
    pub headless: bool,
    pub submit: bool,
    pub limit: usize,
    pub wait_ms: u64,
}

impl Default for BrowserOptions {
    fn default() -> Self {
        Self {
            op: "tabs".to_string(),
            port: 9222,
            tab_id: None,
            url: None,
            target_ref: None,
            selector: None,
            text: None,
            value: None,
            script: None,
            headless: false,
            submit: false,
            limit: 50,
            wait_ms: 650,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserReport {
    pub ok: bool,
    pub op: String,
    pub elapsed_ms: u64,
    pub result: Value,
    #[serde(skip)]
    pub inline_png_base64: Option<String>,
}

fn resolve_node_exe() -> PathBuf {
    if let Some(found) = find_tool_binary(
        &["TOTALCONTROLLER_NODE_BIN", "NODE_BIN"],
        &["node.exe", "node"],
    ) {
        return found;
    }
    if let Ok(home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) {
        let bin_name = if cfg!(windows) { "node.exe" } else { "node" };
        let bundled = PathBuf::from(home)
            .join(".gemini")
            .join("antigravity")
            .join("bin")
            .join(bin_name);
        if bundled.is_file() {
            return bundled;
        }
    }
    PathBuf::from("node")
}

pub fn run_cdp_browser(paths: &ControlPaths, opts: &BrowserOptions) -> Result<BrowserReport> {
    let started = Instant::now();
    let bridge = paths
        .control_root
        .join("integrations")
        .join("cdp-bridge.mjs");
    if !bridge.is_file() {
        return Err(ExoError::NotFound(format!(
            "CDP bridge script not found at {}",
            bridge.display()
        )));
    }

    let payload = json!({
        "op": opts.op,
        "port": opts.port,
        "tabId": opts.tab_id,
        "url": opts.url,
        "targetRef": opts.target_ref,
        "selector": opts.selector,
        "text": opts.text,
        "value": opts.value,
        "script": opts.script,
        "headless": opts.headless,
        "submit": opts.submit,
        "limit": opts.limit,
        "waitMs": opts.wait_ms,
    });

    let node_bin = resolve_node_exe();
    let out = Command::new(&node_bin)
        .arg(&bridge)
        .arg(serde_json::to_string(&payload)?)
        .output()?;

    let stdout_raw = String::from_utf8_lossy(&out.stdout);
    let mut parsed: Value = serde_json::from_str(stdout_raw.trim()).unwrap_or_else(|_| {
        let stderr_clean = redact_secrets(&String::from_utf8_lossy(&out.stderr));
        json!({
            "ok": false,
            "error": format!("CDP bridge output invalid: {} {}", stdout_raw.trim(), stderr_clean.trim())
        })
    });

    let ok = parsed.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let mut inline_png_base64 = None;
    if let Some(obj) = parsed.as_object_mut()
        && let Some(b64) = obj
            .remove("pngBase64")
            .and_then(|v| v.as_str().map(ToString::to_string))
        && !b64.is_empty()
    {
        inline_png_base64 = Some(b64);
    }

    if !ok {
        let msg = parsed
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("CDP browser operation failed");
        return Err(ExoError::InvalidInput(redact_secrets(msg)));
    }

    Ok(BrowserReport {
        ok: true,
        op: opts.op.clone(),
        elapsed_ms: started.elapsed().as_millis() as u64,
        result: parsed,
        inline_png_base64,
    })
}
