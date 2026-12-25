//! Controlling a browser through the DevTools protocol, without the user's mouse.
//!
//! `integrations/cdp-bridge.mjs` runs in Node.js for as long as the session: the first request pays
//! for its start, and it keeps the console and the network of each tab between requests.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use exo_core::config::{ControlPaths, find_tool_binary};
use exo_core::privacy::redact_secrets;
use exo_core::proc::env_deadline;
use exo_core::task;
use exo_core::{ExoError, Result};
use serde_json::{Value, json};

/// Longest a browser operation may take beyond the wait the caller asked for.
const BROWSER_DEADLINE_MS: u64 = 45_000;

struct Bridge {
    script: PathBuf,
    child: Child,
    input: ChildStdin,
    answers: Receiver<Value>,
    next_id: u64,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        // The browser is a process of its own and stays.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

static BRIDGE: Mutex<Option<Bridge>> = Mutex::new(None);

impl Bridge {
    fn start(script: PathBuf) -> Result<Self> {
        let mut child = Command::new(resolve_node_exe())
            .arg(&script)
            .arg("--serve")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| ExoError::NotFound(format!("Node.js could not start: {e}")))?;
        let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(ExoError::InvalidInput("no pipes to Node.js".to_string()));
        };
        let (tx, answers) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(|l| l.ok()) {
                if let Ok(answer) = serde_json::from_str(&line)
                    && tx.send(answer).is_err()
                {
                    break;
                }
            }
        });
        Ok(Self {
            script,
            child,
            input,
            answers,
            next_id: 1,
        })
    }

    /// `None` when the bridge is gone, and then nothing was done.
    fn send(&mut self, request: &Value) -> Option<u64> {
        let id = self.next_id;
        self.next_id += 1;
        let mut request = request.clone();
        request["id"] = json!(id);
        self.input
            .write_all(format!("{request}\n").as_bytes())
            .and_then(|()| self.input.flush())
            .ok()
            .map(|()| id)
    }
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

/// Whether an operation may open a browser when there is none. What only looks, or closes, must
/// not leave one running: it takes hundreds of MB.
fn may_launch(op: &str, asked: Option<bool>) -> bool {
    asked.unwrap_or(matches!(op, "navigate" | "click" | "type" | "eval"))
}

/// Does one operation. `request` holds the arguments of the tool as they came.
pub fn run_browser(paths: &ControlPaths, request: &Value) -> Result<Value> {
    let started = Instant::now();
    let script = paths
        .control_root
        .join("integrations")
        .join("cdp-bridge.mjs");
    if !script.is_file() {
        return Err(ExoError::NotFound(format!(
            "CDP bridge script not found at {}",
            script.display()
        )));
    }
    let op = request["op"].as_str().unwrap_or("tabs").to_lowercase();
    let mut request = request.clone();
    request["autoLaunch"] = json!(may_launch(&op, request["autoLaunch"].as_bool()));
    let request = &request;
    let wait = request["waitMs"].as_u64().unwrap_or(0).min(60_000);
    let deadline = env_deadline("TOTALCONTROLLER_BROWSER_TIMEOUT_MS", BROWSER_DEADLINE_MS)
        + Duration::from_millis(wait);

    let mut slot = BRIDGE.lock().unwrap_or_else(PoisonError::into_inner);
    if slot.as_ref().is_some_and(|b| b.script != script) {
        *slot = None;
    }
    let mut id = slot.as_mut().and_then(|b| b.send(request));
    if id.is_none() {
        id = slot.insert(Bridge::start(script)?).send(request);
    }
    let (Some(bridge), Some(id)) = (slot.as_mut(), id) else {
        *slot = None;
        return Err(ExoError::InvalidInput(
            "the browser bridge does not start".to_string(),
        ));
    };
    let mut answer = loop {
        match bridge.answers.recv_timeout(Duration::from_millis(50)) {
            Ok(answer) if answer["id"] == id => break answer,
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => {
                let cancelled = task::is_cancelled();
                if !cancelled && started.elapsed() < deadline {
                    continue;
                }
                *slot = None;
                task::check()?;
                return Err(ExoError::InvalidInput(format!(
                    "Browser operation '{op}' exceeded its {} ms deadline and was stopped. The page may have already received the action: check it with op='dom-map' or 'screenshot' before repeating.",
                    deadline.as_millis()
                )));
            }
            Err(RecvTimeoutError::Disconnected) => {
                *slot = None;
                return Err(ExoError::InvalidInput(format!(
                    "the browser bridge ended during '{op}'; check the page before repeating it"
                )));
            }
        }
    };
    if answer["ok"] != true {
        let why = answer["error"]
            .as_str()
            .unwrap_or("the browser operation failed");
        return Err(ExoError::InvalidInput(redact_secrets(why)));
    }
    if let Some(map) = answer.as_object_mut() {
        map.remove("id");
    }
    answer["elapsedMs"] = json!(started.elapsed().as_millis() as u64);
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looking_never_opens_a_browser_unless_asked() {
        for op in [
            "tabs",
            "dom-map",
            "text",
            "wait",
            "console",
            "network",
            "screenshot",
            "close",
        ] {
            assert!(!may_launch(op, None), "{op}");
            assert!(may_launch(op, Some(true)), "{op}");
        }
        assert!(may_launch("navigate", None));
        assert!(!may_launch("navigate", Some(false)));
    }

    #[test]
    fn without_a_browser_tabs_is_empty_and_reading_says_how_to_open_one() {
        // A port where nobody listens: it was free a moment ago.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("port")
            .port();
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let paths = ControlPaths::from_root(root);
        let tabs = run_browser(&paths, &json!({ "op": "tabs", "port": port })).expect("tabs");
        assert_eq!(
            (&tabs["count"], &tabs["running"], &tabs["autoLaunched"]),
            (&json!(0), &json!(false), &json!(false)),
            "{tabs}"
        );
        let err = run_browser(&paths, &json!({ "op": "dom-map", "port": port }))
            .expect_err("nothing to read")
            .to_string();
        assert!(err.contains("op='launch'"), "{err}");
        // Still nobody: neither of them started a browser.
        assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err());
    }
}
