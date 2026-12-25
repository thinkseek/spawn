//! Browser Web Push state: owner opt-in, subscriptions and the VAPID key
//! (see `sql/push.sql`). Event fan-out lives in `push_events.rs`.

use serde_json::Value;
use spawn_core::port::StoreError;

use crate::PostgresStore;

/// Public owner-scoped push status (no private key material).
#[derive(Debug, Clone)]
pub struct PushStatus {
    /// Whether the owner opted in (default false).
    pub enabled: bool,
    /// Server-generated VAPID application-server public key (base64url).
    pub vapid_public_key: Option<String>,
    /// Number of subscriptions registered for the owner.
    pub subscriptions: i64,
}

impl PostgresStore {
    /// Read the owner's public push status through the reader role.
    pub fn push_status(&self, owner: &str) -> Result<PushStatus, StoreError> {
        let row = self
            .lock()
            .query_one("select spawn_push_status($1)", &[&owner])
            .map_err(|error| crate::backend(&error))?;
        let value: Value = row.get(0);
        Ok(PushStatus {
            enabled: value["enabled"].as_bool().unwrap_or(false),
            vapid_public_key: value["vapid_public_key"].as_str().map(str::to_owned),
            subscriptions: value["subscriptions"].as_i64().unwrap_or(0),
        })
    }

    /// Run one owner-scoped human push operation (definer function).
    pub fn push_human(&self, op: &str, payload: &Value) -> Result<Value, StoreError> {
        self.lock()
            .query_one("select spawn_human_push($1, $2)", &[&op, payload])
            .map(|row| row.get(0))
            .map_err(|error| crate::backend(&error))
    }
}
