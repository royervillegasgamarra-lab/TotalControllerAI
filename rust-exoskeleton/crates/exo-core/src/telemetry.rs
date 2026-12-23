use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{ControlPaths, RING_BUFFER_KEEP_FRACTION};

const TELEMETRY_MAX_BYTES: u64 = 512 * 1024; // 512 KB O(1) ring cap

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SixClockEvent {
    pub at: String,
    pub op: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observe_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inference_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dispatch_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_response_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feedback_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

impl SixClockEvent {
    pub fn now(op: impl Into<String>) -> Self {
        Self {
            at: Utc::now().to_rfc3339(),
            op: op.into(),
            ..Default::default()
        }
    }
}

fn telemetry_handle() -> &'static Mutex<Option<(PathBuf, File)>> {
    static HANDLE: OnceLock<Mutex<Option<(PathBuf, File)>>> = OnceLock::new();
    HANDLE.get_or_init(|| Mutex::new(None))
}

pub fn record_six_clock(paths: &ControlPaths, event: &SixClockEvent) {
    static TELEMETRY_WRITES: AtomicU64 = AtomicU64::new(0);
    let Ok(line) = serde_json::to_string(event) else {
        return;
    };
    if cfg!(test) {
        let opened = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&paths.telemetry_file)
            .or_else(|_| {
                fs::create_dir_all(&paths.memory_dir)?;
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&paths.telemetry_file)
            });
        if let Ok(mut file) = opened {
            let _ = writeln!(file, "{line}");
        } else {
            return;
        }
    } else if let Ok(mut guard) = telemetry_handle().lock() {
        let needs_open = guard
            .as_ref()
            .is_none_or(|(p, _)| p != &paths.telemetry_file);
        if needs_open {
            let opened = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&paths.telemetry_file)
                .or_else(|_| {
                    fs::create_dir_all(&paths.memory_dir)?;
                    OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&paths.telemetry_file)
                });
            match opened {
                Ok(f) => *guard = Some((paths.telemetry_file.clone(), f)),
                Err(_) => return,
            }
        }
        if let Some((_, file)) = guard.as_mut() {
            let _ = writeln!(file, "{line}");
        }
    }
    // O(1) disk bound on telemetry log (checked periodically to avoid per-call stat overhead)
    let n = TELEMETRY_WRITES.fetch_add(1, Ordering::Relaxed);
    if n.is_multiple_of(32)
        && let Ok(meta) = fs::metadata(&paths.telemetry_file)
        && meta.len() > TELEMETRY_MAX_BYTES
    {
        if let Ok(mut guard) = telemetry_handle().lock() {
            *guard = None;
        }
        if let Ok(raw) = fs::read_to_string(&paths.telemetry_file) {
            let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
            let keep = ((lines.len() as f64) * RING_BUFFER_KEEP_FRACTION)
                .ceil()
                .max(1.0) as usize;
            let start = lines.len().saturating_sub(keep);
            let mut out = String::new();
            for l in &lines[start..] {
                out.push_str(l);
                out.push('\n');
            }
            let _ = fs::write(&paths.telemetry_file, out);
        }
    }
}

pub fn read_recent_telemetry(paths: &ControlPaths, limit: usize) -> Vec<Value> {
    let Ok(raw) = fs::read_to_string(&paths.telemetry_file) else {
        return Vec::new();
    };
    let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
    let start = lines.len().saturating_sub(limit);
    lines[start..]
        .iter()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}
