//! Multi-agent coordination writes: contracts, decisions, handoffs, and chain bundles.

use serde::Serialize;
use spawn_core::coord::{Canonical, DecisionRecord, HandoffPacket, TaskContract};
use spawn_core::port::StoreError;

use crate::PostgresStore;

impl PostgresStore {
    /// Record `contract` as its task's next revision (`task.contracted`) and return its event id.
    pub fn task_contract(&self, contract: &TaskContract) -> Result<i64, StoreError> {
        let text = canonical_text("contract", contract)?;
        self.query_scalar("select spawn_task_contract($1)", &[&text])
    }

    /// Record `decision` (`decision.recorded`) and return its event id.
    pub fn decision_record(&self, decision: &DecisionRecord) -> Result<i64, StoreError> {
        let text = canonical_text("decision", decision)?;
        self.query_scalar("select spawn_decision_record($1)", &[&text])
    }

    /// Store a delivered task's report sealed as `handoff`.
    pub fn task_reported_handoff(&self, handoff: &HandoffPacket) -> Result<bool, StoreError> {
        let (packet, digest) = handoff_args(handoff)?;
        self.query_scalar(
            "select spawn_task_reported($1, $2, $3, $4, $5)",
            &[
                &handoff.task,
                &handoff.summary.as_str(),
                &handoff.commit.as_str(),
                &packet,
                &digest,
            ],
        )
    }

    /// Upsert a verified self-authenticating chain bundle JSON for `task_id`.
    pub fn save_chain_bundle(
        &self,
        task_id: i64,
        chain_digest: &str,
        bundle: &serde_json::Value,
    ) -> Result<(), StoreError> {
        let sealed_at_ms = self.now_ms()?;
        self.exec_void_migrated(
            "insert into coord_chain_bundles (task, chain_digest, bundle, sealed_at_ms) \
             values ($1, $2, $3, $4) on conflict (task) do update set \
             chain_digest = excluded.chain_digest, bundle = excluded.bundle, sealed_at_ms = excluded.sealed_at_ms",
            &[&task_id, &chain_digest, bundle, &sealed_at_ms],
        )
    }
}

pub(crate) fn handoff_args(
    handoff: &HandoffPacket,
) -> Result<(serde_json::Value, String), StoreError> {
    let packet = unmasked("handoff", handoff)?;
    let digest = handoff
        .digest()
        .map_err(|error| refused("handoff", &error))?;
    Ok((packet, digest.to_string()))
}

/// Reject `record` if any string field contains credential-shaped text.
pub fn credential_free<R: Serialize>(what: &str, record: &R) -> Result<(), StoreError> {
    unmasked(what, record).map(|_| ())
}

pub(crate) fn canonical_text<R: Canonical>(what: &str, record: &R) -> Result<String, StoreError> {
    unmasked(what, record)?;
    let bytes = record.encode().map_err(|error| refused(what, &error))?;
    String::from_utf8(bytes).map_err(|error| refused(what, &error))
}

fn unmasked<R: Serialize>(what: &str, record: &R) -> Result<serde_json::Value, StoreError> {
    let value = serde_json::to_value(record).map_err(|error| refused(what, &error))?;
    let locations = credential_locations(&value);
    if locations.is_empty() {
        Ok(value)
    } else {
        let shown = locations
            .iter()
            .take(MAX_NAMED_FIELDS)
            .cloned()
            .collect::<Vec<_>>()
            .join("; ");
        let more = locations.len().saturating_sub(MAX_NAMED_FIELDS);
        let tail = if more > 0 {
            format!("; and {more} more field(s)")
        } else {
            String::new()
        };
        Err(StoreError::Rejected(format!(
            "the {what} holds credential-shaped text: {} field(s) changed under redact: \
             {shown}{tail}: mask it before it is sealed",
            locations.len()
        )))
    }
}

/// How many offending fields a refusal names before it is truncated.
const MAX_NAMED_FIELDS: usize = 8;
/// How many characters of a masked field excerpt the refusal carries.
const FIELD_EXCERPT_CHARS: usize = 160;

/// Walk a serialized record and name every string field the structured
/// credential policy changes, with the rule that matched and a masked excerpt so
/// the worker can locate and fix the field in one round.
fn credential_locations(value: &serde_json::Value) -> Vec<String> {
    let mut locations = Vec::new();
    collect_credential_locations(value, "$", &mut locations);
    locations
}

fn collect_credential_locations(value: &serde_json::Value, path: &str, out: &mut Vec<String>) {
    match value {
        serde_json::Value::String(text) => {
            let (masked, hits) = spawn_core::redact::redact_record_traced(text);
            if masked == *text {
                return;
            }
            let rules = hits
                .iter()
                .map(|hit| hit.rule)
                .collect::<Vec<_>>()
                .join(",");
            let excerpt = masked_excerpt(&masked, FIELD_EXCERPT_CHARS);
            out.push(format!("{path} [{rules}] masked as `{excerpt}`"));
        }
        serde_json::Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                collect_credential_locations(item, &format!("{path}[{index}]"), out);
            }
        }
        serde_json::Value::Object(map) => {
            for (key, item) in map {
                collect_credential_locations(item, &format!("{path}.{key}"), out);
            }
        }
        _ => {}
    }
}

/// A bounded, single-line rendering of a masked field for a refusal note.
fn masked_excerpt(text: &str, max_chars: usize) -> String {
    let one_line = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>();
    let mut chars = one_line.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{taken}…")
    } else {
        taken
    }
}

fn refused(what: &str, error: &dyn std::fmt::Display) -> StoreError {
    StoreError::Rejected(format!("{what} refused: {error}"))
}

#[cfg(test)]
mod credential_gate_tests {
    use super::*;
    use serde_json::json;

    /// The standalone 65/71-character pure-alphabetic selector names from the
    /// rejected handoffs. The Log policy's stray-key-row heuristic flags them;
    /// the structured Record policy must treat them as words.
    const COMPANION_PROGRESS: &str =
        "companionApplyLiveProgressSupportsBothPrefixesAndUpdatesTurnPhase";
    const COMPANION_STREAM: &str =
        "companionTurnStreamPhaseStreamingDeltaConfirmationAndInterruptLifecycle";

    #[test]
    fn word_like_selector_rows_and_verification_hex_pass_record_gate() {
        let record = json!({
            "summary": "Companion turn-stream work verified; release.ll=26fae89176e8 matches \
                        the build. TMPDIR=/tmp is fine; spawn and spawn-gate are not on PATH.",
            "facts": [
                {"claim": "release.ll=26fae89176e8 reproduced green",
                 "evidence": {"type": "test", "name": COMPANION_PROGRESS, "passed": true}},
                {"claim": "stream lifecycle passes",
                 "evidence": {"type": "test", "name": COMPANION_STREAM, "passed": true}}
            ]
        });
        credential_free("handoff", &record).expect("word-like rows must not be credentials");
    }

    #[test]
    fn genuine_token_refusal_names_field_rule_and_masked_value_only() {
        // Split at runtime so the source contains no raw github-pat literal;
        // the concatenated fixture value is identical to the original.
        let token = concat!("ghp_", "0123456789abcdefABCDEF0123");
        let record = json!({
            "summary": format!("rotated the deploy token {token} in CI"),
            "facts": [
                {"claim": "release.ll=26fae89176e8 ok", "evidence": {"kind": "Check"}}
            ]
        });
        let error = credential_free("handoff", &record).unwrap_err();
        let message = match error {
            StoreError::Rejected(message) => message,
            other => panic!("expected Rejected, got {other:?}"),
        };
        assert!(
            message.contains("holds credential-shaped text"),
            "backbone phrase missing: {message}"
        );
        assert!(message.contains("mask it before it is sealed"));
        assert!(
            message.contains("$.summary"),
            "field path missing: {message}"
        );
        assert!(message.contains("prefixed-key"), "rule missing: {message}");
        assert!(
            message.contains("[redacted]"),
            "masked excerpt missing: {message}"
        );
        assert!(
            !message.contains(token),
            "raw token leaked into refusal: {message}"
        );
    }

    #[test]
    fn assignment_secret_names_fact_claim_path_and_assignment_rule() {
        let secret = "hunter2";
        let record = json!({
            "summary": "deployed",
            "facts": [
                {"claim": format!("set PGPASSWORD={secret} for the backup job"),
                 "evidence": {"kind": "Check"}}
            ]
        });
        let message = match credential_free("handoff", &record).unwrap_err() {
            StoreError::Rejected(message) => message,
            other => panic!("expected Rejected, got {other:?}"),
        };
        assert!(
            message.contains("$.facts[0].claim"),
            "path missing: {message}"
        );
        assert!(
            message.contains("secret-assignment"),
            "rule missing: {message}"
        );
        assert!(!message.contains(secret), "raw secret leaked: {message}");
    }

    #[test]
    fn refusal_caps_named_fields_and_reports_remainder() {
        let facts: Vec<serde_json::Value> = (0..MAX_NAMED_FIELDS + 3)
            .map(|i| {
                json!({"claim": format!("token ghp_{:040x}", i), "evidence": {"kind": "Check"}})
            })
            .collect();
        let record = json!({"facts": facts});
        let message = match credential_free("handoff", &record).unwrap_err() {
            StoreError::Rejected(message) => message,
            other => panic!("expected Rejected, got {other:?}"),
        };
        assert!(message.contains("11 field(s) changed"), "{message}");
        assert!(message.contains("and 3 more field(s)"), "{message}");
        assert_eq!(message.matches("$.facts[").count(), MAX_NAMED_FIELDS);
    }
}
