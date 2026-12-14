//! Owner triage marks (`spawn_attention_triage`) for Home attention items.

use serde::{Deserialize, Serialize};
use spawn_core::port::StoreError;

use crate::PostgresStore;
use crate::row::corrupt;

/// Longest snooze in milliseconds (30 days).
pub const MAX_SNOOZE_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// Longest triage target key in bytes.
pub const MAX_TRIAGE_TARGET_BYTES: usize = 512;

/// Target state for a triage mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TriageTo {
    /// Active in the queue.
    Active {},
    /// Settled until a newer event.
    Settled {},
    /// Snoozed for `for_ms` from database now.
    Snoozed {
        /// Snooze duration (`1..=MAX_SNOOZE_MS`).
        for_ms: i64,
    },
}

/// One entry of a triage batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TriageSet {
    /// Item key.
    pub target: String,
    /// Desired triage state.
    pub to: TriageTo,
}

/// Applied triage batch response with server clock and undo batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TriageApplied {
    /// Database time when applied.
    pub now_ms: i64,
    /// Inverse batch restoring previous marks.
    pub undo: Vec<TriageSet>,
}

/// Stored triage mark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriageMark {
    /// Settled at `at_ms`.
    Settled {
        /// Timestamp in ms.
        at_ms: i64,
    },
    /// Snoozed at `at_ms` until `until_ms`.
    Snoozed {
        /// Timestamp in ms.
        at_ms: i64,
        /// Wake timestamp in ms.
        until_ms: i64,
    },
}

/// Snapshot of stored triage marks with database clock.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TriageMarks {
    /// Database time of read.
    pub now_ms: i64,
    /// Marks keyed by target.
    pub marks: std::collections::BTreeMap<String, TriageMark>,
}

impl PostgresStore {
    /// Read stored triage marks and current database clock.
    pub fn attention_triage(&self) -> Result<TriageMarks, StoreError> {
        let mut read = TriageMarks::default();
        for row in self.query(
            "select spawn_now_ms() as now_ms, t.target, t.state, t.at_ms, t.until_ms \
             from (select 1) one left join spawn_attention_triage t on true",
            &[],
        )? {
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

    /// Apply triage batch `set` through `spawn_human_attention_triage`.
    pub fn human_attention_triage(&self, set: &[TriageSet]) -> Result<TriageApplied, StoreError> {
        let batch = serde_json::to_value(set).map_err(corrupt)?;
        self.query_decoded("select spawn_human_attention_triage($1)", &[&batch])
    }
}
