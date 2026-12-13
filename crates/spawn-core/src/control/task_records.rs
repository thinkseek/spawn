//! Task lifecycle payloads of [`ControlRecord`](super::ControlRecord), from
//! delivery to landing.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::error::{ControlRecordError, invariant_err};
use super::vocab::GateVerdict;
use super::wire::{GradeWire, deserialize_opt_grade_wire, deserialize_opt_vec_i64};

/// Payload for `task.delivered`: a task delivered either to its session on
/// this host (`command_id`, the delivering command) or to an agent on a
/// node (`remote_job`, AR-5C `spawn task remote`), exactly one of the two
/// ([`Self::delivery`]); a record naming neither, or both, is refused when
/// read, in every mode.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "TaskDeliveredWire")]
pub struct TaskDeliveredRecord {
    /// Task ID that was delivered.
    pub id: i64,
    /// Delivered command ID, for a session on this host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_id: Option<i64>,
    /// The agent job it was delivered as, for an agent on a node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_job: Option<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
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

/// [`TaskDeliveredRecord`] as read, before its delivery is checked.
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

/// Payload for `task.report_unfinished`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskReportUnfinishedRecord {
    /// Task ID whose report had unfinished markers.
    pub id: i64,
    /// Report revision rejected by the unfinished-marker check.
    pub revision: u32,
    /// Digest of the rejected report text.
    pub digest: String,
    /// Detected unfinished-marker evidence JSON.
    pub markers: Value,
    /// Feedback note sent back to the worker.
    pub note: String,
    /// Command ID used to deliver the feedback note.
    pub command_id: i64,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `task.fork_failed`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskForkFailedRecord {
    /// New task ID whose workspace fork failed.
    pub id: i64,
    /// Prior task ID from which the fork was attempted.
    pub from: i64,
    /// Base commit SHA that failed to check out/fork.
    pub commit: String,
    /// Error description from the workspace adapter.
    pub error: String,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `task.reviewed`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskReviewedRecord {
    /// Reviewed task ID.
    pub id: i64,
    /// Whether the review accepted (`true`) or sent the task back (`false`).
    pub accepted: bool,
    /// Optional reviewer feedback note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Optional report revision targeted by this review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u32>,
    /// Whether a send-back judges the work's quality: `false` only for a
    /// remote handoff refused for its draft alone, which counts no quality
    /// rejection; absent (every other record) is `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<bool>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `task.rerouted`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskReroutedRecord {
    /// Rerouted task ID.
    pub id: i64,
    /// Newly selected preset identifier.
    pub preset_id: String,
    /// Model profile string selected by the reroute.
    pub model: String,
    /// Previous preset identifier replaced by `preset_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_preset_id: Option<String>,
    /// Optional report revision triggering the reroute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u32>,
    /// Stepped difficulty rank routed at.
    #[serde(
        default,
        deserialize_with = "deserialize_opt_grade_wire",
        skip_serializing_if = "Option::is_none"
    )]
    pub routed_difficulty: Option<GradeWire>,
    /// Optional execution profile selected with the new preset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_profile: Option<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Closed classification of a `task.restarted` record: either a local
/// session resume (task stays `delivered`) or a remote dead/terminal job
/// redispatch (task resets to `assigned` or `revise`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartMode<'a> {
    /// Local worker restart; the task stays `delivered`.
    LocalResume {
        /// Optional restarted execution identifier.
        execution_id: Option<&'a str>,
    },
    /// Remote non-running job restart; resets task state for fresh dispatch.
    RemoteRedispatch {
        /// Previous terminal remote job identifier.
        old_remote_job: Option<&'a str>,
        /// Task revision count at the time of restart.
        revisions: i64,
    },
}

/// Payload for `task.restarted`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskRestartedRecord {
    /// SQL `spawn_task_restart_as` writes `task` (not `id`).
    pub task: i64,
    /// Target Spawn session identifier.
    pub session_id: String,
    /// Agent identifier restarted for this task.
    pub agent_id: String,
    /// Optional new execution identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<String>,
    /// Optional actor that initiated the restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// Optional restart reason text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Optional restart sequence counter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n: Option<u64>,
    /// Optional alert or idempotency key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// True when resetting a terminal remote job for a fresh remote dispatch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub redispatch: bool,
    /// True when the restart originated on a remote-delivered task.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub remote: bool,
    /// Previous terminal remote job id when `redispatch` is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_remote_job: Option<String>,
    /// Parent mission id when recorded on remote redispatch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mission_id: Option<i64>,
    /// Task revision count at restart time (decides `assigned` vs `revise`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revisions: Option<i64>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

impl TaskRestartedRecord {
    /// Closed restart mode matching SQL `spawn_control_apply`.
    #[must_use]
    pub fn restart_mode(&self) -> RestartMode<'_> {
        if self.redispatch {
            RestartMode::RemoteRedispatch {
                old_remote_job: self.old_remote_job.as_deref(),
                revisions: self.revisions.unwrap_or(0),
            }
        } else {
            RestartMode::LocalResume {
                execution_id: self.execution_id.as_deref(),
            }
        }
    }

    /// Task state transition produced by this restart, or `None` when the task
    /// stays `delivered` (matches `sql/schema.sql::spawn_control_apply`).
    #[must_use]
    pub fn reset_state(&self, fallback_revisions: i64) -> Option<crate::mission::TaskState> {
        match self.restart_mode() {
            RestartMode::LocalResume { .. } => None,
            RestartMode::RemoteRedispatch { .. } => {
                let revs = self.revisions.unwrap_or(fallback_revisions);
                Some(if revs > 0 {
                    crate::mission::TaskState::Revise
                } else {
                    crate::mission::TaskState::Assigned
                })
            }
        }
    }
}

/// Payload for `task.cancelled`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskCancelledRecord {
    /// Cancelled task ID.
    pub id: i64,
    /// Optional actor cancelling the task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// Optional cancellation reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Optional follow-up task ID that reissued this task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reissued_as: Option<i64>,
    /// Optional follow-up task ID that reassigned this task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reassigned_as: Option<i64>,
    /// Optional recorded attempt diagnostics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempts: Option<Vec<Value>>,
    /// Whether cancellation followed explicit worker yield/exhaustion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yielded: Option<bool>,
    /// Optional objective number marked solved prior to closure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub solved: Option<i64>,
    /// Optional idempotency/alert key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `task.stolen`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskStolenRecord {
    /// Task ID stolen from another queued worker.
    pub id: i64,
    /// Previous worker session ID.
    pub from_session: String,
    /// Previous worker agent ID.
    pub from_agent: String,
    /// New worker session ID.
    pub to_session: String,
    /// New worker agent ID.
    pub to_agent: String,
    /// Optional worker pool name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,
    /// Actor/subsystem executing the work steal.
    pub by: String,
    /// Optional reason for stealing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Epoch milliseconds since the task sat queued on the previous worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_since_ms: Option<i64>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `task.aborted`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskAbortedRecord {
    /// Aborted task ID.
    pub id: i64,
    /// Optional abort reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Optional judging identifier if aborted after judge escalation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judging: Option<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `task.over_budget`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskOverBudgetRecord {
    /// Task ID that exceeded its configured budget.
    pub id: i64,
    /// Budget limit reason (`tool_calls`, `elapsed_ms`, etc.).
    pub reason: String,
    /// Observed tool call count when halted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<u64>,
    /// Observed elapsed execution time in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<i64>,
    /// Configured budget JSON object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<Value>,
    /// Retained branch name carrying partial work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Retained commit SHA on `branch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `task.shadow_gated`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskShadowGatedRecord {
    /// Gated task ID.
    pub id: i64,
    /// Shadow gate runner identifier.
    pub runner: String,
    /// Optional report revision tested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u32>,
    /// Verdict produced by the shadow runner, if completed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<GateVerdict>,
    /// Input parameters passed to the shadow runner.
    pub inputs: Value,
    /// Per-field diffs against primary gate results.
    #[serde(default)]
    pub unequal: Vec<Value>,
    /// Whether shadow verdict agreed with primary verdict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agrees: Option<bool>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `task.held`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskHeldRecord {
    /// Task ID placed on hold.
    pub id: i64,
    /// Source hold ID blocking landing.
    pub hold: i64,
    /// Source repository name under hold.
    pub source: String,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `task.released`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskReleasedRecord {
    /// Task ID released from hold.
    pub id: i64,
    /// Actor releasing the task.
    pub by: String,
    /// Human-readable release reason.
    pub reason: String,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `task.landed`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskLandedRecord {
    /// Landed task ID.
    pub id: i64,
    /// Previous target branch commit before landing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// New target branch commit after landing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// Mission IDs advanced by this landing.
    #[serde(
        default,
        deserialize_with = "deserialize_opt_vec_i64",
        skip_serializing_if = "Option::is_none"
    )]
    pub missions: Option<Vec<i64>>,
    /// Optional judging identifier if judge intervened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judging: Option<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}
