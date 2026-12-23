//! What stands between a call and its effect: how far it reaches, whether the user has to agree, and
//! the note of what was done.

use std::sync::atomic::{AtomicBool, Ordering};

use exo_core::audit::{self, Decision, Entry};
use exo_core::config::ControlPaths;
use exo_core::governance::PolicyTier;
use exo_core::policy::is_read_only_call;
use exo_core::risk::{Level, Risk, of_command, of_label, outside_source};
use exo_core::task::{self, Phase};
use exo_core::{ExoError, Result};
use exo_desktop::actions::{DesktopMode, touches};
use exo_desktop::confirm::{Answer, Question, ask};
use serde_json::Value;

use crate::calls::describe;

/// The user said yes to ordinary commands for the rest of the session, outside text or not.
static COMMANDS_ALLOWED: AtomicBool = AtomicBool::new(false);

/// A call that may go on, and what will be written about it.
pub struct Pass {
    level: Level,
    what: String,
    decision: Decision,
}

fn text<'a>(args: &'a Value, key: &str) -> &'a str {
    args[key].as_str().unwrap_or("").trim()
}

/// How far a call reaches, what exactly it does and whether it runs something of the model's.
fn judge(tool: &str, args: &Value) -> (Risk, String, bool) {
    let command = |c: &str| (of_command(c), c.to_string(), true);
    let label = || describe(tool, args).1;
    match tool {
        "tca_sys_and_memory" => match text(args, "domain") {
            "exec" | "job-start" => command(text(args, "command")),
            "job-write" => {
                let id = text(args, "id");
                let into = exo_system::jobs::command_of(id).unwrap_or_default();
                let (risk, typed, _) = command(text(args, "input"));
                (risk, format!("En «{into}» se escribe:\n{typed}"), true)
            }
            "process-stop" => (
                Risk::new(Level::Destructive, "Detiene un programa"),
                {
                    let number = |key: &str| args[key].as_u64().unwrap_or(0);
                    let pid = number("pid");
                    exo_system::process_name(pid as u32, number("startedAt"))
                        .map_or_else(|e| e.to_string(), |name| format!("{name} (proceso {pid})"))
                },
                false,
            ),
            _ => (Risk::new(Level::Reversible, ""), label(), false),
        },
        "tca_screen_act" => {
            let mut worst = Risk::new(Level::Execute, "");
            let mut what = label();
            let acts = matches!(
                DesktopMode::parse(args["mode"].as_str()),
                Ok(DesktopMode::Drive | DesktopMode::Background)
            );
            let mut runs = false;
            if acts && let Ok(action) = crate::parse_mcp_desktop_action(args) {
                let touched = touches(&action);
                let labels = touched
                    .labels
                    .into_iter()
                    .filter_map(|l| Some((of_label(&l)?, format!("Pulsar «{l}»"))));
                let commands = touched.commands.into_iter().map(|c| {
                    (
                        of_command(&c),
                        format!("Abrir o escribir en un terminal:\n{c}"),
                    )
                });
                for (risk, detail) in commands {
                    runs = true;
                    if risk.level >= worst.level {
                        (worst, what) = (risk, detail);
                    }
                }
                for (risk, detail) in labels {
                    if risk.level > worst.level {
                        (worst, what) = (risk, detail);
                    }
                }
            }
            (worst, what, runs)
        }
        // Python with the reach of the user.
        "tca_3d_studio" if !text(args, "script").is_empty() => (
            Risk::new(Level::Execute, "Ejecuta un guion de Python en Blender"),
            text(args, "script").to_string(),
            true,
        ),
        "tca_browser" => {
            let script = text(args, "script");
            let sends = [
                "fetch",
                "xmlhttprequest",
                "sendbeacon",
                "submit",
                "click",
                "websocket",
            ]
            .iter()
            .any(|w| script.to_lowercase().contains(w));
            if text(args, "op") == "eval" && sends {
                let why = "Ejecuta en la página un guion que puede enviar datos o pulsar botones";
                (Risk::new(Level::External, why), script.to_string(), true)
            } else {
                (Risk::new(Level::Execute, ""), label(), false)
            }
        }
        "tca_code_verify" | "tca_loop" => (Risk::new(Level::Execute, ""), label(), false),
        _ => (Risk::new(Level::Reversible, ""), label(), false),
    }
}

/// Lets a call go on, asking the user when its reach calls for it.
pub fn enter(paths: &ControlPaths, tool: &str, args: &Value) -> Result<Pass> {
    if is_read_only_call(tool, args) {
        return Ok(Pass {
            level: Level::Observe,
            what: String::new(),
            decision: Decision::NotNeeded,
        });
    }
    let (risk, what, runs) = judge(tool, args);
    permit(paths, tool, &risk, &what, runs)
}

/// The same for an effect that is only known halfway through a call.
pub fn permit(
    paths: &ControlPaths,
    tool: &str,
    risk: &Risk,
    what: &str,
    runs: bool,
) -> Result<Pass> {
    let outside = outside_source();
    let reach = risk.level >= Level::External;
    let doubtful =
        runs && !risk.known && outside.is_some() && !COMMANDS_ALLOWED.load(Ordering::SeqCst);
    let mut pass = Pass {
        level: risk.level,
        what: what.to_string(),
        decision: Decision::NotNeeded,
    };
    if !reach && !doubtful {
        return Ok(pass);
    }
    if PolicyTier::env_is_unrestricted() {
        pass.decision = Decision::Unrestricted;
        return Ok(pass);
    }
    let question = Question {
        why: if reach || !risk.why.is_empty() {
            risk.why.to_string()
        } else {
            "Ejecuta una acción".to_string()
        },
        detail: exo_core::privacy::redact_secrets(what),
        note: outside.as_ref().map(|from| {
            format!(
                "En esta sesión el asistente ha leído texto de fuera ({from}), que podría darle órdenes. Permite solo lo que hayas pedido tú."
            )
        }),
        offer_session: !reach,
    };
    // Tests never put a window on the screen.
    let answer = if cfg!(test) {
        Answer::Nobody
    } else {
        ask(&question)
    };
    pass.decision = match answer {
        Answer::Once => Decision::UserYes,
        Answer::Session => {
            COMMANDS_ALLOWED.store(true, Ordering::SeqCst);
            Decision::UserSession
        }
        Answer::No | Answer::Nobody => {
            pass.decision = Decision::UserNo;
            leave(paths, tool, pass, false, None);
            task::check()?;
            let how = if answer == Answer::No {
                "the user said no"
            } else {
                "nobody answered the question on the screen"
            };
            let instead = if risk.level == Level::Destructive {
                " To delete files, domain 'file-trash' sends them to the Recycle Bin without asking."
            } else {
                ""
            };
            return Err(ExoError::ConstitutionalBlocked(format!(
                "Nothing was done: it needs the user's permission and {how}. Do not try the same thing another way; tell them what you need and why.{instead}"
            )));
        }
    };
    let (phase, label) = describe(tool, &Value::Null);
    task::report(
        if phase == Phase::Waiting {
            Phase::Execute
        } else {
            phase
        },
        label,
        None,
    );
    Ok(pass)
}

/// Writes down what was done. A note that cannot be written does not undo the work.
pub fn leave(paths: &ControlPaths, tool: &str, pass: Pass, ok: bool, undo: Option<String>) {
    if pass.level == Level::Observe {
        return;
    }
    let _ = audit::record(
        paths,
        &Entry {
            level: pass.level,
            tool,
            what: &pass.what,
            decision: pass.decision,
            ok,
            undo,
        },
    );
}

/// How to take back what a call did, from its result.
pub fn undo_of(result: &Value) -> Option<String> {
    let checkpoint = [result, &result["result"], &result["edit"]]
        .into_iter()
        .find_map(|v| v["checkpointId"].as_str());
    checkpoint
        .map(|id| format!("tca_checkpoint restore {id}"))
        .or_else(|| {
            result["undoId"]
                .as_str()
                .map(|id| format!("file-undo {id}"))
        })
        .or_else(|| result["sceneBackup"].as_str().map(|p| format!("open {p}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn what_reaches_far_stops_without_a_person_and_is_written_down() {
        let root = std::env::temp_dir().join(format!("tca_gate_{}", std::process::id()));
        let paths = ControlPaths::from_root(root.clone());
        let run = |tool: &str, args: Value| enter(&paths, tool, &args);
        let exec = |c: &str| json!({ "domain": "exec", "command": c });
        assert!(run("tca_sys_and_memory", exec("git push")).is_err());
        let refused = run("tca_sys_and_memory", exec("Remove-Item x"))
            .err()
            .expect("no");
        assert!(refused.to_string().contains("file-trash"));
        assert!(
            run(
                "tca_browser",
                json!({ "op": "eval", "script": "fetch('/x')" })
            )
            .is_err()
        );
        assert!(run("tca_sys_and_memory", json!({ "domain": "process-stop" })).is_err());
        assert!(run("tca_code_edit_tx", json!({})).is_ok());
        assert_eq!(
            run("tca_code_map", json!({})).expect("read").level,
            Level::Observe
        );
        // Ordinary commands go on; the ones that are not known stop once outside text was read.
        assert!(run("tca_sys_and_memory", exec("python x.py")).is_ok());
        let log = audit::read(&paths, 10).expect("audit");
        assert_eq!((&log["total"], &log["intact"]), (&json!(4), &json!(true)));
        assert_eq!(log["entries"][0]["decision"], "user-no");
        let _ = std::fs::remove_dir_all(root);
    }
}
