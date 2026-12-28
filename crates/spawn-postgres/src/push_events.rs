//! Terminal-event scanning and delivery outbox operations (`push_events.sql`).

use serde_json::{Value, json};
use spawn_core::port::StoreError;

use crate::PostgresStore;

/// A terminal/decision event scanned from the event ledger.
#[derive(Debug, Clone)]
pub struct PushEvent {
    /// `spawn_events.id`.
    pub id: i64,
    /// Generated event name.
    pub event_name: String,
    /// Session the event belongs to (`session_control` for control records).
    pub session_id: String,
    /// Control record or semantic observation object.
    pub record: Value,
}

/// One pending delivery claimed by the sender, with its subscription keys.
#[derive(Debug, Clone)]
pub struct PushClaim {
    /// Delivery row id.
    pub id: i64,
    /// Browser push endpoint URL.
    pub endpoint: String,
    /// P-256 uncompressed client public key (base64url).
    pub p256dh: String,
    /// 16-byte ECDH auth secret (base64url).
    pub auth: String,
    /// Safe card payload.
    pub payload: Value,
    /// Attempts already made.
    pub attempts: i64,
}

impl PostgresStore {
    /// Terminal control records and decision observations after the cursor.
    pub fn push_terminal_events_after(
        &self,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<PushEvent>, StoreError> {
        let rows = self
            .lock()
            .query(
                "select id, event_name, session_id,
                        case when event_name = 'control.recorded'
                             then kind -> 'detail' -> 'record'
                             else kind -> 'detail' -> 'observation' end as record
                   from spawn_events
                  where id > $1
                    and event_name in ('control.recorded', 'observation.recorded')
                  order by id limit $2",
                &[&after_id, &limit],
            )
            .map_err(|error| crate::backend(&error))?;
        Ok(rows
            .iter()
            .map(|row| PushEvent {
                id: row.get(0),
                event_name: row.get(1),
                session_id: row.get(2),
                record: row.get::<_, Value>(3),
            })
            .collect())
    }

    /// Mission/task identity for a task control record.
    pub fn push_task_identity(
        &self,
        task_id: i64,
    ) -> Result<(Option<i64>, Option<String>), StoreError> {
        let row = self
            .lock()
            .query_opt(
                "select mission_id, session_id from mission_tasks where id = $1",
                &[&task_id],
            )
            .map_err(|error| crate::backend(&error))?;
        Ok(match row {
            Some(row) => (row.get(0), row.get(1)),
            None => (None, None),
        })
    }

    /// Total cost in micro-USD for a task and/or mission.
    pub fn push_cost_micro(
        &self,
        task_id: Option<i64>,
        mission_id: Option<i64>,
    ) -> Result<Option<i64>, StoreError> {
        let value: Option<i64> = self
            .lock()
            .query_one(
                "select coalesce(round(coalesce(sum(usd), 0) * 1000000), 0)::bigint
                   from spawn_cost_messages
                  where ($1::bigint is not null and task_id = $1)
                     or ($1::bigint is null and $2::bigint is not null and mission_id = $2)",
                &[&task_id, &mission_id],
            )
            .map_err(|error| crate::backend(&error))?
            .get(0);
        Ok(value.filter(|micros| *micros > 0))
    }

    /// Highest event id (startup cursor; old events are never backfilled).
    pub fn push_max_event_id(&self) -> Result<i64, StoreError> {
        self.lock()
            .query_one("select coalesce(max(id), 0) from spawn_events", &[])
            .map(|row| row.get::<_, i64>(0))
            .map_err(|error| crate::backend(&error))
    }

    fn push_events(&self, op: &str, payload: &Value) -> Result<Value, StoreError> {
        self.lock()
            .query_one("select spawn_human_push_events($1, $2)", &[&op, payload])
            .map(|row| row.get(0))
            .map_err(|error| crate::backend(&error))
    }

    /// Claim up to `limit` pending deliveries for sending.
    pub fn push_claim(&self, limit: i64) -> Result<Vec<PushClaim>, StoreError> {
        let value = self.push_events("claim", &json!({"limit": limit}))?;
        Ok(value
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        Some(PushClaim {
                            id: item["id"].as_i64()?,
                            endpoint: item["endpoint"].as_str()?.to_owned(),
                            p256dh: item["p256dh"].as_str()?.to_owned(),
                            auth: item["auth"].as_str()?.to_owned(),
                            payload: item["payload"].clone(),
                            attempts: item["attempts"].as_i64().unwrap_or(1),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Record a delivery outcome; `gone` also removes the dead subscription.
    pub fn push_mark(&self, id: i64, outcome: &str) -> Result<(), StoreError> {
        self.push_events("mark", &json!({"id": id, "outcome": outcome}))
            .map(|_| ())
    }

    /// Return a sending claim to the pending queue for retry.
    pub fn push_requeue(&self, id: i64) -> Result<(), StoreError> {
        self.push_events("requeue", &json!({"id": id})).map(|_| ())
    }

    /// Enqueue one event fan-out for enabled owners.
    pub fn push_enqueue_event(
        &self,
        event_id: i64,
        event_name: &str,
        dedupe_key: &str,
        payload: &Value,
    ) -> Result<i64, StoreError> {
        let value = self.push_events(
            "enqueue",
            &json!({
                "event_id": event_id,
                "event_name": event_name,
                "dedupe_key": dedupe_key,
                "payload": payload,
            }),
        )?;
        Ok(value["enqueued"].as_i64().unwrap_or(0))
    }
}
