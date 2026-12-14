//! The `task.assigned` payload and the earlier task it names.

use serde_json::Value;

use super::error::{ControlRecordError, invariant_err};
use super::kind::ControlRecordKind;
use super::vocab::TaskKind;

record_struct! {
    /// Payload for `task.assigned`.
    pub struct TaskAssignedRecord {
        id: i64,
        mission_id: i64,
        kind: TaskKind,
        agent_id: String,
        session_id: String,
        brief: String,
        opt model: String,
        opt created_by: String,
        opt objective: i32,
        opt scenario: String,
        opt reissue_of: i64,
        opt continues: i64,
        opt reassign_of: i64,
        opt duplicate_of: i64,
        opt pinned: bool,
        opt_grade difficulty,
        opt preset_id: String,
        opt first_preset_id: String,
        opt quality_rejections: u32,
        opt execution_profile: String,
        opt classification: Value,
        opt engine: String,
        opt model_label: String,
        opt tier_role: String,
    }
}

/// Which earlier task a `task.assigned` record's task comes from.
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
    /// Where the task comes from ([`TaskOrigin`]).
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
        let mut set = named.iter().filter_map(|(f, o)| o.map(|o| (f, o)));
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
