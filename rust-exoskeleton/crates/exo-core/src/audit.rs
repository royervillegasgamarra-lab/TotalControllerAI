//! What was done in the user's name: one line per action, each tied to the one before by its hash,
//! so a line that is changed or taken out later shows.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};

use serde_json::{Value, json};

use crate::config::ControlPaths;
use crate::governance::compute_intent_digest;
use crate::privacy::redact_secrets;
use crate::risk::Level;
use crate::{ExoError, Result};

const MAX_BYTES: u64 = 4 * 1024 * 1024;
const DOMAIN: &str = "audit";

/// Outcome of asking, or of not having to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    NotNeeded,
    UserYes,
    UserSession,
    UserNo,
    /// `TOTALCONTROLLER_POLICY=unrestricted`, set by the user outside.
    Unrestricted,
}

impl Decision {
    fn as_str(self) -> &'static str {
        match self {
            Self::NotNeeded => "not-needed",
            Self::UserYes => "user-yes",
            Self::UserSession => "user-session",
            Self::UserNo => "user-no",
            Self::Unrestricted => "unrestricted",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Entry<'a> {
    pub level: Level,
    pub tool: &'a str,
    pub what: &'a str,
    pub decision: Decision,
    pub ok: bool,
    /// How to take it back, when there is a way.
    pub undo: Option<String>,
}

fn path(paths: &ControlPaths) -> std::path::PathBuf {
    paths.control_root.join("audit").join("actions.jsonl")
}

fn last_hash(file: &mut File) -> Result<String> {
    let len = file.metadata()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(8 * 1024)))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    let tail = String::from_utf8_lossy(&tail);
    Ok(tail
        .lines()
        .next_back()
        .and_then(|l| serde_json::from_str::<Value>(l).ok())
        .and_then(|v| v["hash"].as_str().map(str::to_string))
        .unwrap_or_default())
}

pub fn record(paths: &ControlPaths, entry: &Entry) -> Result<()> {
    let path = path(paths);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(&path)?;
    // Several sessions write to the same chain.
    file.lock()?;
    let mut previous = last_hash(&mut file)?;
    if file.metadata()?.len() > MAX_BYTES {
        // The new file starts with the last hash of the old one, so the chain goes on.
        fs::copy(&path, path.with_extension("1.jsonl"))?;
        file.set_len(0)?;
        previous = format!("continues:{previous}");
    }
    let what: String = redact_secrets(entry.what).chars().take(400).collect();
    let mut line = json!({
        "at": chrono::Local::now().to_rfc3339(),
        "pid": std::process::id(),
        "level": entry.level,
        "tool": entry.tool,
        "what": what,
        "decision": entry.decision.as_str(),
        "ok": entry.ok,
        "undo": entry.undo,
        "prev": previous,
    });
    line["hash"] = json!(compute_intent_digest(DOMAIN, &line.to_string()));
    file.write_all(format!("{line}\n").as_bytes())?;
    Ok(())
}

/// The last `limit` actions, newest first, and whether the whole file is as it was written.
pub fn read(paths: &ControlPaths, limit: usize) -> Result<Value> {
    let raw = match fs::read_to_string(path(paths)) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(ExoError::Io(e)),
    };
    let mut broken_at = None;
    let mut previous: Option<String> = None;
    let mut entries = Vec::new();
    for (i, line) in raw.lines().enumerate() {
        let mut entry: Value = serde_json::from_str(line).unwrap_or_default();
        let hash = entry
            .as_object_mut()
            .and_then(|m| m.remove("hash"))
            .and_then(|h| h.as_str().map(str::to_string))
            .unwrap_or_default();
        let linked = previous.as_ref().is_none_or(|p| entry["prev"] == json!(p));
        if broken_at.is_none()
            && !(linked && hash == compute_intent_digest(DOMAIN, &entry.to_string()))
        {
            broken_at = Some(i + 1);
        }
        previous = Some(hash);
        if let Some(map) = entry.as_object_mut() {
            map.remove("prev");
            map.retain(|_, v| !v.is_null());
        }
        entries.push(entry);
    }
    let total = entries.len();
    entries.reverse();
    entries.truncate(limit);
    Ok(json!({
        "ok": true,
        "total": total,
        "intact": broken_at.is_none(),
        "firstBrokenLine": broken_at,
        "entries": entries,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_changed_or_missing_line_shows() {
        let root = std::env::temp_dir().join(format!("tca_audit_{}", std::process::id()));
        let paths = ControlPaths::from_root(root.clone());
        for what in ["one", "two API_KEY=hunter2hunter2", "three"] {
            let entry = Entry {
                level: Level::Execute,
                tool: "t",
                what,
                decision: Decision::NotNeeded,
                ok: true,
                undo: None,
            };
            record(&paths, &entry).expect("record");
        }
        let good = read(&paths, 2).expect("read");
        assert_eq!((&good["intact"], &good["total"]), (&json!(true), &json!(3)));
        assert_eq!(good["entries"][0]["what"], "three");
        let raw = fs::read_to_string(path(&paths)).expect("raw");
        assert!(!raw.contains("hunter2"));

        fs::write(path(&paths), raw.replace("two", "TWO")).expect("write");
        assert_eq!(read(&paths, 1).expect("read")["firstBrokenLine"], 2);
        let without: Vec<&str> = raw
            .lines()
            .enumerate()
            .filter(|(i, _)| *i != 1)
            .map(|(_, l)| l)
            .collect();
        fs::write(path(&paths), without.join("\n")).expect("write");
        assert_eq!(read(&paths, 1).expect("read")["intact"], false);
        let _ = fs::remove_dir_all(root);
    }
}
