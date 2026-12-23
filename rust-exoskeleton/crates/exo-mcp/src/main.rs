mod catalog;
mod mcp_server;
#[cfg(test)]
mod regression_tests;

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::Instant;

use catalog::export_agent_schemas;
use exo_code::edit_tx::{
    FileEditOp, apply_transactional_edits, apply_transactional_edits_with_governance,
};
use exo_code::graph::{
    RepoHub, analyze_impact_cached, build_pagerank_repomap_cached, invalidate_ram_graph_cache,
    localize_code_ego_graph,
};
use exo_code::lsp::{LspQueryOptions, query_symbolic_lsp};
use exo_code::oracles::run_governed_command;
use exo_code::parser::{list_directory_tree, map_target, read_file_lines};
use exo_code::solve::{
    SelfEvolveOptions, SolveCandidate, SolveTournamentOptions, build_algebraic_blueprint,
    evolve_from_archive_and_mechanisms, ideate_innovation_lenses, run_evolutionary_tournament,
    run_self_evolution_loop,
};
use exo_code::studio3d::{Studio3dMode, Studio3dOptions, run_studio_3d};
use exo_code::tools::{code_ast_rewrite, code_search, query_codebase_memory};
use exo_code::verify::{VerifyOptions, VerifyProfile, run_verify_pipeline};
use exo_core::checkpoint::{
    create_checkpoint, list_checkpoints, load_checkpoint_manifest, restore_checkpoint,
    rollback_transaction,
};
use exo_core::config::{ControlPaths, ExternalToolInventory, discover_external_tools};
use exo_core::git_info::{RepoGitSnapshot, inspect_git_repo};
use exo_core::governance::{DEFAULT_LLM_BUDGET_BYTES, PolicyTier, enforce_json_budget};
use exo_core::memory::{
    GraphEdge, Lesson, add_lesson, compact_memory, list_lessons, load_graph, query_knowledge_graph,
    search_lessons, upsert_graph_knowledge,
};
use exo_core::policy::{authorize, canonical_tool_name};
use exo_core::privacy::check_path_privacy;
use exo_core::telemetry::{SixClockEvent, read_recent_telemetry, record_six_clock};
use exo_core::trajectories::{CompiledMacro, load_compiled_macros};
use exo_core::workspaces::{
    Workspace, list_workspaces, register_workspace, resolve_workspace, scan_for_projects,
};
use exo_desktop::actions::{DesktopAction, DesktopMode, dispatch_action_with_governance};
use exo_desktop::browser::{BrowserOptions, run_cdp_browser};
use exo_desktop::capture::{CaptureOptions, capture_screen_with_options, parse_roi_csv};
use exo_desktop::dpi_win32::{list_monitors, list_windows};
use exo_desktop::killswitch::KillSwitch;
use exo_desktop::ocr::observe_screen_ocr;
use exo_desktop::uia::inspect_window_uia;
use exo_system::{
    SystemHealth, find_processes, get_listening_ports, get_system_health,
    get_system_health_with_mode,
};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct OrientReport {
    engine: String,
    observe_ms: u64,
    system: SystemHealth,
    workspace: Workspace,
    git: RepoGitSnapshot,
    top_hubs: Vec<RepoHub>,
    core_lessons: Vec<Lesson>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    recovery_hints: Vec<GraphEdge>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    compiled_macros: Vec<CompiledMacro>,
    checkpoints_count: usize,
    external_tools: ExternalToolInventory,
}

fn parse_cli(args: &[String]) -> (Vec<String>, HashMap<String, String>) {
    let mut pos = Vec::new();
    let mut flags = HashMap::new();
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if let Some(key) = tok.strip_prefix("--") {
            let next = args.get(i + 1);
            match next {
                Some(val) if !val.starts_with("--") => {
                    flags.insert(key.to_string(), val.clone());
                    i += 2;
                }
                _ => {
                    flags.insert(key.to_string(), "true".to_string());
                    i += 1;
                }
            }
        } else {
            pos.push(tok.clone());
            i += 1;
        }
    }
    (pos, flags)
}

fn split_csv(val: Option<&String>) -> Vec<String> {
    val.map(|s| {
        s.split(',')
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToString::to_string)
            .collect()
    })
    .unwrap_or_default()
}

fn flag_bool(flags: &HashMap<String, String>, key: &str) -> bool {
    flags
        .get(key)
        .is_some_and(|v| v == "true" || v == "1" || v.eq_ignore_ascii_case("yes"))
}

fn json_str_vec(val: Option<&Value>) -> Vec<String> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_policy_tier_opt(raw: Option<&str>) -> Option<PolicyTier> {
    match raw.map(str::trim) {
        Some("read-only-clean-room" | "readonly" | "clean-room") => {
            Some(PolicyTier::ReadOnlyCleanRoom)
        }
        Some("autonomous-sandbox" | "sandbox") => Some(PolicyTier::AutonomousSandbox),
        Some("guarded-transactional" | "guarded") => Some(PolicyTier::GuardedTransactional),
        Some("unrestricted" | "full-autonomy") => Some(PolicyTier::Unrestricted),
        _ => None,
    }
}

fn parse_mcp_desktop_action(args: &Value) -> exo_core::Result<DesktopAction> {
    let act_name = args.get("action").and_then(Value::as_str).unwrap_or("");
    let normalized = args
        .get("normalized")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let button = args
        .get("button")
        .and_then(Value::as_str)
        .unwrap_or("left")
        .to_string();

    match act_name {
        "uia-pattern" => Ok(DesktopAction::UiaPattern {
            target_ref: args
                .get("targetRef")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            op: args
                .get("uiaOp")
                .and_then(Value::as_str)
                .unwrap_or("invoke")
                .to_string(),
            value: args
                .get("value")
                .and_then(Value::as_str)
                .map(ToString::to_string),
        }),
        "click-text" => Ok(DesktopAction::ClickText {
            text: args
                .get("value")
                .or_else(|| args.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            window_title: args
                .get("title")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            button,
            double_click: args
                .get("doubleClick")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }),
        "wait-text" => Ok(DesktopAction::WaitText {
            text: args
                .get("value")
                .or_else(|| args.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            window_title: args
                .get("title")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            max_wait_ms: args.get("waitMs").and_then(Value::as_u64).unwrap_or(4_000),
        }),
        "click-ref" => Ok(DesktopAction::ClickRef {
            target_ref: args
                .get("targetRef")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            button,
            double_click: args
                .get("doubleClick")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }),
        "highlight" => Ok(DesktopAction::Highlight {
            x: args.get("x").and_then(Value::as_i64).unwrap_or(0) as i32,
            y: args.get("y").and_then(Value::as_i64).unwrap_or(0) as i32,
            w: args.get("w").and_then(Value::as_i64).unwrap_or(64) as i32,
            h: args.get("h").and_then(Value::as_i64).unwrap_or(64) as i32,
            duration_ms: args
                .get("durationMs")
                .and_then(Value::as_u64)
                .unwrap_or(900),
            normalized,
        }),
        "focus" => Ok(DesktopAction::Focus {
            title: args
                .get("value")
                .or_else(|| args.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        }),
        "open" => Ok(DesktopAction::Open {
            target: args
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        }),
        "click" => {
            let x = args
                .get("x")
                .and_then(Value::as_i64)
                .ok_or_else(|| exo_core::ExoError::InvalidInput("Missing x".to_string()))?
                as i32;
            let y = args
                .get("y")
                .and_then(Value::as_i64)
                .ok_or_else(|| exo_core::ExoError::InvalidInput("Missing y".to_string()))?
                as i32;
            Ok(DesktopAction::Click {
                x,
                y,
                button,
                normalized,
            })
        }
        "double-click" => {
            let x = args
                .get("x")
                .and_then(Value::as_i64)
                .ok_or_else(|| exo_core::ExoError::InvalidInput("Missing x".to_string()))?
                as i32;
            let y = args
                .get("y")
                .and_then(Value::as_i64)
                .ok_or_else(|| exo_core::ExoError::InvalidInput("Missing y".to_string()))?
                as i32;
            Ok(DesktopAction::DoubleClick {
                x,
                y,
                button,
                normalized,
            })
        }
        "scroll" => Ok(DesktopAction::Scroll {
            x: args.get("x").and_then(Value::as_i64).map(|v| v as i32),
            y: args.get("y").and_then(Value::as_i64).map(|v| v as i32),
            dx: args.get("dx").and_then(Value::as_i64).unwrap_or(0) as i32,
            dy: args.get("dy").and_then(Value::as_i64).unwrap_or(-3) as i32,
            normalized,
        }),
        "drag" => {
            let from_x = args
                .get("fromX")
                .and_then(Value::as_i64)
                .ok_or_else(|| exo_core::ExoError::InvalidInput("Missing fromX".to_string()))?
                as i32;
            let from_y = args
                .get("fromY")
                .and_then(Value::as_i64)
                .ok_or_else(|| exo_core::ExoError::InvalidInput("Missing fromY".to_string()))?
                as i32;
            let to_x = args
                .get("toX")
                .and_then(Value::as_i64)
                .ok_or_else(|| exo_core::ExoError::InvalidInput("Missing toX".to_string()))?
                as i32;
            let to_y = args
                .get("toY")
                .and_then(Value::as_i64)
                .ok_or_else(|| exo_core::ExoError::InvalidInput("Missing toY".to_string()))?
                as i32;
            let duration_ms = args
                .get("durationMs")
                .and_then(Value::as_u64)
                .unwrap_or(240);
            Ok(DesktopAction::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
                button,
                normalized,
                duration_ms,
            })
        }
        "wait" => Ok(DesktopAction::Wait {
            ms: args.get("waitMs").and_then(Value::as_u64).unwrap_or(250),
        }),
        "wait-change" => Ok(DesktopAction::WaitChange {
            max_wait_ms: args.get("waitMs").and_then(Value::as_u64).unwrap_or(2_500),
            settle_ms: args.get("settleMs").and_then(Value::as_u64).unwrap_or(120),
        }),
        "sequence" => {
            let raw_steps = args.get("steps").and_then(Value::as_array).ok_or_else(|| {
                exo_core::ExoError::InvalidInput(
                    "action='sequence' requires a 'steps' array".to_string(),
                )
            })?;
            let mut steps = Vec::with_capacity(raw_steps.len());
            for item in raw_steps {
                steps.push(parse_mcp_desktop_action(item)?);
            }
            Ok(DesktopAction::Sequence { steps })
        }
        "type" => Ok(DesktopAction::TypeText {
            text: args
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        }),
        "hotkey" => Ok(DesktopAction::Hotkey {
            keys: args
                .get("keys")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        }),
        "clipboard-read" => Ok(DesktopAction::ClipboardRead),
        "clipboard-write" => Ok(DesktopAction::ClipboardWrite {
            text: args
                .get("value")
                .or_else(|| args.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        }),
        "paste-text" => Ok(DesktopAction::PasteText {
            text: args
                .get("value")
                .or_else(|| args.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        }),
        "window-manage" => Ok(DesktopAction::WindowManage {
            title: args
                .get("title")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            op: args
                .get("windowOp")
                .or_else(|| args.get("value"))
                .and_then(Value::as_str)
                .unwrap_or("restore")
                .to_string(),
            x: args.get("x").and_then(Value::as_i64).map(|v| v as i32),
            y: args.get("y").and_then(Value::as_i64).map(|v| v as i32),
            w: args.get("w").and_then(Value::as_i64).map(|v| v as i32),
            h: args.get("h").and_then(Value::as_i64).map(|v| v as i32),
            normalized,
        }),
        "sweep-capture" => Ok(DesktopAction::SweepCapture {
            x: args.get("x").and_then(Value::as_i64).map(|v| v as i32),
            y: args.get("y").and_then(Value::as_i64).map(|v| v as i32),
            button: args
                .get("button")
                .and_then(Value::as_str)
                .unwrap_or("middle")
                .to_string(),
            sweep_dx: args.get("sweepDx").and_then(Value::as_i64).unwrap_or(160) as i32,
            sweep_dy: args.get("sweepDy").and_then(Value::as_i64).unwrap_or(0) as i32,
            views: args
                .get("views")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
                .unwrap_or(4),
            settle_ms: args.get("settleMs").and_then(Value::as_u64).unwrap_or(110),
            normalized,
            window_title: args
                .get("title")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            max_width: args
                .get("maxWidth")
                .and_then(Value::as_u64)
                .map(|v| v as u32)
                .unwrap_or(768),
        }),
        other => Err(exo_core::ExoError::InvalidInput(format!(
            "Unsupported tca_screen_act action '{other}'"
        ))),
    }
}

fn run_orient(paths: &ControlPaths, ws_arg: Option<&str>) -> exo_core::Result<Value> {
    let started = Instant::now();
    let workspace = resolve_workspace(paths, ws_arg)?;
    // Fast RAM + disk probe (~2 ms) without enumerating all Windows processes
    let system = get_system_health_with_mode(false);
    exo_desktop::overlay::orb_set_ram_pct(system.used_ram_pct.round().clamp(0.0, 100.0) as u8);
    let repo_path = Path::new(&workspace.path);
    let git = inspect_git_repo(repo_path, workspace.invariants.as_ref());
    let top_hubs =
        if repo_path.is_dir() && workspace.kind != "files" && workspace.kind != "user-home" {
            build_pagerank_repomap_cached(repo_path, "", 5, Some(&paths.ast_cache_dir)).top_hubs
        } else {
            Vec::new()
        };
    let core_lessons = list_lessons(paths, Some(&workspace.id))?;
    let recovery_hints: Vec<GraphEdge> = load_graph(paths)
        .map(|g| {
            g.edges
                .into_iter()
                .rev()
                .filter(|e| e.relation.eq_ignore_ascii_case("recovered_by"))
                .take(5)
                .collect()
        })
        .unwrap_or_default();
    let compiled_macros: Vec<CompiledMacro> = load_compiled_macros(paths)
        .map(|m| m.into_iter().take(5).collect())
        .unwrap_or_default();
    let checkpoints_count = list_checkpoints(paths)?.len();
    let external_tools = discover_external_tools();
    let observe_ms = started.elapsed().as_millis() as u64;

    let mut ev = SixClockEvent::now("tca_orient");
    ev.observe_ms = Some(observe_ms);
    ev.detail = Some(json!({
        "workspace": workspace.id,
        "policyTier": workspace.policy_tier,
        "freeRamMb": system.free_ram_mb,
        "ramPressure": system.ram_pressure,
        "hubs": top_hubs.len(),
    }));
    record_six_clock(paths, &ev);

    let raw_report = serde_json::to_value(OrientReport {
        engine: exo_core::engine_banner(),
        observe_ms,
        system,
        workspace,
        git,
        top_hubs,
        core_lessons,
        recovery_hints,
        compiled_macros,
        checkpoints_count,
        external_tools,
    })?;
    Ok(enforce_json_budget(raw_report, DEFAULT_LLM_BUDGET_BYTES))
}

/// Executes the `tca_batch` single-turn closed loop (`edit_tx` -> `verify` -> `rollback_on_fail`).
fn run_batch_pipeline(
    paths: &ControlPaths,
    workspace: &Workspace,
    label: &str,
    ops: &[FileEditOp],
    auto_tests: bool,
    skip_tsc: bool,
    rollback_on_verify_fail: bool,
) -> exo_core::Result<Value> {
    let t0 = Instant::now();
    let edit_report = apply_transactional_edits(paths, workspace, label, ops, false)?;
    let touched_files: Vec<String> = edit_report.edits.iter().map(|e| e.path.clone()).collect();
    let cp_id = edit_report.checkpoint_id.clone();

    let verify_opts = VerifyOptions {
        files: touched_files,
        tests: Vec::new(),
        auto_tests,
        fix: false,
        readiness: false,
        skip_format: false,
        skip_lint: false,
        skip_arch: false,
        skip_tsc,
        ast_cache_dir: Some(paths.ast_cache_dir.clone()),
        control_paths: Some(paths.clone()),
        ..VerifyOptions::default()
    };
    let verify_report = run_verify_pipeline(workspace, &verify_opts);

    let mut rolled_back = false;
    let mut rollback_error = None;
    if !verify_report.ok && rollback_on_verify_fail {
        let undone = match cp_id {
            Some(ref id) => rollback_transaction(paths, id).map(|_| ()),
            None => Err(exo_core::ExoError::NotFound(
                "the edit reported no checkpoint".to_string(),
            )),
        };
        invalidate_ram_graph_cache(Path::new(&workspace.path));
        match undone {
            Ok(()) => rolled_back = true,
            Err(err) => rollback_error = Some(err.to_string()),
        }
    }

    let total_ms = t0.elapsed().as_millis() as u64;
    let mut ev = SixClockEvent::now("tca_batch");
    ev.dispatch_ms = Some(total_ms.saturating_sub(verify_report.total_ms));
    ev.feedback_ms = Some(verify_report.total_ms);
    ev.detail = Some(json!({
        "ok": verify_report.ok,
        "rolledBack": rolled_back,
        "workspace": workspace.id,
    }));
    record_six_clock(paths, &ev);

    let mut out = json!({
        "ok": verify_report.ok,
        "rolledBack": rolled_back,
        "totalMs": total_ms,
        "edit": edit_report,
        "verify": verify_report,
    });
    if let Some(err) = rollback_error {
        out["rollbackError"] = json!(err);
    }
    Ok(out)
}

/// Restores a checkpoint unless its workspace is governed as read-only.
fn restore_checkpoint_governed(paths: &ControlPaths, id: &str) -> exo_core::Result<Value> {
    let manifest = load_checkpoint_manifest(paths, id)?;
    let ws = resolve_workspace(paths, Some(&manifest.base_dir))?;
    ws.policy_tier
        .ensure_mutable(&ws.id, "tca_checkpoint(restore)", false)?;
    Ok(serde_json::to_value(restore_checkpoint(paths, id)?)?)
}

/// Unified MCP `tools/call` handler supporting all 14 v3 tools + v2 aliases (`exo_sys_inspect`, `exo_memory`).
pub(crate) fn handle_mcp_tool_call(
    paths: &ControlPaths,
    tool_name: &str,
    args: &Value,
) -> exo_core::Result<Value> {
    let ws_arg = args.get("ws").and_then(Value::as_str);

    let canonical_tool = canonical_tool_name(tool_name);
    authorize(paths.read_only, &canonical_tool, args)?;
    match canonical_tool.as_str() {
        "tca_orient" => run_orient(paths, ws_arg),

        "tca_code_localize" => {
            let ws = resolve_workspace(paths, ws_arg)?;
            let query = args.get("query").and_then(Value::as_str).unwrap_or("");
            let hops = args
                .get("hops")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
                .unwrap_or(2);
            let t0 = Instant::now();
            let res = localize_code_ego_graph(
                Path::new(&ws.path),
                query,
                hops,
                Some(&paths.ast_cache_dir),
            )?;
            let ms = t0.elapsed().as_millis() as u64;
            let mut ev = SixClockEvent::now("tca_code_localize");
            ev.observe_ms = Some(ms);
            record_six_clock(paths, &ev);
            Ok(json!({ "observeMs": ms, "result": res }))
        }

        "tca_code_map" => {
            let ws = resolve_workspace(paths, ws_arg)?;
            let target = args.get("target").and_then(Value::as_str).unwrap_or(".");
            let mode = args
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("skeleton");
            let t0 = Instant::now();
            let repo = Path::new(&ws.path);
            let res_val = match mode {
                "read" => {
                    let start_line = args
                        .get("startLine")
                        .and_then(Value::as_u64)
                        .map(|v| v as usize)
                        .unwrap_or(1);
                    let end_line = args
                        .get("endLine")
                        .and_then(Value::as_u64)
                        .map(|v| v as usize)
                        .unwrap_or(0);
                    serde_json::to_value(read_file_lines(repo, target, start_line, end_line)?)?
                }
                "tree" => {
                    let depth = args
                        .get("depth")
                        .and_then(Value::as_u64)
                        .map(|v| v as usize)
                        .unwrap_or(2);
                    let limit = args
                        .get("limit")
                        .and_then(Value::as_u64)
                        .map(|v| v as usize)
                        .unwrap_or(100);
                    serde_json::to_value(list_directory_tree(repo, target, depth, limit)?)?
                }
                _ => serde_json::to_value(map_target(repo, target)?)?,
            };
            let ms = t0.elapsed().as_millis() as u64;
            let mut ev = SixClockEvent::now("tca_code_map");
            ev.observe_ms = Some(ms);
            record_six_clock(paths, &ev);
            Ok(json!({ "observeMs": ms, "mode": mode, "result": res_val }))
        }

        "tca_code_impact" | "exo_code_repomap" => {
            let ws = resolve_workspace(paths, ws_arg)?;
            let mode = if tool_name == "exo_code_repomap" {
                "repomap"
            } else {
                args.get("mode").and_then(Value::as_str).unwrap_or("impact")
            };
            let query = args.get("query").and_then(Value::as_str).unwrap_or("");
            let t0 = Instant::now();
            if mode == "repomap" {
                let top_n = args
                    .get("topN")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize)
                    .unwrap_or(20);
                let res = build_pagerank_repomap_cached(
                    Path::new(&ws.path),
                    query,
                    top_n,
                    Some(&paths.ast_cache_dir),
                );
                let ms = t0.elapsed().as_millis() as u64;
                let mut ev = SixClockEvent::now("exo_code_repomap");
                ev.observe_ms = Some(ms);
                record_six_clock(paths, &ev);
                Ok(json!({ "observeMs": ms, "result": res }))
            } else {
                let res =
                    analyze_impact_cached(Path::new(&ws.path), query, Some(&paths.ast_cache_dir))?;
                let ms = t0.elapsed().as_millis() as u64;
                let mut ev = SixClockEvent::now("tca_code_impact");
                ev.observe_ms = Some(ms);
                record_six_clock(paths, &ev);
                Ok(json!({ "observeMs": ms, "result": res }))
            }
        }

        "tca_code_search" => {
            let ws = resolve_workspace(paths, ws_arg)?;
            let pattern = args.get("pattern").and_then(Value::as_str).unwrap_or("");
            let sub = args.get("subPath").and_then(Value::as_str);
            let glob = args.get("glob").and_then(Value::as_str);
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
                .unwrap_or(40);
            let t0 = Instant::now();
            let res = code_search(Path::new(&ws.path), pattern, sub, glob, limit)?;
            let ms = t0.elapsed().as_millis() as u64;
            let mut ev = SixClockEvent::now("tca_code_search");
            ev.observe_ms = Some(ms);
            record_six_clock(paths, &ev);
            Ok(json!({ "observeMs": ms, "result": res }))
        }

        "tca_code_cbm_query" => {
            let ws = resolve_workspace(paths, ws_arg)?;
            let cbm_tool = args.get("tool").and_then(Value::as_str).unwrap_or("");
            let cbm_args = args.get("args");
            let t0 = Instant::now();
            let res = query_codebase_memory(&ws, cbm_tool, cbm_args)?;
            let ms = t0.elapsed().as_millis() as u64;
            let mut ev = SixClockEvent::now("tca_code_cbm_query");
            ev.observe_ms = Some(ms);
            record_six_clock(paths, &ev);
            Ok(json!({ "observeMs": ms, "result": res }))
        }

        "tca_code_edit_tx" => {
            let ws = resolve_workspace(paths, ws_arg)?;
            let ops_val = args.get("ops").cloned().ok_or_else(|| {
                exo_core::ExoError::InvalidInput("Missing 'ops' array".to_string())
            })?;
            let ops: Vec<FileEditOp> = serde_json::from_value(ops_val)?;
            let label = args
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("edit-tx");
            let apply = args.get("apply").and_then(Value::as_bool).unwrap_or(false);
            let intent_digest = args.get("intentDigest").and_then(Value::as_str);
            let t0 = Instant::now();
            let res = apply_transactional_edits_with_governance(
                paths,
                &ws,
                label,
                &ops,
                !apply,
                intent_digest,
                false,
            )?;
            let ms = t0.elapsed().as_millis() as u64;
            let mut ev = SixClockEvent::now("tca_code_edit_tx");
            ev.dispatch_ms = Some(ms);
            record_six_clock(paths, &ev);
            Ok(json!({ "dispatchMs": ms, "result": res }))
        }

        "tca_code_ast_rewrite" => {
            let ws = resolve_workspace(paths, ws_arg)?;
            let pattern = args.get("pattern").and_then(Value::as_str).unwrap_or("");
            let rewrite = args.get("rewrite").and_then(Value::as_str);
            let lang = args.get("lang").and_then(Value::as_str);
            let sub = args.get("subPath").and_then(Value::as_str);
            let apply = args.get("apply").and_then(Value::as_bool).unwrap_or(false);
            let t0 = Instant::now();
            let res = code_ast_rewrite(paths, &ws, pattern, rewrite, lang, sub, !apply)?;
            let ms = t0.elapsed().as_millis() as u64;
            let mut ev = SixClockEvent::now("tca_code_ast_rewrite");
            ev.dispatch_ms = Some(ms);
            record_six_clock(paths, &ev);
            Ok(json!({ "dispatchMs": ms, "result": res }))
        }

        "tca_code_verify" => {
            let ws = resolve_workspace(paths, ws_arg)?;
            let profile = VerifyProfile::parse(args.get("profile").and_then(Value::as_str));
            let opts = VerifyOptions {
                profile,
                files: json_str_vec(args.get("files")),
                tests: json_str_vec(args.get("tests")),
                auto_tests: args
                    .get("autoTests")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                fix: args.get("fix").and_then(Value::as_bool).unwrap_or(false),
                readiness: args
                    .get("readiness")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                skip_format: args
                    .get("skipFormat")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                skip_lint: args
                    .get("skipLint")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                skip_arch: args
                    .get("skipArch")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                skip_tsc: args
                    .get("skipTsc")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                ast_cache_dir: Some(paths.ast_cache_dir.clone()),
                control_paths: Some(paths.clone()),
                seed: args.get("seed").and_then(Value::as_u64),
                target_expr: args
                    .get("targetExpr")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                iterations: args
                    .get("iterations")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize),
                max_mutants: args
                    .get("maxMutants")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize),
            };
            if opts.fix {
                ws.policy_tier
                    .ensure_mutable(&ws.id, "tca_code_verify(fix)", false)?;
            }
            let report = run_verify_pipeline(&ws, &opts);
            let mut ev = SixClockEvent::now("tca_code_verify");
            ev.feedback_ms = Some(report.total_ms);
            ev.detail = Some(json!({
                "ok": report.ok,
                "profile": report.profile,
                "workspace": report.workspace,
            }));
            record_six_clock(paths, &ev);
            Ok(serde_json::to_value(report)?)
        }

        "tca_batch" => {
            let ws = resolve_workspace(paths, ws_arg)?;
            let ops_val = args.get("ops").cloned().ok_or_else(|| {
                exo_core::ExoError::InvalidInput("Missing 'ops' array".to_string())
            })?;
            let ops: Vec<FileEditOp> = serde_json::from_value(ops_val)?;
            let label = args
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("batch-tx");
            let auto_tests = args
                .get("autoTests")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let skip_tsc = args
                .get("skipTsc")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let rollback = args
                .get("rollbackOnVerifyFail")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            run_batch_pipeline(paths, &ws, label, &ops, auto_tests, skip_tsc, rollback)
        }

        "tca_solve" => {
            let ws = resolve_workspace(paths, ws_arg)?;
            let mode = args
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("tournament");
            if mode.eq_ignore_ascii_case("ideate") {
                let query = args.get("query").and_then(Value::as_str).unwrap_or("");
                let t0 = Instant::now();
                let rep = ideate_innovation_lenses(paths, &ws, query)?;
                let ms = t0.elapsed().as_millis() as u64;
                let mut ev = SixClockEvent::now("tca_solve.ideate");
                ev.observe_ms = Some(ms);
                record_six_clock(paths, &ev);
                return Ok(json!({ "observeMs": ms, "result": rep }));
            }
            if mode.eq_ignore_ascii_case("blueprint") {
                let query = args.get("query").and_then(Value::as_str).unwrap_or("");
                let goal = args.get("goal").and_then(Value::as_str);
                let states = json_str_vec(args.get("states"));
                let invariants = json_str_vec(args.get("invariants"));
                let t0 = Instant::now();
                let rep = build_algebraic_blueprint(paths, &ws, query, goal, &states, &invariants)?;
                let ms = t0.elapsed().as_millis() as u64;
                let mut ev = SixClockEvent::now("tca_solve.blueprint");
                ev.observe_ms = Some(ms);
                record_six_clock(paths, &ev);
                return Ok(json!({ "observeMs": ms, "result": rep }));
            }
            if mode.eq_ignore_ascii_case("evolve") {
                let query = args.get("query").and_then(Value::as_str);
                let goal = args.get("goal").and_then(Value::as_str);
                let t0 = Instant::now();
                let rep = evolve_from_archive_and_mechanisms(paths, &ws, query, goal)?;
                let ms = t0.elapsed().as_millis() as u64;
                let mut ev = SixClockEvent::now("tca_solve.evolve");
                ev.observe_ms = Some(ms);
                record_six_clock(paths, &ev);
                return Ok(json!({ "observeMs": ms, "result": rep }));
            }
            if mode.eq_ignore_ascii_case("self-evolve") {
                let goal = args
                    .get("goal")
                    .and_then(Value::as_str)
                    .unwrap_or("Trace-driven self-evolution cycle")
                    .to_string();
                let candidates: Vec<SolveCandidate> = match args.get("candidates").cloned() {
                    Some(v) => serde_json::from_value(v)?,
                    None => Vec::new(),
                };
                let evaluator_files = json_str_vec(args.get("evaluatorFiles"));
                let run_outcome_tests = args
                    .get("runOutcomeTests")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let apply_winner = args
                    .get("applyWinner")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let t0 = Instant::now();
                let rep = run_self_evolution_loop(
                    paths,
                    &ws,
                    &SelfEvolveOptions {
                        goal,
                        candidates,
                        evaluator_files,
                        run_outcome_tests,
                        apply_winner,
                        operator_override: false,
                    },
                )?;
                let ms = t0.elapsed().as_millis() as u64;
                let mut ev = SixClockEvent::now("tca_solve.self-evolve");
                ev.feedback_ms = Some(ms);
                ev.detail = Some(json!({
                    "evaluated": rep.candidates_evaluated,
                    "promoted": rep.promoted_id,
                    "evaluatorIntact": rep.evaluator_integrity_verified,
                }));
                record_six_clock(paths, &ev);
                return Ok(serde_json::to_value(rep)?);
            }

            let goal = args
                .get("goal")
                .and_then(Value::as_str)
                .unwrap_or("Evolutionary multi-hypothesis optimization")
                .to_string();
            let cands_val = args.get("candidates").cloned().ok_or_else(|| {
                exo_core::ExoError::InvalidInput(
                    "tca_solve(mode='tournament') requires 'candidates' array".to_string(),
                )
            })?;
            let candidates: Vec<SolveCandidate> = serde_json::from_value(cands_val)?;
            let apply_winner = args
                .get("applyWinner")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let auto_tests = args
                .get("autoTests")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let skip_tsc = args
                .get("skipTsc")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let falsify_expr = args
                .get("falsifyExpr")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let bench_expr = args
                .get("benchExpr")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let mutate_winner = args
                .get("mutateWinner")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let rep = run_evolutionary_tournament(
                paths,
                &ws,
                &SolveTournamentOptions {
                    goal,
                    candidates,
                    apply_winner,
                    auto_tests,
                    skip_tsc,
                    operator_override: false,
                    falsify_expr,
                    bench_expr,
                    mutate_winner,
                },
            )?;
            let mut ev = SixClockEvent::now("tca_solve.tournament");
            ev.feedback_ms = Some(rep.total_ms);
            ev.detail = Some(json!({
                "evaluated": rep.candidates_evaluated,
                "passing": rep.passing_candidates,
                "winner": rep.winner_id,
                "applied": rep.applied,
                "promoted": rep.promoted_to_mechanisms,
            }));
            record_six_clock(paths, &ev);
            Ok(serde_json::to_value(rep)?)
        }

        "tca_checkpoint" => {
            let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
            match action {
                "create" => {
                    let ws = resolve_workspace(paths, ws_arg)?;
                    let label = args.get("label").and_then(Value::as_str).unwrap_or("snap");
                    let files = json_str_vec(args.get("files"));
                    Ok(serde_json::to_value(create_checkpoint(
                        paths,
                        Path::new(&ws.path),
                        label,
                        &files,
                    )?)?)
                }
                "list" => Ok(serde_json::to_value(list_checkpoints(paths)?)?),
                "restore" => {
                    let id = args.get("id").and_then(Value::as_str).unwrap_or("");
                    restore_checkpoint_governed(paths, id)
                }
                other => Err(exo_core::ExoError::InvalidInput(format!(
                    "Invalid checkpoint action '{other}'"
                ))),
            }
        }

        "tca_screen_observe" => {
            let op = args.get("op").and_then(Value::as_str).unwrap_or("uia");
            let title = args.get("title").and_then(Value::as_str);
            match op {
                "windows" => {
                    let t0 = Instant::now();
                    let wins = list_windows();
                    let ms = t0.elapsed().as_millis() as u64;
                    Ok(json!({ "observeMs": ms, "count": wins.len(), "windows": wins }))
                }
                "monitors" => {
                    let t0 = Instant::now();
                    let mons = list_monitors();
                    let ms = t0.elapsed().as_millis() as u64;
                    Ok(json!({ "observeMs": ms, "count": mons.len(), "monitors": mons }))
                }
                "capture" => {
                    let monitor = args
                        .get("monitor")
                        .and_then(Value::as_u64)
                        .map(|v| v as usize);
                    let roi = match args.get("roi").and_then(Value::as_str) {
                        Some(r) if !r.trim().is_empty() => Some(parse_roi_csv(r)?),
                        _ => None,
                    };
                    let annotate_som = args
                        .get("annotateSom")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let prev_hash = args.get("prevHash").and_then(Value::as_str);
                    let inline_image = args
                        .get("inlineImage")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    let format_str = args.get("format").and_then(Value::as_str).unwrap_or("png");
                    let fast_jpeg = format_str.eq_ignore_ascii_case("jpeg")
                        || format_str.eq_ignore_ascii_case("jpg");
                    let default_w = if fast_jpeg { 768 } else { 1024 };
                    let max_width = args
                        .get("maxWidth")
                        .and_then(Value::as_u64)
                        .map(|v| v as u32)
                        .unwrap_or(default_w);
                    let rep = capture_screen_with_options(
                        paths,
                        &CaptureOptions {
                            window_title: title,
                            monitor,
                            custom_path: None,
                            prev_hash,
                            roi,
                            annotate_som,
                            inline_image,
                            max_width,
                            fast_jpeg,
                        },
                    )?;
                    let mut ev = SixClockEvent::now("tca_screen_observe.capture");
                    ev.observe_ms = Some(rep.observe_ms);
                    record_six_clock(paths, &ev);
                    let mut out = serde_json::to_value(&rep)?;
                    if let (Some(b64), Some(mime)) = (&rep.inline_base64, rep.inline_mime_type)
                        && let Some(obj) = out.as_object_mut()
                    {
                        obj.insert(
                            "__exoInlineImage".to_string(),
                            json!({ "data": b64, "mimeType": mime }),
                        );
                    }
                    Ok(out)
                }
                "ocr" => {
                    let limit = args
                        .get("limit")
                        .and_then(Value::as_u64)
                        .map(|v| v as usize)
                        .unwrap_or(80);
                    let rep = observe_screen_ocr(title, limit)?;
                    let mut ev = SixClockEvent::now("tca_screen_observe.ocr");
                    ev.observe_ms = Some(rep.observe_ms);
                    record_six_clock(paths, &ev);
                    Ok(serde_json::to_value(rep)?)
                }
                _ => {
                    let limit = args
                        .get("limit")
                        .and_then(Value::as_u64)
                        .map(|v| v as usize)
                        .unwrap_or(45);
                    let rep = inspect_window_uia(title, limit)?;
                    let mut ev = SixClockEvent::now("tca_screen_observe.uia");
                    ev.observe_ms = Some(rep.observe_ms);
                    record_six_clock(paths, &ev);
                    Ok(serde_json::to_value(rep)?)
                }
            }
        }

        "tca_screen_act" => {
            let mode = DesktopMode::parse(args.get("mode").and_then(Value::as_str))?;
            let desktop_action = parse_mcp_desktop_action(args)?;
            let ks = if mode == DesktopMode::Drive {
                KillSwitch::spawn_esc_listener()
            } else {
                KillSwitch::new_inactive()
            };
            let expected_digest = args.get("intentDigest").and_then(Value::as_str);
            let measure_resp = args
                .get("measureResponse")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let rep = dispatch_action_with_governance(
                mode,
                desktop_action,
                &ks,
                expected_digest,
                measure_resp,
            )?;
            let mut ev = SixClockEvent::now("tca_screen_act");
            ev.dispatch_ms = Some(rep.dispatch_ms);
            ev.app_response_ms = rep.app_response_ms;
            record_six_clock(paths, &ev);

            let mut out = serde_json::to_value(&rep)?;
            if let (Some(b64), Some(mime)) = (&rep.inline_base64, rep.inline_mime_type)
                && let Some(obj) = out.as_object_mut()
            {
                obj.insert(
                    "__exoInlineImage".to_string(),
                    json!({ "data": b64, "mimeType": mime }),
                );
            }
            let observe_after = args
                .get("observeAfter")
                .and_then(Value::as_str)
                .unwrap_or("none");
            let after_fast_jpeg = args
                .get("format")
                .and_then(Value::as_str)
                .is_some_and(|f| f.eq_ignore_ascii_case("jpeg") || f.eq_ignore_ascii_case("jpg"));
            if rep.executed && observe_after.eq_ignore_ascii_case("uia") {
                if let Ok(uia_rep) = inspect_window_uia(None, 35)
                    && let Some(obj) = out.as_object_mut()
                {
                    obj.insert("afterUia".to_string(), serde_json::to_value(uia_rep)?);
                }
            } else if rep.executed
                && observe_after.eq_ignore_ascii_case("capture")
                && let Ok(cap_rep) = capture_screen_with_options(
                    paths,
                    &CaptureOptions {
                        window_title: None,
                        monitor: None,
                        custom_path: None,
                        prev_hash: None,
                        roi: None,
                        annotate_som: true,
                        inline_image: true,
                        max_width: if after_fast_jpeg { 768 } else { 1024 },
                        fast_jpeg: after_fast_jpeg,
                    },
                )
                && let Some(obj) = out.as_object_mut()
            {
                if let (Some(b64), Some(mime)) = (&cap_rep.inline_base64, cap_rep.inline_mime_type)
                {
                    obj.insert(
                        "__exoInlineImage".to_string(),
                        json!({ "data": b64, "mimeType": mime }),
                    );
                }
                obj.insert("afterCapture".to_string(), serde_json::to_value(cap_rep)?);
            }
            Ok(out)
        }

        "tca_sys_and_memory" | "exo_sys_inspect" | "exo_memory" => {
            let default_domain = if tool_name == "exo_memory" {
                "memory-list"
            } else {
                "health"
            };
            let domain = args
                .get("domain")
                .and_then(Value::as_str)
                .unwrap_or(default_domain);
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
                .unwrap_or(15);

            match domain {
                "health" => {
                    let h = get_system_health();
                    exo_desktop::overlay::orb_set_ram_pct(
                        h.used_ram_pct.round().clamp(0.0, 100.0) as u8
                    );
                    Ok(serde_json::to_value(h)?)
                }
                "ports" => Ok(serde_json::to_value(get_listening_ports()?)?),
                "processes" => {
                    let q = args.get("query").and_then(Value::as_str).unwrap_or("");
                    Ok(serde_json::to_value(find_processes(q, limit))?)
                }
                "telemetry" => Ok(serde_json::to_value(read_recent_telemetry(
                    paths,
                    limit.clamp(1, 100),
                ))?),
                "workspaces" => Ok(serde_json::to_value(list_workspaces(paths)?)?),
                "scan-projects" => Ok(serde_json::to_value(scan_for_projects(paths))?),
                "exec" => {
                    let ws = resolve_workspace(paths, ws_arg)?;
                    let command = args.get("command").and_then(Value::as_str).unwrap_or("");
                    let shell = args.get("shell").and_then(Value::as_str);
                    let timeout_ms = args
                        .get("timeoutMs")
                        .and_then(Value::as_u64)
                        .unwrap_or(15_000);
                    let rep = run_governed_command(&ws, command, shell, timeout_ms)?;
                    let mut ev = SixClockEvent::now("tca_sys_and_memory.exec");
                    ev.dispatch_ms = Some(rep.elapsed_ms);
                    ev.detail = Some(json!({ "ok": rep.ok, "exitCode": rep.exit_code }));
                    record_six_clock(paths, &ev);
                    Ok(serde_json::to_value(rep)?)
                }
                "memory-list" => {
                    let scope = args.get("scope").and_then(Value::as_str);
                    Ok(serde_json::to_value(list_lessons(paths, scope)?)?)
                }
                "memory-search" => {
                    let q = args.get("query").and_then(Value::as_str).unwrap_or("");
                    Ok(serde_json::to_value(search_lessons(paths, q)?)?)
                }
                "memory-add" => {
                    let id = args.get("id").and_then(Value::as_str).unwrap_or("");
                    let scope = args
                        .get("scope")
                        .and_then(Value::as_str)
                        .unwrap_or("global");
                    let category = args
                        .get("category")
                        .and_then(Value::as_str)
                        .unwrap_or("lesson");
                    let rule = args.get("rule").and_then(Value::as_str).unwrap_or("");
                    Ok(serde_json::to_value(add_lesson(
                        paths,
                        id,
                        scope,
                        category,
                        rule,
                        "mcp-agent",
                    )?)?)
                }
                "memory-compact" => Ok(serde_json::to_value(compact_memory(
                    paths,
                    limit.clamp(20, 500),
                )?)?),
                "graph-upsert" => {
                    let id = args.get("id").and_then(Value::as_str).unwrap_or("");
                    let kind = args
                        .get("category")
                        .or_else(|| args.get("scope"))
                        .and_then(Value::as_str)
                        .unwrap_or("concept");
                    let summary = args
                        .get("rule")
                        .or_else(|| args.get("query"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let tags = json_str_vec(args.get("tags"));
                    let rel_opt = args.get("relation").and_then(Value::as_str);
                    let to_opt = args.get("to").and_then(Value::as_str);
                    let edge = match (rel_opt, to_opt) {
                        (Some(r), Some(t)) => Some((r, t, None)),
                        _ => None,
                    };
                    Ok(serde_json::to_value(upsert_graph_knowledge(
                        paths, id, kind, summary, &tags, edge,
                    )?)?)
                }
                "graph-query" => {
                    let q = args.get("query").and_then(Value::as_str).unwrap_or("");
                    Ok(serde_json::to_value(query_knowledge_graph(
                        paths, q, limit,
                    )?)?)
                }
                other => Err(exo_core::ExoError::InvalidInput(format!(
                    "Unknown tca_sys_and_memory domain '{other}'"
                ))),
            }
        }

        "tca_3d_studio" => {
            let ws = resolve_workspace(paths, ws_arg)?;
            let opts = Studio3dOptions {
                mode: Studio3dMode::parse(args.get("mode").and_then(Value::as_str)),
                stage: args
                    .get("stage")
                    .and_then(Value::as_str)
                    .unwrap_or("blockout")
                    .to_string(),
                script: args
                    .get("script")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                base_blend: args
                    .get("baseBlend")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                out_blend: args
                    .get("outBlend")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                export_path: args
                    .get("exportPath")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                reference_image: args
                    .get("referenceImage")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                reference_view: args
                    .get("referenceView")
                    .and_then(Value::as_str)
                    .unwrap_or("front")
                    .to_string(),
                render_views: args
                    .get("renderViews")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                view_size: args
                    .get("viewSize")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32)
                    .unwrap_or(384),
                timeout_ms: args
                    .get("timeoutMs")
                    .and_then(Value::as_u64)
                    .unwrap_or(45_000),
            };
            let rep = run_studio_3d(&ws, &opts)?;
            let mut ev = SixClockEvent::now("tca_3d_studio");
            ev.feedback_ms = Some(rep.elapsed_ms);
            ev.detail = Some(json!({
                "ok": rep.ok,
                "mode": rep.mode,
                "stage": rep.stage,
                "health": rep.mesh_oracle.as_ref().map(|m| m.mesh_health_score),
            }));
            record_six_clock(paths, &ev);
            let mut out = serde_json::to_value(&rep)?;
            if let Some(ref b64) = rep.inline_png_base64
                && let Some(obj) = out.as_object_mut()
            {
                let mime = rep.inline_mime_type.as_deref().unwrap_or("image/png");
                obj.insert(
                    "__exoInlineImage".to_string(),
                    json!({ "data": b64, "mimeType": mime }),
                );
            }
            Ok(out)
        }

        "tca_browser" => {
            let opts = BrowserOptions {
                op: args
                    .get("op")
                    .and_then(Value::as_str)
                    .unwrap_or("tabs")
                    .to_string(),
                port: args
                    .get("port")
                    .and_then(Value::as_u64)
                    .map(|v| v as u16)
                    .unwrap_or(9222),
                tab_id: args
                    .get("tabId")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                url: args
                    .get("url")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                target_ref: args
                    .get("targetRef")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                selector: args
                    .get("selector")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                text: args
                    .get("text")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                value: args
                    .get("value")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                script: args
                    .get("script")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                headless: args
                    .get("headless")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                submit: args.get("submit").and_then(Value::as_bool).unwrap_or(false),
                limit: args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize)
                    .unwrap_or(50),
                wait_ms: args.get("waitMs").and_then(Value::as_u64).unwrap_or(650),
            };
            let rep = run_cdp_browser(paths, &opts)?;
            let mut ev = SixClockEvent::now("tca_browser");
            ev.dispatch_ms = Some(rep.elapsed_ms);
            record_six_clock(paths, &ev);
            let mut out = serde_json::to_value(&rep)?;
            if let Some(ref b64) = rep.inline_png_base64
                && let Some(obj) = out.as_object_mut()
            {
                obj.insert(
                    "__exoInlineImage".to_string(),
                    json!({ "data": b64, "mimeType": "image/png" }),
                );
            }
            Ok(out)
        }

        "tca_code_lsp" => {
            let ws = resolve_workspace(paths, ws_arg)?;
            let opts = LspQueryOptions {
                op: args
                    .get("op")
                    .and_then(Value::as_str)
                    .unwrap_or("symbols")
                    .to_string(),
                file: args
                    .get("file")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                symbol: args
                    .get("symbol")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                line: args.get("line").and_then(Value::as_u64).map(|v| v as u32),
                character: args
                    .get("character")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32),
                prefer_external_lsp: args
                    .get("preferExternalLsp")
                    .and_then(Value::as_bool)
                    .unwrap_or(true)
                    // An external language server runs build scripts and project plugins.
                    && !paths.read_only,
            };
            let rep = query_symbolic_lsp(&ws, &opts, Some(&paths.ast_cache_dir))?;
            let mut ev = SixClockEvent::now("tca_code_lsp");
            ev.observe_ms = Some(rep.elapsed_ms);
            record_six_clock(paths, &ev);
            Ok(serde_json::to_value(rep)?)
        }

        other => Err(exo_core::ExoError::NotFound(format!(
            "Unknown MCP tool '{other}'"
        ))),
    }
}

fn dispatch_code(
    paths: &ControlPaths,
    workspace: &Workspace,
    action: &str,
    rest: &[String],
    flags: &HashMap<String, String>,
) -> exo_core::Result<Value> {
    let repo = Path::new(&workspace.path);
    match action {
        "localize" => {
            let query = rest.first().map(String::as_str).unwrap_or("");
            if query.is_empty() {
                return Err(exo_core::ExoError::InvalidInput(
                    "Usage: code localize <symbol|file> [--hops 1..3] [--ws id|path]".to_string(),
                ));
            }
            let hops = flags
                .get("hops")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(2);
            let t0 = Instant::now();
            let res = localize_code_ego_graph(repo, query, hops, Some(&paths.ast_cache_dir))?;
            let ms = t0.elapsed().as_millis() as u64;
            let mut ev = SixClockEvent::now("code.localize");
            ev.observe_ms = Some(ms);
            record_six_clock(paths, &ev);
            Ok(json!({ "observeMs": ms, "result": res }))
        }
        "map" => {
            let target = rest.first().map(String::as_str).unwrap_or("");
            if target.is_empty() {
                return Err(exo_core::ExoError::InvalidInput(
                    "Usage: code map <file|dir> [--ws id|path]".to_string(),
                ));
            }
            let t0 = Instant::now();
            let res = map_target(repo, target)?;
            let ms = t0.elapsed().as_millis() as u64;
            let mut ev = SixClockEvent::now("code.map");
            ev.observe_ms = Some(ms);
            record_six_clock(paths, &ev);
            Ok(json!({ "observeMs": ms, "result": res }))
        }
        "repomap" => {
            let scope = rest.first().map(String::as_str).unwrap_or("");
            let top_n = rest
                .get(1)
                .and_then(|v| v.parse::<usize>().ok())
                .or_else(|| flags.get("top").and_then(|v| v.parse::<usize>().ok()))
                .unwrap_or(20);
            let t0 = Instant::now();
            let res = build_pagerank_repomap_cached(
                repo,
                scope,
                top_n,
                Some(&paths.ast_cache_dir),
            );
            let ms = t0.elapsed().as_millis() as u64;
            let mut ev = SixClockEvent::now("code.repomap");
            ev.observe_ms = Some(ms);
            record_six_clock(paths, &ev);
            Ok(json!({ "observeMs": ms, "result": res }))
        }
        "impact" => {
            let query = rest.first().map(String::as_str).unwrap_or("");
            if query.is_empty() {
                return Err(exo_core::ExoError::InvalidInput(
                    "Usage: code impact <file|symbol> [--ws id|path]".to_string(),
                ));
            }
            let t0 = Instant::now();
            let res = analyze_impact_cached(repo, query, Some(&paths.ast_cache_dir))?;
            let ms = t0.elapsed().as_millis() as u64;
            let mut ev = SixClockEvent::now("code.impact");
            ev.observe_ms = Some(ms);
            record_six_clock(paths, &ev);
            Ok(json!({ "observeMs": ms, "result": res }))
        }
        "search" => {
            let pattern = rest.first().map(String::as_str).unwrap_or("");
            let sub = flags
                .get("path")
                .map(String::as_str)
                .or_else(|| rest.get(1).map(String::as_str));
            let glob = flags.get("glob").map(String::as_str);
            let limit = flags
                .get("limit")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(50);
            let t0 = Instant::now();
            let res = code_search(repo, pattern, sub, glob, limit)?;
            let ms = t0.elapsed().as_millis() as u64;
            let mut ev = SixClockEvent::now("code.search");
            ev.observe_ms = Some(ms);
            record_six_clock(paths, &ev);
            Ok(json!({ "observeMs": ms, "result": res }))
        }
        "cbm" => {
            let cbm_tool = rest.first().map(String::as_str).unwrap_or("list_projects");
            let cbm_args = flags
                .get("args")
                .or_else(|| rest.get(1))
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
            let t0 = Instant::now();
            let res = query_codebase_memory(workspace, cbm_tool, cbm_args.as_ref())?;
            let ms = t0.elapsed().as_millis() as u64;
            let mut ev = SixClockEvent::now("code.cbm");
            ev.observe_ms = Some(ms);
            record_six_clock(paths, &ev);
            Ok(json!({ "observeMs": ms, "result": res }))
        }
        "rewrite" => {
            let pattern = flags
                .get("pattern")
                .map(String::as_str)
                .or_else(|| rest.first().map(String::as_str))
                .unwrap_or("");
            let rewrite = flags
                .get("rewrite")
                .map(String::as_str)
                .or_else(|| rest.get(1).map(String::as_str));
            let lang = flags.get("lang").map(String::as_str);
            let sub = flags.get("path").map(String::as_str);
            let dry_run = !flag_bool(flags, "apply");
            let t0 = Instant::now();
            let res = code_ast_rewrite(paths, workspace, pattern, rewrite, lang, sub, dry_run)?;
            let ms = t0.elapsed().as_millis() as u64;
            let mut ev = SixClockEvent::now("code.rewrite");
            ev.dispatch_ms = Some(ms);
            record_six_clock(paths, &ev);
            Ok(json!({ "elapsedMs": ms, "result": res }))
        }
        "edit-tx" | "batch" => {
            let raw_json = if let Some(spec_path) = flags.get("spec-file") {
                fs::read_to_string(spec_path)?
            } else if let Some(inline) = flags.get("ops-json").or_else(|| rest.first()) {
                inline.clone()
            } else {
                return Err(exo_core::ExoError::InvalidInput(
                    "Usage: code edit-tx|batch --spec-file <json> [--label name] [--apply] [--ws id|path]"
                        .to_string(),
                ));
            };
            let ops: Vec<FileEditOp> = serde_json::from_str(&raw_json)?;
            let label = flags.get("label").map(String::as_str).unwrap_or("edit-tx");
            if action == "batch" {
                let auto_tests = !flag_bool(flags, "no-auto-tests");
                let skip_tsc = flag_bool(flags, "skip-tsc");
                let rollback = !flag_bool(flags, "no-rollback");
                return run_batch_pipeline(
                    paths,
                    workspace,
                    label,
                    &ops,
                    auto_tests,
                    skip_tsc,
                    rollback,
                );
            }
            let dry_run = !flag_bool(flags, "apply");
            let expected_digest = flags.get("intent-digest").map(String::as_str);
            let t0 = Instant::now();
            let res = apply_transactional_edits_with_governance(
                paths,
                workspace,
                label,
                &ops,
                dry_run,
                expected_digest,
                false,
            )?;
            let ms = t0.elapsed().as_millis() as u64;
            let mut ev = SixClockEvent::now("code.edit_tx");
            ev.dispatch_ms = Some(ms);
            record_six_clock(paths, &ev);
            Ok(json!({ "elapsedMs": ms, "result": res }))
        }
        "verify" => {
            let profile = VerifyProfile::parse(
                flags
                    .get("profile")
                    .map(String::as_str)
                    .or_else(|| rest.first().map(String::as_str)),
            );
            let opts = VerifyOptions {
                profile,
                files: split_csv(flags.get("files")),
                tests: split_csv(flags.get("tests")),
                auto_tests: flag_bool(flags, "auto-tests"),
                fix: flag_bool(flags, "fix"),
                readiness: flag_bool(flags, "readiness"),
                skip_format: flag_bool(flags, "skip-format"),
                skip_lint: flag_bool(flags, "skip-lint"),
                skip_arch: flag_bool(flags, "skip-arch"),
                skip_tsc: flag_bool(flags, "skip-tsc"),
                ast_cache_dir: Some(paths.ast_cache_dir.clone()),
                control_paths: Some(paths.clone()),
                seed: flags.get("seed").and_then(|s| s.parse::<u64>().ok()),
                target_expr: flags.get("expr").or_else(|| flags.get("target-expr")).cloned(),
                iterations: flags
                    .get("iterations")
                    .and_then(|s| s.parse::<usize>().ok()),
                max_mutants: flags
                    .get("max-mutants")
                    .and_then(|s| s.parse::<usize>().ok()),
            };
            let report = run_verify_pipeline(workspace, &opts);
            let mut ev = SixClockEvent::now("code.verify");
            ev.feedback_ms = Some(report.total_ms);
            ev.detail = Some(json!({
                "ok": report.ok,
                "profile": report.profile,
                "workspace": report.workspace,
            }));
            record_six_clock(paths, &ev);
            Ok(serde_json::to_value(report)?)
        }
        "solve" => {
            let sub_mode = rest.first().map(String::as_str).unwrap_or("ideate");
            if sub_mode == "ideate" {
                let query = flags
                    .get("query")
                    .map(String::as_str)
                    .or_else(|| rest.get(1).map(String::as_str))
                    .unwrap_or("");
                let t0 = Instant::now();
                let rep = ideate_innovation_lenses(paths, workspace, query)?;
                let ms = t0.elapsed().as_millis() as u64;
                Ok(json!({ "observeMs": ms, "result": rep }))
            } else if sub_mode == "blueprint" {
                let query = flags
                    .get("query")
                    .map(String::as_str)
                    .or_else(|| rest.get(1).map(String::as_str))
                    .unwrap_or("");
                let goal = flags.get("goal").map(String::as_str);
                let states = split_csv(flags.get("states"));
                let invariants = split_csv(flags.get("invariants"));
                let t0 = Instant::now();
                let rep =
                    build_algebraic_blueprint(paths, workspace, query, goal, &states, &invariants)?;
                let ms = t0.elapsed().as_millis() as u64;
                Ok(json!({ "observeMs": ms, "result": rep }))
            } else if sub_mode == "evolve" {
                let query = flags
                    .get("query")
                    .map(String::as_str)
                    .or_else(|| rest.get(1).map(String::as_str));
                let goal = flags.get("goal").map(String::as_str);
                let t0 = Instant::now();
                let rep = evolve_from_archive_and_mechanisms(paths, workspace, query, goal)?;
                let ms = t0.elapsed().as_millis() as u64;
                Ok(json!({ "observeMs": ms, "result": rep }))
            } else if sub_mode == "self-evolve" {
                let candidates: Vec<SolveCandidate> = if let Some(spec_path) =
                    flags.get("spec-file").or_else(|| rest.get(1))
                {
                    let raw = fs::read_to_string(spec_path)?;
                    serde_json::from_str(&raw)?
                } else {
                    Vec::new()
                };
                let goal = flags
                    .get("goal")
                    .cloned()
                    .unwrap_or_else(|| "CLI trace-driven self-evolution".to_string());
                let rep = run_self_evolution_loop(
                    paths,
                    workspace,
                    &SelfEvolveOptions {
                        goal,
                        candidates,
                        evaluator_files: split_csv(flags.get("evaluator-files")),
                        run_outcome_tests: flag_bool(flags, "outcome-tests"),
                        apply_winner: flag_bool(flags, "apply"),
                        operator_override: false,
                    },
                )?;
                Ok(serde_json::to_value(rep)?)
            } else {
                let spec_path = flags
                    .get("spec-file")
                    .or_else(|| rest.get(1))
                    .ok_or_else(|| {
                        exo_core::ExoError::InvalidInput(
                            "Usage: code solve <ideate <query> | blueprint <query> | evolve [query] | tournament --spec-file <json>> [--apply] [--ws id|path]"
                                .to_string(),
                        )
                    })?;
                let raw = fs::read_to_string(spec_path)?;
                let candidates: Vec<SolveCandidate> = serde_json::from_str(&raw)?;
                let goal = flags
                    .get("goal")
                    .cloned()
                    .unwrap_or_else(|| "CLI evolutionary tournament".to_string());
                let rep = run_evolutionary_tournament(
                    paths,
                    workspace,
                    &SolveTournamentOptions {
                        goal,
                        candidates,
                        apply_winner: flag_bool(flags, "apply"),
                        auto_tests: !flag_bool(flags, "no-auto-tests"),
                        skip_tsc: flag_bool(flags, "skip-tsc"),
                        operator_override: false,
                        falsify_expr: flags.get("falsify-expr").cloned(),
                        bench_expr: flags.get("bench-expr").cloned(),
                        mutate_winner: flag_bool(flags, "mutate-winner"),
                    },
                )?;
                Ok(serde_json::to_value(rep)?)
            }
        }
        _ => Err(exo_core::ExoError::InvalidInput(
            "Usage: code <localize|map|repomap|impact|search|cbm|rewrite|edit-tx|batch|solve|verify> [--ws id|path]"
                .to_string(),
        )),
    }
}

fn dispatch_screen(
    paths: &ControlPaths,
    action: &str,
    rest: &[String],
    flags: &HashMap<String, String>,
) -> exo_core::Result<Value> {
    match action {
        "windows" => {
            let t0 = Instant::now();
            let wins = list_windows();
            let ms = t0.elapsed().as_millis() as u64;
            let mut ev = SixClockEvent::now("screen.windows");
            ev.observe_ms = Some(ms);
            ev.detail = Some(json!({ "count": wins.len() }));
            record_six_clock(paths, &ev);
            Ok(json!({ "observeMs": ms, "count": wins.len(), "windows": wins }))
        }
        "uia" => {
            let title = flags
                .get("title")
                .map(String::as_str)
                .or_else(|| rest.first().map(String::as_str))
                .filter(|s| !s.trim().is_empty());
            let limit = flags
                .get("limit")
                .and_then(|v| v.parse::<usize>().ok())
                .or_else(|| rest.get(1).and_then(|v| v.parse::<usize>().ok()))
                .unwrap_or(45);
            let report = inspect_window_uia(title, limit)?;
            let mut ev = SixClockEvent::now("screen.uia");
            ev.observe_ms = Some(report.observe_ms);
            ev.detail = Some(json!({
                "found": report.found,
                "returned": report.elements.len(),
                "totalScanned": report.total_scanned,
            }));
            record_six_clock(paths, &ev);
            Ok(serde_json::to_value(report)?)
        }
        "capture" => {
            let window = flags.get("window").map(String::as_str);
            let out_path = flags
                .get("out")
                .map(Path::new)
                .or_else(|| rest.first().map(Path::new));
            let prev_hash = flags.get("prev-hash").map(String::as_str);
            let roi = match flags.get("roi").map(String::as_str) {
                Some(r) if !r.trim().is_empty() => Some(parse_roi_csv(r)?),
                _ => None,
            };
            let annotate_som = flag_bool(flags, "som") || flag_bool(flags, "annotate-som");
            let fast_jpeg = flag_bool(flags, "jpeg")
                || matches!(
                    flags.get("format").map(String::as_str),
                    Some("jpeg" | "jpg")
                );
            let max_width = flags
                .get("max-width")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(if fast_jpeg { 768 } else { 1024 });
            let report = capture_screen_with_options(
                paths,
                &CaptureOptions {
                    window_title: window,
                    monitor: flags.get("monitor").and_then(|v| v.parse::<usize>().ok()),
                    custom_path: out_path,
                    prev_hash,
                    roi,
                    annotate_som,
                    inline_image: false,
                    max_width,
                    fast_jpeg,
                },
            )?;
            let mut ev = SixClockEvent::now("screen.capture");
            ev.observe_ms = Some(report.observe_ms);
            ev.detail = Some(json!({
                "source": report.source,
                "dhash": report.dhash_hex,
                "hamming": report.dhash_hamming,
                "changed": report.changed_from_prev,
                "somBoxes": report.som_boxes_drawn,
            }));
            record_six_clock(paths, &ev);
            Ok(serde_json::to_value(report)?)
        }
        "act" => {
            let op = rest.first().map(String::as_str).unwrap_or("");
            let op_args = if rest.len() > 1 { &rest[1..] } else { &[] };
            let mode = if flag_bool(flags, "live") {
                DesktopMode::Drive
            } else {
                DesktopMode::parse(flags.get("mode").map(String::as_str))?
            };
            let desktop_action = match op {
                "uia" | "uia-pattern" => {
                    let target_ref = op_args
                        .first()
                        .cloned()
                        .or_else(|| flags.get("ref").cloned())
                        .unwrap_or_default();
                    let uia_op = op_args
                        .get(1)
                        .cloned()
                        .unwrap_or_else(|| "invoke".to_string());
                    let value = if op_args.len() > 2 {
                        Some(op_args[2..].join(" "))
                    } else {
                        flags.get("value").cloned()
                    };
                    DesktopAction::UiaPattern {
                        target_ref,
                        op: uia_op,
                        value,
                    }
                }
                "focus" => {
                    let title = op_args.join(" ");
                    if title.trim().is_empty() {
                        return Err(exo_core::ExoError::InvalidInput(
                            "Usage: screen act focus <title> [--mode drive|background]".to_string(),
                        ));
                    }
                    DesktopAction::Focus { title }
                }
                "open" => DesktopAction::Open {
                    target: op_args.join(" "),
                },
                "click" => {
                    let x = op_args
                        .first()
                        .and_then(|v| v.parse::<i32>().ok())
                        .ok_or_else(|| {
                            exo_core::ExoError::InvalidInput(
                                "Usage: screen act click <x> <y> [left|right] [--normalized] [--mode drive]"
                                    .to_string(),
                            )
                        })?;
                    let y = op_args
                        .get(1)
                        .and_then(|v| v.parse::<i32>().ok())
                        .ok_or_else(|| {
                            exo_core::ExoError::InvalidInput(
                                "Usage: screen act click <x> <y> [left|right] [--normalized] [--mode drive]"
                                    .to_string(),
                            )
                        })?;
                    let button = op_args
                        .get(2)
                        .cloned()
                        .unwrap_or_else(|| "left".to_string());
                    DesktopAction::Click {
                        x,
                        y,
                        button,
                        normalized: flag_bool(flags, "normalized"),
                    }
                }
                "type" => DesktopAction::TypeText {
                    text: op_args.join(" "),
                },
                "hotkey" | "keys" => DesktopAction::Hotkey {
                    keys: op_args.join("+"),
                },
                _ => {
                    return Err(exo_core::ExoError::InvalidInput(
                        "Usage: screen act <uia|focus|open|click|type|hotkey> [args..] [--mode dry-run|background|drive|guide]"
                            .to_string(),
                    ));
                }
            };
            let kill_switch = if mode == DesktopMode::Drive {
                KillSwitch::spawn_esc_listener()
            } else {
                KillSwitch::new_inactive()
            };
            let expected_digest = flags.get("intent-digest").map(String::as_str);
            let measure_resp = flag_bool(flags, "measure-response");
            let report = dispatch_action_with_governance(
                mode,
                desktop_action,
                &kill_switch,
                expected_digest,
                measure_resp,
            )?;
            let mut ev = SixClockEvent::now("screen.act");
            ev.dispatch_ms = Some(report.dispatch_ms);
            ev.app_response_ms = report.app_response_ms;
            ev.detail = Some(json!({ "executed": report.executed, "mode": report.mode }));
            record_six_clock(paths, &ev);
            Ok(serde_json::to_value(report)?)
        }
        _ => Err(exo_core::ExoError::InvalidInput(
            "Usage: screen <windows|uia|capture|act>".to_string(),
        )),
    }
}

fn dispatch(
    paths: &ControlPaths,
    pos: &[String],
    flags: &HashMap<String, String>,
) -> exo_core::Result<Value> {
    let domain = pos.first().map(String::as_str).unwrap_or("status");
    let action = pos.get(1).map(String::as_str).unwrap_or("");
    let rest = if pos.len() > 2 { &pos[2..] } else { &[] };
    let ws_flag = flags
        .get("ws")
        .or_else(|| flags.get("repo"))
        .map(String::as_str);

    match domain {
        "status" | "--version" | "-V" => Ok(json!({
            "ok": true,
            "engine": exo_core::engine_banner(),
            "transport": ["mcp-stdio-zero-tokio", "cli-json", "universal-agent-schema"],
            "root": paths.control_root,
            "crates": [
                exo_system::crate_ready(),
                exo_code::crate_ready(),
                exo_desktop::crate_ready(),
            ],
            "toolsCount": catalog::build_tool_catalog().len(),
            "workspaces": list_workspaces(paths)?.len(),
            "lessons": list_lessons(paths, None)?.len(),
            "checkpoints": list_checkpoints(paths)?.len(),
            "externalTools": discover_external_tools(),
        })),

        "schema" | "agent-schema" => {
            let fmt = flags
                .get("format")
                .map(String::as_str)
                .or_else(|| pos.get(1).map(String::as_str))
                .unwrap_or("mcp");
            Ok(export_agent_schemas(fmt))
        }

        "orient" => run_orient(paths, ws_flag),

        "code" => {
            let ws = resolve_workspace(paths, ws_flag)?;
            dispatch_code(paths, &ws, action, rest, flags)
        }

        "screen" => dispatch_screen(paths, action, rest, flags),

        "sys" => match action {
            "health" => {
                let h = get_system_health();
                let mut ev = SixClockEvent::now("sys.health");
                ev.observe_ms = Some(h.observe_ms);
                record_six_clock(paths, &ev);
                Ok(serde_json::to_value(h)?)
            }
            "ports" => Ok(serde_json::to_value(get_listening_ports()?)?),
            "find" => {
                let pattern = rest.first().map(String::as_str).unwrap_or("");
                let limit = flags
                    .get("limit")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(20);
                Ok(serde_json::to_value(find_processes(pattern, limit))?)
            }
            _ => Err(exo_core::ExoError::InvalidInput(
                "Usage: sys <health|ports|find [pattern]>".to_string(),
            )),
        },

        "ws" => match action {
            "list" => Ok(serde_json::to_value(list_workspaces(paths)?)?),
            "scan" => Ok(serde_json::to_value(scan_for_projects(paths))?),
            "register" => {
                let id = rest.first().map(String::as_str).unwrap_or("");
                let path = rest.get(1).map(String::as_str).unwrap_or("");
                let kind = rest.get(2).map(String::as_str);
                let desc = flags.get("desc").map(String::as_str);
                let policy = parse_policy_tier_opt(flags.get("policy").map(String::as_str));
                Ok(serde_json::to_value(register_workspace(
                    paths, id, path, kind, desc, policy,
                )?)?)
            }
            _ => Err(exo_core::ExoError::InvalidInput(
                "Usage: ws <list|scan|register <id> <path> [kind] [--policy guarded|readonly|sandbox]>"
                    .to_string(),
            )),
        },

        "checkpoint" => match action {
            "create" => {
                let ws = resolve_workspace(paths, ws_flag)?;
                let label = rest.first().map(String::as_str).unwrap_or("snap");
                let explicit = if rest.len() > 1 { &rest[1..] } else { &[] };
                let t0 = Instant::now();
                let manifest = create_checkpoint(paths, Path::new(&ws.path), label, explicit)?;
                let mut ev = SixClockEvent::now("checkpoint.create");
                ev.dispatch_ms = Some(t0.elapsed().as_millis() as u64);
                record_six_clock(paths, &ev);
                Ok(serde_json::to_value(manifest)?)
            }
            "list" => Ok(serde_json::to_value(list_checkpoints(paths)?)?),
            "restore" => {
                let id = rest.first().map(String::as_str).unwrap_or("");
                if id.is_empty() {
                    return Err(exo_core::ExoError::InvalidInput(
                        "Usage: checkpoint restore <id>".to_string(),
                    ));
                }
                let t0 = Instant::now();
                let report = restore_checkpoint_governed(paths, id)?;
                let mut ev = SixClockEvent::now("checkpoint.restore");
                ev.dispatch_ms = Some(t0.elapsed().as_millis() as u64);
                record_six_clock(paths, &ev);
                Ok(report)
            }
            _ => Err(exo_core::ExoError::InvalidInput(
                "Usage: checkpoint <create|list|restore>".to_string(),
            )),
        },

        "memory" => match action {
            "list" => Ok(serde_json::to_value(list_lessons(
                paths,
                rest.first().map(String::as_str),
            )?)?),
            "search" => Ok(serde_json::to_value(search_lessons(
                paths,
                &rest.join(" "),
            )?)?),
            "add" => {
                let id = rest.first().map(String::as_str).unwrap_or("");
                let scope = rest.get(1).map(String::as_str).unwrap_or("global");
                let category = rest.get(2).map(String::as_str).unwrap_or("lesson");
                let rule = if rest.len() > 3 {
                    rest[3..].join(" ")
                } else {
                    String::new()
                };
                let source = flags.get("source").map(String::as_str).unwrap_or("session");
                Ok(serde_json::to_value(add_lesson(
                    paths, id, scope, category, &rule, source,
                )?)?)
            }
            _ => Err(exo_core::ExoError::InvalidInput(
                "Usage: memory <list|search|add>".to_string(),
            )),
        },

        "privacy" => match action {
            "check" => {
                let target = rest.first().map(String::as_str).unwrap_or("");
                if target.is_empty() {
                    return Err(exo_core::ExoError::InvalidInput(
                        "Usage: privacy check <path>".to_string(),
                    ));
                }
                Ok(serde_json::to_value(check_path_privacy(Path::new(target)))?)
            }
            _ => Err(exo_core::ExoError::InvalidInput(
                "Usage: privacy check <path>".to_string(),
            )),
        },

        "telemetry" => {
            let limit = action.parse::<usize>().unwrap_or(10).clamp(1, 100);
            Ok(serde_json::to_value(read_recent_telemetry(paths, limit))?)
        }

        "orb-preview" => {
            let state_str = flags
                .get("state")
                .map(String::as_str)
                .or_else(|| (!action.is_empty()).then_some(action))
                .unwrap_or("idle");
            let state = match state_str.to_ascii_lowercase().as_str() {
                "thinking" => exo_desktop::overlay::OrbState::Thinking,
                "code" | "codeast" => exo_desktop::overlay::OrbState::CodeAst,
                "desktop" | "desktopact" => exo_desktop::overlay::OrbState::DesktopAct,
                "browser" | "browsercdp" => exo_desktop::overlay::OrbState::BrowserCdp,
                "sculpt" | "sculpt3d" => exo_desktop::overlay::OrbState::Sculpt3D,
                "evolve" | "selfevolve" => exo_desktop::overlay::OrbState::SelfEvolve,
                "alert" => exo_desktop::overlay::OrbState::Alert,
                _ => exo_desktop::overlay::OrbState::Idle,
            };
            let phase: f32 = flags
                .get("phase")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0.35);
            let ram_pct: f32 = flags
                .get("ram")
                .and_then(|v| v.parse().ok())
                .unwrap_or(62.0);
            let dark_bg = !matches!(
                flags.get("dark").map(String::as_str),
                Some("0" | "false" | "off")
            );
            if let Some(out_file) = flags.get("out") {
                let out_path = std::path::PathBuf::from(out_file);
                let (avg_us, fps_cap) = exo_desktop::overlay::render_orb_preview_png(
                    &out_path, state, phase, ram_pct, dark_bg,
                )?;
                return Ok(json!({
                    "ok": true,
                    "out": out_path.to_string_lossy(),
                    "state": format!("{state:?}"),
                    "dim": exo_desktop::overlay::ORB_DIM,
                    "avgUsPerFrame": avg_us,
                    "fpsCapacity": fps_cap,
                }));
            }
            let secs: u64 = flags
                .get("secs")
                .and_then(|v| v.parse().ok())
                .unwrap_or(8)
                .clamp(1, 30);
            let states = [
                exo_desktop::overlay::OrbState::Idle,
                exo_desktop::overlay::OrbState::Thinking,
                exo_desktop::overlay::OrbState::CodeAst,
                exo_desktop::overlay::OrbState::DesktopAct,
                exo_desktop::overlay::OrbState::BrowserCdp,
                exo_desktop::overlay::OrbState::Sculpt3D,
                exo_desktop::overlay::OrbState::SelfEvolve,
                exo_desktop::overlay::OrbState::Alert,
            ];
            let step_ms = ((secs * 1000) / states.len() as u64).max(400);
            for st in states {
                exo_desktop::overlay::orb_set_state(st, None);
                std::thread::sleep(std::time::Duration::from_millis(step_ms));
            }
            Ok(json!({
                "ok": true,
                "previewedStates": states.len(),
                "durationSecs": secs,
            }))
        }

        other => Err(exo_core::ExoError::InvalidInput(format!(
            "Unknown domain '{other}'. Available: mcp, schema, status, orient, code, screen, sys, ws, checkpoint, memory, privacy, telemetry, orb-preview"
        ))),
    }
}

fn main() {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let (pos, flags) = parse_cli(&raw_args);
    let paths = ControlPaths::from_env();

    // Native MCP JSON-RPC 2.0 stdio transport (`totalcontrollerai mcp` or `--mcp`)
    if pos.first().is_some_and(|d| d == "mcp") || flag_bool(&flags, "mcp") {
        if let Err(err) = mcp_server::run_stdio_server(&paths) {
            eprintln!("{{\"ok\":false,\"error\":\"{}\"}}", err);
            std::process::exit(1);
        }
        return;
    }

    match dispatch(&paths, &pos, &flags) {
        Ok(val) => {
            let exit_fail = val.get("ok").and_then(Value::as_bool) == Some(false);
            match serde_json::to_string_pretty(&val) {
                Ok(s) => println!("{s}"),
                Err(e) => {
                    eprintln!("{{\"ok\":false,\"error\":\"{e}\"}}");
                    std::process::exit(1);
                }
            }
            if exit_fail {
                std::process::exit(1);
            }
        }
        Err(err) => {
            let payload = json!({ "ok": false, "error": err.to_string() });
            println!("{payload}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_server::process_mcp_message;

    #[test]
    fn mcp_jsonrpc_handshake_tools_resources_prompts_and_schemas_work() {
        let tmp = std::env::temp_dir().join(format!("exo_mcp_v3_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let paths = ControlPaths::from_root(tmp.clone());

        // 1. Initialize handshake
        let init_reply = process_mcp_message(
            &paths,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": "2025-03-26" }
            }),
        )
        .expect("initialize response");
        assert_eq!(init_reply["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(
            init_reply["result"]["serverInfo"]["name"],
            "totalcontrollerai"
        );
        let init_latest = process_mcp_message(
            &paths,
            &json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "initialize",
                "params": { "protocolVersion": "2025-11-25" }
            }),
        )
        .expect("initialize 2025-11-25");
        assert_eq!(init_latest["result"]["protocolVersion"], "2025-11-25");

        // 2. Notification produces NO reply
        assert!(
            process_mcp_message(
                &paths,
                &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })
            )
            .is_none()
        );

        // 3. tools/list returns all 18 tools
        let tools_reply = process_mcp_message(
            &paths,
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        )
        .expect("tools/list");
        let tools_arr = tools_reply["result"]["tools"]
            .as_array()
            .expect("tools array");
        assert_eq!(tools_arr.len(), 18);

        // 4. resources/list & prompts/get
        let res_list = process_mcp_message(
            &paths,
            &json!({ "jsonrpc": "2.0", "id": 3, "method": "resources/list" }),
        )
        .expect("resources/list");
        assert_eq!(
            res_list["result"]["resources"]
                .as_array()
                .expect("res")
                .len(),
            4
        );

        let prompt_get = process_mcp_message(
            &paths,
            &json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "prompts/get",
                "params": { "name": "tca_system2_protocol", "arguments": { "ws": "engine" } }
            }),
        )
        .expect("prompts/get");
        assert!(
            prompt_get["result"]["messages"][0]["content"]["text"]
                .as_str()
                .unwrap_or("")
                .contains("tca_orient")
        );

        // 5. Universal LLM schema export formats (OpenAI, Gemini, Anthropic)
        assert_eq!(export_agent_schemas("openai")["count"], 18);
        assert_eq!(export_agent_schemas("gemini")["count"], 18);
        assert_eq!(export_agent_schemas("anthropic")["count"], 18);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn mcp_batch_pipeline_applies_and_respects_clean_room_guard() {
        let tmp = std::env::temp_dir().join(format!("exo_mcp_batch_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let ctrl = tmp.join("ctrl");
        let repo = tmp.join("repo");
        fs::create_dir_all(&repo).expect("repo");
        fs::write(repo.join("calc.ts"), "export const x: number = 1;\n").expect("write");

        let paths = ControlPaths::from_root(ctrl);
        register_workspace(
            &paths,
            "demo-ts",
            &repo.to_string_lossy(),
            Some("nextjs-ts"),
            None,
            Some(PolicyTier::GuardedTransactional),
        )
        .expect("register");

        let call_res = process_mcp_message(
            &paths,
            &json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "tools/call",
                "params": {
                    "name": "tca_batch",
                    "arguments": {
                        "ws": "demo-ts",
                        "ops": [{
                            "path": "calc.ts",
                            "oldText": "x: number = 1",
                            "newText": "x: number = 99"
                        }]
                    }
                }
            }),
        )
        .expect("batch call");
        assert_eq!(call_res["result"]["isError"], false);
        assert_eq!(
            fs::read_to_string(repo.join("calc.ts")).expect("read"),
            "export const x: number = 99;\n"
        );

        // Verify v5 unified tools (`tca_solve` mode='blueprint'/'evolve' & `tca_code_verify` profile='falsify') over MCP
        let bp_res = process_mcp_message(
            &paths,
            &json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": {
                    "name": "tca_solve",
                    "arguments": {
                        "ws": "demo-ts",
                        "mode": "blueprint",
                        "query": "calc.ts"
                    }
                }
            }),
        )
        .expect("blueprint call");
        assert_eq!(bp_res["result"]["isError"], false);

        let falsify_res = process_mcp_message(
            &paths,
            &json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "tools/call",
                "params": {
                    "name": "tca_code_verify",
                    "arguments": {
                        "ws": "demo-ts",
                        "profile": "falsify",
                        "files": ["calc.ts"],
                        "targetExpr": "() => x === 99",
                        "iterations": 16
                    }
                }
            }),
        )
        .expect("falsify call");
        assert_eq!(falsify_res["result"]["isError"], false);

        let evolve_res = process_mcp_message(
            &paths,
            &json!({
                "jsonrpc": "2.0",
                "id": 12,
                "method": "tools/call",
                "params": {
                    "name": "tca_solve",
                    "arguments": {
                        "ws": "demo-ts",
                        "mode": "evolve",
                        "query": "calc.ts"
                    }
                }
            }),
        )
        .expect("evolve call");
        assert_eq!(evolve_res["result"]["isError"], false);

        let _ = fs::remove_dir_all(&tmp);
    }
}
