//! The `task.assigned` payload and the earlier task it names
//! ([`TaskOrigin`]).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::error::{ControlRecordError, invariant_err};
use super::kind::ControlRecordKind;
use super::vocab::TaskKind;
use super::wire::{GradeWire, deserialize_opt_grade_wire};

/// Payload for `task.assigned`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskAssignedRecord {
    /// Assigned task ID.
    pub id: i64,
    /// Parent mission ID.
    pub mission_id: i64,
    /// Worker kind (`resident` or `ephemeral`).
    pub kind: TaskKind,
    /// Assigned agent identifier.
    pub agent_id: String,
    /// Spawn session identifier assigned to run the task.
    pub session_id: String,
    /// Task brief text.
    pub brief: String,
    /// Optional requested model profile wire string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Optional creator/assigner label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    /// Optional numeric objective index within the mission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub objective: Option<i32>,
    /// Optional scenario name targeted by this task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scenario: Option<String>,
    /// Optional prior task ID if this task reissues an earlier one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reissue_of: Option<i64>,
    /// Optional prior task ID whose branch/work this task continues.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continues: Option<i64>,
    /// Optional prior task ID reassigned onto this task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reassign_of: Option<i64>,
    /// Optional task ID this assignment duplicates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duplicate_of: Option<i64>,
    /// Whether this task is pinned against automatic reassignment/stealing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned: Option<bool>,
    /// Classified or explicitly assigned task difficulty rank.
    #[serde(
        default,
        deserialize_with = "deserialize_opt_grade_wire",
        skip_serializing_if = "Option::is_none"
    )]
    pub difficulty: Option<GradeWire>,
    /// Routing preset ID chosen for this task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset_id: Option<String>,
    /// Initial preset ID first assigned to the task (calibration attribution).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_preset_id: Option<String>,
    /// Cumulative quality rejection count carried onto the task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality_rejections: Option<u32>,
    /// Optional execution profile name carried from the preset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_profile: Option<String>,
    /// Optional structured difficulty classification metadata JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classification: Option<Value>,
    /// Optional engine label from the routed preset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    /// Optional model label from the routed preset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_label: Option<String>,
    /// Optional top-down tier role (`mechanical-offload`, `mainline`, or `top-decision`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier_role: Option<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Which earlier task a `task.assigned` record's task comes from: the
/// record's four lineage fields read once. Each is written by one writer
/// alone (`schema.sql`, every version), so a record names at most one:
/// `duplicate_of` by `spawn_task_assign` (assigned again on purpose
/// while a task with the same brief is open), `reissue_of` by the
/// dispatcher's re-issue of an undelivered task, `reassign_of` by a
/// reassign to a fresh per-task worker, and `continues` by the
/// integrator's objective assign (a continuation of an overrun).
///
/// The ledger keeps [`TaskAssignedRecord`]'s wire fields unchanged (an
/// append-only log is never rewritten); this is the one reading of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskOrigin {
    /// A first assignment: no earlier task.
    New,
    /// Assigned again while task `of`, with the same brief, is open.
    Duplicate {
        /// The open task with the same brief.
        of: i64,
    },
    /// Re-issued in place of task `of`, which was cancelled for it.
    Reissue {
        /// The task re-issued.
        of: i64,
    },
    /// Task `of`'s work, taken over by a fresh per-task worker.
    Reassign {
        /// The task reassigned.
        of: i64,
    },
    /// Continues the work of task `of`, an objective's overrun.
    Continuation {
        /// The task continued.
        of: i64,
    },
}

impl TaskOrigin {
    /// The earlier task, unless this is a first assignment.
    pub const fn of(self) -> Option<i64> {
        match self {
            Self::New => None,
            Self::Duplicate { of }
            | Self::Reissue { of }
            | Self::Reassign { of }
            | Self::Continuation { of } => Some(of),
        }
    }
}

impl TaskAssignedRecord {
    /// Where the task comes from ([`TaskOrigin`]). Refuses only what no
    /// writer ever recorded: two lineage fields on one record.
    pub fn origin(&self) -> Result<TaskOrigin, ControlRecordError> {
        let named = [
            (
                "duplicate_of",
                self.duplicate_of.map(|of| TaskOrigin::Duplicate { of }),
            ),
            (
                "reissue_of",
                self.reissue_of.map(|of| TaskOrigin::Reissue { of }),
            ),
            (
                "reassign_of",
                self.reassign_of.map(|of| TaskOrigin::Reassign { of }),
            ),
            (
                "continues",
                self.continues.map(|of| TaskOrigin::Continuation { of }),
            ),
        ];
        let mut set = named
            .iter()
            .filter_map(|(field, origin)| origin.map(|o| (field, o)));
        match (set.next(), set.next()) {
            (None, _) => Ok(TaskOrigin::New),
            (Some((_, origin)), None) => Ok(origin),
            (Some((first, _)), Some((second, _))) => Err(invariant_err(
                ControlRecordKind::TaskAssigned.as_str(),
                format!("`{first}` and `{second}` name two earlier tasks"),
            )),
        }
    }
}
