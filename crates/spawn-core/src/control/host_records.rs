//! Integrator, host, execution, alert and deploy payloads of
//! [`ControlRecord`](super::ControlRecord).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::vocab::{
    AlertVerdict, DeployBy, HostDiskState, HostJudgeState, InterruptionCause, RecoveryPath,
};

/// Parent/ancestor process entry recorded in [`IntegratorStartedRecord`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessAncestor {
    /// Operating system process ID.
    pub pid: u64,
    /// Process executable name (`comm`).
    pub comm: String,
}

/// Payload for `integrator.started`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IntegratorStartedRecord {
    /// Integrator daemon PID.
    pub pid: u64,
    /// Parent process PID.
    pub ppid: u64,
    /// Optional parent executable name.
    #[serde(default)]
    pub parent_comm: Option<String>,
    /// Process ancestor chain captured at startup.
    pub ancestors: Vec<ProcessAncestor>,
    /// Working directory of the integrator process.
    #[serde(default)]
    pub cwd: Option<String>,
    /// Linux cgroup path, if readable.
    #[serde(default)]
    pub cgroup: Option<String>,
    /// Gate script path configured for this integrator.
    pub gate: String,
    /// Whether `gate` came from environment override rather than mission config.
    pub gate_from_env: bool,
    /// Workspace store root directory.
    pub root: String,
    /// Whether running single-shot (`--once`).
    pub once: bool,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `integrator.draining`, `integrator.drained`, and `integrator.drain_expired`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IntegratorDrainRecord {
    /// Drain timeout window in seconds.
    pub bound_s: u64,
    /// Optional gate run IDs still active or drained.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gates: Option<Vec<i64>>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `host.disk`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostDiskRecord {
    /// Filesystem path checked.
    pub path: String,
    /// Threshold crossing direction (`low` or `recovered`).
    pub state: HostDiskState,
    /// Available bytes measured on the filesystem.
    pub free_bytes: u64,
    /// Optional filesystem label (e.g. `root`, `tmp`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Configured warning threshold in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warn_bytes: Option<u64>,
    /// Configured hard floor threshold in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub floor_bytes: Option<u64>,
    /// Optional human/diagnostic explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `host.storage`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostStorageRecord {
    /// Total bytes across archived transcripts.
    pub archive_bytes: u64,
    /// Total files across archived transcripts.
    pub archive_files: u64,
    /// Total bytes across managed workspace project trees.
    pub projects_bytes: u64,
    /// Total files across managed workspace project trees.
    pub projects_files: u64,
    /// Optional PostgreSQL database size in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database_bytes: Option<u64>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `host.core_lines`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostCoreLinesRecord {
    /// Sampled core source-line metrics keyed by subsystem.
    pub values: BTreeMap<String, Value>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `host.storage_bytes`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostStorageBytesRecord {
    /// Per-source storage byte breakdown keyed by source/area name.
    pub sources: BTreeMap<String, Value>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `host.judge`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostJudgeRecord {
    /// Configured judge identifier/label.
    pub judge: String,
    /// Judge availability state (`down` or `up`).
    pub state: HostJudgeState,
    /// Optional last error string when state is `down`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Timestamp when judge failures began (epoch ms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_failed_ms: Option<i64>,
    /// Consecutive failed judge call count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_calls: Option<u64>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `host.gc`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostGcRecord {
    /// Whether the sweep ran in dry-run mode (always `false` on recorded sweeps).
    pub dry_run: bool,
    /// Number of active Bridge shards holding live advisory locks during the sweep.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_bridges: Option<u64>,
    /// Stale `spawn_bridge_shards` rows removed.
    pub stale_shards: u64,
    /// Expired `spawn_agent_queue` `delivering` leases transitioned to failed.
    pub expired_queue_leases: u64,
    /// Terminal `spawn_agent_queue` rows deleted past retention.
    pub deleted_queue_rows: u64,
    /// Terminal `spawn_remote_jobs` rows deleted past retention.
    pub deleted_remote_jobs: u64,
    /// Optional `spawn_node_sweep()` summary JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_sweep: Option<Value>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `host.messages_marked`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostMessagesMarkedRecord {
    /// Baseline cutoff timestamp in Unix epoch milliseconds.
    pub started_at_ms: i64,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `host.loop_started`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostLoopStartedRecord {
    /// Ephemeral boot identifier for the started host loop instance.
    pub boot_id: String,
    /// Loop start timestamp in Unix epoch milliseconds.
    pub started_at_ms: i64,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `execution.interrupted`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionInterruptedRecord {
    /// Agent identifier of the interrupted worker.
    pub agent_id: String,
    /// Session identifier owning the execution.
    pub session_id: String,
    /// Execution identifier that was interrupted.
    pub execution_id: String,
    /// Categorized interruption cause.
    pub cause: InterruptionCause,
    /// Recovery action selected for the interruption.
    pub path: RecoveryPath,
    /// Recovery attempt counter (1-based).
    pub attempt: u64,
    /// Structured evidence explaining the interruption.
    pub evidence: Value,
    /// Next retry due timestamp in Unix epoch milliseconds, if scheduled.
    #[serde(default)]
    pub due_ms: Option<i64>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `execution.cleared`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionClearedRecord {
    /// Execution identifier cleared after recovery.
    pub execution_id: String,
    /// Session identifier owning the execution.
    pub session_id: String,
    /// Optional interruption cause that had paused execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<InterruptionCause>,
    /// Total duration spent waiting before clearance (ms).
    pub waited_ms: i64,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `alert.fired`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlertFiredRecord {
    /// Unique deduplication key for the alert.
    pub key: String,
    /// Alert category name.
    pub kind: String,
    /// Target entity identifier/subject of the alert.
    pub subject: String,
    /// Optional human-readable alert text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Whether this record is an informational notice rather than an active alert.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<bool>,
    /// Optional structured evidence JSON payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Value>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `alert.updated`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlertUpdatedRecord {
    /// Deduplication key of the updated alert.
    pub key: String,
    /// Alert category name.
    pub kind: String,
    /// Target entity identifier/subject of the alert.
    pub subject: String,
    /// Updated human-readable alert description.
    pub text: String,
    /// Optional updated evidence JSON payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Value>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `alert.judged`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlertJudgedRecord {
    /// Deduplication key of the judged alert.
    pub key: String,
    /// Operator verdict recorded against the alert.
    pub verdict: AlertVerdict,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `alert.cleared`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlertClearedRecord {
    /// Deduplication key of the cleared alert.
    pub key: String,
    /// Alert category name.
    pub kind: String,
    /// Target entity identifier/subject of the alert.
    pub subject: String,
    /// Optional structured clearance evidence JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Value>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `deploy.finished`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeployFinishedRecord {
    /// Whether the deploy succeeded (`true`) or failed (`false`).
    pub ok: bool,
    /// Deployed commit SHA.
    pub head: String,
    /// Deploy trigger source (`landing` or `owner`).
    pub by: DeployBy,
    /// Explanation or status detail.
    pub reason: String,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}
