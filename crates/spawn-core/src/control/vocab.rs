//! The closed vocabularies payloads carry: task kinds, close states, accept
//! modes, gate verdicts, alert verdicts, host states, interruption causes,
//! recovery paths and backup areas.

use serde::{Deserialize, Serialize};

/// Worker kind on `task.assigned` (`resident` or `ephemeral`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    /// Persistent named resident worker holding charter state across tasks.
    Resident,
    /// Single-task ephemeral worker spawned for one assignment.
    Ephemeral,
}

impl TaskKind {
    /// Wire string representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Resident => "resident",
            Self::Ephemeral => "ephemeral",
        }
    }
}

/// Terminal state of a closed mission (`done` or `dropped`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissionCloseState {
    /// Mission completed cleanly (`done`).
    Done,
    /// Mission abandoned or cancelled (`dropped`).
    Dropped,
}

/// How a gated mission accepts tasks (`review` or `gate`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcceptMode {
    /// Accepted by human/coordinator review before landing.
    #[default]
    Review,
    /// Requires integrator gate acceptance and landing onto base branch.
    Gate,
}

/// Integrator gate verdict on `task.gated` and `task.shadow_gated`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateVerdict {
    /// Gate scenarios passed and commit is eligible to land.
    Accepted,
    /// Code/behavior checks failed (`code` fault).
    Rejected,
    /// Rebase or merge conflict against current main (`code` fault).
    Conflict,
    /// Candidate head incompatible with baseline (`code` fault).
    Incompatible,
    /// Gate run was aborted before reaching a code verdict (`infrastructure` fault).
    Aborted,
    /// Candidate became obsolete before gate completion (`superseded`).
    Stale,
    /// Host ran out of disk or temporary workspace capacity (`infrastructure` fault).
    NoRoom,
    /// Gate runner or host infrastructure failed (`infrastructure` fault).
    HostFault,
}

impl GateVerdict {
    /// The verdict a wire value names, or `None` for a name outside the
    /// vocabulary.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "accepted" => Some(Self::Accepted),
            "rejected" => Some(Self::Rejected),
            "conflict" => Some(Self::Conflict),
            "incompatible" => Some(Self::Incompatible),
            "aborted" => Some(Self::Aborted),
            "stale" => Some(Self::Stale),
            "no_room" => Some(Self::NoRoom),
            "host_fault" => Some(Self::HostFault),
            _ => None,
        }
    }

    /// SQL wire value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
            Self::Conflict => "conflict",
            Self::Incompatible => "incompatible",
            Self::Aborted => "aborted",
            Self::Stale => "stale",
            Self::NoRoom => "no_room",
            Self::HostFault => "host_fault",
        }
    }
}

/// Responsibility class of a gate verdict (`code`, `infrastructure`, `superseded`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateVerdictClass {
    /// Verdict reflects the submitted code change itself.
    Code,
    /// Verdict reflects runner, host, or storage infrastructure conditions.
    Infrastructure,
    /// Submission was superseded by newer state on main or a newer task.
    Superseded,
}

/// Reason category for `objective.retired`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ObjectiveRetireKind {
    /// Objective was already fulfilled on `main`.
    #[serde(rename = "on-main")]
    OnMain,
    /// Objective was merged/renumbered into another objective ID.
    #[serde(rename = "renumbered")]
    Renumbered,
    /// Objective is no longer relevant or applicable.
    #[serde(rename = "obsolete")]
    Obsolete,
}

/// Result of `objective.verified` (`pass` or `fail`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationResult {
    /// Live environment verification succeeded.
    Pass,
    /// Live environment verification failed.
    Fail,
}

/// Originator of `deploy.finished` (`landing` or `owner`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeployBy {
    /// Automated post-landing deploy pipeline.
    Landing,
    /// Manual deploy initiated by the operator/owner.
    Owner,
}

/// Human verdict on `alert.judged`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertVerdict {
    /// Alert accurately identified a real problem.
    Right,
    /// Alert was a false positive.
    False,
    /// Alert described a condition already resolved before review.
    Stale,
    /// Alert duplicated an existing active alert.
    Duplicate,
}

/// Threshold crossing state on `host.disk`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostDiskState {
    /// Free disk bytes crossed below configured warning/floor threshold.
    Low,
    /// Free disk bytes recovered above thresholds.
    Recovered,
}

/// Health crossing state on `host.judge`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostJudgeState {
    /// Semantic judge endpoint failed calls and transitioned down.
    Down,
    /// Semantic judge endpoint resumed healthy responses.
    Up,
}

/// Execution interruption causes allowed by `spawn_host_record`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterruptionCause {
    /// Engine process exited normally or unexpectedly mid-task.
    Exited,
    /// Engine process crashed or terminated with fatal signal.
    Crashed,
    /// Engine execution hit cgroup/host memory limit.
    MemoryLimit,
    /// Engine context window was exhausted.
    ContextExhausted,
    /// Configured model endpoint was unavailable.
    ModelUnavailable,
    /// Engine authentication credentials expired or were rejected.
    ModelAuth,
    /// Model provider returned a runtime API error.
    ModelError,
    /// Host or daemon restarted underneath running executions.
    HostRestart,
    /// Backing PostgreSQL database was unavailable.
    DatabaseUnavailable,
    /// Host disk or temporary volume filled up.
    DiskFull,
    /// Task reached budget or elapsed-time limit.
    Budget,
    /// Operator or loop stopped the execution.
    Stopped,
    /// Execution was explicitly restarted.
    Restarted,
    /// Task was reassigned to another worker.
    Reassigned,
}

/// Recovery paths allowed by `spawn_host_record`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryPath {
    /// Resume the existing native session cleanly.
    Resume,
    /// Hand off work into a fresh session/continuation.
    Handoff,
    /// Hold and wait for external/human remediation before retrying.
    Wait,
    /// Terminal state with no automatic recovery.
    Final,
}

/// Storage area on `backup.stored`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupArea {
    /// Archived native session transcripts directory.
    Transcripts,
    /// Session snapshots and metadata directory.
    Sessions,
}
