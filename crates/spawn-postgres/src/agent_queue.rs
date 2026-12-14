//! PostgreSQL persistence for the persistent agent queue bus (`spawn_agent_queue`)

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

macro_rules! queue_cols {
    () => {
        "id, terminal_address, agent_id, session_id, managed_session_id, idempotency_key, \
         mode, body, position, status, principal, revision, error, created_at_ms, updated_at_ms, \
         claimed_at_ms, lease_ms, delivered_at_ms"
    };
}

/// Domain error returned by global agent queue and ledger ingest store calls.
#[derive(Debug)]
pub enum AgentQueueError {
    /// Request parameters failed domain or SQL boundary validation (HTTP 400).
    InvalidInput(String),
    /// Referenced terminal queue item does not exist (HTTP 404).
    NotFound(String),
    /// Idempotency key conflict or illegal state transition (HTTP 409).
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
    /// Deterministic ledger identity binding.
    pub identity: &'a AgentLedgerIdentity,
    /// Caller-supplied idempotency key (`1..=240` bytes).
    pub key: &'a str,
    /// Delivery mode (`auto | steer | queue | interrupt`).
    pub mode: AgentQueueMode,
    /// Message text payload (`""` permitted only for `interrupt`).
    pub text: &'a str,
    /// Insert directly in `delivering` state when true.
    pub claim_now: bool,
    /// Live status of the backing terminal.
    pub is_live: bool,
    /// Optional delivery lease duration in ms.
    pub lease_ms: Option<i64>,
}

/// Persisted queue row together with immutable initial request fingerprint fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentQueueKeyMatch {
    /// Current state of the persisted queue item.
    pub item: AgentQueueItem,
    /// Immutable delivery mode from the original enqueue request.
    pub initial_mode: AgentQueueMode,
    /// Immutable lowercase hex SHA-256 of the original request text.
    pub initial_body_sha256: String,
}

fn map_queue_db_error(error: &postgres::Error) -> AgentQueueError {
    if let Some(db) = error.as_db_error() {
        let (code, message) = (db.code(), db.message().to_string());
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

fn require_pos_id(id: i64) -> Result<(), AgentQueueError> {
    if id <= 0 {
        return Err(AgentQueueError::InvalidInput(
            "queue item id must be positive".to_string(),
        ));
    }
    Ok(())
}

fn decode_queue_row(row: &Row) -> Result<AgentQueueItem, StoreError> {
    Ok(AgentQueueItem {
        id: row.get("id"),
        terminal_address: row.get("terminal_address"),
        agent_id: row.get("agent_id"),
        session_id: row.get("session_id"),
        managed_session_id: row.get("managed_session_id"),
        idempotency_key: row.get("idempotency_key"),
        mode: AgentQueueMode::parse(&row.get::<_, String>("mode")).map_err(corrupt)?,
        text: row.get("body"),
        position: row.get("position"),
        status: AgentQueueStatus::parse(&row.get::<_, String>("status")).map_err(corrupt)?,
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
            .query_one(
                "select spawn_human_agent_queue($1, $2, $3)",
                &[&op, &terminal.as_str(), payload],
            )
            .map_err(|err| map_queue_db_error(&err))?;
        Ok(row.get(0))
    }

    fn queue_item_op(
        &self,
        op: &str,
        terminal: &TerminalAddress,
        id: i64,
    ) -> Result<AgentQueueItem, AgentQueueError> {
        require_pos_id(id)?;
        let res = self.call_human_agent_queue(op, terminal, &json!({ "id": id }))?;
        parse_item_value(&res["item"])
    }

    /// List queue entries for `terminal` (`delivering`, then `queued`, then optional closed rows).
    pub fn list_agent_queue(
        &self,
        terminal: &TerminalAddress,
        include_closed: bool,
        limit: usize,
    ) -> Result<AgentQueueList, StoreError> {
        let bounded = limit.clamp(1, MAX_QUEUE_LIST_LIMIT);
        let queued_raw: i64 = self.query_scalar(
            "select count(*)::bigint from spawn_agent_queue where terminal_address = $1 and status = 'queued'",
            &[&terminal.as_str()],
        )?;
        let sql = if include_closed {
            concat!(
                "select ",
                queue_cols!(),
                " from spawn_agent_queue where terminal_address = $1 \
                 order by case status when 'delivering' then 0 when 'queued' then 1 else 2 end, \
                 case when status in ('delivering', 'queued') then position else -id end, id asc limit $2"
            )
        } else {
            concat!(
                "select ",
                queue_cols!(),
                " from spawn_agent_queue where terminal_address = $1 \
                 and status in ('queued', 'delivering') \
                 order by case status when 'delivering' then 0 else 1 end, position asc, id asc limit $2"
            )
        };
        let items = self.query_vec(
            sql,
            &[&terminal.as_str(), &bigint(bounded)],
            decode_queue_row,
        )?;
        Ok(AgentQueueList {
            address: terminal.as_str().to_string(),
            count: items.len(),
            queued_count: usize::try_from(queued_raw.max(0)).unwrap_or(0),
            items,
        })
    }

    /// Fetch a single queue item by `(terminal, id)`.
    pub fn get_agent_queue_item(
        &self,
        terminal: &TerminalAddress,
        id: i64,
    ) -> Result<Option<AgentQueueItem>, StoreError> {
        self.query_opt(
            concat!(
                "select ",
                queue_cols!(),
                " from spawn_agent_queue where terminal_address = $1 and id = $2"
            ),
            &[&terminal.as_str(), &id],
        )?
        .as_ref()
        .map(decode_queue_row)
        .transpose()
    }

    /// Look up a queue item and immutable initial fingerprint by `(principal, idempotency_key)`.
    pub fn find_agent_queue_by_key(
        &self,
        principal: &str,
        key: &str,
    ) -> Result<Option<AgentQueueKeyMatch>, StoreError> {
        self.query_opt(
            concat!("select ", queue_cols!(), ", initial_mode, initial_body_sha256 from spawn_agent_queue where principal = $1 and idempotency_key = $2"),
            &[&principal, &key],
        )?
        .map(|row| {
            Ok(AgentQueueKeyMatch {
                item: decode_queue_row(&row)?,
                initial_mode: AgentQueueMode::parse(&row.get::<_, String>("initial_mode")).map_err(corrupt)?,
                initial_body_sha256: row.get("initial_body_sha256"),
            })
        })
        .transpose()
    }

    /// Count open (`queued` or non-expired `delivering`) items buffered for `terminal`.
    pub fn count_open_agent_queue(&self, terminal: &TerminalAddress) -> Result<usize, StoreError> {
        let count: i64 = self.query_scalar(
            "select count(*)::bigint from spawn_agent_queue where terminal_address = $1 \
             and (status = 'queued' or (status = 'delivering' \
                  and coalesce(claimed_at_ms, updated_at_ms) + lease_ms \
                      > (extract(epoch from clock_timestamp()) * 1000)::bigint))",
            &[&terminal.as_str()],
        )?;
        Ok(usize::try_from(count.max(0)).unwrap_or(0))
    }

    /// Idempotently enqueue (or immediately claim) a queue item under `L0 -> L3` locking.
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
        obj.insert("key".into(), json!(params.key));
        obj.insert("mode".into(), json!(params.mode.as_str()));
        obj.insert("body".into(), json!(params.text));
        obj.insert("claim_now".into(), json!(params.claim_now));
        obj.insert("is_live".into(), json!(params.is_live));
        if let Some(lease_ms) = params.lease_ms {
            obj.insert("lease_ms".into(), json!(lease_ms));
        }
        obj.insert("summary".into(), json!(redacted_queue_summary(params.text)));
        let res = self.call_human_agent_queue("enqueue", params.terminal, &payload)?;
        Ok((
            parse_item_value(&res["item"])?,
            res["replayed"].as_bool().unwrap_or(false),
        ))
    }

    /// Update a `queued` item's body text while preserving position and idempotency key.
    pub fn agent_queue_edit(
        &self,
        terminal: &TerminalAddress,
        id: i64,
        text: &str,
    ) -> Result<AgentQueueItem, AgentQueueError> {
        require_pos_id(id)?;
        validate_queue_text(text, false).map_err(AgentQueueError::InvalidInput)?;
        let res = self.call_human_agent_queue(
            "edit",
            terminal,
            &json!({ "id": id, "body": text, "summary": redacted_queue_summary(text) }),
        )?;
        parse_item_value(&res["item"])
    }

    /// Reorder a queued item before `before_id` (or to the tail when `None`).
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
        let res = self.call_human_agent_queue(
            "reorder",
            terminal,
            &json!({ "id": id, "before_id": before_id }),
        )?;
        let items: Vec<AgentQueueItem> =
            serde_json::from_value(res["items"].clone()).map_err(|err| {
                AgentQueueError::Store(corrupt(format!("decode reordered items: {err}")))
            })?;
        Ok((parse_item_value(&res["item"])?, items))
    }

    /// Atomically promote a `queued` item to `delivering` with `mode = steer`.
    pub fn agent_queue_promote(
        &self,
        terminal: &TerminalAddress,
        id: i64,
    ) -> Result<AgentQueueItem, AgentQueueError> {
        self.queue_item_op("promote", terminal, id)
    }

    /// Atomically claim the lowest-position `queued` item for `terminal`.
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

    /// Return a `delivering` or `failed` item back to `queued` preserving position.
    pub fn agent_queue_requeue(
        &self,
        terminal: &TerminalAddress,
        id: i64,
    ) -> Result<AgentQueueItem, AgentQueueError> {
        self.queue_item_op("requeue", terminal, id)
    }

    /// Complete a claimed `delivering` item as terminal `delivered` or `failed`.
    pub fn agent_queue_complete(
        &self,
        terminal: &TerminalAddress,
        id: i64,
        delivered: bool,
        audit_action: Option<&str>,
        error: Option<&str>,
    ) -> Result<AgentQueueItem, AgentQueueError> {
        require_pos_id(id)?;
        if let Some(action) = audit_action {
            validate_complete_audit_action(delivered, action)
                .map_err(AgentQueueError::InvalidInput)?;
        }
        let res = self.call_human_agent_queue(
            "complete",
            terminal,
            &json!({
                "id": id,
                "delivered": delivered,
                "audit_action": audit_action,
                "error": error.map(redact),
            }),
        )?;
        parse_item_value(&res["item"])
    }

    /// Cancel a `queued` item before delivery.
    pub fn agent_queue_cancel(
        &self,
        terminal: &TerminalAddress,
        id: i64,
    ) -> Result<AgentQueueItem, AgentQueueError> {
        self.queue_item_op("cancel", terminal, id)
    }

    /// Idempotently ingest bounded, secret-redacted `agent.observed` events into `spawn_events`.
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
            sanitized.push(json!({ "source_event_id": ev.source_event_id, "kind": kind_json }));
        }
        let mut payload = preferred_session_payload(identity);
        payload
            .as_object_mut()
            .expect("object payload")
            .insert("events".into(), Value::Array(sanitized));
        let res: Value = self
            .lock()
            .query_one(
                "select spawn_human_agent_events_ingest($1, $2)",
                &[&terminal.as_str(), &payload],
            )
            .map_err(|err| map_queue_db_error(&err))?
            .get(0);
        let count = |k: &str| usize::try_from(res[k].as_u64().unwrap_or(0)).unwrap_or(usize::MAX);
        Ok(AgentLedgerSyncSummary {
            address: terminal.as_str().to_string(),
            agent_id: res["agent_id"].as_str().unwrap_or_default().to_string(),
            session_id: res["session_id"].as_str().unwrap_or_default().to_string(),
            fidelity,
            received: count("received"),
            inserted: count("inserted"),
            deduplicated: count("deduplicated"),
            latest_key,
            latest_event_id: res["latest_event_id"].as_i64(),
        })
    }
}
