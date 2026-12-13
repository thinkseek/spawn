//! Pure protocol types and validation for remote node local-fusion incremental
//! `agent.observed` event ingest (`POST /node/v1/agent-events`, Wave-AR `AR-5A`).
//!
//! Remote nodes fuse PTY, native-session, and local witness state locally and
//! push bounded, secret-redacted `agent.observed` batches using their local
//! terminal identifier (`"t7"`). The control plane authoritatively prepends the
//! enrolled `<node_name>/` prefix so a remote node can never spoof another host
//! or primary terminal's ledger stream.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::event::EventKind;
use crate::redact::{redact, redact_event, redacted_key, safe_key};
use crate::tui::TerminalAddress;

use super::json as proto_json;
use super::{Error, Limit, VERSION};

/// Canonical node-protocol path for pushing locally fused `agent.observed` batches.
pub const AGENT_EVENTS_PATH: &str = "/node/v1/agent-events";

/// Maximum `agent.observed` entries per node ingest request (matches SQL cap).
pub const MAX_NODE_AGENT_EVENTS_BATCH: usize = 200;

/// Maximum UTF-8 byte length for `latest_key` and `source_event_id`.
pub const MAX_EVENT_KEY_BYTES: usize = 256;

/// One signed `agent.observed` entry pushed by a `spawn-node` host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeAgentEventEntry {
    /// Deterministic producer event key (`1..=256` bytes, no control chars).
    pub source_event_id: String,
    /// Must deserialize to [`EventKind::AgentObserved`].
    pub kind: EventKind,
}

/// Request body for `POST /node/v1/agent-events`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeAgentEventsPush {
    /// Protocol version (`1`).
    pub v: u64,
    /// Cell identifier the node belongs to.
    pub cell_id: String,
    /// Node-local terminal identifier (must not contain `'/'`).
    pub terminal: String,
    /// Optional coarse fidelity tag reported by the node's local fusion pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fidelity: Option<String>,
    /// Optional opaque latest cursor key after this batch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_key: Option<String>,
    /// Bounded batch of locally fused `agent.observed` entries (`<= 200`).
    pub events: Vec<NodeAgentEventEntry>,
}

/// Signed control-plane answer for `POST /node/v1/agent-events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeAgentEventsAnswer {
    /// Protocol version (`1`).
    pub v: u64,
    /// Server timestamp in Unix milliseconds.
    pub server_time_ms: u64,
    /// Authoritative federated address resolved by the ledger (`<node_name>/<terminal>`).
    pub terminal_address: String,
    /// Number of entries validated in this request.
    pub received: u64,
    /// Number of entries newly inserted into `spawn_events`.
    pub inserted: u64,
    /// Number of entries deduplicated by `(session_id, source, source_event_id)`.
    pub deduplicated: u64,
    /// Highest `spawn_events.id` across the inserted/existing entries, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_event_id: Option<i64>,
    /// The execution the terminal resolved to (`exec_<job_id>`), when the
    /// node holds or held the job (`spawn#731`: dropped usage is visible).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<String>,
    /// Usage entries this request booked under the execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_inserted: Option<u64>,
    /// Usage entries this request could not book (no execution resolved).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_dropped: Option<u64>,
}

pub(super) fn valid_bounded_key(text: &str) -> bool {
    !text.is_empty() && text.len() <= MAX_EVENT_KEY_BYTES && !text.chars().any(char::is_control)
}

/// Validates a single-segment node-local terminal identifier (`"t7"`, never `"n252/t7"`),
/// matching PostgreSQL `spawn_node_gw_agent_events` strict ASCII grammar
/// `^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$`.
pub fn validate_node_local_terminal(raw: &str) -> Result<TerminalAddress, Error> {
    let bytes = raw.as_bytes();
    if raw.is_empty()
        || raw.len() > 128
        || !bytes[0].is_ascii_alphanumeric()
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(Error::Body("terminal"));
    }
    let addr = TerminalAddress::parse(raw).map_err(|_| Error::Body("terminal"))?;
    if addr.is_federated() {
        return Err(Error::Body("terminal"));
    }
    Ok(addr)
}

impl NodeAgentEventsPush {
    /// Parses strict JSON within [`Limit::AgentEvents`] and validates all semantic invariants.
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() > Limit::AgentEvents.bytes() {
            return Err(Error::TooLarge {
                limit: Limit::AgentEvents,
                size: bytes.len(),
            });
        }
        let push: Self = proto_json::parse(bytes)?;
        push.validate()?;
        Ok(push)
    }

    /// Validates protocol version, local terminal name, batch cap, keys, and event kinds.
    pub fn validate(&self) -> Result<(), Error> {
        if self.v != VERSION {
            return Err(Error::Body("v"));
        }
        if self.cell_id.is_empty() {
            return Err(Error::Body("cell_id"));
        }
        validate_node_local_terminal(&self.terminal)?;
        if let Some(fidelity) = self.fidelity.as_deref()
            && !matches!(
                fidelity,
                "screen_only" | "control_only" | "session_enriched"
            )
        {
            return Err(Error::Body("fidelity"));
        }
        if let Some(latest) = self.latest_key.as_deref()
            && !valid_bounded_key(latest)
        {
            return Err(Error::Body("latest_key"));
        }
        validate_entries(&self.events)
    }
}

/// A batch's entries: at most [`MAX_NODE_AGENT_EVENTS_BATCH`], each keyed
/// within [`MAX_EVENT_KEY_BYTES`] (no control character) and an
/// `agent.observed` event.
fn validate_entries(events: &[NodeAgentEventEntry]) -> Result<(), Error> {
    if events.len() > MAX_NODE_AGENT_EVENTS_BATCH {
        return Err(Error::Body("events"));
    }
    for entry in events {
        if !valid_bounded_key(&entry.source_event_id) {
            return Err(Error::Body("source_event_id"));
        }
        if !matches!(entry.kind, EventKind::AgentObserved { .. }) {
            return Err(Error::Body("kind"));
        }
    }
    Ok(())
}

/// The payload `spawn_node_gw_agent_events` records, the one copy the
/// gateway and the IPC route share: `{events, usage}`. `events` are the
/// entries, secret-redacted, each keyed as the private `safe_key` helper keeps its key. `usage` holds, for every entry of event kind
/// `model_usage`, the [`EventKind::ModelUsage`] it stands for
/// ([`super::agent::model_usage`], at its `observed_at_ms`), its message
/// id and model checked as sent (bounded as a key: redaction never
/// shrinks or cleans one into bounds), then redacted ([`redact_event`]: a
/// message id that held a credential becomes a digest of itself, distinct
/// per call; a model redaction lengthened past the bound becomes
/// [`crate::redact::REDACTED`]), keyed as its entry; the ledger records them under source `usage` (the entries under
/// `observer`), so the two key spaces never meet, and under the job's
/// execution, where the cost fold reads them. Refused whole: an entry
/// [`NodeAgentEventsPush::validate`] refuses, or a malformed usage entry.
pub fn ledger_payload(events: &[NodeAgentEventEntry]) -> Result<Value, Error> {
    validate_entries(events)?;
    let mut items = Vec::with_capacity(events.len());
    let mut usage = Vec::new();
    for entry in events {
        // Checked as sent, then redacted: no secret reaches the usage.
        let raw_usage = super::agent::model_usage(&entry.kind)?;
        let key = entry_key(&entry.source_event_id, raw_usage.as_ref());
        if let Some(mut model_usage) = raw_usage {
            redact_event(&mut model_usage);
            if let EventKind::ModelUsage {
                message_id, model, ..
            } = &mut model_usage
            {
                if !valid_bounded_key(model) {
                    *model = crate::redact::REDACTED.to_string();
                }
                if !valid_bounded_key(message_id) {
                    return Err(Error::Body("model_usage"));
                }
            }
            usage.push(json!({
                "source_event_id": key,
                "kind": model_usage,
            }));
        }
        let mut kind = entry.kind.clone();
        // A usage report is not the cost contract: its reader keeps the
        // closed members it understands and drops the rest, so a malformed
        // report never takes the usage entries beside it down.
        if let EventKind::AgentObserved {
            event_kind,
            metadata,
            ..
        } = &mut kind
            && event_kind == super::usage_report::USAGE_REPORT
        {
            *metadata = super::usage_report::normalize(metadata);
        }
        redact_event(&mut kind);
        items.push(json!({
            "source_event_id": key,
            "kind": kind,
        }));
    }
    Ok(json!({ "events": items, "usage": usage }))
}

/// The key an entry is kept under. The node's may embed a message id
/// (the Go emitter's `n:<boot8>:<terminal>:usage:<message_id>:<hex12>`),
/// and with it a credential a whole-text pass does not see: a key run of
/// base64 is one only standing alone. So when the entry's own usage
/// carries a credential (in its message id or model), or any `:` segment
/// of the key does, or the whole key does, it is kept as
/// [`redacted_key`] of itself; otherwise as [`safe_key`] keeps it.
fn entry_key(source_event_id: &str, raw_usage: Option<&EventKind>) -> String {
    let changed = |text: &str| redact(text) != text;
    let usage_credential = match raw_usage {
        Some(EventKind::ModelUsage {
            message_id, model, ..
        }) => changed(message_id) || changed(model),
        _ => false,
    };
    if usage_credential || source_event_id.split(':').any(changed) || changed(source_event_id) {
        redacted_key(source_event_id)
    } else {
        safe_key(source_event_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redact::REDACTED;

    fn sample_observed(summary: &str) -> EventKind {
        EventKind::AgentObserved {
            terminal_address: "t7".to_string(),
            managed_session_id: Some("session_forged_9".to_string()),
            engine: Some("claude".to_string()),
            native_session_id: Some("nat-1".to_string()),
            fidelity: "session_enriched".to_string(),
            origins: vec!["herdr_pty".to_string(), "native_session".to_string()],
            event_kind: "tool_started".to_string(),
            summary: Some(summary.to_string()),
            observed_at_ms: Some(1_700_000_000_000),
            metadata: json!({ "tool_name": "Bash" }),
        }
    }

    #[test]
    fn node_agent_events_push_validates_bounds_local_terminal_and_redacts() {
        let push = NodeAgentEventsPush {
            v: VERSION,
            cell_id: "c0".to_string(),
            terminal: "t7".to_string(),
            fidelity: Some("session_enriched".to_string()),
            latest_key: Some("k-1".to_string()),
            events: vec![NodeAgentEventEntry {
                source_event_id: "node:t7:k-1".to_string(),
                kind: sample_observed("export TOKEN=ghp_0123456789abcdefghij012345"),
            }],
        };
        let bytes = proto_json::to_vec(&push);
        let parsed = NodeAgentEventsPush::parse(&bytes).expect("parse valid push");
        assert_eq!(parsed.terminal, "t7");
        let ledger = ledger_payload(&parsed.events).expect("a ledger payload");
        let serialized = ledger.to_string();
        assert!(!serialized.contains("ghp_012345"));
        assert!(serialized.contains(REDACTED));
        assert_eq!(ledger["usage"], json!([]), "a tool call carries no usage");

        let too_long_term = "a".repeat(129);
        for bad_term in [
            "n252/t7",
            "../t7",
            ".",
            "..",
            "-t1",
            ".t1",
            "_t1",
            "",
            "bad term",
            "\u{00a0}t1",
            "t1\u{2028}x",
            "t1\u{202e}x",
            too_long_term.as_str(),
        ] {
            let mut bad = push.clone();
            bad.terminal = bad_term.to_string();
            assert!(
                NodeAgentEventsPush::parse(&proto_json::to_vec(&bad)).is_err(),
                "{bad_term:?}"
            );
        }

        let mut bad_kind = push.clone();
        bad_kind.events[0].kind = EventKind::MessageReceived;
        assert!(NodeAgentEventsPush::parse(&proto_json::to_vec(&bad_kind)).is_err());

        let mut too_many = push;
        too_many.events = vec![
            NodeAgentEventEntry {
                source_event_id: "k".to_string(),
                kind: sample_observed("ok"),
            };
            MAX_NODE_AGENT_EVENTS_BATCH + 1
        ];
        assert!(NodeAgentEventsPush::parse(&proto_json::to_vec(&too_many)).is_err());
    }

    /// A node's `model_usage` entry keyed `key`, carrying `metadata`.
    fn usage_entry(key: &str, metadata: Value) -> NodeAgentEventEntry {
        NodeAgentEventEntry {
            source_event_id: key.to_string(),
            kind: EventKind::AgentObserved {
                terminal_address: "t7".to_string(),
                managed_session_id: None,
                engine: Some("claude".to_string()),
                native_session_id: Some("nat-1".to_string()),
                fidelity: "session_enriched".to_string(),
                origins: vec!["native_session".to_string()],
                event_kind: super::super::agent::MODEL_USAGE.to_string(),
                summary: None,
                observed_at_ms: Some(1_764_400_000_000),
                metadata,
            },
        }
    }

    /// A model call's usage, as a node's entry carries it.
    fn sample_usage() -> Value {
        json!({"message_id": "msg_01", "model": "claude-opus-5-5",
               "input_tokens": 1200, "output_tokens": 340,
               "cache_write_tokens": 5000, "cache_read_tokens": 80000})
    }

    /// A `model_usage` entry becomes one `model.usage` usage entry keyed
    /// `<key>:usage`, beside the entry itself; a malformed one, or one whose
    /// usage key would pass 256 bytes, refuses the whole payload.
    #[test]
    fn the_ledger_payload_carries_each_model_calls_usage_once() {
        let usage = sample_usage();
        let events = [
            NodeAgentEventEntry {
                source_event_id: "n:t7:k-1".to_string(),
                kind: sample_observed("Bash: cargo test"),
            },
            usage_entry("n:t7:k-2", usage.clone()),
        ];
        let payload = ledger_payload(&events).expect("a ledger payload");
        assert_eq!(payload["events"].as_array().map(Vec::len), Some(2));
        assert_eq!(
            payload["usage"],
            json!([{"source_event_id": "n:t7:k-2",
                    "kind": {"name": "model.usage", "detail": {
                        "message_id": "msg_01", "model": "claude-opus-5-5",
                        "at_ms": 1_764_400_000_000_u64, "input_tokens": 1200,
                        "output_tokens": 340, "cache_write_tokens": 5000,
                        "cache_read_tokens": 80000}}}])
        );

        // Keyed as its entry, to the longest key there is, and no longer.
        let longest = "k".repeat(MAX_EVENT_KEY_BYTES);
        let payload = ledger_payload(&[usage_entry(&longest, usage.clone())]).unwrap();
        assert_eq!(
            payload["usage"][0]["source_event_id"]
                .as_str()
                .map(str::len),
            Some(MAX_EVENT_KEY_BYTES)
        );
        let over = "k".repeat(MAX_EVENT_KEY_BYTES + 1);
        assert_eq!(
            ledger_payload(&[usage_entry(&over, usage.clone())]),
            Err(Error::Body("source_event_id"))
        );
        let mut extra = usage.clone();
        extra["usd"] = json!(3);
        assert!(ledger_payload(&[usage_entry("n:t7:k-3", extra)]).is_err());
        assert!(ledger_payload(&[usage_entry("n:t7:k-4", json!({}))]).is_err());

        // A message id or a model bounded as a key: 256 bytes, no control
        // character (the ledger keys the cost fold by the message id).
        for (field, bad) in [
            ("message_id", noise(3000)),
            ("model", noise(3000)),
            ("message_id", "k".repeat(MAX_EVENT_KEY_BYTES + 1)),
            ("message_id", "msg\u{85}01".to_string()),
            ("model", "opus\n".to_string()),
        ] {
            let mut oversized = usage.clone();
            oversized[field] = json!(bad);
            assert_eq!(
                ledger_payload(&[usage_entry("n:t7:k-5", oversized)]),
                Err(Error::Body("model_usage")),
                "{field}: {} bytes",
                bad.len()
            );
        }
        let mut widest = usage.clone();
        widest["message_id"] = json!("m".repeat(MAX_EVENT_KEY_BYTES));
        widest["model"] = json!("o".repeat(MAX_EVENT_KEY_BYTES));
        assert!(ledger_payload(&[usage_entry("n:t7:k-6", widest)]).is_ok());
    }

    /// A usage entry's message id and model are checked as sent, then
    /// redacted: a credential redaction would shrink into bounds is
    /// refused; two calls with different secrets keep two keys, each the
    /// same on a retry; a secret is redacted in the entry and its usage.
    #[test]
    fn a_usage_entry_is_checked_as_sent_then_redacted() {
        let usage = sample_usage();

        // Checked as sent: a credential that redaction would shrink into
        // bounds, or a control character it would remove, is refused.
        for (field, bad) in [
            (
                "message_id",
                format!("TOKEN={}", "x".repeat(MAX_EVENT_KEY_BYTES)),
            ),
            (
                "model",
                format!("TOKEN={}", "x".repeat(MAX_EVENT_KEY_BYTES)),
            ),
            ("message_id", "{\"token\": \"ab\tcd\"}".to_string()),
            ("model", "{\"token\": \"ab\tcd\"}".to_string()),
        ] {
            let mut raw = usage.clone();
            raw[field] = json!(bad);
            assert_eq!(
                ledger_payload(&[usage_entry("n:t7:k-8", raw)]),
                Err(Error::Body("model_usage")),
                "{field}: {bad:?}"
            );
        }

        // Two calls whose message ids hold different secrets: two keys,
        // each the same on a retry, no secret in either.
        let call = |secret: &str| {
            let mut entry = usage.clone();
            entry["message_id"] = json!(format!("msg {secret}"));
            ledger_payload(&[usage_entry("n:t7:k-9", entry)]).unwrap()["usage"][0]["kind"]["detail"]
                ["message_id"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let (one, two) = (
            call("ghp_0123456789abcdefghij012345"),
            call("ghp_9876543210abcdefghij012345"),
        );
        assert_ne!(one, two, "two calls, two keys");
        assert_eq!(
            call("ghp_0123456789abcdefghij012345"),
            one,
            "a retry, one key"
        );
        for key in [&one, &two] {
            assert!(key.starts_with(REDACTED) && !key.contains("ghp_"), "{key}");
        }

        // A secret in a usage entry's message id or model is redacted in
        // its entry and its usage alike.
        let secret = "ghp_0123456789abcdefghij012345";
        let mut leaky = usage;
        leaky["message_id"] = json!(format!("msg {secret}"));
        leaky["model"] = json!(format!("opus TOKEN={secret}"));
        let payload = ledger_payload(&[usage_entry("n:t7:k-7", leaky)]).unwrap();
        assert!(!payload.to_string().contains("ghp_012345"), "{payload}");
        let detail = &payload["usage"][0]["kind"]["detail"];
        for field in ["message_id", "model"] {
            assert!(
                detail[field].as_str().unwrap().contains(REDACTED),
                "usage {field}: {detail}"
            );
            assert!(
                payload["events"][0]["kind"]["detail"]["metadata"][field]
                    .as_str()
                    .unwrap()
                    .contains(REDACTED),
                "entry {field}"
            );
        }
    }

    /// The Go emitter's usage key embeds the message id
    /// (`n:<boot8>:<terminal>:usage:<message_id>:<hex12>`): a credential in
    /// it reaches no part of the payload, and the key stays one per call,
    /// the same on a retry; a plain key written as a credential call's
    /// generated one never aliases it.
    #[test]
    fn a_usage_key_holding_a_credential_is_kept_safe_and_distinct() {
        let usage_entry = |key: &str, message_id: &str| NodeAgentEventEntry {
            source_event_id: key.to_string(),
            kind: EventKind::AgentObserved {
                terminal_address: "t7".to_string(),
                managed_session_id: None,
                engine: Some("claude".to_string()),
                native_session_id: None,
                fidelity: "session_enriched".to_string(),
                origins: vec!["native_session".to_string()],
                event_kind: super::super::agent::MODEL_USAGE.to_string(),
                summary: None,
                observed_at_ms: Some(1_764_400_000_000),
                metadata: json!({"message_id": message_id, "model": "claude-opus-5-5",
                                 "input_tokens": 1, "output_tokens": 1,
                                 "cache_write_tokens": 0, "cache_read_tokens": 0}),
            },
        };
        let go_call = |secret: &str| {
            let message_id = format!("msg {secret}");
            let key = format!("n:deadbeef:t7:usage:{message_id}:0123456789ab");
            ledger_payload(&[usage_entry(&key, &message_id)]).expect("a payload")
        };
        let keys = |payload: &Value| {
            (
                payload["events"][0]["source_event_id"]
                    .as_str()
                    .unwrap()
                    .to_string(),
                payload["usage"][0]["source_event_id"]
                    .as_str()
                    .unwrap()
                    .to_string(),
                payload["usage"][0]["kind"]["detail"]["message_id"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            )
        };
        let (first, second) = (
            "ghp_0123456789abcdefghij012345",
            "ghp_9876543210abcdefghij012345",
        );
        let one = go_call(first);
        let two = go_call(second);
        for (payload, secret) in [(&one, first), (&two, second)] {
            let text = payload.to_string();
            assert!(!text.contains(secret) && !text.contains("ghp_"), "{text}");
        }
        let (one_keys, two_keys) = (keys(&one), keys(&two));
        assert_eq!(
            one_keys.0, one_keys.1,
            "the entry and its usage keyed alike"
        );
        assert!(one_keys.0.starts_with(REDACTED), "{}", one_keys.0);
        assert_ne!(one_keys.0, two_keys.0, "two calls, two keys");
        assert_ne!(one_keys.2, two_keys.2, "two calls, two message ids");
        assert_eq!(keys(&go_call(first)), one_keys, "a retry, the same keys");

        // A plain call whose key and message id are written as the
        // credential call's generated ones: kept apart from it.
        let forged = ledger_payload(&[usage_entry(&one_keys.0, &one_keys.2)]).unwrap();
        let forged_keys = keys(&forged);
        assert!(
            forged_keys.0.starts_with("literal:sha256:"),
            "{}",
            forged_keys.0
        );
        assert!(
            forged_keys.2.starts_with("literal:sha256:"),
            "{}",
            forged_keys.2
        );
        assert_ne!(forged_keys.0, one_keys.0);
        assert_ne!(forged_keys.2, one_keys.2, "never the same cost row");
        // A plain key is kept as sent.
        let plain = ledger_payload(&[usage_entry(
            "n:deadbeef:t7:usage:msg_01:0123456789ab",
            "msg_01",
        )])
        .unwrap();
        assert_eq!(
            keys(&plain),
            (
                "n:deadbeef:t7:usage:msg_01:0123456789ab".to_string(),
                "n:deadbeef:t7:usage:msg_01:0123456789ab".to_string(),
                "msg_01".to_string()
            )
        );
    }

    /// A message id that is a run of 64 base64 characters of both cases (a
    /// key row only when it stands alone) is redacted in the usage and the
    /// entry, and the Go emitter's key that embeds it is kept as a digest:
    /// no stretch of it reaches the payload; two ids, two keys; a retry,
    /// the same keys.
    #[test]
    fn a_usage_key_embedding_a_base64_row_is_kept_as_a_digest() {
        let entry = |message_id: &str| {
            let key = format!("n:deadbeef:t7:usage:{message_id}:0123456789ab");
            NodeAgentEventEntry {
                source_event_id: key,
                kind: EventKind::AgentObserved {
                    terminal_address: "t7".to_string(),
                    managed_session_id: None,
                    engine: Some("claude".to_string()),
                    native_session_id: None,
                    fidelity: "session_enriched".to_string(),
                    origins: vec!["native_session".to_string()],
                    event_kind: super::super::agent::MODEL_USAGE.to_string(),
                    summary: None,
                    observed_at_ms: Some(1_764_400_000_000),
                    metadata: json!({"message_id": message_id, "model": "claude-opus-5-5",
                                     "input_tokens": 1, "output_tokens": 1,
                                     "cache_write_tokens": 0, "cache_read_tokens": 0}),
                },
            }
        };
        let rows = [
            "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789AbCdEfGhIjKlMnOpQrStUvWxYz+/",
            "ZyXwVuTsRqPoNmLkJiHgFeDcBa9876543210ZyXwVuTsRqPoNmLkJiHgFeDcBa/+",
        ];
        let mut seen = Vec::new();
        for row in rows {
            assert_eq!(row.len(), 64);
            assert_ne!(redact(row), row, "a key row standing alone");
            let payload = ledger_payload(&[entry(row)]).expect("a payload");
            let text = payload.to_string();
            for window in row.as_bytes().windows(12) {
                let window = std::str::from_utf8(window).unwrap();
                assert!(!text.contains(window), "{window} in {text}");
            }
            let keys = (
                payload["events"][0]["source_event_id"]
                    .as_str()
                    .unwrap()
                    .to_string(),
                payload["usage"][0]["source_event_id"]
                    .as_str()
                    .unwrap()
                    .to_string(),
                payload["usage"][0]["kind"]["detail"]["message_id"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
            assert_eq!(keys.0, keys.1);
            assert!(
                keys.0.starts_with(&format!("{REDACTED}:sha256:")),
                "{}",
                keys.0
            );
            let again = ledger_payload(&[entry(row)]).unwrap();
            assert_eq!(again, payload, "a retry, the same payload");
            seen.push(keys);
        }
        assert_ne!(seen[0].0, seen[1].0, "two ids, two keys");
        assert_ne!(seen[0].2, seen[1].2, "two ids, two message ids");
    }

    /// A node's usage-report entry keyed `key`, carrying `metadata`.
    fn report_entry(key: &str, metadata: Value) -> NodeAgentEventEntry {
        NodeAgentEventEntry {
            source_event_id: key.to_string(),
            kind: EventKind::AgentObserved {
                terminal_address: "t7".to_string(),
                managed_session_id: None,
                engine: Some("agy".to_string()),
                native_session_id: None,
                fidelity: "control_only".to_string(),
                origins: vec!["spawn_control".to_string()],
                event_kind: super::super::usage_report::USAGE_REPORT.to_string(),
                summary: None,
                observed_at_ms: Some(1_765_000_000_000),
                metadata,
            },
        }
    }

    /// A usage report is stored beside the cost entries, normalized to the
    /// members this reader knows; it never becomes a `model.usage` entry,
    /// and a malformed one cannot take the usage entries down with it.
    #[test]
    fn a_usage_report_is_stored_beside_usage_and_never_as_usage() {
        let report = json!({
            "attempt": 3,
            "source": "unavailable",
            "reason": "no_native_usage",
            "requested_model": "claude-opus-5-5",
            "reported_model": "",
            "account": "keep:0123456789abcdef",
            "fault": "quota_exhausted",
            "quota_reset_at_ms": 1_765_000_003_600_000u64,
            "sampled_at_ms": 1_765_000_000_000u64,
            "future_field": {"a": 1},
        });
        let events = [
            usage_entry("n:t7:k-2", sample_usage()),
            report_entry("n:t7:usage-report:3", report),
        ];
        let payload = ledger_payload(&events).expect("a ledger payload");
        assert_eq!(payload["usage"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            payload["events"][1]["kind"]["detail"]["metadata"],
            json!({
                "attempt": 3,
                "source": "unavailable",
                "reason": "no_native_usage",
                "requested_model": "claude-opus-5-5",
                "account": "keep:0123456789abcdef",
                "fault": "quota_exhausted",
                "quota_reset_at_ms": 1_765_000_003_600_000u64,
                "sampled_at_ms": 1_765_000_000_000u64,
            })
        );
        assert_eq!(
            super::super::usage_report::usage_report_of(&events[1].kind),
            Some(payload["events"][1]["kind"]["detail"]["metadata"].clone())
        );
        assert_eq!(
            super::super::agent::usage_of(&NodeAgentEventsPush {
                v: 1,
                cell_id: "c0".into(),
                terminal: "t7".into(),
                fidelity: None,
                latest_key: None,
                events: events.to_vec(),
            })
            .expect("usage"),
            vec![EventKind::ModelUsage {
                message_id: "msg_01".into(),
                model: "claude-opus-5-5".into(),
                at_ms: 1_764_400_000_000,
                input_tokens: 1200,
                output_tokens: 340,
                cache_write_tokens: 5000,
                cache_read_tokens: 80000,
            }]
        );

        // Missing or malformed members are dropped, not refused: the
        // usage entry beside the report still lands.
        let payload = ledger_payload(&[
            usage_entry("n:t7:k-2", sample_usage()),
            report_entry("n:t7:usage-report:3", json!("not an object")),
        ])
        .expect("a report is diagnostic");
        assert_eq!(payload["usage"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            payload["events"][1]["kind"]["detail"]["metadata"],
            json!({})
        );
    }

    /// `len` bytes no compressor shrinks much (a xorshift stream as hex).
    fn noise(len: usize) -> String {
        use std::fmt::Write as _;
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut text = String::with_capacity(len);
        while text.len() < len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let _ = write!(text, "{state:016x}");
        }
        text.truncate(len);
        text
    }
}
