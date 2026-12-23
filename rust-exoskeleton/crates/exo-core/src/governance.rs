//! Constitutional governance, PolicyTier enforcement, domain-separated SHA-256 intent digests,
//! and strict UTF-8 / JSON byte-budget envelopes to prevent LLM Lost-in-the-Middle saturation.

use std::env;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::privacy::{redact_secrets, truncate_utf8_budget};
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

fn shrink_json_arrays(val: &mut Value, max_items: usize) -> bool {
    let mut shrunk = false;
    match val {
        Value::Array(arr) => {
            if arr.len() > max_items {
                arr.truncate(max_items);
                shrunk = true;
            }
            for item in arr.iter_mut() {
                shrunk |= shrink_json_arrays(item, max_items);
            }
        }
        Value::Object(map) => {
            for (_k, v) in map.iter_mut() {
                shrunk |= shrink_json_arrays(v, max_items);
            }
        }
        _ => {}
    }
    shrunk
}

/// Enforces a strict byte budget and secret redaction on any JSON Value destined for an LLM agent.
/// Progressively trims large arrays first to keep valid structured JSON, falling back to UTF-8 preview.
pub fn enforce_json_budget(mut value: Value, max_bytes: usize) -> Value {
    let budget = max_bytes.max(512);
    let Ok(initial_raw) = serde_json::to_string(&value) else {
        return value;
    };
    let redacted_initial = redact_secrets(&initial_raw);
    if redacted_initial.len() <= budget {
        return serde_json::from_str(&redacted_initial).unwrap_or(value);
    }

    let original_bytes = redacted_initial.len();
    for cap in [25usize, 12, 6, 3] {
        shrink_json_arrays(&mut value, cap);
        if let Value::Object(ref mut map) = value {
            map.insert("budgetTruncated".to_string(), Value::Bool(true));
            map.insert("originalBytes".to_string(), json!(original_bytes));
            map.insert("budgetBytes".to_string(), json!(budget));
            map.insert(
                "paginationHint".to_string(),
                json!(
                    "Narrow scope/subPath/limit to inspect remaining items within context budget."
                ),
            );
        }
        if let Ok(candidate) = serde_json::to_string(&value) {
            let clean = redact_secrets(&candidate);
            if clean.len() <= budget {
                return serde_json::from_str(&clean).unwrap_or(value);
            }
        }
    }

    let (preview, _) = truncate_utf8_budget(&redacted_initial, budget.saturating_sub(180));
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
}
