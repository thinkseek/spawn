//! Orthogonal domain contracts for the global agent persistent queue bus

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::agent_events::{
    EventFidelity, EventOrigin, FusedAgentEvent, FusedEventKind, FusedEventsReport,
};
use crate::event::EventKind;
use crate::id::SessionId;
use crate::node_proto::codec::sha256_hex;
use crate::redact::{redact, redact_event};
use crate::tui::{ScreenGuard, TerminalAddress, TerminalOrigin, TuiActionOutcome};

pub(crate) const MAX_QUEUE_TEXT_BYTES: usize = 8192;

pub(crate) const MAX_QUEUE_KEY_BYTES: usize = 240;

/// Default maximum queue items returned by list queries.
pub const DEFAULT_QUEUE_LIST_LIMIT: usize = 50;

/// Hard cap on queue items returned by list queries.
pub const MAX_QUEUE_LIST_LIMIT: usize = 200;

/// Maximum events accepted in a single `spawn_human_agent_events_ingest` batch.
pub const MAX_LEDGER_BATCH_EVENTS: usize = 200;

pub(crate) const MAX_LEDGER_SUMMARY_BYTES: usize = 1024;

pub(crate) const MAX_QUEUE_AUDIT_SUMMARY_CHARS: usize = 256;

pub(crate) const DEFAULT_QUEUE_LEASE_MS: i64 = 60_000;

const fn default_queue_lease_ms() -> i64 {
    DEFAULT_QUEUE_LEASE_MS
}

pub(crate) const COMPLETE_DELIVERED_ACTIONS: [&str; 3] = ["delivered", "steered", "interrupted"];

pub(crate) const COMPLETE_FAILED_ACTIONS: [&str; 2] = ["failed", "lease_expired"];

/// Delivery mode for a global agent queue message.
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

impl_str_enum!(AgentQueueMode, as_str {
    Auto => "auto",
    Steer => "steer",
    Queue => "queue",
    Interrupt => "interrupt",
});

impl AgentQueueMode {
    /// All closed queue delivery modes in canonical CLI/API order.
    pub const ALL: [Self; 4] = [Self::Auto, Self::Steer, Self::Queue, Self::Interrupt];

    /// Parses a wire delivery mode (`auto | steer | queue | interrupt`).
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        Self::ALL
            .into_iter()
            .find(|mode| mode.as_str() == trimmed)
            .ok_or_else(|| format!("mode {raw:?} is not one of auto, steer, queue, interrupt"))
    }
}

/// Lifecycle state of one persisted item in `spawn_agent_queue`.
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

impl_str_enum!(AgentQueueStatus, as_str {
    Queued => "queued",
    Delivering => "delivering",
    Delivered => "delivered",
    Cancelled => "cancelled",
    Failed => "failed",
});

impl AgentQueueStatus {
    /// Parses a wire status string.
    pub fn parse(raw: &str) -> Result<Self, String> {
        [
            Self::Queued,
            Self::Delivering,
            Self::Delivered,
            Self::Cancelled,
            Self::Failed,
        ]
        .into_iter()
        .find(|s| s.as_str() == raw.trim())
        .ok_or_else(|| format!("unknown agent queue status {:?}", raw.trim()))
    }

    /// True while the item has not reached a terminal state.
    pub const fn is_open(self) -> bool {
        matches!(self, Self::Queued | Self::Delivering)
    }
}

impl_display_as_str!(AgentQueueMode, AgentQueueStatus);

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
    sha256_hex(text.as_bytes())
}

/// Validates that `action` belongs to the closed audit action allowlist for `delivered`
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

#[must_use]
pub(crate) fn bounded_source_event_id(prefix: &str, raw_key: &str) -> String {
    let candidate = format!("{prefix}{raw_key}");
    if !raw_key.is_empty()
        && candidate.len() <= MAX_QUEUE_KEY_BYTES
        && !candidate.chars().any(char::is_control)
    {
        return candidate;
    }
    let digest = &sha256_hex(raw_key.as_bytes())[..32];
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
    (!trimmed.is_empty()).then(|| {
        let mut end = trimmed.len().min(MAX_LEDGER_SUMMARY_BYTES);
        while !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        trimmed[..end].to_string()
    })
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}
