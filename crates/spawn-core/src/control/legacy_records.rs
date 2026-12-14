//! The legacy import: the tables it reads ([`LegacyTable`]) and its payload.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Table imported by `legacy.imported`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LegacyTable {
    /// Imported `mission_missions` row.
    MissionMissions,
    /// Imported `mission_residents` row.
    MissionResidents,
    /// Imported `mission_tasks` row.
    MissionTasks,
}

record_struct! {
    /// Payload for `legacy.imported`.
    pub struct LegacyImportedRecord {
        table: LegacyTable,
        row: Value,
    }
}
