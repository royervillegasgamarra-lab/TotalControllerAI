//! Constitutional governance, PolicyTier enforcement, domain-separated SHA-256 intent digests,
//! and strict UTF-8 / JSON byte-budget envelopes to prevent LLM Lost-in-the-Middle saturation.

use std::env;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::privacy::{elide_middle, redact_json, truncate_utf8_budget};
use crate::{ExoError, Result};

/// Default hard budget for MCP / CLI tool outputs aimed at an LLM context window (6 KiB).
pub const DEFAULT_LLM_BUDGET_BYTES: usize = 6 * 1024;
/// Extended budget for explicit single-file skeleton or verification reports (14 KiB).
pub const EXTENDED_LLM_BUDGET_BYTES: usize = 14 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum PolicyTier {
    /// Strict clean-room immutability (e.g. frozen production baseline).
    /// Blocks all file writes, AST rewrites (`apply`), and restores unless explicitly overridden.
    ReadOnlyCleanRoom,
    /// Transactional guarded engineering (default for registered project workspaces).
    /// Enforces frozen-file checks, pre-flight AST validation, and SHA-256 checkpoints.
    #[default]
    GuardedTransactional,
    /// Scratch or isolated sandbox directory allowing autonomous rapid iteration.
    AutonomousSandbox,
    /// Full-autonomy execution tier (opt-in per workspace or `TOTALCONTROLLER_POLICY=unrestricted`).
    /// Permits unrestricted code edits, shell execution, WinCOM/D-Bus automations, and macro
    /// execution without friction while keeping the 3 non-negotiable invariants active:
    /// Frozen Evaluator SHA-256, Atomic Rollback, Privacy Guard & Physical Kill-Switch.
    Unrestricted,
}

impl PolicyTier {
    pub fn env_is_unrestricted() -> bool {
        env::var("TOTALCONTROLLER_POLICY")
            .ok()
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("unrestricted"))
    }

    pub fn effective_for_env(self) -> Self {
        if self != Self::ReadOnlyCleanRoom && Self::env_is_unrestricted() {
            Self::Unrestricted
        } else {
            self
        }
    }

    pub fn is_unrestricted(self) -> bool {
        self.effective_for_env() == Self::Unrestricted
    }

    pub fn allows_mutation(self, operator_override: bool) -> bool {
        match self {
            Self::ReadOnlyCleanRoom => operator_override,
            Self::GuardedTransactional | Self::AutonomousSandbox | Self::Unrestricted => true,
        }
    }

    pub fn ensure_mutable(
        self,
        workspace_id: &str,
        op_name: &str,
        operator_override: bool,
    ) -> Result<()> {
        if self.allows_mutation(operator_override) {
            Ok(())
        } else {
            Err(ExoError::ConstitutionalBlocked(format!(
                "Workspace '{workspace_id}' is governed by PolicyTier::ReadOnlyCleanRoom; mutating operation '{op_name}' is hard-blocked"
            )))
        }
    }
}

/// Computes a canonical 64-char lowercase hex SHA-256 digest binding a domain and exact intent payload
/// (`EXACT_INTENT_BINDING` / `SCHEMA_VALIDITY != AUTHORITY`).
pub fn compute_intent_digest(domain: &str, canonical_payload: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"totalcontrollerai:v1:");
    hasher.update(domain.as_bytes());
    hasher.update(b":");
    hasher.update(canonical_payload.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Validates an optional expected intent digest against the freshly computed canonical digest.
pub fn verify_intent_digest(
    expected: Option<&str>,
    domain: &str,
    canonical_payload: &str,
) -> Result<String> {
    let actual = compute_intent_digest(domain, canonical_payload);
    if let Some(exp) = expected.map(str::trim).filter(|s| !s.is_empty())
        && !exp.eq_ignore_ascii_case(&actual)
    {
        return Err(ExoError::ConstitutionalBlocked(format!(
            "Exact intent digest mismatch for '{domain}': expected {exp}, computed {actual}"
        )));
    }
    Ok(actual)
}

/// Lists an agent cannot safely lose entries from: dropping one hides a failure.
const CRITICAL_LISTS: &[&str] = &["steps", "diagnostics"];

/// Trims arrays to `max_items`; critical lists are only touched when `critical` is set.
fn shrink_json_arrays(val: &mut Value, max_items: usize, critical: bool) {
    match val {
        Value::Array(arr) => {
            arr.truncate(max_items);
            for item in arr.iter_mut() {
                shrink_json_arrays(item, max_items, critical);
            }
        }
        Value::Object(map) => {
            for (key, v) in map.iter_mut() {
                match v {
                    Value::Array(items) if CRITICAL_LISTS.contains(&key.as_str()) => {
                        if critical {
                            items.truncate(max_items);
                        }
                        for item in items.iter_mut() {
                            shrink_json_arrays(item, max_items, critical);
                        }
                    }
                    _ => shrink_json_arrays(v, max_items, critical),
                }
            }
        }
        _ => {}
    }
}

/// Elides the middle of every string longer than `max_bytes`. Text inside `diagnostics` is left
/// whole unless `critical` is set.
fn elide_json_strings(val: &mut Value, max_bytes: usize, critical: bool) {
    match val {
        Value::String(s) if s.len() > max_bytes => *s = elide_middle(s, max_bytes).0,
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                elide_json_strings(item, max_bytes, critical);
            }
        }
        Value::Object(map) => {
            for (key, v) in map.iter_mut() {
                if critical || key != "diagnostics" {
                    elide_json_strings(v, max_bytes, critical);
                }
            }
        }
        _ => {}
    }
}

/// Redacts every text of the value and measures the result as it will be sent.
fn redact_and_measure(mut value: Value) -> (Value, usize) {
    redact_json(&mut value);
    let size = serde_json::to_string(&value).map_or(0, |raw| raw.len());
    (value, size)
}

/// Enforces a strict byte budget and secret redaction on any JSON Value destined for an LLM agent.
///
/// Whatever is cut, the result stays structured: scalar fields such as exit codes always survive,
/// long texts keep both ends, and failure lists are the last thing to shrink.
pub fn enforce_json_budget(value: Value, max_bytes: usize) -> Value {
    let budget = max_bytes.max(512);
    let (mut value, original_bytes) = redact_and_measure(value);
    if original_bytes <= budget {
        return value;
    }

    if let Value::Object(ref mut map) = value {
        map.insert("budgetTruncated".to_string(), Value::Bool(true));
        map.insert("originalBytes".to_string(), json!(original_bytes));
        map.insert("budgetBytes".to_string(), json!(budget));
        map.insert(
            "paginationHint".to_string(),
            json!("Narrow scope/subPath/limit to inspect remaining items within context budget."),
        );
    }
    let half = budget / 2;
    // (max items per array, max bytes per string, whether failure lists may shrink too)
    let stages = [
        (25, usize::MAX, false),
        (12, usize::MAX, false),
        (6, half, false),
        (3, half / 2, false),
        (3, half / 4, false),
        (3, 256, false),
        (50, 1_000, true),
        (25, 400, true),
        (12, 256, true),
        (6, 160, true),
        (3, 120, true),
    ];
    for (items, text, critical) in stages {
        shrink_json_arrays(&mut value, items, critical);
        if text < usize::MAX {
            elide_json_strings(&mut value, text, critical);
        }
        let (candidate, size) = redact_and_measure(value);
        if size <= budget {
            return candidate;
        }
        value = candidate;
    }

    let raw = serde_json::to_string(&value).unwrap_or_default();
    let (preview, _) = truncate_utf8_budget(&raw, budget.saturating_sub(180));
    json!({
        "budgetTruncated": true,
        "originalBytes": original_bytes,
        "budgetBytes": budget,
        "compactPreview": preview,
        "paginationHint": "Response exceeded hard context budget; query a narrower file/symbol range."
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_room_policy_blocks_mutation_without_override() {
        let tier = PolicyTier::ReadOnlyCleanRoom;
        assert!(
            tier.ensure_mutable("cleanroom-repo", "edit_tx", false)
                .is_err()
        );
        assert!(
            tier.ensure_mutable("cleanroom-repo", "edit_tx", true)
                .is_ok()
        );
        assert!(
            PolicyTier::GuardedTransactional
                .ensure_mutable("sample-app", "edit_tx", false)
                .is_ok()
        );
        assert!(
            PolicyTier::Unrestricted
                .ensure_mutable("full-auto", "edit_tx", false)
                .is_ok()
        );
        assert!(PolicyTier::Unrestricted.is_unrestricted());
    }

    #[test]
    fn intent_digest_is_64_lowercase_hex_and_verifies_exact_binding() {
        let d = compute_intent_digest("screen.act", "click:400,300:left");
        assert_eq!(d.len(), 64);
        assert!(
            d.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        assert!(verify_intent_digest(Some(&d), "screen.act", "click:400,300:left").is_ok());
        assert!(verify_intent_digest(Some(&d), "screen.act", "click:401,300:left").is_err());
    }

    #[test]
    fn json_budget_compacts_oversized_arrays_cleanly() {
        let big_items: Vec<Value> = (0..120)
            .map(|i| json!({ "idx": i, "line": format!("symbol_entry_number_{i}_with_padding_text") }))
            .collect();
        let payload = json!({ "ok": true, "items": big_items });
        let bounded = enforce_json_budget(payload, 1500);
        let serialized = serde_json::to_string(&bounded).expect("serialize");
        assert!(serialized.len() <= 1500);
        assert_eq!(
            bounded.get("budgetTruncated").and_then(Value::as_bool),
            Some(true)
        );
    }

    #[test]
    fn json_budget_keeps_scalars_text_ends_and_every_failure() {
        let long = format!("HEAD{}TAIL", "\"x\"\\".repeat(4_000));
        let exec = enforce_json_budget(json!({ "exitCode": 3, "stdout": long }), 6 * 1024);
        assert_eq!(exec["exitCode"], 3);
        let out = exec["stdout"].as_str().expect("stdout survives");
        assert!(out.starts_with("HEAD") && out.ends_with("TAIL"), "{out}");

        let diags: Vec<Value> = (0..30)
            .map(|i| json!({ "test": format!("t{i}"), "message": "expected u32, found &str" }))
            .collect();
        let verify = enforce_json_budget(
            json!({ "steps": [{ "diagnostics": diags, "detail": "z".repeat(30_000) }] }),
            6 * 1024,
        );
        assert!(serde_json::to_string(&verify).expect("json").len() <= 6 * 1024);
        assert_eq!(
            verify["steps"][0]["diagnostics"]
                .as_array()
                .expect("diagnostics")
                .len(),
            30
        );
    }

    #[test]
    fn json_budget_applies_even_when_redaction_would_break_the_json() {
        let payload = json!({ "content": format!("x password=1;{}", "y".repeat(20_000)) });
        let bounded = enforce_json_budget(payload, 2_000);
        assert!(serde_json::to_string(&bounded).expect("json").len() <= 2_000);
    }

    #[test]
    fn secrets_never_pass_because_of_quotes_or_newlines_around_them() {
        let payload = json!({
            "stdout": "a \"quoted\" line\nDB_PASSWORD=hunter2hunter2\nthe \"end\"",
            "nested": [{ "apiKey": "abcdef123456" }],
            "exitCode": 0
        });
        let clean = enforce_json_budget(payload, 6 * 1024);
        assert_eq!(
            clean["stdout"],
            "a \"quoted\" line\nDB_PASSWORD=[REDACTED]\nthe \"end\""
        );
        assert_eq!(clean["nested"][0]["apiKey"], "[REDACTED]");
        assert_eq!(clean["exitCode"], 0);
    }
}
