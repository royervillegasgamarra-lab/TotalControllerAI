//! What each call touches and how it is described to the user while it runs.

use std::path::PathBuf;

use exo_core::checkpoint::load_checkpoint_manifest;
use exo_core::config::ControlPaths;
use exo_core::policy::is_read_only_call;
use exo_core::task::{Phase, short_name};
use exo_core::workspaces::resolve_workspace;
use exo_desktop::overlay::OrbState;
use serde_json::Value;

use crate::lanes::{Access, Claims, Resource};

fn text<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn project(paths: &ControlPaths, ws: Option<&str>) -> Resource {
    let path = resolve_workspace(paths, ws)
        .map(|w| w.path)
        .unwrap_or_else(|_| ws.unwrap_or_default().to_string());
    let path = path.replace('\\', "/");
    Resource::Project(PathBuf::from(if cfg!(windows) {
        path.to_lowercase()
    } else {
        path
    }))
}

/// `tool` is the canonical name.
pub fn claims_for(paths: &ControlPaths, tool: &str, args: &Value) -> Claims {
    use Access::{Read, Run, Write};
    let project = || project(paths, text(args, "ws"));
    let read_only = is_read_only_call(tool, args);
    match tool {
        "tca_orient" => vec![(project(), Read), (Resource::Memory, Read)],
        "tca_code_verify" => {
            let fixes = args["fix"].as_bool() == Some(true);
            vec![
                (project(), if fixes { Write } else { Run }),
                (Resource::Compiler, Write),
            ]
        }
        "tca_batch" | "tca_solve" | "tca_loop" if !read_only => {
            vec![(project(), Write), (Resource::Compiler, Write)]
        }
        "tca_checkpoint" if !read_only => {
            let mut claims = vec![(project(), Write)];
            // A checkpoint knows its own project, whatever `ws` says.
            if let Some(manifest) =
                text(args, "id").and_then(|id| load_checkpoint_manifest(paths, id).ok())
            {
                claims.push((self::project(paths, Some(&manifest.base_dir)), Write));
            }
            claims
        }
        "tca_screen_observe" | "tca_screen_act" => vec![(Resource::Desktop, Write)],
        // It does not touch the open browser.
        "tca_browser" if text(args, "op") == Some("read") => Vec::new(),
        "tca_browser" => vec![(Resource::Browser, Write)],
        // These two are for a job that is still running.
        "tca_3d_studio" if matches!(text(args, "mode"), Some("status" | "cancel")) => Vec::new(),
        "tca_3d_studio" if !read_only => vec![(Resource::Blender, Write)],
        "tca_sys_and_memory" => match text(args, "domain").unwrap_or("health") {
            "exec" => {
                let mut claims = vec![(project(), Run)];
                if text(args, "command").is_some_and(|c| c.contains("cargo ")) {
                    claims.push((Resource::Compiler, Write));
                }
                claims
            }
            "file-move" | "file-copy" | "file-trash" | "file-undo" => vec![(project(), Write)],
            "memory-list" | "memory-search" | "graph-query" | "episodes" => {
                vec![(Resource::Memory, Read)]
            }
            "memory-add" | "memory-compact" | "graph-upsert" => vec![(Resource::Memory, Write)],
            _ => Vec::new(),
        },
        _ => vec![(project(), if read_only { Read } else { Write })],
    }
}

pub fn shorten(s: &str, max: usize) -> String {
    let first = s.lines().next().unwrap_or("").trim();
    if first.chars().count() <= max {
        return first.to_string();
    }
    let head: String = first.chars().take(max - 1).collect();
    format!("{head}…")
}

/// File that a call works on, for the line under the Orb. `Some("")` when it is about something
/// else, and `None` when it goes on with what the session had in hand: checking it, running it.
pub fn in_hand(tool: &str, args: &Value) -> Option<String> {
    let path = match tool {
        "tca_batch" | "tca_code_edit_tx" => match args["ops"].as_array().map(Vec::as_slice) {
            Some([op, ..]) => op["path"].as_str(),
            _ => text(args, "file").or_else(|| text(args, "path")),
        },
        "tca_code_map" => text(args, "target").filter(|t| *t != "."),
        "tca_code_lsp" => text(args, "file"),
        _ => None,
    };
    if let Some(path) = path {
        return Some(shorten(short_name(path), 32));
    }
    let goes_on = matches!(
        tool,
        "tca_batch"
            | "tca_code_edit_tx"
            | "tca_code_verify"
            | "tca_code_impact"
            | "tca_checkpoint"
            | "tca_loop"
            | "tca_sys_and_memory"
    );
    (!goes_on).then(String::new)
}

/// Phase and label shown while the call runs. `tool` is the canonical name.
pub fn describe(tool: &str, args: &Value) -> (Phase, String) {
    let file = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| text(args, k))
            .map(|p| shorten(short_name(p), 26))
    };
    let edited = || {
        let ops = args.get("ops").and_then(Value::as_array);
        match ops.map(Vec::as_slice) {
            Some([op]) => format!(
                "Editando {}",
                shorten(short_name(op["path"].as_str().unwrap_or("")), 26)
            ),
            Some(ops) => format!("Editando {} cambios", ops.len()),
            None if tool == "tca_batch" && args["check"].is_array() && args["patch"].is_null() => {
                "Comprobando".to_string()
            }
            None => "Editando".to_string(),
        }
    };
    let with = |verb: &str, what: Option<String>| match what {
        Some(what) => format!("{verb} {what}"),
        None => verb.to_string(),
    };
    match tool {
        "tca_orient" => (Phase::Orient, "Orientándome".to_string()),
        "tca_code_map" => (Phase::Read, with("Leyendo", file(&["target"]))),
        "tca_code_localize" => (Phase::Read, with("Localizando", file(&["query"]))),
        "tca_code_search" => (Phase::Read, with("Buscando", file(&["pattern"]))),
        "tca_code_impact" => (Phase::Read, "Midiendo impacto".to_string()),
        "tca_context_pack" => (Phase::Orient, "Poniéndome al día".to_string()),
        "tca_code_lsp" | "tca_code_cbm_query" => {
            (Phase::Read, with("Consultando", file(&["file", "symbol"])))
        }
        "tca_code_edit_tx" | "tca_batch" => (Phase::Edit, edited()),
        "tca_code_ast_rewrite" => (Phase::Edit, "Reescribiendo código".to_string()),
        "tca_checkpoint" => (Phase::Edit, "Punto de restauración".to_string()),
        "tca_code_verify" => (Phase::Compile, "Verificando".to_string()),
        "tca_loop" => match text(args, "action").unwrap_or("next") {
            "start" => (Phase::Test, "Preparando el trabajo".to_string()),
            "verify" => (Phase::Test, "Comprobando la tarea".to_string()),
            _ => (Phase::Orient, "Siguiente tarea".to_string()),
        },
        "tca_solve" => (Phase::Evolve, "Explorando soluciones".to_string()),
        "tca_screen_observe" => (Phase::Desktop, "Mirando la pantalla".to_string()),
        "tca_screen_act" => (Phase::Desktop, "Actuando en el escritorio".to_string()),
        "tca_browser" => {
            let label = match text(args, "op").unwrap_or("tabs") {
                "read" | "text" | "dom-map" => "Leyendo una página",
                "click" => "Pulsando en la página",
                "type" => "Escribiendo en la página",
                "wait" => "Esperando a la página",
                "console" | "network" => "Revisando la página",
                "screenshot" => "Mirando la página",
                _ => "Navegando",
            };
            (Phase::Browser, label.to_string())
        }
        "tca_3d_studio" => {
            let label = match text(args, "mode").unwrap_or("sculpt") {
                "inspect" => "Inspeccionando la escena",
                "export" => "Exportando el modelo",
                "guide" => "Consultando la guía 3D",
                "status" => "Siguiendo el trabajo en Blender",
                "cancel" => "Deteniendo Blender",
                _ => match text(args, "stage") {
                    Some("detail") => "Esculpiendo detalles",
                    Some("polish") => "Puliendo el modelo",
                    _ => "Esculpiendo en Blender",
                },
            };
            (Phase::Blender, label.to_string())
        }
        "tca_sys_and_memory" => match text(args, "domain").unwrap_or("health") {
            "exec" | "job-start" => (
                Phase::Execute,
                shorten(
                    &exo_core::privacy::redact_secrets(text(args, "command").unwrap_or("")),
                    34,
                ),
            ),
            "job-read" | "job-list" => (Phase::Execute, "Siguiendo un trabajo".to_string()),
            "job-write" => (Phase::Execute, "Respondiendo a un programa".to_string()),
            "job-stop" => (Phase::Execute, "Deteniendo un trabajo".to_string()),
            "process-stop" => (Phase::Execute, "Deteniendo un programa".to_string()),
            "file-move" => (Phase::Edit, with("Moviendo", file(&["from"]))),
            "file-copy" => (Phase::Edit, with("Copiando", file(&["from"]))),
            "file-trash" => (Phase::Edit, with("A la Papelera:", file(&["from"]))),
            "file-undo" => (Phase::Edit, "Deshaciendo un cambio".to_string()),
            "result" => (Phase::Read, "Leyendo un resultado".to_string()),
            d if d.starts_with("memory") || d.starts_with("graph") => {
                (Phase::Orient, "Consultando la memoria".to_string())
            }
            _ => (Phase::Orient, "Mirando el sistema".to_string()),
        },
        _ => (Phase::Orient, "Trabajando".to_string()),
    }
}

/// How the call ended, for the Orb: its look and a few words. No words means that what it was
/// doing says enough.
pub fn outcome(phase: Phase, result: &Value, error: Option<&str>) -> (OrbState, String) {
    let errors = result["errorCount"].as_u64().unwrap_or(0)
        + [&result["steps"], &result["verify"]["steps"]]
            .into_iter()
            .filter_map(Value::as_array)
            .flatten()
            .filter_map(|s| s["errorCount"].as_u64())
            .sum::<u64>();
    let said = match error {
        None => {
            let said = match phase {
                _ if result["status"] == "done" && result["loop"].is_string() => {
                    "Trabajo terminado y comprobado"
                }
                _ if result["closed"].is_string() => "Tarea cerrada",
                Phase::Edit if result["applied"] == true => "Cambios aplicados",
                Phase::Compile | Phase::Test => "Todo correcto",
                Phase::Execute if result["state"] == "running" => "Sigue en marcha",
                Phase::Execute => "Comando terminado",
                Phase::Blender if result["stillRunning"] == true => "Blender sigue trabajando",
                Phase::Blender => "Modelo listo",
                _ => return (OrbState::Idle, String::new()),
            };
            return (OrbState::Done, said.to_string());
        }
        Some(_) if result["paused"].is_string() => "Trabajo en pausa: decide tú".to_string(),
        Some("Cancelled") => return (OrbState::Idle, "Cancelado".to_string()),
        Some("ConstitutionalBlocked")
            if result["error"]
                .as_str()
                .is_some_and(|e| e.contains("needs the user's permission")) =>
        {
            "Sin tu permiso, no se hace".to_string()
        }
        Some("ConstitutionalBlocked") => "Bloqueado por seguridad".to_string(),
        Some("PrivacyBlocked") => "Dato privado protegido".to_string(),
        Some("IntegrityMismatch") => "El archivo cambió mientras tanto".to_string(),
        Some("ResourceExhausted") => "Falta memoria libre".to_string(),
        Some("NotFound") => "No encontrado".to_string(),
        Some(_) if result["hint"].is_array() => "Falló, pero sé qué lo arregló".to_string(),
        Some(_) if result["rolledBack"] == true => "Falló: cambios revertidos".to_string(),
        Some(_) if errors == 1 => "1 error".to_string(),
        Some(_) if errors > 1 => format!("{errors} errores"),
        Some(_) => match result["exitCode"].as_i64() {
            Some(code) => format!("El comando falló ({code})"),
            None => "No ha salido bien".to_string(),
        },
    };
    (OrbState::Alert, said)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn labels_are_short_and_never_show_a_secret() {
        for (tool, args, want) in [
            (
                "tca_code_map",
                json!({ "target": "src/a/verify.rs" }),
                "Leyendo verify.rs",
            ),
            (
                "tca_batch",
                json!({ "ops": [{ "path": "x/b.rs" }] }),
                "Editando b.rs",
            ),
            (
                "tca_batch",
                json!({ "ops": [{}, {}] }),
                "Editando 2 cambios",
            ),
        ] {
            assert_eq!(describe(tool, &args).1, want);
        }
        let secret = json!({ "domain": "exec", "command": "API_KEY=hunter2hunter2 run" });
        let (phase, label) = describe("tca_sys_and_memory", &secret);
        assert!(
            phase == Phase::Execute && !label.contains("hunter2"),
            "{label}"
        );
        for tool in crate::catalog::build_tool_catalog() {
            let long = json!({ "target": "é".repeat(300), "command": "ñ".repeat(300) });
            assert!(
                describe(tool.name, &long).1.chars().count() <= 48,
                "{}",
                tool.name
            );
        }
    }

    #[test]
    fn the_file_in_hand_stays_while_it_is_checked() {
        let at = |tool: &str, args: Value| in_hand(tool, &args);
        let edit = json!({ "ops": [{ "path": "src/auth.rs" }, { "path": "b.rs" }] });
        assert_eq!(at("tca_batch", edit).as_deref(), Some("auth.rs"));
        assert_eq!(
            at("tca_code_map", json!({ "target": "C:\\x\\main.rs" })).as_deref(),
            Some("main.rs")
        );
        assert_eq!(at("tca_code_verify", json!({})), None);
        assert_eq!(at("tca_sys_and_memory", json!({ "domain": "exec" })), None);
        assert_eq!(
            at("tca_browser", json!({ "op": "tabs" })).as_deref(),
            Some("")
        );
        assert_eq!(
            at("tca_code_map", json!({ "target": "." })).as_deref(),
            Some("")
        );
    }

    #[test]
    fn outcomes_say_what_happened() {
        let said = |phase, result: Value, error| outcome(phase, &result, error);
        assert_eq!(
            said(Phase::Edit, json!({ "applied": false }), None).0,
            OrbState::Idle,
            "a preview is not a change"
        );
        assert_eq!(
            said(Phase::Compile, json!({}), None),
            (OrbState::Done, "Todo correcto".to_string())
        );
        let failed = Some("LogicalFailure");
        let steps = json!({ "steps": [{ "errorCount": 2 }, { "errorCount": 1 }] });
        assert_eq!(said(Phase::Compile, steps, failed).1, "3 errores");
        assert_eq!(
            said(Phase::Edit, json!({ "rolledBack": true }), failed).1,
            "Falló: cambios revertidos"
        );
        assert_eq!(
            said(Phase::Read, json!({}), Some("Cancelled")).0,
            OrbState::Idle
        );
    }

    #[test]
    fn a_call_claims_exactly_what_it_may_change() {
        let root = std::env::temp_dir().join(format!("tca_claims_{}", std::process::id()));
        let paths = ControlPaths::from_root(root.clone());
        let ws = root.to_string_lossy().to_string();
        let access = |tool: &str, mut args: Value| {
            args["ws"] = json!(ws);
            claims_for(&paths, tool, &args)
                .iter()
                .map(|(r, a)| (matches!(r, Resource::Project(_)), *a))
                .collect::<Vec<_>>()
        };
        use Access::{Read, Run, Write};
        assert_eq!(access("tca_code_map", json!({})), [(true, Read)]);
        assert_eq!(
            access("tca_code_edit_tx", json!({ "apply": true })),
            [(true, Write)]
        );
        assert_eq!(
            access("tca_code_verify", json!({})),
            [(true, Run), (false, Write)]
        );
        assert_eq!(
            access("tca_code_verify", json!({ "fix": true })),
            [(true, Write), (false, Write)]
        );
        assert_eq!(
            access("tca_batch", json!({})),
            [(true, Write), (false, Write)]
        );
        let exec = |c: &str| json!({ "domain": "exec", "command": c });
        assert_eq!(
            access("tca_sys_and_memory", exec("git status")),
            [(true, Run)]
        );
        assert_eq!(access("tca_sys_and_memory", exec("cargo test")).len(), 2);
        assert!(access("tca_sys_and_memory", json!({ "domain": "result" })).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }
}
