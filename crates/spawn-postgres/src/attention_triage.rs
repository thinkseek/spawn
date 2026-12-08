//! The owner's triage of Home's attention items (#620,
//! `spawn_attention_triage`): which are settled, which snoozed and until
//! when, on this server's clock. The human login writes a batch through
//! `spawn_human_attention_triage`, which answers the batch that undoes it;
//! the reader reads the rows with the database's time.

use serde::{Deserialize, Serialize};
use spawn_core::port::StoreError;

use crate::PostgresStore;
use crate::row::corrupt;

/// Longest snooze, in milliseconds (30 days; the SQL function's bound too).
pub const MAX_SNOOZE_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// Longest triage target (an item's `key`), in bytes.
pub const MAX_TRIAGE_TARGET_BYTES: usize = 512;

/// What one item becomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TriageTo {
    /// Back in the queue (its row deleted).
    Active {},
    /// Settled until a newer event about it.
    Settled {},
    /// Hidden for `for_ms` from now on the server's clock, or until a newer event.
    Snoozed {
        /// How long, `1..=MAX_SNOOZE_MS`.
        for_ms: i64,
    },
}

/// One entry of a triage batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TriageSet {
    /// The item's key (`/api/home` `action_required.items[].key`).
    pub target: String,
    /// What it becomes.
    pub to: TriageTo,
}

/// What a batch did: the server's time and the batch that undoes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TriageApplied {
    /// When it was applied, on the database's clock.
    pub now_ms: i64,
    /// Every target back as it was, in the batch's order.
    pub undo: Vec<TriageSet>,
}

/// A stored triage: the item is settled or snoozed since `at_ms`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriageMark {
    /// Settled at `at_ms`.
    Settled {
        /// When.
        at_ms: i64,
    },
    /// Snoozed at `at_ms` until `until_ms`.
    Snoozed {
        /// When.
        at_ms: i64,
        /// Wakes then.
        until_ms: i64,
    },
}

/// Every stored triage with the database's time when it was read.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TriageMarks {
    /// The database's time of the read.
    pub now_ms: i64,
    /// By target.
    pub marks: std::collections::BTreeMap<String, TriageMark>,
}

const READ_TRIAGE: &str = "select spawn_now_ms() as now_ms, t.target, t.state, t.at_ms, t.until_ms
  from (select 1) one left join spawn_attention_triage t on true";

const HUMAN_TRIAGE: &str = "select spawn_human_attention_triage($1)";

impl PostgresStore {
    /// The stored triages ([`TriageMarks`]); the reader's or the owner's read.
    pub fn attention_triage(&self) -> Result<TriageMarks, StoreError> {
        let mut read = TriageMarks::default();
        for row in self.query(READ_TRIAGE, &[])? {
            read.now_ms = row.get("now_ms");
            let Some(target) = row.get::<_, Option<String>>("target") else {
                continue;
            };
            let at_ms: i64 = row.get("at_ms");
            let mark = match (row.get::<_, String>("state").as_str(), row.get("until_ms")) {
                ("settled", None) => TriageMark::Settled { at_ms },
                ("snoozed", Some(until_ms)) => TriageMark::Snoozed { at_ms, until_ms },
                (state, _) => return Err(StoreError::Corrupt(format!("triage state {state:?}"))),
            };
            read.marks.insert(target, mark);
        }
        Ok(read)
    }

    /// Apply `set` in one transaction through `spawn_human_attention_triage`
    /// (the human login's, or the owner's).
    pub fn human_attention_triage(&self, set: &[TriageSet]) -> Result<TriageApplied, StoreError> {
        let batch = serde_json::to_value(set).map_err(corrupt)?;
        let row = self
            .lock()
            .query_one(HUMAN_TRIAGE, &[&batch])
            .map_err(|error| crate::backend(&error))?;
        serde_json::from_value(row.get(0)).map_err(corrupt)
    }
}
