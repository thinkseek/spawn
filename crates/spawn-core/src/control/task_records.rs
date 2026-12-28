//! Task lifecycle payloads of [`ControlRecord`](super::ControlRecord).

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

use super::error::{ControlRecordError, invariant_err};
use super::vocab::GateVerdict;

record_struct! {
    /// Payload for `task.delivered`.
    #[serde(try_from = "TaskDeliveredWire")]
    pub struct TaskDeliveredRecord {
        id: i64,
        opt command_id: i64,
        opt remote_job: String,
    }
}

/// Where a task was delivered ([`TaskDeliveredRecord::delivery`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskDelivery<'a> {
    /// To its session on this host, by this command.
    Command(i64),
    /// To an agent on a node, as this job.
    Remote(&'a str),
}

impl TaskDeliveredRecord {
    /// Where the task was delivered: a command or a remote job, exactly one.
    pub fn delivery(&self) -> Result<TaskDelivery<'_>, ControlRecordError> {
        match (self.command_id, self.remote_job.as_deref()) {
            (Some(command), None) => Ok(TaskDelivery::Command(command)),
            (None, Some(job)) if !job.trim().is_empty() => Ok(TaskDelivery::Remote(job)),
            _ => Err(invariant_err(
                "task.delivered",
                "exactly one of `command_id` (a session on this host) and `remote_job` (an \
                 agent on a node) is required",
            )),
        }
    }
}

#[derive(Deserialize)]
struct TaskDeliveredWire {
    id: i64,
    #[serde(default)]
    command_id: Option<i64>,
    #[serde(default)]
    remote_job: Option<String>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

impl TryFrom<TaskDeliveredWire> for TaskDeliveredRecord {
    type Error = ControlRecordError;

    fn try_from(wire: TaskDeliveredWire) -> Result<Self, Self::Error> {
        let record = Self {
            id: wire.id,
            command_id: wire.command_id,
            remote_job: wire.remote_job,
            extra: wire.extra,
        };
        record.delivery()?;
        Ok(record)
    }
}

record_struct! {
    /// Payload for `task.report_unfinished`.
    pub struct TaskReportUnfinishedRecord {
        id: i64,
        revision: u32,
        digest: String,
        markers: Value,
        note: String,
        command_id: i64,
    }
}

record_struct! {
    /// Payload for `task.fork_failed`.
    pub struct TaskForkFailedRecord {
        id: i64,
        from: i64,
        commit: String,
        error: String,
    }
}

record_struct! {
    /// Payload for `task.reviewed`.
    pub struct TaskReviewedRecord {
        id: i64,
        accepted: bool,
        opt note: String,
        opt revision: u32,
        opt quality: bool,
        opt by: String,
    }
}

record_struct! {
    /// Payload for `task.rerouted`.
    pub struct TaskReroutedRecord {
        id: i64,
        preset_id: String,
        model: String,
        opt from_preset_id: String,
        opt revision: u32,
        opt_grade routed_difficulty,
        opt execution_profile: String,
    }
}

/// Task state transition for a `task.restarted` control record.
#[must_use]
pub const fn remote_restart_reset_state(
    redispatch: bool,
    revisions: i64,
) -> Option<crate::mission::TaskState> {
    if !redispatch {
        return None;
    }
    Some(if revisions > 0 {
        crate::mission::TaskState::Revise
    } else {
        crate::mission::TaskState::Assigned
    })
}

record_struct! {
    /// Payload for `task.restarted`.
    pub struct TaskRestartedRecord {
        task: i64,
        session_id: String,
        agent_id: String,
        opt execution_id: String,
        opt by: String,
        opt reason: String,
        opt n: u64,
        opt key: String,
        flag redispatch,
        flag remote,
        opt old_remote_job: String,
        opt mission_id: i64,
        opt revisions: i64,
    }
}

impl TaskRestartedRecord {
    /// Task state transition produced by this restart, or `None` when not redispatching.
    #[must_use]
    pub fn reset_state(&self, fallback_revisions: i64) -> Option<crate::mission::TaskState> {
        remote_restart_reset_state(
            self.redispatch,
            self.revisions.unwrap_or(fallback_revisions),
        )
    }
}

record_struct! {
    /// Payload for `task.cancelled`.
    pub struct TaskCancelledRecord {
        id: i64,
        opt by: String,
        opt reason: String,
        opt reissued_as: i64,
        opt reassigned_as: i64,
        opt attempts: Vec<Value>,
        opt yielded: bool,
        opt solved: i64,
        opt key: String,
    }
}

record_struct! {
    /// Payload for `task.stolen`.
    pub struct TaskStolenRecord {
        id: i64,
        from_session: String,
        from_agent: String,
        to_session: String,
        to_agent: String,
        opt pool: String,
        by: String,
        opt reason: String,
        opt queued_since_ms: i64,
    }
}

record_struct! {
    /// Payload for `task.aborted`.
    pub struct TaskAbortedRecord {
        id: i64,
        opt reason: String,
        opt judging: String,
    }
}

record_struct! {
    /// Payload for `task.over_budget`.
    pub struct TaskOverBudgetRecord {
        id: i64,
        reason: String,
        opt tool_calls: u64,
        opt elapsed_ms: i64,
        opt budget: Value,
        opt branch: String,
        opt commit: String,
    }
}

record_struct! {
    /// Payload for `task.shadow_gated`.
    pub struct TaskShadowGatedRecord {
        id: i64,
        runner: String,
        opt revision: u32,
        opt verdict: GateVerdict,
        inputs: Value,
        vec unequal: Value,
        opt agrees: bool,
    }
}

record_struct! {
    /// Payload for `task.held`.
    pub struct TaskHeldRecord {
        id: i64,
        hold: i64,
        source: String,
    }
}

record_struct! {
    /// Payload for `task.released`.
    pub struct TaskReleasedRecord {
        id: i64,
        by: String,
        reason: String,
    }
}

record_struct! {
    /// Payload for `task.landed`.
    pub struct TaskLandedRecord {
        id: i64,
        opt from: String,
        opt to: String,
        opt_i64s missions,
        opt judging: String,
    }
}
