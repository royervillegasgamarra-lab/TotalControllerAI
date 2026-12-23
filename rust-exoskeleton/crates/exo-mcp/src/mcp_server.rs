use std::io::{self, BufRead, BufReader, Write};

use exo_core::config::ControlPaths;
use exo_core::governance::{
    DEFAULT_LLM_BUDGET_BYTES, EXTENDED_LLM_BUDGET_BYTES, enforce_json_budget,
};
use exo_core::trajectories::record_mcp_trajectory_and_reflect;
use serde_json::{Value, json};

use crate::catalog::{build_tool_catalog, system2_cognitive_prompt};
use crate::handle_mcp_tool_call;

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

/// Processes a single JSON-RPC 2.0 request/notification message.
/// Returns `None` for notifications (no `id` field), per JSON-RPC 2.0 & MCP specification.
pub fn process_mcp_message(paths: &ControlPaths, msg: &Value) -> Option<Value> {
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    // JSON-RPC notifications do not carry an `id` and MUST NOT produce a reply
    let id = msg.get("id").cloned()?;

    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    match method {
        "initialize" => {
            // Keep Neural Orb v3.2 hidden on connect; manifest only when real work starts
            exo_desktop::overlay::orb_play_cue(exo_desktop::overlay::HoloCue::Connect);
            let client_ver = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or("2024-11-05");
            let negotiated = match client_ver {
                "2025-11-25" => "2025-11-25",
                "2025-06-18" => "2025-06-18",
                "2025-03-26" => "2025-03-26",
                _ => "2024-11-05",
            };
            Some(rpc_ok(
                id,
                json!({
                    "protocolVersion": negotiated,
                    "capabilities": {
                        "tools": { "listChanged": false },
                        "resources": { "subscribe": false, "listChanged": false },
                        "prompts": { "listChanged": false }
                    },
                    "serverInfo": {
                        "name": exo_core::ENGINE_NAME,
                        "version": exo_core::ENGINE_VERSION,
                    },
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
                name,
                "tca_code_map"
                    | "tca_code_verify"
                    | "tca_batch"
                    | "tca_solve"
                    | "exo_code_map"
                    | "exo_code_verify"
                    | "exo_batch"
                    | "exo_solve"
            ) {
                EXTENDED_LLM_BUDGET_BYTES
            } else {
                DEFAULT_LLM_BUDGET_BYTES
            };

            let active_orb_state = if name.contains("code_") || name.contains("batch") {
                exo_desktop::overlay::OrbState::CodeAst
            } else if name.contains("screen_act") {
                exo_desktop::overlay::OrbState::DesktopAct
            } else if name.contains("browser") {
                exo_desktop::overlay::OrbState::BrowserCdp
            } else if name.contains("3d_studio") {
                exo_desktop::overlay::OrbState::Sculpt3D
            } else if name.contains("solve") {
                exo_desktop::overlay::OrbState::SelfEvolve
            } else {
                exo_desktop::overlay::OrbState::Thinking
            };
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
            let orb_guard = exo_desktop::overlay::orb_begin_work(active_orb_state, orb_anchor);
            let t_call = std::time::Instant::now();
            let call_res = handle_mcp_tool_call(paths, name, &args);
            let call_ms = t_call.elapsed().as_millis() as u64;

            // Phase 4 MCP Post-Call Middleware (< 0.5 ms): record into O(1) TrajectoryLedger
            // and run zero-LLM Deterministic Micro-Reflector (failure->recovery + macro compilation)
            let ws_label = args.get("ws").and_then(Value::as_str).unwrap_or("default");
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
                    };
                    (false, Some(kind.to_string()))
                }
            };
            let reflect = record_mcp_trajectory_and_reflect(
                paths,
                name,
                ws_label,
                target_hint,
                call_ms,
                is_ok,
                err_kind.clone(),
            );

            // Synchronize Neural Orb v3.3 completion / alert / evolution wave cleanly with outcome
            if matches!(
                err_kind.as_deref(),
                Some("ConstitutionalBlocked" | "PrivacyBlocked" | "IntegrityMismatch")
            ) {
                orb_guard.finish(exo_desktop::overlay::OrbState::Alert, false, 2_200);
            } else if !is_ok {
                orb_guard.finish(exo_desktop::overlay::OrbState::Alert, false, 950);
            } else if reflect.promoted_macro_id.is_some() || reflect.upserted_recovery_edge {
                orb_guard.finish(exo_desktop::overlay::OrbState::SelfEvolve, false, 1_800);
            } else {
                orb_guard.finish(exo_desktop::overlay::OrbState::Idle, call_ms >= 140, 520);
            }
            match call_res {
                Ok(mut val) => {
                    // Extract optional inline MCP image block before applying text JSON budget
                    let inline_img = val
                        .as_object_mut()
                        .and_then(|obj| obj.remove("__exoInlineImage"));
                    let bounded = enforce_json_budget(val, budget);
                    let text = serde_json::to_string(&bounded).unwrap_or_else(|_| "{}".to_string());
                    let mut content = vec![json!({ "type": "text", "text": text })];
                    if let Some(img_obj) = inline_img
                        && let (Some(data), Some(mime)) = (
                            img_obj.get("data").and_then(Value::as_str),
                            img_obj.get("mimeType").and_then(Value::as_str),
                        )
                    {
                        content.push(json!({
                            "type": "image",
                            "data": data,
                            "mimeType": mime,
                        }));
                    }
                    Some(rpc_ok(
                        id,
                        json!({
                            "content": content,
                            "isError": false,
                        }),
                    ))
                }
                Err(err) => {
                    let err_payload = json!({
                        "ok": false,
                        "tool": name,
                        "error": err.to_string(),
                    });
                    let text =
                        serde_json::to_string(&err_payload).unwrap_or_else(|_| err.to_string());
                    Some(rpc_ok(
                        id,
                        json!({
                            "content": [{ "type": "text", "text": text }],
                            "isError": true,
                        }),
                    ))
                }
            }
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

/// Runs the Zero-Tokio MCP JSON-RPC 2.0 `stdio` loop (< 4 MB RSS RAM, zero stdout log leaks).
pub fn run_stdio_server(paths: &ControlPaths) -> exo_core::Result<()> {
    // Guarantee panics only ever touch stderr, never polluting MCP stdout wire framing
    std::panic::set_hook(Box::new(|info| {
        let _ = writeln!(io::stderr(), "[totalcontrollerai panic] {info}");
    }));

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = stdout.lock();

    loop {
        match read_next_rpc_message(&mut reader) {
            Ok(Some((msg, framing))) => {
                let req_id = msg.get("id").cloned();
                let reply_opt = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    process_mcp_message(paths, &msg)
                })) {
                    Ok(opt) => opt,
                    Err(_) => {
                        let _ = writeln!(
                            io::stderr(),
                            "[totalcontrollerai] recovered from internal tool panic"
                        );
                        req_id.map(|id| {
                            rpc_err(
                                id,
                                -32603,
                                "Internal engine panic recovered safely; server remains online.",
                            )
                        })
                    }
                };
                if let Some(reply) = reply_opt {
                    write_rpc_response(&mut writer, &reply, framing)?;
                }
            }
            Ok(None) => {
                exo_desktop::overlay::orb_shutdown();
                let _ = exo_code::lsp::shutdown_all_lsp_sessions();
                break; // Clean EOF from MCP host
            }
            Err(err) => {
                let _ = writeln!(io::stderr(), "[totalcontrollerai rpc parse error] {err}");
                let parse_err = rpc_err(Value::Null, -32700, &format!("Parse error: {err}"));
                let _ = write_rpc_response(&mut writer, &parse_err, WireFraming::Ndjson);
            }
        }
    }
    Ok(())
}
