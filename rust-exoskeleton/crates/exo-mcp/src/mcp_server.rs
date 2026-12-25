use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use exo_core::config::ControlPaths;
use exo_core::governance::{
    DEFAULT_LLM_BUDGET_BYTES, EXTENDED_LLM_BUDGET_BYTES, enforce_json_budget,
};
use exo_core::policy::canonical_tool_name;
use exo_core::settings::Settings;
use exo_core::task::{self, Phase, TaskContext, TaskEvent};
use exo_core::trajectories::{
    CallMetrics, error_signature, phase_of, record_mcp_trajectory_and_reflect,
};
use exo_core::workspaces::{project_key, resolve_workspace};
use exo_desktop::overlay::{OrbState, orb_begin_work, state_of};
use serde_json::{Value, json};

use crate::calls::{claims_for, describe, in_hand, outcome};
use crate::catalog::{build_tool_catalog, system2_cognitive_prompt};
use crate::desk::{Desk, Place, Waiter};
use crate::handle_mcp_tool_call;
use crate::lanes::Lanes;

/// Hard safety cap on a single Content-Length framed JSON-RPC message (16 MiB) to prevent OOM on 8 GB hosts.
const MAX_RPC_CONTENT_LENGTH_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WireFraming {
    Ndjson,
    ContentLength,
}

fn read_next_rpc_message<R: BufRead>(reader: &mut R) -> io::Result<Option<(Value, WireFraming)>> {
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(None); // EOF
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Support LSP-style `Content-Length: <bytes>\r\n\r\n{...}` framing seamlessly
        if trimmed.len() >= 15 && trimmed[..15].eq_ignore_ascii_case("content-length:") {
            let len_str = trimmed[15..].trim();
            let content_len: usize = len_str.parse().map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Invalid Content-Length header '{len_str}': {e}"),
                )
            })?;
            if content_len > MAX_RPC_CONTENT_LENGTH_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "Content-Length {content_len} exceeds max allowed {MAX_RPC_CONTENT_LENGTH_BYTES} bytes"
                    ),
                ));
            }
            // Consume remaining headers until blank line
            loop {
                let mut hdr = String::new();
                let hn = reader.read_line(&mut hdr)?;
                if hn == 0 || hdr.trim().is_empty() {
                    break;
                }
            }
            let mut body = vec![0u8; content_len];
            reader.read_exact(&mut body)?;
            let parsed: Value = serde_json::from_slice(&body)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            return Ok(Some((parsed, WireFraming::ContentLength)));
        }

        // Standard MCP stdio newline-delimited JSON (NDJSON)
        let parsed: Value = serde_json::from_str(trimmed)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        return Ok(Some((parsed, WireFraming::Ndjson)));
    }
}

fn write_rpc_response<W: Write>(
    writer: &mut W,
    response: &Value,
    framing: WireFraming,
) -> io::Result<()> {
    let serialized = serde_json::to_string(response)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    match framing {
        WireFraming::Ndjson => {
            writer.write_all(serialized.as_bytes())?;
            writer.write_all(b"\n")?;
        }
        WireFraming::ContentLength => {
            let header = format!("Content-Length: {}\r\n\r\n", serialized.len());
            writer.write_all(header.as_bytes())?;
            writer.write_all(serialized.as_bytes())?;
        }
    }
    writer.flush()
}

fn rpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn rpc_err(id: Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

/// The most specific text a failed result gives: its error, its first diagnostic or its exit code.
fn failure_text(result: &Value) -> String {
    fn find(v: &Value) -> Option<String> {
        match v {
            Value::Object(map) => {
                if let Some(e) = map.get("error").and_then(Value::as_str) {
                    return Some(e.to_string());
                }
                if let Some(d) = map.get("diagnostics").and_then(|d| d.get(0)) {
                    let code = d["code"].as_str().unwrap_or("diagnostic");
                    return Some(format!("{code}: {}", d["message"].as_str().unwrap_or("")));
                }
                map.values()
                    .filter(|v| v["ok"].as_bool() != Some(true))
                    .find_map(find)
            }
            Value::Array(items) => items
                .iter()
                .filter(|v| v["ok"].as_bool() != Some(true))
                .find_map(find),
            _ => None,
        }
    }
    find(result).unwrap_or_else(|| match result["exitCode"].as_i64() {
        Some(code) => format!("exit code {code}"),
        None => "the tool reported a failure without a reason".to_string(),
    })
}

/// The app on the other side, as it calls itself.
static CLIENT: Mutex<String> = Mutex::new(String::new());
/// Shorter than the minute that several apps wait for a tool.
const REPLY_WITHIN: Duration = Duration::from_secs(50);

/// How long this client waits for an answer. Claude Code waits for hours, and asking it to call
/// again would only cost it tokens.
pub fn patience(paths: &ControlPaths) -> Option<Duration> {
    let asked = Settings::load(paths).ok().and_then(|s| s.reply_within_secs);
    match asked {
        Some(0) => None,
        Some(secs) => Some(Duration::from_secs(secs)),
        None => {
            // How many seconds this client was told to wait, for whoever configures it.
            let told = std::env::var("TOTALCONTROLLER_CALL_SECS").ok();
            if let Some(secs) = told.and_then(|s| s.trim().parse::<u64>().ok()) {
                return Some(Duration::from_secs(secs.saturating_sub(30).max(20)));
            }
            let client = CLIENT.lock().unwrap_or_else(PoisonError::into_inner);
            (!client.starts_with("claude-code")).then_some(REPLY_WITHIN)
        }
    }
}

/// The name of the client goes to its Orb.
fn introduce(client: &str) {
    *CLIENT.lock().unwrap_or_else(PoisonError::into_inner) = client.to_ascii_lowercase();
    exo_desktop::overlay::orb_set_agent(client);
}

/// Processes a single JSON-RPC 2.0 request/notification message.
/// Returns `None` for notifications (no `id` field), per JSON-RPC 2.0 & MCP specification.
pub fn process_mcp_message(paths: &ControlPaths, msg: &Value) -> Option<Value> {
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    // JSON-RPC notifications do not carry an `id` and MUST NOT produce a reply
    let id = msg.get("id").cloned()?;

    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    match method {
        "initialize" => {
            // The Orb takes the name of its client, and appears with the first call.
            if let Some(client) = params["clientInfo"]["name"].as_str() {
                introduce(client);
            }
            exo_desktop::overlay::orb_play_cue(exo_desktop::overlay::HoloCue::Connect);
            let client_ver = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or("2024-11-05");
            // The latest one when the client asks for something else, as the protocol says.
            let negotiated = LEGACY_PROTOCOLS
                .into_iter()
                .find(|v| *v == client_ver)
                .unwrap_or(LEGACY_PROTOCOLS[0]);
            Some(rpc_ok(
                id,
                json!({
                    "protocolVersion": negotiated,
                    "capabilities": {
                        "tools": { "listChanged": false },
                        "resources": { "subscribe": false, "listChanged": false },
                        "prompts": { "listChanged": false }
                    },
                    "serverInfo": server_info(),
                    "instructions": system2_cognitive_prompt(),
                }),
            ))
        }

        "ping" => Some(rpc_ok(id, json!({}))),

        "tools/list" => {
            let tools: Vec<Value> = build_tool_catalog()
                .into_iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "inputSchema": t.input_schema,
                        "annotations": t.annotations,
                    })
                })
                .collect();
            Some(rpc_ok(id, json!({ "tools": tools })))
        }

        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(rpc_err(id, -32602, "Missing 'name' in tools/call params"));
            };
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let budget = if matches!(
                canonical_tool_name(name).as_str(),
                "tca_code_map" | "tca_code_verify" | "tca_batch" | "tca_solve" | "tca_loop"
            ) {
                EXTENDED_LLM_BUDGET_BYTES
            } else {
                DEFAULT_LLM_BUDGET_BYTES
            };

            let (phase, label) = describe(&canonical_tool_name(name), &args);
            // Resolve live spatial anchor so the orb orbits beside Blender, Browser, or observed windows
            let orb_anchor = if cfg!(test) {
                None
            } else if name.contains("3d_studio") {
                exo_desktop::dpi_win32::find_window(Some("Blender"))
                    .filter(|w| !w.minimized && w.bounds.w > 200 && w.bounds.h > 200)
                    .map(|w| (w.bounds.x + w.bounds.w - 96, w.bounds.y + 96))
            } else if name.contains("browser") {
                ["Edge", "Chrome", "Brave", "Chromium"]
                    .iter()
                    .find_map(|b| exo_desktop::dpi_win32::find_window(Some(b)))
                    .filter(|w| !w.minimized && w.bounds.w > 200 && w.bounds.h > 200)
                    .map(|w| (w.bounds.x + w.bounds.w - 96, w.bounds.y + 96))
            } else if name.contains("screen_observe") {
                args.get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .and_then(|t| exo_desktop::dpi_win32::find_window(Some(t)))
                    .filter(|w| !w.minimized && w.bounds.w > 80 && w.bounds.h > 80)
                    .map(|w| (w.bounds.x + w.bounds.w / 2, w.bounds.y + w.bounds.h / 2))
            } else {
                None
            };
            if let Some(how) = args["orb"].as_str() {
                exo_desktop::overlay::orb_embody(how);
            }
            if let Some(file) = in_hand(&canonical_tool_name(name), &args) {
                exo_desktop::overlay::orb_set_task(&file);
            }
            let orb_guard = orb_begin_work(state_of(phase), orb_anchor);
            task::report(phase, label, None);
            let t_call = Instant::now();
            let call_res = handle_mcp_tool_call(paths, name, &args);
            let call_ms = t_call.elapsed().as_millis() as u64;

            // Phase 4 MCP Post-Call Middleware (< 0.5 ms): record into O(1) TrajectoryLedger
            // and run zero-LLM Deterministic Micro-Reflector (failure->recovery + macro compilation)
            // By project and not by folder: what is learned in a worktree is about the project.
            let ws_label = args["ws"]
                .as_str()
                .and_then(|ws| resolve_workspace(paths, Some(ws)).ok())
                .map_or_else(
                    || "default".to_string(),
                    |ws| project_key(Path::new(&ws.path)),
                );
            let ws_label = ws_label.as_str();
            let target_hint = args
                .get("target")
                .or_else(|| args.get("query"))
                .or_else(|| args.get("file"))
                .or_else(|| args.get("action"))
                .or_else(|| args.get("op"))
                .or_else(|| args.get("domain"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let (is_ok, err_kind) = match &call_res {
                Ok(v) => {
                    let logical_ok = v.get("ok").and_then(Value::as_bool).unwrap_or(true);
                    if logical_ok {
                        (true, None)
                    } else {
                        (false, Some("LogicalFailure".to_string()))
                    }
                }
                Err(e) => {
                    let kind = match e {
                        exo_core::ExoError::Io(_) => "IoError",
                        exo_core::ExoError::Json(_) => "JsonError",
                        exo_core::ExoError::InvalidInput(_) => "InvalidInput",
                        exo_core::ExoError::NotFound(_) => "NotFound",
                        exo_core::ExoError::PrivacyBlocked(_) => "PrivacyBlocked",
                        exo_core::ExoError::ConstitutionalBlocked(_) => "ConstitutionalBlocked",
                        exo_core::ExoError::ResourceExhausted(_) => "ResourceExhausted",
                        exo_core::ExoError::IntegrityMismatch(_) => "IntegrityMismatch",
                        exo_core::ExoError::Cancelled => "Cancelled",
                    };
                    (false, Some(kind.to_string()))
                }
            };
            let failure = (!is_ok).then(|| match &call_res {
                Ok(v) => failure_text(v),
                Err(e) => e.to_string(),
            });
            let mut payload = call_res.unwrap_or_else(
                |err| json!({ "ok": false, "tool": name, "error": err.to_string() }),
            );
            // Images travel in their own block, outside the text budget, and also mirror
            // to `captures/latest_view.b64.txt`, with a thumbnail that is read in one call, so
            // text-only MCP hosts can inspect every render or capture with zero external APIs.
            let inline_img = payload
                .as_object_mut()
                .and_then(|obj| obj.remove("__exoInlineImage"))
                .filter(|img| img["data"].is_string() && img["mimeType"].is_string())
                .map(|img| {
                    if let (Some(data), Some(mime)) =
                        (img["data"].as_str(), img["mimeType"].as_str())
                        && let Some((view, thumb)) =
                            write_vision_bridge(&paths.captures_dir, data, mime)
                        && let Some(obj) = payload.as_object_mut()
                    {
                        obj.insert("visionBridge".to_string(), json!(view));
                        if let Some(thumb) = thumb {
                            obj.insert("visionBridgeThumb".to_string(), json!(thumb));
                        }
                    }
                    json!({ "type": "image", "data": img["data"], "mimeType": img["mimeType"] })
                });
            // So does source code, that JSON would escape and the budget would cut anywhere.
            let extra = payload
                .as_object_mut()
                .and_then(|obj| obj.remove("__exoText"))
                .and_then(|v| v.as_str().map(str::to_string));
            let extra_len = extra.as_ref().map_or(0, String::len) as u64;
            let omitted = payload
                .as_object_mut()
                .and_then(|obj| obj.remove("__exoOmittedBytes"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let bounded = enforce_json_budget(payload, budget);
            let text = serde_json::to_string(&bounded).unwrap_or_else(|_| "{}".to_string());
            let metrics = CallMetrics {
                bytes_in: args.to_string().len() as u64,
                bytes_out: text.len() as u64 + extra_len,
                raw_bytes: omitted
                    + extra_len
                    + bounded["originalBytes"]
                        .as_u64()
                        .unwrap_or(text.len() as u64),
                truncated: bounded.get("budgetTruncated").is_some(),
                phase: phase_of(&canonical_tool_name(name)).to_string(),
                error_sig: failure.as_deref().map(error_signature),
                engine: format!(
                    "{}+{}",
                    exo_core::ENGINE_VERSION,
                    exo_core::engine_binary_id()
                ),
            };
            record_mcp_trajectory_and_reflect(
                paths,
                name,
                ws_label,
                target_hint,
                call_ms,
                is_ok,
                err_kind.clone(),
                metrics,
            );

            let (outcome, said) = outcome(phase, &bounded, err_kind.as_deref());
            if bounded["learned"].is_string() {
                orb_guard.finish(OrbState::SelfEvolve, "He aprendido algo nuevo", 1_800);
            } else {
                let hold = match outcome {
                    OrbState::Alert => 3_000,
                    OrbState::Done => 1_600,
                    _ => 450,
                };
                orb_guard.finish(outcome, &said, hold);
            }
            let mut content = vec![json!({ "type": "text", "text": text })];
            content.extend(extra.map(|t| json!({ "type": "text", "text": t })));
            content.extend(inline_img);
            // `isError` also when the tool ran, but what it was asked to do failed.
            Some(rpc_ok(id, json!({ "content": content, "isError": !is_ok })))
        }

        "resources/list" => Some(rpc_ok(
            id,
            json!({
                "resources": [
                    {
                        "uri": "tca://orient/current",
                        "name": "Current TotalControllerAI Orientation Snapshot",
                        "description": "Live RAM pressure, workspace PolicyTier, git state, lessons, and top-5 PageRank hubs.",
                        "mimeType": "application/json"
                    },
                    {
                        "uri": "tca://workspaces/registry",
                        "name": "Constitutional Workspace Registry",
                        "description": "Registered local workspaces and their PolicyTier invariants.",
                        "mimeType": "application/json"
                    },
                    {
                        "uri": "tca://memory/lessons",
                        "name": "Institutional Episodic Memory",
                        "description": "Persistent hardware, SQL, UIA, and architecture lessons across sessions.",
                        "mimeType": "application/json"
                    },
                    {
                        "uri": "tca://telemetry/six-clocks",
                        "name": "Six Clocks Latency Telemetry",
                        "description": "Recent observation, dispatch, app_response, and feedback latencies.",
                        "mimeType": "application/json"
                    }
                ]
            }),
        )),

        "resources/read" => {
            let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
            let res_val = match uri {
                "tca://orient/current" => handle_mcp_tool_call(paths, "tca_orient", &json!({})),
                "tca://workspaces/registry" => handle_mcp_tool_call(
                    paths,
                    "tca_sys_and_memory",
                    &json!({ "domain": "workspaces" }),
                ),
                "tca://memory/lessons" => handle_mcp_tool_call(
                    paths,
                    "tca_sys_and_memory",
                    &json!({ "domain": "memory-list" }),
                ),
                "tca://telemetry/six-clocks" => handle_mcp_tool_call(
                    paths,
                    "tca_sys_and_memory",
                    &json!({ "domain": "telemetry", "limit": 20 }),
                ),
                other => {
                    return Some(rpc_err(
                        id,
                        -32602,
                        &format!("Unknown resource URI: {other}"),
                    ));
                }
            };
            match res_val {
                Ok(v) => {
                    let bounded = enforce_json_budget(v, DEFAULT_LLM_BUDGET_BYTES);
                    let text = serde_json::to_string(&bounded).unwrap_or_else(|_| "{}".to_string());
                    Some(rpc_ok(
                        id,
                        json!({
                            "contents": [{
                                "uri": uri,
                                "mimeType": "application/json",
                                "text": text,
                            }]
                        }),
                    ))
                }
                Err(e) => Some(rpc_err(id, -32603, &e.to_string())),
            }
        }

        "prompts/list" => Some(rpc_ok(
            id,
            json!({
                "prompts": [{
                    "name": "tca_system2_protocol",
                    "description": "Activates the System-1 (LLM) <-> System-2 (TotalControllerAI) deterministic workflow.",
                    "arguments": [{
                        "name": "ws",
                        "description": "Target workspace ID (e.g. engine) or absolute path.",
                        "required": false
                    }]
                }]
            }),
        )),

        "prompts/get" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            if name != "tca_system2_protocol" {
                return Some(rpc_err(id, -32602, &format!("Unknown prompt: {name}")));
            }
            let ws_hint = params
                .get("arguments")
                .and_then(|a| a.get("ws"))
                .and_then(Value::as_str)
                .unwrap_or("engine");
            Some(rpc_ok(
                id,
                json!({
                    "description": "TotalControllerAI System-2 Cognitive Protocol",
                    "messages": [{
                        "role": "user",
                        "content": {
                            "type": "text",
                            "text": format!("{}\n\nActive target workspace: '{}'. Call `tca_orient` now before reasoning.", system2_cognitive_prompt(), ws_hint)
                        }
                    }]
                }),
            ))
        }

        other => Some(rpc_err(id, -32601, &format!("Method not found: {other}"))),
    }
}

/// Newest revision, stateless: every request says which one it speaks in `_meta`.
const MODERN_PROTOCOL: &str = "2026-07-28";
/// Revisions negotiated once with `initialize`, newest first.
const LEGACY_PROTOCOLS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";
const META_CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";
/// The lists only change when the engine is replaced, which starts a new process.
const LIST_TTL_MS: u64 = 3_600_000;

fn supported_protocols() -> Vec<&'static str> {
    std::iter::once(MODERN_PROTOCOL)
        .chain(LEGACY_PROTOCOLS)
        .collect()
}

fn server_info() -> Value {
    json!({ "name": exo_core::ENGINE_NAME, "version": exo_core::ENGINE_VERSION })
}

/// Answers one message in the revision it was written in. `None` when it needs no answer.
pub fn answer(paths: &ControlPaths, msg: &Value) -> Option<Value> {
    let id = msg.get("id").filter(|id| !id.is_null())?.clone();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let meta = &msg["params"]["_meta"];
    let version = meta.get(META_VERSION);
    if version.is_none() && method != "server/discover" {
        return process_mcp_message(paths, msg);
    }
    let Some(version) = version.and_then(Value::as_str) else {
        return Some(rpc_err(
            id,
            -32602,
            &format!("Missing or invalid _meta[\"{META_VERSION}\"]"),
        ));
    };
    if version != MODERN_PROTOCOL {
        if LEGACY_PROTOCOLS.contains(&version) && method != "server/discover" {
            return process_mcp_message(paths, msg);
        }
        let mut reply = rpc_err(id, -32022, "Unsupported protocol version");
        reply["error"]["data"] =
            json!({ "supported": supported_protocols(), "requested": version });
        return Some(reply);
    }
    if !meta[META_CAPABILITIES].is_object() {
        return Some(rpc_err(
            id,
            -32602,
            &format!("Missing or invalid _meta[\"{META_CAPABILITIES}\"]"),
        ));
    }
    // Without `initialize`, every request says who sends it. The first one is enough.
    static KNOWN: AtomicBool = AtomicBool::new(false);
    if let Some(client) = meta[META_CLIENT_INFO]["name"].as_str()
        && !KNOWN.swap(true, Ordering::AcqRel)
    {
        introduce(client);
    }

    let mut reply = match method {
        "server/discover" => rpc_ok(
            id,
            json!({
                "supportedVersions": supported_protocols(),
                "capabilities": { "tools": {}, "resources": {}, "prompts": {} },
                "instructions": system2_cognitive_prompt(),
            }),
        ),
        "tools/call" if !is_known_tool(&msg["params"]["name"]) => {
            rpc_err(id, -32602, "Unknown tool")
        }
        _ => process_mcp_message(paths, msg)?,
    };
    if let Some(result) = reply.get_mut("result") {
        result["resultType"] = json!("complete");
        result["_meta"] = json!({ META_SERVER_INFO: server_info() });
        if method == "server/discover" || method.ends_with("/list") {
            result["ttlMs"] = json!(LIST_TTL_MS);
            result["cacheScope"] = json!("public");
        } else if method == "resources/read" {
            result["ttlMs"] = json!(0);
            result["cacheScope"] = json!("private");
        }
    }
    Some(reply)
}

fn is_known_tool(name: &Value) -> bool {
    name.as_str().is_some_and(|name| {
        let canonical = canonical_tool_name(name);
        build_tool_catalog().iter().any(|t| t.name == canonical)
    })
}

/// The only way to stdout. Whole messages, one at a time.
struct Output<W>(Mutex<W>);

impl<W: Write> Output<W> {
    fn send(&self, message: &Value, framing: WireFraming) {
        let mut writer = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        // The client is gone when this fails; the reader sees the end of stdin and closes.
        let _ = write_rpc_response(&mut *writer, message, framing);
    }
}

const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);

/// Listener of one call: moves the Orb and, if the client asked for it, sends MCP progress.
fn call_listener<W: Write + Send + 'static>(
    output: &Arc<Output<W>>,
    framing: WireFraming,
    desk: &Desk<WireFraming>,
    number: u64,
    cancelled: &Arc<AtomicBool>,
) -> Arc<dyn Fn(&TaskEvent) + Send + Sync> {
    let output = Arc::clone(output);
    let desk = desk.clone();
    let cancelled = Arc::clone(cancelled);
    let sent = Mutex::new((0u64, None::<(Instant, String)>));
    Arc::new(move |event| {
        exo_desktop::overlay::orb_report(event);
        // The request that waits for this call may not be the one that began it.
        let waiter = desk.doing(number, &event.label);
        let Some(token) = waiter
            .and_then(|w| w.token)
            .filter(|_| !cancelled.load(Ordering::Acquire))
        else {
            return;
        };
        // Nothing follows a wait for a while, so it is never the one that is left out.
        let is_wait = matches!(event.phase, Phase::Queued | Phase::Waiting);
        let mut sent = sent.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((at, label)) = &sent.1
            && (*label == event.label || (at.elapsed() < PROGRESS_INTERVAL && !is_wait))
        {
            return;
        }
        // The protocol wants a number that always grows, and a call changes phase as it goes, so
        // it counts updates; the figures are in the message.
        sent.0 += 1;
        sent.1 = Some((Instant::now(), event.label.clone()));
        output.send(
            &json!({
                "jsonrpc": "2.0",
                "method": "notifications/progress",
                "params": { "progressToken": token, "progress": sent.0, "message": event.label }
            }),
            framing,
        );
    })
}

/// Time given to the calls in progress once the client closes stdin.
// A test computer may be busy with the rest of the suite.
const EOF_GRACE_MS: u64 = if cfg!(test) { 30_000 } else { 5_000 };
const EOF_CLEANUP: Duration = Duration::from_secs(5);

/// Reads messages until the end of `reader`. Calls run in their lanes; everything else is
/// answered here at once, so the server responds while it works.
fn serve<R: BufRead, W: Write + Send + 'static>(paths: &ControlPaths, mut reader: R, writer: W) {
    let output = Arc::new(Output(Mutex::new(writer)));
    let lanes = Lanes::default();
    let desk = Desk::new();
    answer_late_ones(&desk, &output);
    loop {
        let (msg, framing) = match read_next_rpc_message(&mut reader) {
            Ok(Some(next)) => next,
            Ok(None) => break,
            Err(err) => {
                let _ = writeln!(io::stderr(), "[totalcontrollerai rpc parse error] {err}");
                let reply = rpc_err(Value::Null, -32700, &format!("Parse error: {err}"));
                output.send(&reply, WireFraming::Ndjson);
                if err.kind() != io::ErrorKind::InvalidData {
                    break;
                }
                continue;
            }
        };
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        if method == "notifications/cancelled" {
            let id = &msg["params"]["requestId"];
            lanes.cancel(&desk.cancel(id).unwrap_or_else(|| id.clone()));
            continue;
        }
        let params = &msg["params"];
        let claims = match method {
            "tools/call" => claims_for(
                paths,
                &canonical_tool_name(params["name"].as_str().unwrap_or("")),
                &params["arguments"],
            ),
            "resources/read" => Vec::new(),
            _ => {
                if let Some(reply) = answer_safely(paths, &msg) {
                    output.send(&reply, framing);
                }
                continue;
            }
        };
        let Some(id) = msg.get("id").filter(|id| !id.is_null()).cloned() else {
            continue;
        };
        let token = params["_meta"]
            .get("progressToken")
            .filter(|t| t.is_string() || t.is_number())
            .cloned();
        let waiter = Waiter {
            id: id.clone(),
            token,
            framing,
            until: patience(paths).map(|limit| Instant::now() + limit),
        };
        let tool = match method {
            "tools/call" => canonical_tool_name(params["name"].as_str().unwrap_or("")),
            _ => method.to_string(),
        };
        let writes = !exo_core::policy::is_read_only_call(&tool, &params["arguments"]);
        let number = match desk.arrive(&tool, &params["arguments"], writes, waiter) {
            Place::New(number) => number,
            Place::Joined => continue,
            Place::Ready(reply) => {
                output.send(&reply, framing);
                continue;
            }
        };
        let (paths, output, desk) = (paths.clone(), Arc::clone(&output), desk.clone());
        lanes.submit(
            id,
            claims,
            Box::new(move |cancelled| {
                let listener = call_listener(&output, framing, &desk, number, &cancelled);
                let _scope = task::enter(TaskContext {
                    cancelled: Arc::clone(&cancelled),
                    listener: Some(listener),
                });
                let reply = answer_safely(&paths, &msg);
                // A cancelled request is not on the desk any more, and gets no answer.
                if let Some((reply, framing)) = reply.and_then(|r| desk.finish(number, r))
                    && !cancelled.load(Ordering::Acquire)
                {
                    output.send(&reply, framing);
                }
            }),
        );
    }
    let grace = exo_core::proc::env_deadline("TOTALCONTROLLER_EOF_GRACE_MS", EOF_GRACE_MS);
    lanes.close(grace, EOF_CLEANUP);
}

/// Tells the calls that take long to come back, while there is a server.
fn answer_late_ones<W: Write + Send + 'static>(desk: &Desk<WireFraming>, output: &Arc<Output<W>>) {
    let (desk, output) = (desk.clone(), Arc::clone(output));
    std::thread::spawn(move || {
        while desk.is_open() {
            for (reply, framing) in desk.late(Instant::now()) {
                output.send(&reply, framing);
            }
            desk.sleep();
        }
    });
}

fn answer_safely(paths: &ControlPaths, msg: &Value) -> Option<Value> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| answer(paths, msg))).unwrap_or_else(
        |_| {
            let _ = writeln!(
                io::stderr(),
                "[totalcontrollerai] recovered from internal tool panic"
            );
            Some(rpc_err(
                msg.get("id").cloned()?,
                -32603,
                "Internal engine panic recovered safely; server remains online.",
            ))
        },
    )
}

/// Runs the MCP server on stdio until the client closes it. No Tokio: a reader and one thread per
/// call in progress.
pub fn run_stdio_server(paths: &ControlPaths) -> exo_core::Result<()> {
    // Hash the binary now, off the main thread, so no call pays for it.
    std::thread::spawn(exo_core::engine_binary_id);
    // Guarantee panics only ever touch stderr, never polluting MCP stdout wire framing
    std::panic::set_hook(Box::new(|info| {
        let _ = writeln!(io::stderr(), "[totalcontrollerai panic] {info}");
    }));
    exo_code::lsp_host::share(&paths.state_root);
    serve(paths, BufReader::new(io::stdin().lock()), io::stdout());
    exo_desktop::overlay::orb_shutdown();
    let _ = exo_code::lsp::shutdown_all_lsp_sessions();
    Ok(())
}

/// Longest line of a picture written as text: any reader takes it whole.
const BRIDGE_LINE: usize = 180;
/// The file of the thumbnail, which has to fit in one read.
const BRIDGE_THUMB_BYTES: usize = 12 * 1024;

/// `DATA:<mime>:` in the first line and then the base64, in lines of `BRIDGE_LINE`. Joining the
/// lines gives the picture back.
fn bridge_text(mime: &str, data_b64: &str) -> String {
    let mut out = String::with_capacity(data_b64.len() + data_b64.len() / BRIDGE_LINE + 64);
    out.push_str("DATA:");
    out.push_str(mime);
    out.push_str(":\n");
    let mut rest = data_b64;
    while !rest.is_empty() {
        let (line, more) = rest.split_at(rest.floor_char_boundary(BRIDGE_LINE));
        out.push_str(line);
        out.push('\n');
        rest = more;
    }
    out
}

fn replace_file(target: &std::path::Path, body: &str) -> std::io::Result<()> {
    // Two servers may be writing the same view.
    let tmp = target.with_extension(format!("{}.tmp", std::process::id()));
    if std::fs::write(&tmp, body).is_ok() && std::fs::rename(&tmp, target).is_ok() {
        return Ok(());
    }
    let _ = std::fs::remove_file(&tmp);
    std::fs::write(target, body)
}

/// Leaves the last picture as text, whole and as a thumbnail. Returns both paths.
fn write_vision_bridge(
    captures_dir: &std::path::Path,
    data_b64: &str,
    mime: &str,
) -> Option<(String, Option<String>)> {
    std::fs::create_dir_all(captures_dir).ok()?;
    let view = captures_dir.join("latest_view.b64.txt");
    replace_file(&view, &bridge_text(mime, data_b64)).ok()?;

    let small = captures_dir.join("latest_view_thumb.b64.txt");
    // Room for the first line and the line breaks.
    let room = BRIDGE_THUMB_BYTES - BRIDGE_THUMB_BYTES / BRIDGE_LINE - 32;
    let written = exo_desktop::capture::thumbnail_base64(data_b64, room)
        .is_some_and(|jpeg| replace_file(&small, &bridge_text("image/jpeg", &jpeg)).is_ok());
    if !written {
        // The thumbnail of another picture would be a lie.
        let _ = std::fs::remove_file(&small);
    }
    let text = |path: &std::path::Path| path.to_string_lossy().to_string();
    Some((text(&view), written.then(|| text(&small))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::path::PathBuf;
    use std::sync::mpsc::{Receiver, Sender, channel};

    /// The server at the other end of two in-memory pipes.
    struct Session {
        root: PathBuf,
        input: Option<Sender<Vec<u8>>>,
        output: Receiver<Value>,
        server: Option<std::thread::JoinHandle<()>>,
    }

    struct PipeReader(Receiver<Vec<u8>>);
    impl Read for PipeReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let Ok(bytes) = self.0.recv() else {
                return Ok(0);
            };
            buf[..bytes.len()].copy_from_slice(&bytes);
            Ok(bytes.len())
        }
    }

    struct PipeWriter(Sender<Value>, Vec<u8>);
    impl Write for PipeWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.1.extend_from_slice(buf);
            while let Some(end) = self.1.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.1.drain(..=end).collect();
                let _ = self
                    .0
                    .send(serde_json::from_slice(&line).expect("one JSON per line"));
            }
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Session {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!("tca_srv_{tag}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("repo")).expect("repo");
            let paths = ControlPaths::from_root(root.join("ctrl"));
            let (input, rx) = channel();
            let (tx, output) = channel();
            let server = std::thread::spawn(move || {
                serve(
                    &paths,
                    BufReader::new(PipeReader(rx)),
                    PipeWriter(tx, Vec::new()),
                );
            });
            Self {
                root,
                input: Some(input),
                output,
                server: Some(server),
            }
        }

        fn send(&self, msg: Value) {
            let line = format!("{msg}\n").into_bytes();
            self.input.as_ref().expect("open").send(line).expect("send");
        }

        fn call(&self, id: u64, tool: &str, mut args: Value) {
            args["ws"] = json!(self.root.join("repo"));
            self.send(json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": { "name": tool, "arguments": args, "_meta": { "progressToken": id } }
            }));
        }

        fn next(&self) -> Value {
            self.output
                .recv_timeout(Duration::from_secs(30))
                .expect("message")
        }

        /// The next answer, skipping progress.
        fn reply(&self) -> Value {
            loop {
                let msg = self.next();
                if msg.get("id").is_some() {
                    return msg;
                }
            }
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            drop(self.input.take());
            if let Some(server) = self.server.take() {
                let _ = server.join();
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// Runs for 20 s unless it is stopped.
    fn slow_exec() -> Value {
        if cfg!(windows) {
            json!({ "domain": "exec", "shell": "cmd", "command": "ping -n 21 127.0.0.1", "timeoutMs": 60000 })
        } else {
            json!({ "domain": "exec", "command": "sleep 20", "timeoutMs": 60000 })
        }
    }

    /// As with an app that gives up after a minute, in small.
    #[test]
    fn a_call_longer_than_the_client_waits_is_done_once_and_answered_on_return() {
        let s = Session::new("patience");
        let state = ControlPaths::from_root(s.root.join("ctrl")).state_root;
        std::fs::create_dir_all(&state).expect("state");
        std::fs::write(state.join("settings.json"), r#"{"replyWithinSecs": 2}"#).expect("settings");
        let (shell, command) = if cfg!(windows) {
            (
                "cmd",
                "echo x>>marks.txt& ping -n 7 127.0.0.1>nul& echo finished",
            )
        } else {
            ("sh", "echo x>>marks.txt; sleep 6; echo finished")
        };
        let work = json!({ "domain": "exec", "shell": shell, "timeoutMs": 60000,
            "command": command });
        let (mut id, mut told) = (1, 0);
        let said = loop {
            let started = Instant::now();
            s.call(id, "tca_sys_and_memory", work.clone());
            let reply = s.reply();
            assert_eq!(reply["id"], id, "{reply}");
            assert!(
                started.elapsed() < Duration::from_secs(4),
                "{:?}",
                started.elapsed()
            );
            let text = reply["result"]["content"][0]["text"].to_string();
            if !text.contains("still_running") {
                break text;
            }
            told += 1;
            id += 1;
        };
        assert!(told >= 2 && said.contains("finished"), "{told} {said}");
        let marks = std::fs::read_to_string(s.root.join("repo/marks.txt")).expect("marks");
        assert_eq!(marks.lines().count(), 1, "it ran once");
    }

    #[test]
    fn server_answers_while_it_works_and_cancelling_is_immediate_and_silent() {
        let s = Session::new("cancel");
        s.call(1, "tca_sys_and_memory", slow_exec());
        let progress = s.next();
        assert_eq!(progress["method"], "notifications/progress");
        assert_eq!(progress["params"]["progressToken"], 1);
        assert!(
            progress["params"]["message"]
                .as_str()
                .is_some_and(|m| !m.is_empty())
        );

        let started = Instant::now();
        s.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }));
        assert_eq!(s.reply()["id"], 2);
        s.call(3, "tca_code_map", json!({ "target": ".", "mode": "tree" }));
        assert_eq!(s.reply()["id"], 3, "reading goes on during a command");
        // Waits behind the command, so it can only start once that one is really gone.
        s.call(
            4,
            "tca_sys_and_memory",
            json!({ "domain": "exec", "command": "echo after" }),
        );
        s.send(json!({
            "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 1 }
        }));
        let after = s.reply();
        assert_eq!(
            after["id"], 4,
            "the cancelled call is never answered: {after}"
        );
        assert!(started.elapsed() < Duration::from_secs(12));
    }

    #[test]
    fn pipelined_edits_and_reads_keep_their_order() {
        let s = Session::new("order");
        for i in 0..6 {
            let op = if i == 0 {
                json!({ "path": "a.txt", "oldText": "", "newText": "v0\n", "createIfMissing": true })
            } else {
                json!({ "path": "a.txt", "oldText": format!("v{}\n", i - 1), "newText": format!("v{i}\n") })
            };
            s.call(
                i * 2,
                "tca_code_edit_tx",
                json!({ "apply": true, "ops": [op] }),
            );
            s.call(
                i * 2 + 1,
                "tca_code_map",
                json!({ "target": "a.txt", "mode": "read" }),
            );
        }
        for _ in 0..12 {
            let r = s.reply();
            let id = r["id"].as_u64().expect("id");
            assert_eq!(r["result"]["isError"], false, "{r}");
            if id % 2 == 1 {
                let text = r["result"]["content"][1]["text"].as_str().expect("text");
                assert!(text.contains(&format!("v{}", id / 2)), "call {id}: {text}");
            }
        }
    }

    #[test]
    fn closing_stdin_lets_short_calls_finish() {
        let mut s = Session::new("eof");
        s.call(7, "tca_code_map", json!({ "target": ".", "mode": "tree" }));
        drop(s.input.take());
        assert_eq!(s.reply()["id"], 7);
    }

    fn modern(id: u64, method: &str, mut params: Value) -> Value {
        params["_meta"] = json!({ META_VERSION: MODERN_PROTOCOL, META_CAPABILITIES: {} });
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
    }

    #[test]
    fn both_protocol_eras_get_the_same_work_in_their_own_shape() {
        let s = Session::new("eras");
        s.send(modern(1, "server/discover", json!({})));
        let r = s.reply();
        assert_eq!(r["result"]["supportedVersions"][0], MODERN_PROTOCOL);
        assert_eq!(r["result"]["_meta"][META_SERVER_INFO], server_info());

        s.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "initialize",
            "params": { "protocolVersion": "2025-11-25" } }));
        assert_eq!(s.reply()["result"]["protocolVersion"], "2025-11-25");

        for (i, (method, params)) in [
            ("tools/list", json!({})),
            ("resources/list", json!({})),
            ("prompts/list", json!({})),
            ("prompts/get", json!({ "name": "tca_system2_protocol" })),
            (
                "resources/read",
                json!({ "uri": "tca://workspaces/registry" }),
            ),
            (
                "tools/call",
                json!({ "name": "tca_code_map", "arguments": {
                "ws": s.root.join("repo"), "target": ".", "mode": "tree" } }),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let i = i as u64;
            s.send(json!({ "jsonrpc": "2.0", "id": i, "method": method, "params": params }));
            let old = s.reply();
            s.send(modern(i, method, params));
            let mut new = s.reply();
            let result = new["result"].as_object_mut().expect("result");
            assert_eq!(
                result.remove("resultType"),
                Some(json!("complete")),
                "{method}"
            );
            assert!(result.remove("_meta").is_some());
            let cached = result.remove("ttlMs").is_some() && result.remove("cacheScope").is_some();
            assert_eq!(
                cached,
                method.ends_with("/list") || method == "resources/read",
                "{method}"
            );
            assert!(old["result"].is_object());
            if method != "tools/call" && method != "resources/read" {
                assert_eq!(old, new, "{method}");
            }
        }

        let mut wrong = modern(1, "tools/list", json!({}));
        wrong["params"]["_meta"][META_VERSION] = json!("1900-01-01");
        s.send(wrong);
        let r = s.reply();
        assert_eq!(r["error"]["code"], -32022);
        assert_eq!(r["error"]["data"]["requested"], "1900-01-01");
        s.send(json!({ "jsonrpc": "2.0", "id": 1, "method": "server/discover" }));
        assert_eq!(s.reply()["error"]["code"], -32602);
        s.send(modern(1, "tools/call", json!({ "name": "nope" })));
        assert_eq!(s.reply()["error"]["code"], -32602);
    }

    #[test]
    fn vision_bridge_is_read_whole_and_its_thumbnail_in_one_call() {
        let dir = std::env::temp_dir().join(format!("tca_vision_bridge_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let captures = dir.join("captures");
        // A picture hard to compress, as a capture would send it.
        let mut seed = 7u32;
        let noise = image::RgbaImage::from_fn(1280, 720, |_, _| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let [r, g, b, _] = seed.to_be_bytes();
            image::Rgba([r, g, b, 255])
        });
        let (data, _) =
            exo_desktop::capture::encode_fast_inline_jpeg(&noise, 1280, 80).expect("jpeg");
        assert!(data.len() > 100_000);

        let (view, thumb) = write_vision_bridge(&captures, &data, "image/jpeg").expect("bridge");
        let thumb = thumb.expect("thumbnail");
        assert!(view.ends_with("latest_view.b64.txt"));
        assert!(thumb.ends_with("latest_view_thumb.b64.txt"));
        for path in [&view, &thumb] {
            let text = std::fs::read_to_string(path).expect("text");
            assert!(text.starts_with("DATA:image/jpeg:\n"));
            assert!(text.lines().all(|l| l.len() <= 180));
        }
        let text = std::fs::read_to_string(&view).expect("view");
        let joined: String = text.lines().skip(1).collect();
        assert_eq!(joined, data);

        // The reader that models use gives the thumbnail whole, at once.
        let small = std::fs::read_to_string(&thumb).expect("thumb");
        assert!(small.len() <= 12 * 1024, "{}", small.len());
        let spec = exo_code::read::ReadSpec {
            target: thumb.clone(),
            ..Default::default()
        };
        let (read, failed) = exo_code::read::read_many(&dir, None, &[spec]);
        assert_eq!(failed, 0);
        for line in small.lines() {
            assert!(read.contains(line), "a line is missing");
        }

        // Something that is not a picture leaves no thumbnail of the last one.
        let (again, none) = write_vision_bridge(&captures, "AAAA", "image/png").expect("bridge");
        assert_eq!((again, none), (view.clone(), None));
        assert!(!std::path::Path::new(&thumb).exists());
        let text = std::fs::read_to_string(&view).expect("view");
        assert_eq!(text, "DATA:image/png:\nAAAA\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
