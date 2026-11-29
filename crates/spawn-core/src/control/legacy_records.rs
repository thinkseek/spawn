//! The legacy import: the tables it reads ([`LegacyTable`]) and its payload
//! ([`LegacyImportedRecord`]).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Table imported by `legacy.imported`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LegacyTable {
    /// Imported `mission_missions` row.
    #[serde(rename = "mission_missions")]
    MissionMissions,
    /// Imported `mission_residents` row.
    #[serde(rename = "mission_residents")]
    MissionResidents,
    /// Imported `mission_tasks` row.
    #[serde(rename = "mission_tasks")]
    MissionTasks,
}

/// Payload for `legacy.imported`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LegacyImportedRecord {
    /// Legacy SQL table name imported.
    pub table: LegacyTable,
    /// Raw JSON representation of the imported row.
    pub row: Value,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}
