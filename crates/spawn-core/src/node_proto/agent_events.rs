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
