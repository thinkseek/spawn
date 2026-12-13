//! PostgreSQL persistence adapters for the Wave-AR `AR-4C` global agent
//! persistent queue bus (`spawn_agent_queue`) and idempotent observation
//! ledger ingestion (`spawn_events`).
//!
//! Reads execute cleanly under both the schema owner and `spawn_reader`;
//! all mutations execute via the `SECURITY DEFINER` entrypoints
//! `spawn_human_agent_queue` and `spawn_human_agent_events_ingest`,
//! honoring `L0 -> L3` advisory lock ordering and least-privilege grants.

use std::fmt;

use postgres::Row;
use postgres::error::SqlState;
use serde_json::{Value, json};
use spawn_core::agent_events::EventFidelity;
use spawn_core::agent_queue::{
    AgentLedgerEventInput, AgentLedgerIdentity, AgentLedgerSyncSummary, AgentQueueItem,
    AgentQueueList, AgentQueueMode, AgentQueueStatus, MAX_LEDGER_BATCH_EVENTS,
    MAX_QUEUE_LIST_LIMIT, redacted_queue_summary, validate_complete_audit_action,
    validate_queue_key, validate_queue_text,
};
use spawn_core::event::EventKind;
use spawn_core::port::StoreError;
use spawn_core::redact::{redact, redact_event};
use spawn_core::tui::TerminalAddress;

use crate::PostgresStore;
use crate::row::{bigint, corrupt};

const QUEUE_COLS: &str = "id, terminal_address, agent_id, session_id, managed_session_id, \
                          idempotency_key, mode, body, position, status, principal, revision, \
                          error, created_at_ms, updated_at_ms, claimed_at_ms, lease_ms, \
                          delivered_at_ms";

const HUMAN_AGENT_QUEUE_SQL: &str = "select spawn_human_agent_queue($1, $2, $3)";
const HUMAN_AGENT_EVENTS_SQL: &str = "select spawn_human_agent_events_ingest($1, $2)";

/// Domain error returned by global agent queue and ledger ingest store calls.
#[derive(Debug)]
pub enum AgentQueueError {
    /// Request parameters failed domain or SQL boundary validation (HTTP 400).
    InvalidInput(String),
    /// Referenced terminal queue item does not exist (HTTP 404).
    NotFound(String),
    /// Idempotency key conflict or illegal item state transition (HTTP 409).
    Conflict(String),
    /// Lower-level PostgreSQL connectivity, privilege, or corruption error.
    Store(StoreError),
}

impl AgentQueueError {
    /// Returns the wrapped [`StoreError`] when this is a storage/privilege error.
    pub const fn store_error(&self) -> Option<&StoreError> {
        match self {
            Self::Store(err) => Some(err),
            Self::InvalidInput(_) | Self::NotFound(_) | Self::Conflict(_) => None,
        }
    }
}

impl fmt::Display for AgentQueueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg) | Self::NotFound(msg) | Self::Conflict(msg) => f.write_str(msg),
            Self::Store(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for AgentQueueError {}

impl From<StoreError> for AgentQueueError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

/// Parameters for [`PostgresStore::agent_queue_enqueue`].
#[derive(Debug, Clone)]
pub struct AgentQueueEnqueueParams<'a> {
    /// Normalized Herdr terminal address.
    pub terminal: &'a TerminalAddress,
    /// Deterministic ledger identity binding for this terminal.
    pub identity: &'a AgentLedgerIdentity,
    /// Caller-supplied idempotency key (`1..=240` bytes).
    pub key: &'a str,
    /// Delivery mode (`auto | steer | queue | interrupt`).
    pub mode: AgentQueueMode,
    /// Message text payload (`""` permitted only for `interrupt`).
    pub text: &'a str,
    /// True to atomically insert in `delivering` state instead of `queued`.
    pub claim_now: bool,
    /// Live status of the backing terminal (rejected for new rows when false).
    pub is_live: bool,
    /// Optional delivery lease duration in milliseconds (`1_000..=3_600_000`; default `60_000`).
    pub lease_ms: Option<i64>,
}

/// Persisted queue row together with immutable initial request fingerprint fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentQueueKeyMatch {
    /// Current state of the persisted queue item (may reflect later edits/promotions).
    pub item: AgentQueueItem,
    /// Immutable delivery mode from the original enqueue request.
    pub initial_mode: AgentQueueMode,
    /// Immutable lowercase hex SHA-256 of the original request text.
    pub initial_body_sha256: String,
}

fn map_queue_db_error(error: &postgres::Error) -> AgentQueueError {
    if let Some(db) = error.as_db_error() {
        let code = db.code();
        let message = db.message().to_string();
        if *code == SqlState::INVALID_PARAMETER_VALUE {
            return AgentQueueError::InvalidInput(message);
        }
        if *code == SqlState::NO_DATA_FOUND {
            return AgentQueueError::NotFound(message);
        }
        if *code == SqlState::UNIQUE_VIOLATION
            || *code == SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE
        {
            return AgentQueueError::Conflict(message);
        }
    }
    AgentQueueError::Store(crate::backend(error))
}

fn decode_queue_row(row: &Row) -> Result<AgentQueueItem, StoreError> {
    let mode_raw: String = row.get("mode");
    let status_raw: String = row.get("status");
    let mode = AgentQueueMode::parse(&mode_raw).map_err(corrupt)?;
    let status = AgentQueueStatus::parse(&status_raw).map_err(corrupt)?;
    Ok(AgentQueueItem {
        id: row.get("id"),
        terminal_address: row.get("terminal_address"),
        agent_id: row.get("agent_id"),
        session_id: row.get("session_id"),
        managed_session_id: row.get("managed_session_id"),
        idempotency_key: row.get("idempotency_key"),
        mode,
        text: row.get("body"),
        position: row.get("position"),
        status,
        principal: row.get("principal"),
        revision: row.get("revision"),
        error: row.get("error"),
        created_at_ms: row.get("created_at_ms"),
        updated_at_ms: row.get("updated_at_ms"),
        claimed_at_ms: row.get("claimed_at_ms"),
        lease_ms: row.get("lease_ms"),
        delivered_at_ms: row.get("delivered_at_ms"),
    })
}

fn parse_item_value(value: &Value) -> Result<AgentQueueItem, AgentQueueError> {
    serde_json::from_value(value.clone())
        .map_err(|err| AgentQueueError::Store(corrupt(format!("decode AgentQueueItem: {err}"))))
}

fn preferred_session_payload(identity: &AgentLedgerIdentity) -> Value {
    let mut map = serde_json::Map::new();
    if let Some(session) = identity.preferred_session.as_ref() {
        map.insert("preferred_session".to_string(), json!(session.as_str()));
    }
    Value::Object(map)
}

impl PostgresStore {
    fn call_human_agent_queue(
        &self,
        op: &str,
        terminal: &TerminalAddress,
        payload: &Value,
    ) -> Result<Value, AgentQueueError> {
        let row = self
            .lock()
            .query_one(HUMAN_AGENT_QUEUE_SQL, &[&op, &terminal.as_str(), payload])
            .map_err(|err| map_queue_db_error(&err))?;
        Ok(row.get(0))
    }

    /// Lists queue entries for `terminal` in a read-only query snapshot
    /// (readable by owner and `spawn_reader`), ordered `delivering` first, then
    /// `queued` by `(position asc, id asc)`, then closed rows newest-first when
    /// `include_closed` is `true`.
    ///
    /// Errors: invalid stored enum values map to [`StoreError::Corrupt`];
    /// connectivity/privilege faults map to [`StoreError::Unreachable`] /
    /// [`StoreError::Rejected`].
    pub fn list_agent_queue(
        &self,
        terminal: &TerminalAddress,
        include_closed: bool,
        limit: usize,
    ) -> Result<AgentQueueList, StoreError> {
        let bounded = limit.clamp(1, MAX_QUEUE_LIST_LIMIT);
        let count_row = self.query_one(
            "select count(*)::bigint from spawn_agent_queue \
             where terminal_address = $1 and status = 'queued'",
            &[&terminal.as_str()],
        )?;
        let queued_count = usize::try_from(count_row.get::<_, i64>(0).max(0)).unwrap_or(0);
        let sql = if include_closed {
            format!(
                "select {QUEUE_COLS} from spawn_agent_queue \
                 where terminal_address = $1 \
                 order by case status when 'delivering' then 0 when 'queued' then 1 else 2 end, \
                          case when status in ('delivering', 'queued') then position else -id end, \
                          id asc \
                 limit $2"
            )
        } else {
            format!(
                "select {QUEUE_COLS} from spawn_agent_queue \
                 where terminal_address = $1 and status in ('queued', 'delivering') \
                 order by case status when 'delivering' then 0 else 1 end, position asc, id asc \
                 limit $2"
            )
        };
        let rows = self.query(&sql, &[&terminal.as_str(), &bigint(bounded)])?;
        let mut items = Vec::with_capacity(rows.len());
        for row in &rows {
            items.push(decode_queue_row(row)?);
        }
        Ok(AgentQueueList {
            address: terminal.as_str().to_string(),
            count: items.len(),
            queued_count,
            items,
        })
    }

    /// Fetches a single queue item by `(terminal, id)` (readable by owner and `spawn_reader`).
    pub fn get_agent_queue_item(
        &self,
        terminal: &TerminalAddress,
        id: i64,
    ) -> Result<Option<AgentQueueItem>, StoreError> {
        let sql = format!(
            "select {QUEUE_COLS} from spawn_agent_queue where terminal_address = $1 and id = $2"
        );
        match self.query_opt(&sql, &[&terminal.as_str(), &id])? {
            Some(row) => decode_queue_row(&row).map(Some),
            None => Ok(None),
        }
    }

    /// Looks up an existing queue item and its immutable request fingerprint by
    /// `(principal, idempotency_key)` (owner and `spawn_reader`).
    pub fn find_agent_queue_by_key(
        &self,
        principal: &str,
        key: &str,
    ) -> Result<Option<AgentQueueKeyMatch>, StoreError> {
        let sql = format!(
            "select {QUEUE_COLS}, initial_mode, initial_body_sha256 \
             from spawn_agent_queue where principal = $1 and idempotency_key = $2"
        );
        match self.query_opt(&sql, &[&principal, &key])? {
            Some(row) => {
                let item = decode_queue_row(&row)?;
                let initial_mode_raw: String = row.get("initial_mode");
                let initial_mode = AgentQueueMode::parse(&initial_mode_raw).map_err(corrupt)?;
                let initial_body_sha256: String = row.get("initial_body_sha256");
                Ok(Some(AgentQueueKeyMatch {
                    item,
                    initial_mode,
                    initial_body_sha256,
                }))
            }
            None => Ok(None),
        }
    }

    /// Counts open (`queued` or non-expired `delivering`) items currently buffered for `terminal`.
    pub fn count_open_agent_queue(&self, terminal: &TerminalAddress) -> Result<usize, StoreError> {
        let row = self.query_one(
            "select count(*)::bigint from spawn_agent_queue \
             where terminal_address = $1 \
               and (status = 'queued' \
                    or (status = 'delivering' \
                        and coalesce(claimed_at_ms, updated_at_ms) + lease_ms \
                            > (extract(epoch from clock_timestamp()) * 1000)::bigint))",
            &[&terminal.as_str()],
        )?;
        Ok(usize::try_from(row.get::<_, i64>(0).max(0)).unwrap_or(0))
    }

    /// Idempotently persists a queue message (optionally claimed as `delivering`)
    /// in a single `spawn_human_agent_queue('enqueue', ...)` transaction under the
    /// `L0 -> L3` advisory lock hierarchy.
    ///
    /// A repeated `(principal, idempotency_key)` returns the existing row with
    /// `replayed = true` and writes no second row; a fresh insert commits the
    /// queue row and its `agent.queue_updated` audit event atomically.
    ///
    /// Errors: validation failures map to [`AgentQueueError::InvalidInput`],
    /// key/state conflicts to [`AgentQueueError::Conflict`], and storage/privilege
    /// faults to [`AgentQueueError::Store`] (`Rejected` / `Unreachable` / `Corrupt`).
    pub fn agent_queue_enqueue(
        &self,
        params: &AgentQueueEnqueueParams<'_>,
    ) -> Result<(AgentQueueItem, bool), AgentQueueError> {
        validate_queue_key(params.key).map_err(AgentQueueError::InvalidInput)?;
        let allow_empty = params.mode == AgentQueueMode::Interrupt;
        if !(allow_empty && params.text.is_empty()) {
            validate_queue_text(params.text, allow_empty).map_err(AgentQueueError::InvalidInput)?;
        }
        let mut payload = preferred_session_payload(params.identity);
        let obj = payload.as_object_mut().expect("object payload");
        obj.insert("key".to_string(), json!(params.key));
        obj.insert("mode".to_string(), json!(params.mode.as_str()));
        obj.insert("body".to_string(), json!(params.text));
        obj.insert("claim_now".to_string(), json!(params.claim_now));
        obj.insert("is_live".to_string(), json!(params.is_live));
        if let Some(lease_ms) = params.lease_ms {
            obj.insert("lease_ms".to_string(), json!(lease_ms));
        }
        obj.insert(
            "summary".to_string(),
            json!(redacted_queue_summary(params.text)),
        );
        let res = self.call_human_agent_queue("enqueue", params.terminal, &payload)?;
        let item = parse_item_value(&res["item"])?;
        let replayed = res["replayed"].as_bool().unwrap_or(false);
        Ok((item, replayed))
    }

    /// Updates a `queued` item's body text in a single `spawn_human_agent_queue('edit', ...)`
    /// transaction under `L0 -> L3` locking, preserving queue position and
    /// idempotency key while incrementing `revision` by 1 and emitting an audit event.
    pub fn agent_queue_edit(
        &self,
        terminal: &TerminalAddress,
        id: i64,
        text: &str,
    ) -> Result<AgentQueueItem, AgentQueueError> {
        if id <= 0 {
            return Err(AgentQueueError::InvalidInput(
                "queue item id must be positive".to_string(),
            ));
        }
        validate_queue_text(text, false).map_err(AgentQueueError::InvalidInput)?;
        let payload = json!({
            "id": id,
            "body": text,
            "summary": redacted_queue_summary(text),
        });
        let res = self.call_human_agent_queue("edit", terminal, &payload)?;
        parse_item_value(&res["item"])
    }

    /// Reorders a queued item before `before_id` (or to the tail when `None`).
    pub fn agent_queue_reorder(
        &self,
        terminal: &TerminalAddress,
        id: i64,
        before_id: Option<i64>,
    ) -> Result<(AgentQueueItem, Vec<AgentQueueItem>), AgentQueueError> {
        if id <= 0 || before_id.is_some_and(|b| b <= 0) {
            return Err(AgentQueueError::InvalidInput(
                "queue item ids must be positive".to_string(),
            ));
        }
        let payload = json!({ "id": id, "before_id": before_id });
        let res = self.call_human_agent_queue("reorder", terminal, &payload)?;
        let item = parse_item_value(&res["item"])?;
        let items: Vec<AgentQueueItem> =
            serde_json::from_value(res["items"].clone()).map_err(|err| {
                AgentQueueError::Store(corrupt(format!("decode reordered items: {err}")))
            })?;
        Ok((item, items))
    }

    /// Atomically promotes a `queued` item to `delivering` with `mode = steer`.
    pub fn agent_queue_promote(
        &self,
        terminal: &TerminalAddress,
        id: i64,
    ) -> Result<AgentQueueItem, AgentQueueError> {
        if id <= 0 {
            return Err(AgentQueueError::InvalidInput(
                "queue item id must be positive".to_string(),
            ));
        }
        let res = self.call_human_agent_queue("promote", terminal, &json!({ "id": id }))?;
        parse_item_value(&res["item"])
    }

    /// Atomically claims the lowest-position `queued` item for `terminal`
    /// (`None` if empty) in one `spawn_human_agent_queue('claim_head', ...)`
    /// transaction under `L0 -> L3` locking, transitioning it to `delivering`
    /// with a bounded `lease_ms` lease.
    pub fn agent_queue_claim_head(
        &self,
        terminal: &TerminalAddress,
    ) -> Result<Option<AgentQueueItem>, AgentQueueError> {
        let res = self.call_human_agent_queue("claim_head", terminal, &json!({}))?;
        if res["item"].is_null() {
            Ok(None)
        } else {
            parse_item_value(&res["item"]).map(Some)
        }
    }

    /// Returns a `delivering` or `failed` item back to `queued` preserving position.
    ///
    /// Delivery is **at-least-once**: requeueing an item that was already transmitted to Herdr
    /// before its `complete` write failed (or requeueing an in-lease `delivering` item manually)
    /// allows the item to be claimed and delivered again.
    pub fn agent_queue_requeue(
        &self,
        terminal: &TerminalAddress,
        id: i64,
    ) -> Result<AgentQueueItem, AgentQueueError> {
        if id <= 0 {
            return Err(AgentQueueError::InvalidInput(
                "queue item id must be positive".to_string(),
            ));
        }
        let res = self.call_human_agent_queue("requeue", terminal, &json!({ "id": id }))?;
        parse_item_value(&res["item"])
    }

    /// Completes a claimed `delivering` item as terminal `delivered` or `failed`
    /// with a redacted error in one `spawn_human_agent_queue('complete', ...)`
    /// transaction under `L0 -> L3` locking; terminal `delivered` and `cancelled`
    /// rows never return to `queued`.
    pub fn agent_queue_complete(
        &self,
        terminal: &TerminalAddress,
        id: i64,
        delivered: bool,
        audit_action: Option<&str>,
        error: Option<&str>,
    ) -> Result<AgentQueueItem, AgentQueueError> {
        if id <= 0 {
            return Err(AgentQueueError::InvalidInput(
                "queue item id must be positive".to_string(),
            ));
        }
        if let Some(action) = audit_action {
            validate_complete_audit_action(delivered, action)
                .map_err(AgentQueueError::InvalidInput)?;
        }
        let clean_error = error.map(redact);
        let payload = json!({
            "id": id,
            "delivered": delivered,
            "audit_action": audit_action,
            "error": clean_error,
        });
        let res = self.call_human_agent_queue("complete", terminal, &payload)?;
        parse_item_value(&res["item"])
    }

    /// Cancels a still-`queued` item before delivery in one
    /// `spawn_human_agent_queue('cancel', ...)` transaction under `L0 -> L3`
    /// locking; `cancelled` is terminal and never returns to `queued`.
    pub fn agent_queue_cancel(
        &self,
        terminal: &TerminalAddress,
        id: i64,
    ) -> Result<AgentQueueItem, AgentQueueError> {
        if id <= 0 {
            return Err(AgentQueueError::InvalidInput(
                "queue item id must be positive".to_string(),
            ));
        }
        let res = self.call_human_agent_queue("cancel", terminal, &json!({ "id": id }))?;
        parse_item_value(&res["item"])
    }

    /// Idempotently ingests bounded, secret-redacted `agent.observed` events into `spawn_events`.
    pub fn agent_events_ingest(
        &self,
        terminal: &TerminalAddress,
        identity: &AgentLedgerIdentity,
        fidelity: EventFidelity,
        latest_key: Option<String>,
        events: &[AgentLedgerEventInput],
    ) -> Result<AgentLedgerSyncSummary, AgentQueueError> {
        if events.len() > MAX_LEDGER_BATCH_EVENTS {
            return Err(AgentQueueError::InvalidInput(format!(
                "events batch exceeds {MAX_LEDGER_BATCH_EVENTS} items ({} given)",
                events.len()
            )));
        }
        let mut sanitized = Vec::with_capacity(events.len());
        for ev in events {
            let mut kind = ev.kind.clone();
            if !matches!(kind, EventKind::AgentObserved { .. }) {
                return Err(AgentQueueError::InvalidInput(
                    "only agent.observed events may be ingested".to_string(),
                ));
            }
            redact_event(&mut kind);
            let kind_json =
                serde_json::to_value(&kind).map_err(|err| AgentQueueError::Store(corrupt(err)))?;
            sanitized.push(json!({
                "source_event_id": ev.source_event_id,
                "kind": kind_json,
            }));
        }
        let mut payload = preferred_session_payload(identity);
        payload
            .as_object_mut()
            .expect("object payload")
            .insert("events".to_string(), Value::Array(sanitized));
        let row = self
            .lock()
            .query_one(HUMAN_AGENT_EVENTS_SQL, &[&terminal.as_str(), &payload])
            .map_err(|err| map_queue_db_error(&err))?;
        let res: Value = row.get(0);
        let parse_count =
            |k: &str| usize::try_from(res[k].as_u64().unwrap_or(0)).unwrap_or(usize::MAX);
        Ok(AgentLedgerSyncSummary {
            address: terminal.as_str().to_string(),
            agent_id: res["agent_id"].as_str().unwrap_or_default().to_string(),
            session_id: res["session_id"].as_str().unwrap_or_default().to_string(),
            fidelity,
            received: parse_count("received"),
            inserted: parse_count("inserted"),
            deduplicated: parse_count("deduplicated"),
            latest_key,
            latest_event_id: res["latest_event_id"].as_i64(),
        })
    }
}
