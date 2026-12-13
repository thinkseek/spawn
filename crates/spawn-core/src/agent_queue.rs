//! Orthogonal domain contracts for the global agent persistent queue bus
//! and agent observability ledger ingestion (`Wave-AR AR-4C`).
//!
//! Pure domain layer (no IO, no clocks, `#![forbid(unsafe_code)]`):
//! - Closed delivery modes (`auto | steer | queue | interrupt`) and item states;
//! - Strict input validation matching PostgreSQL `spawn_human_agent_queue` bounds;
//! - Deterministic `AgentId` / `SessionId` identity derivation for external and
//!   Spawn-managed Herdr terminals;
//! - Bounded, secret-redacted mapping from [`FusedEventsReport`] entries into
//!   idempotent [`EventKind::AgentObserved`] ledger records.

use std::fmt::{self, Write as _};

use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::agent_events::{
    EventFidelity, EventOrigin, FusedAgentEvent, FusedEventKind, FusedEventsReport,
};
use crate::event::EventKind;
use crate::id::SessionId;
use crate::redact::{redact, redact_event};
use crate::tui::{ScreenGuard, TerminalAddress, TerminalOrigin, TuiActionOutcome};

/// Maximum queued message body size in UTF-8 bytes (aligned with `spawn_human_input`).
pub(crate) const MAX_QUEUE_TEXT_BYTES: usize = 8192;

/// Maximum idempotency key length in UTF-8 bytes (aligned with `MAX_MASTER_KEY_BYTES`).
pub(crate) const MAX_QUEUE_KEY_BYTES: usize = 240;

/// Default maximum queue items returned by list queries.
pub const DEFAULT_QUEUE_LIST_LIMIT: usize = 50;

/// Hard cap on queue items returned by list queries.
pub const MAX_QUEUE_LIST_LIMIT: usize = 200;

/// Maximum events accepted in a single `spawn_human_agent_events_ingest` batch.
pub const MAX_LEDGER_BATCH_EVENTS: usize = 200;

/// Maximum UTF-8 bytes kept in a persisted `agent.observed` summary.
pub(crate) const MAX_LEDGER_SUMMARY_BYTES: usize = 1024;

/// Maximum Unicode scalar values kept in an `agent.queue_updated` audit preview.
pub(crate) const MAX_QUEUE_AUDIT_SUMMARY_CHARS: usize = 256;

/// Default lease duration for a claimed `delivering` queue item (milliseconds).
pub(crate) const DEFAULT_QUEUE_LEASE_MS: i64 = 60_000;

const fn default_queue_lease_ms() -> i64 {
    DEFAULT_QUEUE_LEASE_MS
}

/// Closed allowlist of `audit_action` values when completing as `delivered`.
pub(crate) const COMPLETE_DELIVERED_ACTIONS: [&str; 3] = ["delivered", "steered", "interrupted"];

/// Closed allowlist of `audit_action` values when completing as `failed`.
pub(crate) const COMPLETE_FAILED_ACTIONS: [&str; 2] = ["failed", "lease_expired"];

/// Delivery mode for a global agent queue message.
///
/// Closed `snake_case` wire enum: `"auto"`, `"steer"`, `"queue"`, `"interrupt"`.
/// [`Self::as_str`] and [`Self::parse`] match the serde wire names identically,
/// and any other string is rejected.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentQueueMode {
    /// Deliver immediately when idle and queue is empty; otherwise persist as queued.
    #[default]
    Auto,
    /// Interrupt an active turn if needed and deliver immediately.
    Steer,
    /// Append persistently at the tail without disturbing a live turn.
    Queue,
    /// Send a terminal interrupt (with optional follow-up text).
    Interrupt,
}

impl AgentQueueMode {
    /// All closed queue delivery modes in canonical CLI/API order.
    pub const ALL: [Self; 4] = [Self::Auto, Self::Steer, Self::Queue, Self::Interrupt];

    /// Canonical lowercase wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Steer => "steer",
            Self::Queue => "queue",
            Self::Interrupt => "interrupt",
        }
    }

    /// Parses a wire delivery mode (`auto | steer | queue | interrupt`).
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        Self::ALL
            .into_iter()
            .find(|mode| mode.as_str() == trimmed)
            .ok_or_else(|| format!("mode {raw:?} is not one of auto, steer, queue, interrupt"))
    }
}

impl fmt::Display for AgentQueueMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Lifecycle state of one persisted item in `spawn_agent_queue`.
///
/// Closed `snake_case` wire enum: `"queued"`, `"delivering"`, `"delivered"`,
/// `"cancelled"`, `"failed"`. [`Self::as_str`] and [`Self::parse`] match the
/// serde wire names identically, and any other string is rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentQueueStatus {
    /// Waiting in persistent queue order.
    Queued,
    /// Atomically claimed for live delivery to the target Herdr terminal.
    Delivering,
    /// Successfully delivered to the target Herdr terminal.
    Delivered,
    /// Cancelled before delivery.
    Cancelled,
    /// Delivery attempted and failed.
    Failed,
}

impl AgentQueueStatus {
    /// Canonical lowercase wire status.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Delivering => "delivering",
            Self::Delivered => "delivered",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }

    /// Parses a wire status string.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "queued" => Ok(Self::Queued),
            "delivering" => Ok(Self::Delivering),
            "delivered" => Ok(Self::Delivered),
            "cancelled" => Ok(Self::Cancelled),
            "failed" => Ok(Self::Failed),
            other => Err(format!("unknown agent queue status {other:?}")),
        }
    }

    /// True while the item has not reached a terminal state.
    pub const fn is_open(self) -> bool {
        matches!(self, Self::Queued | Self::Delivering)
    }
}

impl fmt::Display for AgentQueueStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Persisted row in the global agent communication queue (`spawn_agent_queue`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentQueueItem {
    /// Surrogate row identifier.
    pub id: i64,
    /// Normalized Herdr terminal address (`t1` or `machine/t1`).
    pub terminal_address: String,
    /// Bound ledger `agent_id`.
    pub agent_id: String,
    /// Bound ledger `session_id`.
    pub session_id: String,
    /// Verified active Spawn worker session correlated at enqueue time, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_session_id: Option<String>,
    /// Caller-provided idempotency key unique per principal.
    pub idempotency_key: String,
    /// Requested or promoted delivery mode.
    pub mode: AgentQueueMode,
    /// Message text payload (`""` allowed only for `interrupt`).
    pub text: String,
    /// Monotonic ordering rank among open queued items.
    pub position: i64,
    /// Current lifecycle state.
    pub status: AgentQueueStatus,
    /// Acting principal (`human` or `owner`).
    pub principal: String,
    /// Optimistic revision counter incremented on every mutation.
    pub revision: i32,
    /// Bounded redacted delivery error when `status == Failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// UTC creation timestamp in milliseconds.
    pub created_at_ms: i64,
    /// UTC last-updated timestamp in milliseconds.
    pub updated_at_ms: i64,
    /// UTC claim timestamp in milliseconds while `status == Delivering`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_at_ms: Option<i64>,
    /// Lease duration in milliseconds guarding `Delivering` claims.
    #[serde(default = "default_queue_lease_ms")]
    pub lease_ms: i64,
    /// UTC delivery timestamp in milliseconds when delivered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at_ms: Option<i64>,
}

/// Ordered queue snapshot for a single global Herdr terminal address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentQueueList {
    /// Normalized Herdr terminal address.
    pub address: String,
    /// Number of items included in `items`.
    pub count: usize,
    /// Total currently queued items (`status == Queued`) on `address`.
    pub queued_count: usize,
    /// Returned queue items ordered appropriately.
    pub items: Vec<AgentQueueItem>,
}

/// Dispatch request for `POST /api/agents/<addr>/queue` and CLI `send --mode` / `queue add`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentQueueDispatchRequest {
    /// Delivery mode (`auto | steer | queue | interrupt`), defaulting to `auto`.
    #[serde(default)]
    pub mode: AgentQueueMode,
    /// Message text (required for `auto | steer | queue`; optional for `interrupt`).
    #[serde(default)]
    pub text: Option<String>,
    /// Idempotency key (may also arrive via HTTP `Idempotency-Key` header).
    #[serde(default)]
    pub key: Option<String>,
    /// Optional optimistic screen guard checked before live send/interrupt.
    #[serde(default)]
    pub expected_guard: Option<ScreenGuard>,
    /// Deliver even when the live agent reports `blocked` (`auto | steer | interrupt`).
    #[serde(default)]
    pub force: bool,
}

/// Request payload for `PATCH /api/agents/<addr>/queue/<id>` (`queue edit`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentQueueEditRequest {
    /// Replacement message text.
    pub text: String,
}

/// Request payload for `POST /api/agents/<addr>/queue/<id>/reorder` (`queue reorder`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentQueueReorderRequest {
    /// Existing open item id to place this item before, or `None` to move to tail.
    #[serde(default)]
    pub before_id: Option<i64>,
}

/// Request payload for `POST /api/agents/<addr>/queue/<id>/promote` (`queue promote`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentQueuePromoteRequest {
    /// Optional optimistic screen guard checked before interrupting/sending.
    #[serde(default)]
    pub expected_guard: Option<ScreenGuard>,
    /// Send even when the terminal currently reports `blocked`.
    #[serde(default)]
    pub force: bool,
}

/// Request payload for `POST /api/agents/<addr>/queue/drain` (`queue drain`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentQueueDrainRequest {
    /// Optional optimistic screen guard checked before sending the head item.
    #[serde(default)]
    pub expected_guard: Option<ScreenGuard>,
    /// Deliver even when the agent is not idle (`force = true`).
    #[serde(default)]
    pub force: bool,
}

/// Request payload for `POST /api/agents/<addr>/events/sync` (`events --persist`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentEventsSyncRequest {
    /// Maximum fused events to pull and persist (`1..=MAX_LEDGER_BATCH_EVENTS`).
    #[serde(default)]
    pub limit: Option<usize>,
    /// Incremental `latest_key` cursor passed through to event fusion.
    #[serde(default)]
    pub after_key: Option<String>,
}

/// Result of dispatching or enqueueing a global agent message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentQueueDispatchOutcome {
    /// Resulting queue record in PostgreSQL.
    pub item: AgentQueueItem,
    /// True when the request hit an idempotent replay without creating or re-sending.
    pub replayed: bool,
    /// True when the message or interrupt was delivered to the live Herdr terminal.
    pub dispatched: bool,
    /// Outcome from `terminal.send` when text delivery ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<TuiActionOutcome>,
    /// Outcome from `terminal.interrupt` when interruption ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interrupt: Option<TuiActionOutcome>,
}

/// Result of attempting to drain the head open item from a terminal queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentQueueDrainOutcome {
    /// True when a queued item was claimed and delivered.
    pub drained: bool,
    /// Machine-readable reason when `drained == false` (`queue_empty`, `agent_busy`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Claimed and updated queue item when an item was processed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<AgentQueueItem>,
    /// Outcome from `terminal.send` when delivered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<TuiActionOutcome>,
}

/// Deterministic ledger identity binding for a global Herdr terminal address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentLedgerIdentity {
    /// Existing Spawn session id when `origin` is `SpawnManaged` with a valid `SessionId`
    /// and a non-federated local terminal address.
    pub preferred_session: Option<SessionId>,
}

/// One validated, secret-redacted observation ready for idempotent `spawn_events` ingest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentLedgerEventInput {
    /// Bounded deterministic `source_event_id` for `(session_id, 'observer', source_event_id)` dedup.
    pub source_event_id: String,
    /// Normalized [`EventKind::AgentObserved`] payload.
    pub kind: EventKind,
}

/// Summary returned after idempotently ingesting fused agent events into `spawn_events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentLedgerSyncSummary {
    /// Normalized Herdr terminal address.
    pub address: String,
    /// Target `agent_id` in `spawn_events`.
    pub agent_id: String,
    /// Target `session_id` in `spawn_events`.
    pub session_id: String,
    /// Highest provenance fidelity observed across the synced report.
    pub fidelity: EventFidelity,
    /// Number of normalized events submitted in the batch.
    pub received: usize,
    /// Count of newly inserted rows in `spawn_events`.
    pub inserted: usize,
    /// Count of idempotent duplicate rows skipped via `spawn_events_source_key`.
    pub deduplicated: usize,
    /// Latest fused `canonical_key` cursor reported by Herdr/fusion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_key: Option<String>,
    /// Highest `spawn_events.id` touched or matched during this sync, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_event_id: Option<i64>,
}

/// Validates a queued message body against PostgreSQL `spawn_human_agent_queue` bounds.
pub fn validate_queue_text(text: &str, allow_empty: bool) -> Result<(), String> {
    if !allow_empty && text.trim().is_empty() {
        return Err("a queue message needs non-blank text".to_string());
    }
    if text.len() > MAX_QUEUE_TEXT_BYTES {
        return Err(format!(
            "a queue message is at most {MAX_QUEUE_TEXT_BYTES} bytes, not {}",
            text.len()
        ));
    }
    if text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
    {
        return Err("a queue message holds no control character but tab and line ends".to_string());
    }
    Ok(())
}

/// Validates an idempotency key (`1..=240` bytes, no control characters).
pub fn validate_queue_key(key: &str) -> Result<(), String> {
    if key.is_empty() || key.len() > MAX_QUEUE_KEY_BYTES || key.chars().any(char::is_control) {
        return Err(format!(
            "idempotency key must be 1..={MAX_QUEUE_KEY_BYTES} bytes without control characters"
        ));
    }
    Ok(())
}

/// Validates a complete [`AgentQueueDispatchRequest`] and returns its normalized text.
pub fn validate_dispatch_request(req: &AgentQueueDispatchRequest) -> Result<String, String> {
    if req.expected_guard.is_some() && req.force {
        return Err("cannot combine expected_guard with force=true".to_string());
    }
    if req.mode == AgentQueueMode::Queue && (req.expected_guard.is_some() || req.force) {
        return Err("mode \"queue\" does not accept expected_guard or force".to_string());
    }
    if let Some(key) = req.key.as_deref() {
        validate_queue_key(key)?;
    }
    let allow_empty = req.mode == AgentQueueMode::Interrupt;
    let raw = req.text.as_deref().unwrap_or_default();
    if allow_empty && raw.is_empty() {
        return Ok(String::new());
    }
    validate_queue_text(raw, allow_empty)?;
    Ok(raw.to_string())
}

/// Computes the 64-character lowercase SHA-256 hex digest of UTF-8 `text`.
#[must_use]
pub fn queue_body_sha256(text: &str) -> String {
    sha256_prefix(text, 64)
}

/// Validates that `action` belongs to the closed audit action allowlist for `delivered`
/// without echoing the rejected caller input in the error message.
pub fn validate_complete_audit_action(delivered: bool, action: &str) -> Result<(), String> {
    let allowed = if delivered {
        COMPLETE_DELIVERED_ACTIONS.as_slice()
    } else {
        COMPLETE_FAILED_ACTIONS.as_slice()
    };
    if allowed.contains(&action) {
        return Ok(());
    }
    Err(format!(
        "invalid completion audit action for delivered={delivered} (expected one of {})",
        allowed.join(", ")
    ))
}

/// Returns a bounded, secret-redacted preview suitable for `agent.queue_updated.summary`.
#[must_use]
pub fn redacted_queue_summary(text: &str) -> Option<String> {
    let clean = redact(text);
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(truncate_chars(trimmed, MAX_QUEUE_AUDIT_SUMMARY_CHARS))
}

/// Resolves optional managed-session affinity for `address` and `origin`.
/// Federated remote terminals (`<machine>/<terminal>`) never inherit a local
/// `SpawnManaged` `preferred_session`.
#[must_use]
pub fn resolve_terminal_ledger_identity(
    address: &TerminalAddress,
    origin: &TerminalOrigin,
) -> AgentLedgerIdentity {
    let preferred_session = if address.is_federated() {
        None
    } else {
        match origin {
            TerminalOrigin::SpawnManaged { owner_session, .. } => {
                SessionId::new(owner_session.clone()).ok()
            }
            TerminalOrigin::External {} => None,
        }
    };
    AgentLedgerIdentity { preferred_session }
}

/// Builds a deterministic, control-char-free `source_event_id` within `MAX_QUEUE_KEY_BYTES`.
#[must_use]
pub(crate) fn bounded_source_event_id(prefix: &str, raw_key: &str) -> String {
    let candidate = format!("{prefix}{raw_key}");
    if !raw_key.is_empty()
        && candidate.len() <= MAX_QUEUE_KEY_BYTES
        && !candidate.chars().any(char::is_control)
    {
        return candidate;
    }
    let digest = sha256_prefix(raw_key, 32);
    format!("{prefix}sha256:{digest}")
}

/// Maps up to `max_events` newest events from `report` into bounded, redacted ledger inputs.
#[must_use]
pub fn build_ledger_batch(
    report: &FusedEventsReport,
    address: &TerminalAddress,
    max_events: usize,
) -> Vec<AgentLedgerEventInput> {
    let cap = max_events.min(MAX_LEDGER_BATCH_EVENTS);
    if cap == 0 || report.events.is_empty() {
        return Vec::new();
    }
    let start = report.events.len().saturating_sub(cap);
    report.events[start..]
        .iter()
        .map(|ev| build_one_ledger_event(report, address, ev))
        .collect()
}

fn build_one_ledger_event(
    report: &FusedEventsReport,
    address: &TerminalAddress,
    ev: &FusedAgentEvent,
) -> AgentLedgerEventInput {
    let (event_kind, raw_summary, metadata) = fused_kind_parts(&ev.kind);
    let summary = raw_summary.and_then(|s| bound_redacted_summary(&s));
    let terminal_address = if address.is_federated() {
        address.as_str().to_string()
    } else {
        ev.terminal_address
            .clone()
            .unwrap_or_else(|| address.as_str().to_string())
    };
    let mut kind = EventKind::AgentObserved {
        terminal_address,
        managed_session_id: None,
        engine: report.engine.clone(),
        native_session_id: ev.session_id.clone().or_else(|| {
            report
                .session
                .as_ref()
                .and_then(|s| s.native_session_id.clone())
        }),
        fidelity: fidelity_wire(ev.fidelity).to_string(),
        origins: ev
            .origins
            .iter()
            .map(|o| origin_wire(*o).to_string())
            .collect(),
        event_kind: event_kind.to_string(),
        summary,
        observed_at_ms: ev.timestamp_ms,
        metadata,
    };
    redact_event(&mut kind);
    AgentLedgerEventInput {
        source_event_id: bounded_source_event_id("ar4c:obs:", &ev.canonical_key),
        kind,
    }
}

fn fidelity_wire(fidelity: EventFidelity) -> &'static str {
    match fidelity {
        EventFidelity::ScreenOnly => "screen_only",
        EventFidelity::ControlOnly => "control_only",
        EventFidelity::SessionEnriched => "session_enriched",
    }
}

fn origin_wire(origin: EventOrigin) -> &'static str {
    match origin {
        EventOrigin::HerdrPty => "herdr_pty",
        EventOrigin::NativeSession => "native_session",
        EventOrigin::SpawnControl => "spawn_control",
    }
}

fn fused_kind_parts(kind: &FusedEventKind) -> (&'static str, Option<String>, serde_json::Value) {
    match kind {
        FusedEventKind::SessionMeta {
            engine,
            cli_version,
            cwd,
            model,
        } => (
            "session_meta",
            model.clone().or_else(|| engine.clone()),
            json!({ "engine": engine, "cli_version": cli_version, "cwd": cwd, "model": model }),
        ),
        FusedEventKind::TurnStarted { turn_id } => (
            "turn_started",
            turn_id.clone(),
            json!({ "turn_id": turn_id }),
        ),
        FusedEventKind::TurnCompleted {
            turn_id,
            duration_ms,
            error,
        } => (
            "turn_completed",
            error.clone(),
            json!({ "turn_id": turn_id, "duration_ms": duration_ms }),
        ),
        FusedEventKind::UserInput { summary } => ("user_input", Some(summary.clone()), json!({})),
        FusedEventKind::Thinking {
            summary,
            duration_ms,
        } => (
            "thinking",
            Some(summary.clone()),
            json!({ "duration_ms": duration_ms }),
        ),
        FusedEventKind::AssistantMessage { summary } => {
            ("assistant_message", Some(summary.clone()), json!({}))
        }
        FusedEventKind::ToolStarted {
            tool_call_id,
            tool_name,
            summary,
        } => (
            "tool_started",
            Some(format!("{tool_name}: {summary}")),
            json!({ "tool_call_id": tool_call_id, "tool_name": tool_name }),
        ),
        FusedEventKind::ToolCompleted {
            tool_call_id,
            tool_name,
            ok,
            duration_ms,
            summary,
        } => (
            "tool_completed",
            Some(format!("{tool_name}: {summary}")),
            json!({
                "tool_call_id": tool_call_id,
                "tool_name": tool_name,
                "ok": ok,
                "duration_ms": duration_ms,
            }),
        ),
        FusedEventKind::UsageRecorded {
            model,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            cumulative,
        } => (
            "usage_recorded",
            model.clone(),
            json!({
                "model": model,
                "input_tokens": input_tokens,
                "output_tokens": output_tokens,
                "cache_read_tokens": cache_read_tokens,
                "cache_write_tokens": cache_write_tokens,
                "cumulative": cumulative,
            }),
        ),
        FusedEventKind::PromptBlocked {
            rule,
            choices_count,
        } => (
            "prompt_blocked",
            Some(rule.clone()),
            json!({ "rule": rule, "choices_count": choices_count }),
        ),
        FusedEventKind::ProcessState { status, rule } => (
            "process_state",
            Some(status.clone()),
            json!({ "status": status, "rule": rule }),
        ),
        FusedEventKind::ErrorObserved { message } => {
            ("error_observed", Some(message.clone()), json!({}))
        }
    }
}

fn bound_redacted_summary(raw: &str) -> Option<String> {
    let clean = redact(raw);
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(truncate_utf8_bytes(trimmed, MAX_LEDGER_SUMMARY_BYTES))
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in text.chars().enumerate() {
        if idx >= max_chars {
            break;
        }
        out.push(ch);
    }
    out
}

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = 0usize;
    for (idx, ch) in text.char_indices() {
        let next = idx + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    text[..end].to_string()
}

fn sha256_prefix(input: &str, hex_chars: usize) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(hex, "{b:02x}");
    }
    hex.truncate(hex_chars);
    hex
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use crate::agent_events::{
        EventFidelity, EventOrigin, FusedAgentEvent, FusedEventKind, FusedEventsReport,
        SessionDiscoveryStatus, SummaryInput, summarize_agent_observability,
    };
    use crate::event::EventKind;
    use crate::port::AgentStatus;
    use crate::redact::REDACTED;
    use crate::tui::{ScreenGuard, TerminalAddress, TerminalOrigin};

    use super::{
        AgentQueueDispatchRequest, AgentQueueMode, AgentQueueStatus, bounded_source_event_id,
        build_ledger_batch, queue_body_sha256, resolve_terminal_ledger_identity,
        validate_complete_audit_action, validate_dispatch_request, validate_queue_text,
    };

    #[test]
    fn queue_modes_and_statuses_round_trip() {
        for mode in AgentQueueMode::ALL {
            assert_eq!(AgentQueueMode::parse(mode.as_str()).unwrap(), mode);
        }
        assert!(AgentQueueMode::parse("restart").is_err());
        for st in [
            AgentQueueStatus::Queued,
            AgentQueueStatus::Delivering,
            AgentQueueStatus::Delivered,
            AgentQueueStatus::Cancelled,
            AgentQueueStatus::Failed,
        ] {
            assert_eq!(AgentQueueStatus::parse(st.as_str()).unwrap(), st);
        }
    }

    #[test]
    fn dispatch_validation_rejects_contradictions_and_controls() {
        let bad_guard_force = AgentQueueDispatchRequest {
            mode: AgentQueueMode::Auto,
            text: Some("hello".to_string()),
            key: Some("k1".to_string()),
            expected_guard: Some(ScreenGuard::from_raw(7)),
            force: true,
        };
        assert!(validate_dispatch_request(&bad_guard_force).is_err());
        assert!(validate_queue_text("   ", false).is_err());
        assert!(validate_queue_text("hi\x1b[31m", false).is_err());
        assert!(validate_queue_text("line1\n\tline2", false).is_ok());

        let bare_interrupt = AgentQueueDispatchRequest {
            mode: AgentQueueMode::Interrupt,
            text: None,
            key: Some("k2".to_string()),
            expected_guard: None,
            force: false,
        };
        assert_eq!(validate_dispatch_request(&bare_interrupt).unwrap(), "");
    }

    #[test]
    fn ledger_identity_avoids_collisions_and_honors_spawn_managed() {
        let local = TerminalAddress::parse("t7").unwrap();
        let remote = TerminalAddress::federated("n252", "t7").unwrap();
        assert!(
            resolve_terminal_ledger_identity(&local, &TerminalOrigin::External {})
                .preferred_session
                .is_none()
        );
        assert!(
            resolve_terminal_ledger_identity(&remote, &TerminalOrigin::External {})
                .preferred_session
                .is_none()
        );

        let managed = TerminalOrigin::SpawnManaged {
            owner_session: "session_worker_1".to_string(),
            terminal_name: "spawn-1".to_string(),
            workspace: None,
        };
        let id_local = resolve_terminal_ledger_identity(&local, &managed);
        assert_eq!(
            id_local
                .preferred_session
                .as_ref()
                .map(crate::id::SessionId::as_str),
            Some("session_worker_1")
        );
        assert!(
            resolve_terminal_ledger_identity(&remote, &managed)
                .preferred_session
                .is_none()
        );

        let invalid_managed = TerminalOrigin::SpawnManaged {
            owner_session: "bad session!".to_string(),
            terminal_name: "spawn-1".to_string(),
            workspace: None,
        };
        assert!(
            resolve_terminal_ledger_identity(&local, &invalid_managed)
                .preferred_session
                .is_none()
        );
    }

    #[test]
    fn ledger_batch_redacts_secrets_and_bounds_source_key() {
        let addr = TerminalAddress::parse("n2/t1").unwrap();
        let long_key = "k".repeat(400);
        let bounded = bounded_source_event_id("ar4c:obs:", &long_key);
        assert!(bounded.len() <= 240);
        assert!(bounded.starts_with("ar4c:obs:sha256:"));

        let events = vec![FusedAgentEvent {
            canonical_key: "native:1".to_string(),
            timestamp_ms: Some(1234),
            fidelity: EventFidelity::SessionEnriched,
            origins: BTreeSet::from([EventOrigin::NativeSession]),
            kind: FusedEventKind::ErrorObserved {
                message: "failed with sk-ant-secret0123456789abcdef".to_string(),
            },
            session_id: Some("nat-1".to_string()),
            terminal_address: None,
        }];
        let summary = summarize_agent_observability(&SummaryInput {
            events: &events,
            is_live: true,
            agent_status: AgentStatus::Idle,
            active_rule: None,
            has_osc_signal: false,
            process_tree: None,
            discovery_status: SessionDiscoveryStatus::NoLivePid {},
            now_ms: Some(2000),
        });
        let report = FusedEventsReport {
            address: "n2/t1".to_string(),
            engine: Some("claude".to_string()),
            session: None,
            fidelity: EventFidelity::SessionEnriched,
            summary,
            process_tree: None,
            latest_key: Some("native:1".to_string()),
            cursor_reset: false,
            count: 1,
            truncated: false,
            events,
        };
        let batch = build_ledger_batch(&report, &addr, 50);
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].source_event_id, "ar4c:obs:native:1");
        match &batch[0].kind {
            EventKind::AgentObserved {
                terminal_address,
                summary,
                ..
            } => {
                assert_eq!(terminal_address, "n2/t1");
                let s = summary.as_deref().unwrap();
                assert!(!s.contains("sk-ant-secret"));
                assert!(s.contains(REDACTED));
            }
            other => panic!("unexpected event kind: {other:?}"),
        }

        // Federated target address always overrides an unqualified inner event terminal_address.
        let mut unqualified = report;
        unqualified.events[0].terminal_address = Some("t1".to_string());
        let fed_batch = build_ledger_batch(&unqualified, &addr, 50);
        match &fed_batch[0].kind {
            EventKind::AgentObserved {
                terminal_address, ..
            } => assert_eq!(terminal_address, "n2/t1"),
            other => panic!("unexpected event kind: {other:?}"),
        }
    }

    #[test]
    fn request_fingerprint_sha256_and_complete_audit_action_allowlist() {
        assert_eq!(
            queue_body_sha256(""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            queue_body_sha256("hello"),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        for ok in ["delivered", "steered", "interrupted"] {
            assert!(validate_complete_audit_action(true, ok).is_ok());
            assert!(validate_complete_audit_action(false, ok).is_err());
        }
        for ok in ["failed", "lease_expired"] {
            assert!(validate_complete_audit_action(false, ok).is_ok());
            assert!(validate_complete_audit_action(true, ok).is_err());
        }
        let secret_err = validate_complete_audit_action(false, "anything ghp_secret")
            .expect_err("secret action rejected");
        assert!(!secret_err.contains("ghp_secret"));
        assert!(validate_complete_audit_action(true, "queued").is_err());
    }

    #[test]
    fn the_queue_adt_wire_names_are_as_str() {
        for mode in AgentQueueMode::ALL {
            let wire = serde_json::to_value(mode).expect("serialize AgentQueueMode");
            assert_eq!(wire.as_str(), Some(mode.as_str()));
            let back: AgentQueueMode =
                serde_json::from_value(wire).expect("deserialize AgentQueueMode");
            assert_eq!(back, mode);
            assert_eq!(AgentQueueMode::parse(mode.as_str()).unwrap(), mode);
        }
        for bad in ["AUTO", "Queue", "push", ""] {
            assert!(serde_json::from_value::<AgentQueueMode>(serde_json::json!(bad)).is_err());
            assert!(AgentQueueMode::parse(bad).is_err());
        }

        for status in [
            AgentQueueStatus::Queued,
            AgentQueueStatus::Delivering,
            AgentQueueStatus::Delivered,
            AgentQueueStatus::Cancelled,
            AgentQueueStatus::Failed,
        ] {
            let wire = serde_json::to_value(status).expect("serialize AgentQueueStatus");
            assert_eq!(wire.as_str(), Some(status.as_str()));
            let back: AgentQueueStatus =
                serde_json::from_value(wire).expect("deserialize AgentQueueStatus");
            assert_eq!(back, status);
            assert_eq!(AgentQueueStatus::parse(status.as_str()).unwrap(), status);
        }
    }

    #[test]
    fn an_unknown_queue_status_is_refused() {
        for bad in ["QUEUED", "Delivered", "pending", "canceled", ""] {
            assert!(
                serde_json::from_value::<AgentQueueStatus>(serde_json::json!(bad)).is_err(),
                "serde must refuse AgentQueueStatus {bad:?}"
            );
            assert!(
                AgentQueueStatus::parse(bad).is_err(),
                "parse must refuse AgentQueueStatus {bad:?}"
            );
        }
    }

    #[test]
    fn every_queue_request_refuses_an_unknown_field() {
        assert!(
            serde_json::from_value::<AgentQueueDispatchRequest>(serde_json::json!({
                "mode": "queue",
                "text": "hi",
                "unexpected": true
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<super::AgentQueueEditRequest>(serde_json::json!({
                "text": "hi",
                "unexpected": 1
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<super::AgentQueueReorderRequest>(serde_json::json!({
                "before_id": 2,
                "unexpected": "x"
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<super::AgentQueuePromoteRequest>(serde_json::json!({
                "force": false,
                "unexpected": "x"
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<super::AgentQueueDrainRequest>(serde_json::json!({
                "force": false,
                "unexpected": "x"
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<super::AgentEventsSyncRequest>(serde_json::json!({
                "limit": 10,
                "unexpected": "x"
            }))
            .is_err()
        );
    }
}
