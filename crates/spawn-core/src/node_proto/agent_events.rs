//! Pure protocol types and validation for remote node local-fusion incremental

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::event::EventKind;
use crate::redact::{redact, redact_event, redacted_key, safe_key};
use crate::tui::TerminalAddress;

use super::json as proto_json;
use super::{Error, Limit, VERSION};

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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Usage {
    message_id: String,
    model: String,
    input_tokens: u64,
    output_tokens: u64,
    cache_write_tokens: u64,
    cache_read_tokens: u64,
}

/// The [`EventKind::ModelUsage`] an `agent.observed` entry of event kind
fn model_usage(kind: &EventKind) -> Result<Option<EventKind>, Error> {
    let EventKind::AgentObserved {
        event_kind,
        observed_at_ms,
        metadata,
        ..
    } = kind
    else {
        return Ok(None);
    };
    if event_kind != "model_usage" {
        return Ok(None);
    }
    let usage: Usage =
        serde_json::from_value(metadata.clone()).map_err(|_| Error::Body("model_usage"))?;
    let at_ms = observed_at_ms.ok_or(Error::Body("model_usage observed_at_ms"))?;
    if !valid_bounded_key(&usage.message_id) || !valid_bounded_key(&usage.model) {
        return Err(Error::Body("model_usage"));
    }
    Ok(Some(EventKind::ModelUsage {
        message_id: usage.message_id,
        model: usage.model,
        at_ms,
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cache_write_tokens: usage.cache_write_tokens,
        cache_read_tokens: usage.cache_read_tokens,
    }))
}

/// Validates a single-segment node-local terminal identifier (`"t7"`, never `"n252/t7"`),
pub fn validate_node_local_terminal(raw: &str) -> Result<TerminalAddress, Error> {
    let bytes = raw.as_bytes();
    if raw.is_empty()
        || raw.len() > 128
        || raw.contains("..")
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
pub fn ledger_payload(events: &[NodeAgentEventEntry]) -> Result<Value, Error> {
    validate_entries(events)?;
    let mut items = Vec::with_capacity(events.len());
    let mut usage = Vec::new();
    for entry in events {
        let raw_usage = model_usage(&entry.kind)?;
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
#[path = "agent_events_tests.rs"]
mod tests;
