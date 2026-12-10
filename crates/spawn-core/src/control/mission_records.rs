//! Mission, resident and objective payloads of [`ControlRecord`](super::ControlRecord).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::vocab::{AcceptMode, MissionCloseState, ObjectiveRetireKind, VerificationResult};

/// Payload for `mission.added`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MissionAddedRecord {
    /// Assigned mission ID.
    pub id: i64,
    /// Mission goal text.
    pub text: String,
    /// Optional origin caller or source label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// Source repository names attached to the mission.
    #[serde(default)]
    pub sources: Vec<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `mission.configured`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MissionConfiguredRecord {
    /// Mission ID being configured.
    pub id: i64,
    /// Optional gate script or configuration path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<String>,
    /// Optional acceptance mode (`review` or `gate`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accept: Option<AcceptMode>,
    /// Optional JSON budget configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<Value>,
    /// Optional structured objectives JSON specification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub objectives: Option<Value>,
    /// Labels a node must advertise to run the mission's agent and gate
    /// jobs (canonical: sorted, distinct). Absent on records before them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub node_labels: Vec<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `mission.closed`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MissionClosedRecord {
    /// Mission ID being closed.
    pub id: i64,
    /// Terminal mission state (`done` or `dropped`).
    pub state: MissionCloseState,
    /// Optional closure summary text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `mission.halted`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MissionHaltedRecord {
    /// Mission ID that halted.
    pub id: i64,
    /// Optional halt reason message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Optional machine-readable halt cause.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
    /// Optional source repository implicated in the halt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Optional previous head commit/ref on `source`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// Optional new head commit/ref on `source`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// Optional branches/items reported missing or gone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gone: Option<Vec<String>>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `mission.resumed`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MissionResumedRecord {
    /// Mission ID being resumed.
    pub id: i64,
    /// Optional actor resuming the mission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// Optional halt event sequence ID cleared by this resume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub halt: Option<i64>,
    /// Optional idempotency/alert key cleared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `mission.paused`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MissionPausedRecord {
    /// Mission ID being paused.
    pub id: i64,
    /// Optional human-readable pause reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `mission.unpaused`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MissionUnpausedRecord {
    /// Mission ID being unpaused.
    pub id: i64,
    /// Optional sequence ID of the prior pause event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_event: Option<i64>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `resident.proposed`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResidentProposedRecord {
    /// Proposed resident name.
    pub name: String,
    /// Resident charter markdown/text specification.
    pub charter: String,
    /// Optional actor proposing the resident.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposed_by: Option<String>,
    /// Optional worker pool name assigned to the resident.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `resident.approved` and `resident.retired`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResidentNamedRecord {
    /// Resident worker name.
    pub name: String,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `objective.solved`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObjectiveSolvedRecord {
    /// Mission ID owning the solved objective.
    pub id: i64,
    /// Numeric objective index within the mission.
    pub objective: i32,
    /// Optional task ID whose gate proved the objective.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<i64>,
    /// Scenario path/name that passed verification.
    pub scenario: String,
    /// Base commit SHA on which the scenario ran.
    pub base: String,
    /// Optional verification log path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `objective.verified`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObjectiveVerifiedRecord {
    /// Mission ID owning the objective.
    pub mission: i64,
    /// Numeric objective index within the mission.
    pub objective: i32,
    /// Actor recording live verification.
    pub by: String,
    /// Description of how the objective was verified.
    pub how: String,
    /// Verification verdict (`pass` or `fail`).
    pub result: VerificationResult,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `objective.retired`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObjectiveRetiredRecord {
    /// Mission ID owning the retired objective.
    pub id: i64,
    /// Numeric objective index retired.
    pub objective: i32,
    /// Retirement classification (`on-main`, `renumbered`, `obsolete`).
    pub kind: ObjectiveRetireKind,
    /// Actor retiring the objective.
    pub by: String,
    /// Explanation for retiring the objective.
    pub reason: String,
    /// Optional CLI/subsystem caller identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}
