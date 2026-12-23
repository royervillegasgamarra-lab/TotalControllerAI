//! O(1)-Bounded Trajectory Ledger (`memory/trajectories.jsonl`), Fixed-Size Tool Stats
//! (`memory/tool-stats.json`), Deterministic Zero-LLM Micro-Reflector, and Compiled Macro
//! Registry (`memory/compiled-macros.json`, capped at 32 macros with LRU eviction).

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::Result;
use crate::config::{ControlPaths, RING_BUFFER_KEEP_FRACTION, RING_BUFFER_MAX_BYTES};
use crate::memory::upsert_graph_knowledge;

pub const MAX_COMPILED_MACROS: usize = 32;
pub const RECOVERY_WINDOW_MS: u64 = 120_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrajectoryRecord {
    pub ts: String,
    pub tool: String,
    pub ws: String,
    pub latency_ms: u64,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovered_by: Option<String>,
    #[serde(flatten)]
    pub metrics: CallMetrics,
}

/// What a call cost the model and how it failed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CallMetrics {
    /// Size of the arguments the model wrote.
    pub bytes_in: u64,
    /// Size of the text the model received.
    pub bytes_out: u64,
    /// Size of that text had nothing been condensed or cut.
    pub raw_bytes: u64,
    /// Whether that text was cut to fit the budget.
    pub truncated: bool,
    /// `understand`, `edit`, `verify`, `execute`, `desktop`, `browser`, `studio3d` or `other`.
    pub phase: String,
    /// The error without paths, names or numbers, so equal failures can be counted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_sig: Option<String>,
    /// Version and hash of the binary that served the call.
    pub engine: String,
}

/// Stage of the engineering loop a canonical tool belongs to.
pub fn phase_of(canonical_tool: &str) -> &'static str {
    match canonical_tool {
        "tca_orient" | "tca_code_map" | "tca_code_localize" | "tca_code_search"
        | "tca_code_impact" | "tca_code_lsp" | "tca_code_cbm_query" => "understand",
        "tca_code_edit_tx" | "tca_code_ast_rewrite" | "tca_checkpoint" => "edit",
        "tca_code_verify" => "verify",
        "tca_batch" | "tca_solve" | "tca_sys_and_memory" => "execute",
        "tca_screen_observe" | "tca_screen_act" => "desktop",
        "tca_browser" => "browser",
        "tca_3d_studio" => "studio3d",
        _ => "other",
    }
}

/// Reduces an error to its shape: quoted text and paths become `*`, numbers become `#`.
pub fn error_signature(message: &str) -> String {
    let first = message.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let mut shape = String::new();
    let mut closing: Option<char> = None;
    let mut prev = ' ';
    for c in crate::privacy::redact_secrets(first).chars() {
        if let Some(end) = closing {
            if c == end {
                closing = None;
            }
        } else if matches!(c, '\'' | '"' | '`') && !prev.is_alphanumeric() {
            closing = Some(c);
            shape.push('*');
        } else {
            shape.push(c);
        }
        prev = c;
    }
    let words: Vec<String> = shape
        .split_whitespace()
        .map(|w| {
            if w.contains(['/', '\\']) {
                return "*".to_string();
            }
            let mut out = String::new();
            for c in w.chars() {
                if !c.is_ascii_digit() {
                    out.push(c);
                } else if !out.ends_with('#') {
                    out.push('#');
                }
            }
            out
        })
        .collect();
    words.join(" ").chars().take(120).collect()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolStatEntry {
    pub calls: u64,
    pub fail_rate: f64,
    pub p50_ms: u64,
    pub p95_ms: u64,
    #[serde(default)]
    pub avg_bytes_out: u64,
    #[serde(default)]
    pub truncated_rate: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_recovery: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RotationReport {
    pub distilled_records: usize,
    pub kept_records: usize,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub tools_tracked: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompiledMacro {
    pub id: String,
    pub ws: String,
    pub steps: Vec<String>,
    pub occurrences: u32,
    pub success_rate: f64,
    pub created_at: String,
    pub last_used_at: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MicroReflectOutcome {
    pub recovered_by: Option<String>,
    pub upserted_recovery_edge: bool,
    pub promoted_macro_id: Option<String>,
}

#[derive(Debug, Clone)]
struct LastFailureEvent {
    tool: String,
    target: String,
    ws: String,
    error_kind: String,
    at_unix_ms: u64,
}

#[derive(Debug, Default)]
pub struct MicroReflector {
    last_failure: Option<LastFailureEvent>,
    /// Contiguous successful tool calls per workspace (reset on failure to ensure 100% success)
    success_streaks: HashMap<String, Vec<String>>,
    /// Occurrence counts of contiguous 3..=6 step sequences keyed by `(ws, seq_key)`
    seq_counts: HashMap<(String, String), u32>,
}

static GLOBAL_REFLECTOR: OnceLock<Mutex<MicroReflector>> = OnceLock::new();

fn global_reflector() -> &'static Mutex<MicroReflector> {
    GLOBAL_REFLECTOR.get_or_init(|| Mutex::new(MicroReflector::default()))
}

fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn macro_id_for_sequence(ws: &str, steps: &[String]) -> String {
    let mut h = Sha256::new();
    h.update(ws.as_bytes());
    h.update(b":");
    h.update(steps.join("->").as_bytes());
    let hex = format!("{:x}", h.finalize());
    format!("macro_{}", &hex[..12])
}

pub fn compiled_macros_path(paths: &ControlPaths) -> PathBuf {
    paths.memory_dir.join("compiled-macros.json")
}

fn is_homogeneous_steps(steps: &[String]) -> bool {
    steps.len() < 2 || steps.iter().all(|s| s == &steps[0])
}

pub fn load_compiled_macros(paths: &ControlPaths) -> Result<Vec<CompiledMacro>> {
    let p = compiled_macros_path(paths);
    if !p.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(&p)?;
    let parsed: Vec<CompiledMacro> = serde_json::from_str(&raw).unwrap_or_default();
    Ok(parsed
        .into_iter()
        .filter(|m| !is_homogeneous_steps(&m.steps))
        .collect())
}

fn save_compiled_macros(paths: &ControlPaths, macros: &[CompiledMacro]) -> Result<()> {
    fs::create_dir_all(&paths.memory_dir)?;
    let p = compiled_macros_path(paths);
    let tmp = paths
        .memory_dir
        .join(format!(".compiled-macros.{}.tmp", std::process::id()));
    let raw = serde_json::to_string_pretty(macros)?;
    fs::write(&tmp, &raw)?;
    if fs::rename(&tmp, &p).is_err() {
        fs::copy(&tmp, &p)?;
        let _ = fs::remove_file(&tmp);
    }
    Ok(())
}

/// Registers or refreshes a declarative compiled macro in `memory/compiled-macros.json`,
/// enforcing the strict cap of `MAX_COMPILED_MACROS` (32) with LRU eviction by `last_used_at`.
pub fn upsert_compiled_macro(
    paths: &ControlPaths,
    ws: &str,
    steps: &[String],
    occurrences: u32,
) -> Result<CompiledMacro> {
    if is_homogeneous_steps(steps) {
        return Err(crate::ExoError::InvalidInput(
            "Skipping trivial single-tool homogeneous macro sequence".to_string(),
        ));
    }
    let mut list = load_compiled_macros(paths)?;
    let now = Utc::now().to_rfc3339();
    let id = macro_id_for_sequence(ws, steps);

    let entry = if let Some(existing) = list.iter_mut().find(|m| m.id == id) {
        existing.occurrences = existing.occurrences.max(occurrences);
        existing.last_used_at = now;
        existing.success_rate = 1.0;
        existing.clone()
    } else {
        let created = CompiledMacro {
            id: id.clone(),
            ws: ws.to_string(),
            steps: steps.to_vec(),
            occurrences,
            success_rate: 1.0,
            created_at: now.clone(),
            last_used_at: now,
        };
        list.push(created.clone());
        created
    };

    // LRU eviction: keep the 32 most recently used macros
    if list.len() > MAX_COMPILED_MACROS {
        list.sort_by(|a, b| {
            b.last_used_at
                .cmp(&a.last_used_at)
                .then_with(|| b.occurrences.cmp(&a.occurrences))
                .then_with(|| a.id.cmp(&b.id))
        });
        list.truncate(MAX_COMPILED_MACROS);
    }

    save_compiled_macros(paths, &list)?;
    Ok(entry)
}

/// Input payload for deterministic zero-LLM `MicroReflector::observe_call_at`.
#[derive(Debug, Clone, Copy)]
pub struct CallObservation<'a> {
    pub tool: &'a str,
    pub ws: &'a str,
    pub target: &'a str,
    pub ok: bool,
    pub error_kind: Option<&'a str>,
    pub now_ms: u64,
}

impl MicroReflector {
    /// Observes a single tool call outcome deterministically (zero LLM cost):
    /// 1. If call `T-1` failed on `(tool, target)` and call `T` succeeded on the same target/workspace
    ///    within 120s, upserts a `recovered_by` edge into the BM25 Knowledge Graph.
    /// 2. Tracks contiguous 3..=6 step successful sequences; when any sequence occurs >= 3 times
    ///    with 100% success, registers a candidate declarative macro in `memory/compiled-macros.json`.
    pub fn observe_call_at(
        &mut self,
        paths: &ControlPaths,
        obs: &CallObservation<'_>,
    ) -> MicroReflectOutcome {
        let tool = obs.tool;
        let ws = obs.ws;
        let target = obs.target;
        let ok = obs.ok;
        let error_kind = obs.error_kind;
        let now_ms = obs.now_ms;
        let ws_key = if ws.trim().is_empty() {
            "global".to_string()
        } else {
            ws.trim().to_string()
        };
        let target_clean = target.trim().to_string();

        if !ok {
            self.last_failure = Some(LastFailureEvent {
                tool: tool.to_string(),
                target: target_clean,
                ws: ws_key.clone(),
                error_kind: error_kind.unwrap_or("Error").to_string(),
                at_unix_ms: now_ms,
            });
            // Reset contiguous success streak for this workspace on failure
            self.success_streaks.remove(&ws_key);
            return MicroReflectOutcome {
                recovered_by: None,
                upserted_recovery_edge: false,
                promoted_macro_id: None,
            };
        }

        // 1. Failure -> Recovery detection within 120s on same target or workspace
        let mut recovered_by = None;
        let mut upserted_recovery_edge = false;
        if let Some(prev) = self.last_failure.take() {
            let within_window = now_ms.saturating_sub(prev.at_unix_ms) <= RECOVERY_WINDOW_MS;
            let same_scope = prev.ws.eq_ignore_ascii_case(&ws_key)
                || (!prev.target.is_empty()
                    && !target_clean.is_empty()
                    && prev.target.eq_ignore_ascii_case(&target_clean));
            if within_window && same_scope {
                let rec_label = if target_clean.is_empty() {
                    tool.to_string()
                } else {
                    format!("{tool}({target_clean})")
                };
                let fail_id = format!("fail:{}:{}", prev.tool, prev.error_kind);
                let summary = format!(
                    "{} failed ({}) on '{}'; recovered by {} in workspace '{}'",
                    prev.tool, prev.error_kind, prev.target, rec_label, ws_key
                );
                let tags = vec![
                    "auto-reflect".to_string(),
                    "recovery".to_string(),
                    prev.tool.clone(),
                    tool.to_string(),
                    ws_key.clone(),
                ];
                if upsert_graph_knowledge(
                    paths,
                    &fail_id,
                    "recovery",
                    &summary,
                    &tags,
                    Some(("recovered_by", tool, Some(&rec_label))),
                )
                .is_ok()
                {
                    upserted_recovery_edge = true;
                }
                recovered_by = Some(rec_label);
            } else if within_window {
                // Keep unrelated recent failure alive for its own workspace
                self.last_failure = Some(prev);
            }
        }

        // 2. Repeated 3..=6 step 100%-successful tool sequence macro detector
        let streak = self.success_streaks.entry(ws_key.clone()).or_default();
        streak.push(tool.to_string());
        if streak.len() > 24 {
            let drain_n = streak.len() - 24;
            streak.drain(0..drain_n);
        }

        let mut promoted_macro_id = None;
        let len = streak.len();
        // Check window lengths 3..=6 ending at the latest call
        for win in 3..=6usize {
            if len < win {
                break;
            }
            let slice = &streak[(len - win)..len];
            // Only promote true multi-tool workflows (skip homogeneous single-tool polling loops)
            if is_homogeneous_steps(slice) {
                continue;
            }
            let seq_key = slice.join("->");
            let count = self
                .seq_counts
                .entry((ws_key.clone(), seq_key))
                .or_insert(0);
            *count = count.saturating_add(1);
            if (*count == 3 || (*count > 3 && (*count).is_multiple_of(5)))
                && let Ok(m) = upsert_compiled_macro(paths, &ws_key, slice, *count)
            {
                promoted_macro_id = Some(m.id);
            }
        }

        // Bound in-memory sequence map to avoid unbounded RAM in 100,000-call sessions
        if self.seq_counts.len() > 512 {
            self.seq_counts.retain(|_, v| *v >= 2);
            if self.seq_counts.len() > 512 {
                self.seq_counts.clear();
            }
        }

        MicroReflectOutcome {
            recovered_by,
            upserted_recovery_edge,
            promoted_macro_id,
        }
    }
}

/// Runs the global deterministic Micro-Reflector + records the compact trajectory entry.
#[allow(clippy::too_many_arguments)]
pub fn record_mcp_trajectory_and_reflect(
    paths: &ControlPaths,
    tool: &str,
    ws: &str,
    target: &str,
    latency_ms: u64,
    ok: bool,
    error_kind: Option<String>,
    metrics: CallMetrics,
) -> MicroReflectOutcome {
    let now_ms = unix_ms_now();
    let outcome = if let Ok(mut guard) = global_reflector().lock() {
        guard.observe_call_at(
            paths,
            &CallObservation {
                tool,
                ws,
                target,
                ok,
                error_kind: error_kind.as_deref(),
                now_ms,
            },
        )
    } else {
        MicroReflectOutcome {
            recovered_by: None,
            upserted_recovery_edge: false,
            promoted_macro_id: None,
        }
    };

    let mut rec = TrajectoryLedger::make_record(
        tool,
        ws,
        latency_ms,
        ok,
        error_kind,
        outcome.recovered_by.clone(),
    );
    rec.metrics = metrics;
    let _ = TrajectoryLedger::record(paths, &rec);
    outcome
}

fn ledger_append_handle() -> &'static Mutex<Option<(PathBuf, File)>> {
    static HANDLE: OnceLock<Mutex<Option<(PathBuf, File)>>> = OnceLock::new();
    HANDLE.get_or_init(|| Mutex::new(None))
}

pub struct TrajectoryLedger;

impl TrajectoryLedger {
    pub fn ledger_path(paths: &ControlPaths) -> PathBuf {
        paths.memory_dir.join("trajectories.jsonl")
    }

    pub fn stats_path(paths: &ControlPaths) -> PathBuf {
        paths.memory_dir.join("tool-stats.json")
    }

    pub fn record(
        paths: &ControlPaths,
        entry: &TrajectoryRecord,
    ) -> Result<Option<RotationReport>> {
        Self::record_with_max_bytes(paths, entry, RING_BUFFER_MAX_BYTES)
    }

    pub fn record_with_max_bytes(
        paths: &ControlPaths,
        entry: &TrajectoryRecord,
        max_bytes: u64,
    ) -> Result<Option<RotationReport>> {
        static WRITE_COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = Self::ledger_path(paths);
        let line = serde_json::to_string(entry)?;
        if cfg!(test) || max_bytes < 64 * 1024 {
            let mut f = match OpenOptions::new().create(true).append(true).open(&path) {
                Ok(file) => file,
                Err(_) => {
                    fs::create_dir_all(&paths.memory_dir)?;
                    OpenOptions::new().create(true).append(true).open(&path)?
                }
            };
            writeln!(f, "{line}")?;
        } else if let Ok(mut guard) = ledger_append_handle().lock() {
            let needs_open = guard.as_ref().is_none_or(|(p, _)| p != &path);
            if needs_open {
                let opened = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
                    .or_else(|_| {
                        fs::create_dir_all(&paths.memory_dir)?;
                        OpenOptions::new().create(true).append(true).open(&path)
                    })?;
                *guard = Some((path.clone(), opened));
            }
            if let Some((_, file)) = guard.as_mut() {
                writeln!(file, "{line}")?;
            }
        }
        let n = WRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
        if max_bytes < 64 * 1024 || n.is_multiple_of(32) {
            Self::rotate_if_needed(paths, max_bytes)
        } else {
            Ok(None)
        }
    }

    pub fn rotate_if_needed(
        paths: &ControlPaths,
        max_bytes: u64,
    ) -> Result<Option<RotationReport>> {
        let path = Self::ledger_path(paths);
        let Ok(meta) = fs::metadata(&path) else {
            return Ok(None);
        };
        let bytes_before = meta.len();
        if bytes_before <= max_bytes {
            return Ok(None);
        }
        if let Ok(mut guard) = ledger_append_handle().lock() {
            *guard = None;
        }

        let raw = fs::read_to_string(&path)?;
        let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
        if lines.len() < 4 {
            return Ok(None);
        }

        let keep_count = ((lines.len() as f64) * RING_BUFFER_KEEP_FRACTION)
            .ceil()
            .max(1.0) as usize;
        let split_idx = lines.len().saturating_sub(keep_count);
        let (oldest, newest) = lines.split_at(split_idx);

        // 1. Aggregate oldest 75% into fixed-size `memory/tool-stats.json`
        let mut stats = Self::load_tool_stats(paths)?;
        let mut batch_by_tool: HashMap<String, Vec<TrajectoryRecord>> = HashMap::new();
        for line in oldest {
            if let Ok(rec) = serde_json::from_str::<TrajectoryRecord>(line) {
                batch_by_tool.entry(rec.tool.clone()).or_default().push(rec);
            }
        }

        for (tool, records) in batch_by_tool {
            let batch_calls = records.len() as u64;
            if batch_calls == 0 {
                continue;
            }
            let batch_fails = records.iter().filter(|r| !r.ok).count() as u64;
            let mut latencies: Vec<u64> = records.iter().map(|r| r.latency_ms).collect();
            latencies.sort_unstable();
            let batch_p50 = percentile_u64(&latencies, 0.50);
            let batch_p95 = percentile_u64(&latencies, 0.95);

            let mut recovery_counts: HashMap<String, usize> = HashMap::new();
            for r in &records {
                if let Some(ref rec_by) = r.recovered_by
                    && !rec_by.trim().is_empty()
                {
                    *recovery_counts.entry(rec_by.clone()).or_insert(0) += 1;
                }
            }
            let batch_top_recovery = recovery_counts
                .into_iter()
                .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
                .map(|(k, _)| k);

            let entry = stats.entry(tool).or_default();
            let prev_calls = entry.calls;
            let total_calls = prev_calls.saturating_add(batch_calls);
            let prev_fails_est = (entry.fail_rate * prev_calls as f64).round() as u64;
            let new_fail_rate = if total_calls > 0 {
                ((prev_fails_est + batch_fails) as f64 / total_calls as f64 * 10_000.0).round()
                    / 10_000.0
            } else {
                0.0
            };

            let (new_p50, new_p95) = if prev_calls == 0 {
                (batch_p50, batch_p95)
            } else {
                let w_prev = prev_calls as f64 / total_calls as f64;
                let w_batch = batch_calls as f64 / total_calls as f64;
                (
                    (entry.p50_ms as f64 * w_prev + batch_p50 as f64 * w_batch).round() as u64,
                    (entry.p95_ms as f64 * w_prev + batch_p95 as f64 * w_batch).round() as u64,
                )
            };

            let mean = |previous: f64, batch_sum: f64| {
                (previous * prev_calls as f64 + batch_sum) / total_calls as f64
            };
            let batch_bytes: u64 = records.iter().map(|r| r.metrics.bytes_out).sum();
            let batch_cut = records.iter().filter(|r| r.metrics.truncated).count();
            entry.avg_bytes_out =
                mean(entry.avg_bytes_out as f64, batch_bytes as f64).round() as u64;
            entry.truncated_rate =
                (mean(entry.truncated_rate, batch_cut as f64) * 10_000.0).round() / 10_000.0;

            entry.calls = total_calls;
            entry.fail_rate = new_fail_rate;
            entry.p50_ms = new_p50;
            entry.p95_ms = new_p95;
            if let Some(top_rec) = batch_top_recovery {
                entry.top_recovery = Some(top_rec);
            }
        }

        while stats.len() > 128 {
            if let Some(min_key) = stats
                .iter()
                .min_by_key(|(_, v)| v.calls)
                .map(|(k, _)| k.clone())
            {
                stats.remove(&min_key);
            } else {
                break;
            }
        }

        Self::save_tool_stats(paths, &stats)?;

        // 2. Atomically rewrite `trajectories.jsonl` keeping ONLY the newest 25%
        let mut kept_buf = String::with_capacity((bytes_before as usize) / 3 + 64);
        for line in newest {
            kept_buf.push_str(line);
            kept_buf.push('\n');
        }
        let tmp_path = paths
            .memory_dir
            .join(format!(".trajectories.{}.tmp", std::process::id()));
        fs::write(&tmp_path, kept_buf.as_bytes())?;
        if fs::rename(&tmp_path, &path).is_err() {
            fs::copy(&tmp_path, &path)?;
            let _ = fs::remove_file(&tmp_path);
        }

        let bytes_after = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        Ok(Some(RotationReport {
            distilled_records: oldest.len(),
            kept_records: newest.len(),
            bytes_before,
            bytes_after,
            tools_tracked: stats.len(),
        }))
    }

    pub fn load_tool_stats(paths: &ControlPaths) -> Result<BTreeMap<String, ToolStatEntry>> {
        let p = Self::stats_path(paths);
        if !p.exists() {
            return Ok(BTreeMap::new());
        }
        let raw = fs::read_to_string(&p)?;
        Ok(serde_json::from_str(&raw).unwrap_or_default())
    }

    fn save_tool_stats(
        paths: &ControlPaths,
        stats: &BTreeMap<String, ToolStatEntry>,
    ) -> Result<()> {
        fs::create_dir_all(&paths.memory_dir)?;
        let p = Self::stats_path(paths);
        let tmp = paths
            .memory_dir
            .join(format!(".tool-stats.{}.tmp", std::process::id()));
        let raw = serde_json::to_string_pretty(stats)?;
        fs::write(&tmp, &raw)?;
        if fs::rename(&tmp, &p).is_err() {
            fs::copy(&tmp, &p)?;
            let _ = fs::remove_file(&tmp);
        }
        Ok(())
    }

    pub fn read_recent(paths: &ControlPaths, limit: usize) -> Vec<TrajectoryRecord> {
        let path = Self::ledger_path(paths);
        let Ok(raw) = fs::read_to_string(&path) else {
            return Vec::new();
        };
        let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
        let start = lines.len().saturating_sub(limit);
        lines[start..]
            .iter()
            .filter_map(|line| serde_json::from_str::<TrajectoryRecord>(line).ok())
            .collect()
    }

    pub fn make_record(
        tool: &str,
        ws: &str,
        latency_ms: u64,
        ok: bool,
        error_kind: Option<String>,
        recovered_by: Option<String>,
    ) -> TrajectoryRecord {
        TrajectoryRecord {
            ts: Utc::now().to_rfc3339(),
            tool: tool.to_string(),
            ws: ws.to_string(),
            latency_ms,
            ok,
            error_kind,
            recovered_by,
            metrics: CallMetrics::default(),
        }
    }
}

fn percentile_u64(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * pct)
        .round()
        .clamp(0.0, (sorted.len() - 1) as f64) as usize;
    sorted[idx]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::query_knowledge_graph;

    #[test]
    fn ring_buffer_rotates_distilling_oldest_75pct_and_keeping_newest_25pct() {
        let tmp = std::env::temp_dir().join(format!("tca_traj_ring_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let paths = ControlPaths::from_root(tmp.clone());

        let cap_bytes = 4 * 1024u64;
        let mut rotations = 0usize;
        for i in 0..160u64 {
            let ok = i % 5 != 0;
            let rec = TrajectoryLedger::make_record(
                if i % 2 == 0 {
                    "tca_code_localize"
                } else {
                    "tca_code_edit_tx"
                },
                "engine",
                10 + (i % 50),
                ok,
                (!ok).then(|| "InvalidInput".to_string()),
                (i % 10 == 1).then(|| "tca_code_map".to_string()),
            );
            if let Some(rot) =
                TrajectoryLedger::record_with_max_bytes(&paths, &rec, cap_bytes).expect("record")
            {
                rotations += 1;
                assert!(rot.distilled_records >= rot.kept_records * 2);
                assert!(rot.bytes_after < rot.bytes_before);
            }
        }

        assert!(rotations >= 2, "expected multiple O(1) ring rotations");
        let final_size = fs::metadata(TrajectoryLedger::ledger_path(&paths))
            .expect("meta")
            .len();
        assert!(final_size <= cap_bytes);

        let stats = TrajectoryLedger::load_tool_stats(&paths).expect("stats");
        let loc_stat = stats.get("tca_code_localize").expect("loc stat");
        assert!(loc_stat.calls > 0);
        assert!(loc_stat.p50_ms >= 10);
        assert!(loc_stat.p95_ms >= loc_stat.p50_ms);
        assert!(loc_stat.fail_rate > 0.0);

        let edit_stat = stats.get("tca_code_edit_tx").expect("edit stat");
        assert_eq!(edit_stat.top_recovery.as_deref(), Some("tca_code_map"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn error_signature_groups_equal_failures_and_old_records_still_load() {
        let a = error_signature("Not found: file C:\\a\\x.rs at line 12 for 'foo bar'");
        let b = error_signature("Not found: file /tmp/y.rs at line 7 for 'baz'\nmore");
        assert_eq!(a, b);
        assert_eq!(a, "Not found: file * at line # for *");
        assert_eq!(error_signature("can't open"), "can't open");

        let old = r#"{"ts":"t","tool":"x","ws":"w","latencyMs":1,"ok":true}"#;
        let rec: TrajectoryRecord = serde_json::from_str(old).expect("old record");
        assert_eq!(rec.metrics, CallMetrics::default());
    }

    #[test]
    fn micro_reflector_learns_recovery_edge_and_compiles_repeated_macros_bounded_at_32() {
        let tmp = std::env::temp_dir().join(format!("tca_reflect_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let paths = ControlPaths::from_root(tmp.clone());

        let mut reflector = MicroReflector::default();

        // 1. Failure at T-1 followed by success at T within 120s -> auto-upserts `recovered_by` edge
        let r1 = reflector.observe_call_at(
            &paths,
            &CallObservation {
                tool: "tca_code_edit_tx",
                ws: "engine",
                target: "src/lib.rs",
                ok: false,
                error_kind: Some("MatchMismatch"),
                now_ms: 10_000,
            },
        );
        assert!(!r1.upserted_recovery_edge);

        let r2 = reflector.observe_call_at(
            &paths,
            &CallObservation {
                tool: "tca_code_map",
                ws: "engine",
                target: "src/lib.rs",
                ok: true,
                error_kind: None,
                now_ms: 25_000,
            },
        );
        assert!(r2.upserted_recovery_edge);
        assert_eq!(r2.recovered_by.as_deref(), Some("tca_code_map(src/lib.rs)"));

        let kg = query_knowledge_graph(&paths, "recovered_by", 10).expect("kg query");
        assert!(
            kg.related_edges
                .iter()
                .any(|e| e.relation == "recovered_by" && e.to == "tca_code_map")
        );

        // 2. Repeating a 3-step successful sequence 3x promotes a declarative macro
        let seq = ["tca_orient", "tca_code_localize", "tca_code_edit_tx"];
        let mut promoted = None;
        let mut t = 50_000u64;
        for _ in 0..3 {
            for tool in seq {
                t += 500;
                let out = reflector.observe_call_at(
                    &paths,
                    &CallObservation {
                        tool,
                        ws: "engine",
                        target: "a.rs",
                        ok: true,
                        error_kind: None,
                        now_ms: t,
                    },
                );
                if out.promoted_macro_id.is_some() {
                    promoted = out.promoted_macro_id;
                }
            }
        }
        assert!(promoted.is_some());
        let macros = load_compiled_macros(&paths).expect("load macros");
        assert!(macros.iter().any(|m| m.steps == seq && m.occurrences >= 3));

        // 3. LRU cap enforces <= 32 macros
        for i in 0..40 {
            let steps = vec![
                format!("tool_a_{i}"),
                "tool_b".to_string(),
                "tool_c".to_string(),
            ];
            let _ = upsert_compiled_macro(&paths, "engine", &steps, 3).expect("upsert");
        }
        let capped = load_compiled_macros(&paths).expect("capped");
        assert_eq!(capped.len(), MAX_COMPILED_MACROS);

        // 4. Homogeneous single-tool polling loops are rejected and filtered out on load
        assert!(
            upsert_compiled_macro(
                &paths,
                "engine",
                &[
                    "tca_3d_studio".to_string(),
                    "tca_3d_studio".to_string(),
                    "tca_3d_studio".to_string()
                ],
                4
            )
            .is_err()
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
