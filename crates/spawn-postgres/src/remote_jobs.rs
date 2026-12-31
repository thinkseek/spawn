//! spawn-node v1 ledger (`spawn_node_state` and `spawn_remote_jobs`) over `sql/schema.sql`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use spawn_core::node_proto::lease_fence_verified::{
    SpawnLeaseFenceFailoverPolicyStatus, spawn_lease_fence_validate_failover_policy,
};
use spawn_core::port::StoreError;

use crate::{PostgresStore, backend};

pub(crate) const GATEWAY_LOGIN: &str = "spawn_node_gateway";

pub(super) const GATEWAY_TIMEOUTS: [(&str, &str); 3] = [
    ("statement_timeout", "5s"),
    ("lock_timeout", "4s"),
    ("idle_in_transaction_session_timeout", "5s"),
];

fn gateway_role(client: &mut impl postgres::GenericClient) -> Result<String, postgres::Error> {
    Ok(client
        .query_one("select spawn_login_role($1)", &[&GATEWAY_LOGIN])?
        .get(0))
}

pub(crate) fn gateway_login_off(
    client: &mut impl postgres::GenericClient,
) -> Result<(), postgres::Error> {
    let role = gateway_role(client)?;
    client.batch_execute(&format!("alter role \"{role}\" with nologin password null"))
}

pub(crate) fn gateway_login_timeouts(
    client: &mut impl postgres::GenericClient,
) -> Result<(), postgres::Error> {
    let role = gateway_role(client)?;
    for (setting, value) in GATEWAY_TIMEOUTS {
        client.batch_execute(&format!("alter role \"{role}\" set {setting} = '{value}'"))?;
    }
    Ok(())
}

/// What a remote job runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteJobKind {
    /// Gate whose verdict may be believed; never dead-lettered.
    Gate,
    /// Shadow gate run on a node without deciding anything.
    GateShadow,
    /// A build.
    Build,
    /// A batch of DE work.
    DeBatch,
    /// A remote agent session.
    Agent,
}

/// Lifecycle state of a remote job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteJobState {
    /// Waiting for a node.
    Queued,
    /// Leased to a node at its `lease_epoch`.
    Leased,
    /// Lease ended; a result may still arrive within grace.
    ResultPending,
    /// Node result stored.
    Completed,
    /// Primary runs it locally.
    FallbackLocal,
    /// Exhausted attempts.
    DeadLetter,
    /// Shadow gate that ran out of attempts.
    Cancelled,
}

/// A job to queue (`spawn_remote_job_enqueue`).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RemoteJobSpec {
    /// Job identifier (`^[a-z0-9][a-z0-9._-]{7,63}$`).
    pub job_id: String,
    /// What it runs.
    pub kind: RemoteJobKind,
    /// Cell (`c0` when none).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cell_id: Option<String>,
    /// Priority (higher first, 0 when none).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<i32>,
    /// Associated judging id, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub judging_id: Option<String>,
    /// Associated mission, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mission_id: Option<i64>,
    /// Associated task, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<i64>,
    /// Job payload (JSON object, <= 64 KiB).
    pub spec: Value,
    /// Required node capabilities.
    pub requires: BTreeMap<String, String>,
    /// Resource cost deducted from node capacity pools.
    pub cost: BTreeMap<String, i64>,
    /// Base commit (40 hex), if needed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
    /// Max lease attempts (2 when none).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_attempts: Option<i32>,
    /// Queue wait timeout in ms (30 000 when none).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_wait_ms: Option<i64>,
    /// Node pinned for an attended agent job.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attended_on: Option<String>,
    /// Labels a node's `spec.labels` must hold.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_labels: Vec<String>,
}

/// Task revision/worker fence checked under the mission lock on remote delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeliveryFence<'a> {
    /// `mission_tasks.revisions` when read.
    pub revisions: i32,
    /// Worker agent id.
    pub agent_id: &'a str,
    /// Worker session id.
    pub session_id: &'a str,
}

/// Optional staleness fences checked before queuing a remote task delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RemoteDeliveryFence<'a> {
    /// Agent returned-work generation read before publishing the job base.
    pub returned_gen: Option<i64>,
    /// Latest contract digest when the context pack was built (`Some("")` if none).
    pub contract_digest: Option<&'a str>,
    /// Agent sealed-handoff generation when resident memory was folded.
    pub handoff_seq: Option<i64>,
    /// True for unattended auto re-dispatch (re-checks mission open/unpaused under lock).
    pub auto: bool,
}

/// A node's return of an agent job for [`PostgresStore::remote_return_commit`].
#[derive(Debug)]
pub struct NodeReturn<'a> {
    /// Task id.
    pub task: i64,
    /// Worker agent id.
    pub agent: &'a str,
    /// Worker session id.
    pub session: &'a str,
    /// Job id.
    pub job_id: &'a str,
    /// Epoch the job result was stored at.
    pub lease_epoch: i64,
    /// Returned head artifact on the agent's branch.
    pub artifact: spawn_core::event::ArtifactRef,
    /// Agent report text for uncontracted tasks.
    pub report: &'a str,
    /// Sealed handoff for contracted tasks.
    pub handoff: Option<&'a spawn_core::coord::HandoffPacket>,
    /// Collector holding the publication reservation.
    pub writer: &'a ReturnWriter,
}

/// Collector identity, fence token, and hold duration for `spawn_remote_return_locks`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReturnWriter {
    /// Writer label.
    pub writer: String,
    /// Exclusive fence token.
    pub fence: String,
    /// Reservation hold duration (>= 90 s).
    pub hold: std::time::Duration,
}

/// Publication push state in `spawn_remote_return_locks.state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReturnState {
    /// No push of the head has started.
    Publishing,
    /// A push was or may have been started.
    Uncertain,
}

impl ReturnState {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "publishing" => Some(Self::Publishing),
            "uncertain" => Some(Self::Uncertain),
            _ => None,
        }
    }
}

/// Outcome of [`PostgresStore::remote_return_reserve`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reservation {
    /// Reserved for this writer in the given state.
    Reserved(ReturnState),
    /// Another live writer or uncertain push holds the task.
    Busy,
    /// Return is no longer current.
    Stale,
}

/// Active publication reservation for a task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldReturn {
    /// Job being published.
    pub job_id: String,
    /// Result lease epoch.
    pub lease_epoch: i64,
    /// Head commit being pushed.
    pub head: String,
    /// Push certainty state.
    pub state: ReturnState,
    /// Whether the writer hold is past its deadline.
    pub expired: bool,
}

/// Outcome of [`PostgresStore::remote_return_commit`].
#[derive(Debug)]
pub enum Publication {
    /// Writer no longer holds the reservation or return is stale.
    Stale,
    /// Another writer took over the publication.
    Busy,
    /// Checkpoint recorded and reservation released, carrying report outcome.
    Recorded(Result<bool, StoreError>),
}

fn refuse_reserved(outcome: &Value, job_id: &str) -> Result<(), StoreError> {
    if outcome.get("reserved").and_then(Value::as_bool) == Some(true) {
        return Err(StoreError::Rejected(format!(
            "a publication of {job_id}'s return is under way: judged once it settles"
        )));
    }
    Ok(())
}

fn unheld(
    mut tx: postgres::Transaction<'_>,
    task: i64,
    job_id: &str,
    lease_epoch: i64,
    fence: &str,
) -> Result<Publication, StoreError> {
    tx.execute(
        "select spawn_task_remote_return_release($1, $2, $3, $4)",
        &[&task, &job_id, &lease_epoch, &fence],
    )
    .map_err(|error| backend(&error))?;
    let taken: bool = tx
        .query_one(
            "select exists (select 1 from spawn_task_remote_return_reservation($1))",
            &[&task],
        )
        .map_err(|error| backend(&error))?
        .get(0);
    tx.commit().map_err(|error| backend(&error))?;
    Ok(if taken {
        Publication::Busy
    } else {
        Publication::Stale
    })
}

fn node_return_event(
    agent: &str,
    session: &str,
    job_id: &str,
    lease_epoch: i64,
    artifact: spawn_core::event::ArtifactRef,
) -> Result<spawn_core::event::NewEvent, StoreError> {
    use spawn_core::id::{AgentId, ExecutionId, SessionId};
    let invalid = |error: spawn_core::id::InvalidLabel| StoreError::Backend(error.to_string());
    Ok(spawn_core::event::NewEvent {
        agent_id: AgentId::new(agent).map_err(invalid)?,
        session_id: SessionId::new(session).map_err(invalid)?,
        execution_id: Some(ExecutionId::new(format!("exec_{job_id}")).map_err(invalid)?),
        source: spawn_core::event::Source::Bridge,
        source_event_id: Some(format!("node-return:{job_id}:{lease_epoch}")),
        kind: spawn_core::event::EventKind::ArtifactCommitted {
            reason: spawn_core::event::CheckpointReason::NodeReturned,
            artifact,
            files: Vec::new(),
        },
    })
}

/// Historical tmpfs sizing sample from a finished remote gate job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GateTmpfsSample {
    /// Peak tmpfs usage in MiB reported by the node watchdog (L0) or slot scan (L1).
    pub peak_mb: Option<i64>,
    /// Requested tmpfs/scratch reservation in MiB.
    pub requested_mb: i64,
    /// True when the job ended with `tmpfs_budget_exceeded` or spilled L0 `tmpfs_mb` -> L1 `scratch_mb`.
    pub overflowed: bool,
}

/// Per-repo remote gate degradation counters within a rolling window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GateDegradationRow {
    /// Repository key (`spec.inputs.repo`).
    pub repo: String,
    /// Finished gate jobs that spilled L0 `tmpfs_mb` -> L1 `scratch_mb`.
    pub spilled: i64,
    /// Finished gate jobs that ended in `fallback_local`.
    pub fallback_local: i64,
}

/// Unconsumed completed remote `agent` job.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct RemoteAgentCompleted {
    /// Job id.
    pub job_id: String,
    /// Lease epoch of the stored result.
    pub lease_epoch: i64,
    /// Associated task id, if any.
    pub task_id: Option<i64>,
    /// Node name that ran it.
    pub node: String,
}

/// Maximum automatic re-dispatches per `(task, revision)` after a prior agent job ends
/// terminal non-running (`cancelled`, `dead_letter`, or `fallback_local`).
///
/// With the `30s / 60s / 120s` backoff ladder ([`terminal_job_backoff_ms`]), attempts 1..=3
/// schedule retries 1..=3 (up to 4 total deliveries for one revision); attempt 4 stops so a
/// permanently un-leasable queue stays plainly stalled instead of spinning.
/// Bounded below `MAX_AUTO_REMOTE_REVISIONS` (6) and further clamped by the runtime cap.
pub const MAX_TERMINAL_JOB_RETRIES: i32 = 3;

/// Grace/backoff in ms after a prior terminal non-running agent job finishes before it is
/// eligible for automatic re-dispatch (`30s / 60s / 120s`, matching `remote_redispatch`'s
/// retry ladder).
#[must_use]
pub const fn terminal_job_backoff_ms(attempts: i32) -> i64 {
    match attempts {
        i32::MIN..=1 => 30_000,
        2 => 60_000,
        _ => 120_000,
    }
}

/// Prior agent job state attached to a [`RemoteAgentRevision`] row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RevisionPriorJob {
    /// No prior agent job exists (first delivery of a `placement = 'remote'` revise task).
    None,
    /// Prior agent job completed (standard revision re-dispatch).
    Completed,
    /// Prior agent job ended non-running (`cancelled`, `dead_letter`, or `fallback_local`),
    /// eligible for bounded retry after its grace/backoff elapses.
    Terminal {
        /// The terminal non-running state (`Cancelled`, `DeadLetter`, or `FallbackLocal`).
        state: RemoteJobState,
        /// Terminal timestamp (`finished_at_ms`, falling back to `enqueued_at_ms`) in epoch ms.
        finished_at_ms: i64,
        /// Prior non-running attempts already recorded for this `(task, revision)`.
        attempts: i32,
        /// Database observation timestamp (`statement_timestamp()`) in epoch ms.
        observed_at_ms: i64,
    },
}

/// Result of checking whether a [`RevisionPriorJob`] may be automatically re-dispatched now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalRetryGate {
    /// Eligible to dispatch now (non-terminal branch, or grace/backoff elapsed under cap).
    Eligible,
    /// Still within the grace/backoff window after the prior terminal job ended.
    Cooling {
        /// Remaining milliseconds before retry becomes eligible (`>= 1`).
        remaining_ms: i64,
    },
    /// Durable per-`(task, revision)` retry cap reached; leave stalled for a person.
    Exhausted {
        /// Prior non-running attempts observed for this `(task, revision)`.
        attempts: i32,
        /// Effective retry cap that was exceeded (or `0` when disabled).
        cap: i32,
    },
}

impl RevisionPriorJob {
    /// Evaluate durable retry eligibility against `max_revisions` (clamped by
    /// [`MAX_TERMINAL_JOB_RETRIES`]).
    #[must_use]
    pub fn retry_gate(self, max_revisions: i32) -> TerminalRetryGate {
        let Self::Terminal {
            finished_at_ms,
            attempts,
            observed_at_ms,
            ..
        } = self
        else {
            return TerminalRetryGate::Eligible;
        };
        let cap = MAX_TERMINAL_JOB_RETRIES.min(max_revisions.max(0));
        if cap == 0 || attempts > cap {
            return TerminalRetryGate::Exhausted { attempts, cap };
        }
        let elapsed_ms = observed_at_ms.saturating_sub(finished_at_ms).max(0);
        let wait_ms = terminal_job_backoff_ms(attempts);
        if elapsed_ms < wait_ms {
            TerminalRetryGate::Cooling {
                remaining_ms: wait_ms.saturating_sub(elapsed_ms),
            }
        } else {
            TerminalRetryGate::Eligible
        }
    }
}

fn decode_prior_job(
    state: Option<&str>,
    finished_at_ms: Option<i64>,
    attempts: Option<i32>,
    observed_at_ms: Option<i64>,
) -> RevisionPriorJob {
    match (state, finished_at_ms, attempts, observed_at_ms) {
        (Some("completed"), _, _, _) => RevisionPriorJob::Completed,
        (Some("cancelled"), Some(finished_at_ms), Some(attempts), Some(observed_at_ms)) => {
            RevisionPriorJob::Terminal {
                state: RemoteJobState::Cancelled,
                finished_at_ms,
                attempts,
                observed_at_ms,
            }
        }
        (Some("dead_letter"), Some(finished_at_ms), Some(attempts), Some(observed_at_ms)) => {
            RevisionPriorJob::Terminal {
                state: RemoteJobState::DeadLetter,
                finished_at_ms,
                attempts,
                observed_at_ms,
            }
        }
        (Some("fallback_local"), Some(finished_at_ms), Some(attempts), Some(observed_at_ms)) => {
            RevisionPriorJob::Terminal {
                state: RemoteJobState::FallbackLocal,
                finished_at_ms,
                attempts,
                observed_at_ms,
            }
        }
        _ => RevisionPriorJob::None,
    }
}

/// Remote `revise` task eligible for automatic re-dispatch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteAgentRevision {
    /// Task id.
    pub task_id: i64,
    /// Mission id.
    pub mission_id: i64,
    /// Revision round count.
    pub revisions: i32,
    /// Last update timestamp in ms.
    pub updated_at_ms: i64,
    /// Prior job engine, if recorded.
    pub engine: Option<String>,
    /// Prior job model, if recorded.
    pub model: Option<String>,
    /// Prior job timeout in seconds, if recorded.
    pub timeout_s: Option<u64>,
    /// Prior agent job state and durable retry metadata.
    pub prior_job: RevisionPriorJob,
}

/// Stale open remote-agent alert ready to clear.
#[derive(Clone, Debug)]
pub struct DeadLetterAlert {
    /// Alert key.
    pub key: String,
    /// Alert kind.
    pub kind: String,
    /// Alert subject.
    pub subject: String,
    /// Fired evidence payload.
    pub evidence: Value,
}

/// Outcome of `spawn_task_remote_report_refused`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum RemoteReportRefusedOutcome {
    /// Bounced to `revise` with incremented revisions.
    Bounced {
        /// New task revision counter.
        revisions: i32,
    },
    /// Task is already terminal or missing.
    Terminal {
        /// Task state observed under lock.
        state: String,
    },
    /// Task is no longer `delivered` on `job_id`.
    NotCurrent {
        /// Task state observed under lock.
        state: String,
    },
    /// Job was attended; needs owner attention.
    Attended {
        /// Current task revision counter.
        revisions: i32,
    },
    /// Automatic revision cap reached.
    CapExhausted {
        /// Current task revision counter.
        revisions: i32,
    },
    /// Closure rule forbids moving to `revise`.
    CannotRevise {
        /// Current task revision counter.
        revisions: i32,
    },
}

/// Assigned task placed remotely awaiting its first delivery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemotePlacementTask {
    /// Task id.
    pub task_id: i64,
    /// Mission id.
    pub mission_id: i64,
    /// Revision round (`0`).
    pub revisions: i32,
    /// Last update timestamp in ms.
    pub updated_at_ms: i64,
    /// Engine override or preset engine label.
    pub engine: Option<String>,
    /// Model label override or preset model label.
    pub model_label: Option<String>,
    /// Model profile (`default` or `cheap`).
    pub model: String,
}

/// Stored node lifecycle state in `spawn_node_state.status`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeStatus {
    /// Enrolled by token; waiting for key registration.
    #[default]
    Pending,
    /// Key pinned and eligible for heartbeats and grants.
    Active,
    /// Permanently revoked.
    Revoked,
}

impl NodeStatus {
    /// Canonical lowercase wire/SQL representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Active => "active",
            Self::Revoked => "revoked",
        }
    }
}

/// Completion artifacts and exit metadata for a finished remote job.
#[derive(Clone, Debug, PartialEq)]
pub struct RemoteJobResult {
    /// Completion timestamp in epoch ms.
    pub finished_at_ms: i64,
    /// Remote process exit code, if any.
    pub exit_code: Option<i32>,
    /// Uploaded result metadata object.
    pub result: Value,
    /// SHA-256 hex digest of the result artifact.
    pub result_sha256: String,
    /// SHA-256 hex digest of the captured log artifact.
    pub log_sha256: String,
    /// Byte length of the captured remote log (`0..=33_554_432`).
    pub log_bytes: i64,
}

/// Closed lifecycle progress and stage-specific fields of a [`RemoteJob`].
#[derive(Clone, Debug, PartialEq)]
pub enum RemoteJobProgress {
    /// Waiting in the queue for a node lease.
    Queued {
        /// Queue deadline in epoch ms, if bounded.
        queue_deadline_ms: Option<i64>,
    },
    /// Actively leased to a node.
    Leased {
        /// Node holding the lease.
        node_id: String,
        /// Lease start timestamp in epoch ms.
        leased_at_ms: i64,
        /// Lease expiry timestamp in epoch ms.
        lease_expires_ms: i64,
    },
    /// Lease ended; awaiting late result upload within grace.
    ResultPending {
        /// Node holding the expired lease.
        node_id: String,
        /// Lease start timestamp in epoch ms.
        leased_at_ms: i64,
        /// Original lease expiry timestamp in epoch ms.
        lease_expires_ms: i64,
        /// Grace deadline timestamp in epoch ms.
        grace_until_ms: i64,
    },
    /// Completed on a node with verified result artifacts.
    Completed {
        /// Node that finished the run.
        node_id: String,
        /// Lease start timestamp in epoch ms, if recorded.
        leased_at_ms: Option<i64>,
        /// Uploaded completion details.
        completion: RemoteJobResult,
    },
    /// Routed to run locally on the primary host.
    FallbackLocal,
    /// Exhausted all attempts.
    DeadLetter,
    /// Cancelled after exhausting shadow attempts.
    Cancelled,
}

impl RemoteJobProgress {
    /// Projection back to the flat [`RemoteJobState`] tag.
    pub const fn state(&self) -> RemoteJobState {
        match self {
            Self::Queued { .. } => RemoteJobState::Queued,
            Self::Leased { .. } => RemoteJobState::Leased,
            Self::ResultPending { .. } => RemoteJobState::ResultPending,
            Self::Completed { .. } => RemoteJobState::Completed,
            Self::FallbackLocal => RemoteJobState::FallbackLocal,
            Self::DeadLetter => RemoteJobState::DeadLetter,
            Self::Cancelled => RemoteJobState::Cancelled,
        }
    }

    /// Active holder or finishing `node_id` for states that hold one.
    pub fn node_id(&self) -> Option<&str> {
        match self {
            Self::Leased { node_id, .. }
            | Self::ResultPending { node_id, .. }
            | Self::Completed { node_id, .. } => Some(node_id.as_str()),
            Self::Queued { .. } | Self::FallbackLocal | Self::DeadLetter | Self::Cancelled => None,
        }
    }

    /// Uploaded completion details when in [`RemoteJobProgress::Completed`].
    pub const fn completion(&self) -> Option<&RemoteJobResult> {
        match self {
            Self::Completed { completion, .. } => Some(completion),
            _ => None,
        }
    }
}

/// Durable checkpoint row stored in `spawn_remote_checkpoints`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCheckpointRow {
    /// Remote job id.
    pub job_id: String,
    /// Monotonic lease epoch.
    pub lease_epoch: i64,
    /// Monotonic turn sequence within `(job_id, lease_epoch)`.
    pub turn_seq: i64,
    /// Originating node id.
    pub node_id: String,
    /// Root `spawn-snapshot-v1` CAS digest.
    pub snapshot_digest: String,
    /// Verified root `spawn-tree-v1` CAS digest.
    pub tree_digest: String,
    /// Optional parent checkpoint snapshot digest.
    #[serde(default)]
    pub parent_snapshot_digest: Option<String>,
    /// Optional recovery context bundle CAS digest.
    #[serde(default)]
    pub context_bundle_digest: Option<String>,
    /// Optional redacted transcript tail CAS digest.
    #[serde(default)]
    pub transcript_tail_digest: Option<String>,
    /// Optional engine-native session id for same-host resume.
    #[serde(default)]
    pub native_session_id: Option<String>,
    /// Originating node event id.
    pub source_event_id: String,
    /// Idempotency key.
    pub idempotency_key: String,
    /// Checkpoint reason.
    pub reason: String,
    /// Optional progress summary.
    #[serde(default)]
    pub summary: Option<String>,
    /// Optional delta bytes transferred.
    #[serde(default)]
    pub delta_bytes: Option<i64>,
    /// Gateway Unix ms timestamp when committed.
    pub recorded_at_ms: i64,
}

/// A remote job as the ledger holds it.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(try_from = "RawRemoteJob")]
pub struct RemoteJob {
    /// Unique job identifier.
    pub job_id: String,
    /// Scheduling cell identifier.
    pub cell_id: String,
    /// Kind of work performed.
    pub kind: RemoteJobKind,
    /// Dispatch priority.
    pub priority: i32,
    /// Associated judging id, if any.
    pub judging_id: Option<String>,
    /// Associated mission id, if any.
    pub mission_id: Option<i64>,
    /// Associated task id, if any.
    pub task_id: Option<i64>,
    /// Job specification payload.
    pub spec: Value,
    /// Required node capabilities map.
    pub requires: Value,
    /// Resource cost map.
    pub cost: Value,
    /// Baseline Git commit OID, if needed.
    pub base_commit: Option<String>,
    /// Pinned operator node name for an attended agent job.
    pub attended_on: Option<String>,
    /// Excluded node ids.
    pub excluded_nodes: Vec<String>,
    /// Faulted node ids.
    pub fault_nodes: Vec<String>,
    /// Monotonic lease epoch.
    pub lease_epoch: i64,
    /// Execution attempts used so far.
    pub attempts: i32,
    /// Maximum attempts permitted.
    pub max_attempts: i32,
    /// Enqueue timestamp in epoch ms.
    pub enqueued_at_ms: i64,
    /// Closed lifecycle stage and stage-owned fields.
    pub progress: RemoteJobProgress,
}

impl RemoteJob {
    /// Current lifecycle state tag.
    pub const fn state(&self) -> RemoteJobState {
        self.progress.state()
    }
    /// Holder or finishing `node_id`.
    pub fn node_id(&self) -> Option<&str> {
        self.progress.node_id()
    }
    /// Completion artifacts when completed.
    pub const fn completion(&self) -> Option<&RemoteJobResult> {
        self.progress.completion()
    }
}

#[derive(Deserialize)]
struct RawRemoteJob {
    job_id: String,
    cell_id: String,
    kind: RemoteJobKind,
    state: RemoteJobState,
    priority: i32,
    judging_id: Option<String>,
    mission_id: Option<i64>,
    task_id: Option<i64>,
    spec: Value,
    requires: Value,
    cost: Value,
    base_commit: Option<String>,
    #[serde(default)]
    attended_on: Option<String>,
    excluded_nodes: Vec<String>,
    fault_nodes: Vec<String>,
    node_id: Option<String>,
    lease_epoch: i64,
    lease_expires_ms: Option<i64>,
    grace_until_ms: Option<i64>,
    attempts: i32,
    max_attempts: i32,
    enqueued_at_ms: i64,
    queue_deadline_ms: Option<i64>,
    leased_at_ms: Option<i64>,
    finished_at_ms: Option<i64>,
    exit_code: Option<i32>,
    result: Option<Value>,
    result_sha256: Option<String>,
    log_sha256: Option<String>,
    log_bytes: Option<i64>,
}

const MAX_REMOTE_LOG_BYTES: i64 = 33_554_432;

fn raw_has_completion(raw: &RawRemoteJob) -> bool {
    raw.finished_at_ms.is_some()
        || raw.exit_code.is_some()
        || raw.result.is_some()
        || raw.result_sha256.is_some()
        || raw.log_sha256.is_some()
        || raw.log_bytes.is_some()
}

fn require_field<T>(opt: Option<T>, field: &str, state: &str) -> Result<T, String> {
    opt.ok_or_else(|| format!("remote_job state {state} requires {field}"))
}

fn require_non_empty<'a>(
    opt: Option<&'a str>,
    field: &str,
    state: &str,
) -> Result<&'a str, String> {
    let val = opt.ok_or_else(|| format!("remote_job state {state} requires non-null {field}"))?;
    if val.is_empty() {
        return Err(format!(
            "remote_job state {state} requires non-empty {field}"
        ));
    }
    Ok(val)
}

fn forbid_timers(raw: &RawRemoteJob, state: &str) -> Result<(), String> {
    if raw.lease_expires_ms.is_some() {
        return Err(format!(
            "remote_job state {state} must not have lease_expires_ms"
        ));
    }
    if raw.grace_until_ms.is_some() {
        return Err(format!(
            "remote_job state {state} must not have grace_until_ms"
        ));
    }
    Ok(())
}

fn forbid_unexcluded_completion(raw: &RawRemoteJob, state: &str) -> Result<(), String> {
    if raw.excluded_nodes.is_empty() && raw_has_completion(raw) {
        return Err(format!(
            "remote_job state {state} without excluded_nodes must not have completion fields"
        ));
    }
    Ok(())
}

fn decode_remote_job_progress(raw: &mut RawRemoteJob) -> Result<RemoteJobProgress, String> {
    match raw.state {
        RemoteJobState::Queued => {
            if raw.node_id.is_some() {
                return Err("remote_job state queued must not have node_id".to_string());
            }
            forbid_timers(raw, "queued")?;
            forbid_unexcluded_completion(raw, "queued")?;
            Ok(RemoteJobProgress::Queued {
                queue_deadline_ms: raw.queue_deadline_ms,
            })
        }
        RemoteJobState::Leased => {
            if raw.grace_until_ms.is_some() {
                return Err("remote_job state leased must not have grace_until_ms".to_string());
            }
            forbid_unexcluded_completion(raw, "leased")?;
            Ok(RemoteJobProgress::Leased {
                node_id: require_non_empty(raw.node_id.as_deref(), "node_id", "leased")?.into(),
                leased_at_ms: require_field(raw.leased_at_ms, "leased_at_ms", "leased")?,
                lease_expires_ms: require_field(
                    raw.lease_expires_ms,
                    "lease_expires_ms",
                    "leased",
                )?,
            })
        }
        RemoteJobState::ResultPending => {
            forbid_unexcluded_completion(raw, "result_pending")?;
            Ok(RemoteJobProgress::ResultPending {
                node_id: require_non_empty(raw.node_id.as_deref(), "node_id", "result_pending")?
                    .into(),
                leased_at_ms: require_field(raw.leased_at_ms, "leased_at_ms", "result_pending")?,
                lease_expires_ms: require_field(
                    raw.lease_expires_ms,
                    "lease_expires_ms",
                    "result_pending",
                )?,
                grace_until_ms: require_field(
                    raw.grace_until_ms,
                    "grace_until_ms",
                    "result_pending",
                )?,
            })
        }
        RemoteJobState::Completed => decode_completed_progress(raw),
        RemoteJobState::FallbackLocal | RemoteJobState::DeadLetter => {
            let label = if raw.state == RemoteJobState::FallbackLocal {
                "fallback_local"
            } else {
                "dead_letter"
            };
            forbid_timers(raw, label)?;
            if raw.node_id.is_some() && raw.excluded_nodes.is_empty() {
                return Err(format!(
                    "remote_job state {label} with node_id requires non-empty excluded_nodes"
                ));
            }
            Ok(if raw.state == RemoteJobState::FallbackLocal {
                RemoteJobProgress::FallbackLocal
            } else {
                RemoteJobProgress::DeadLetter
            })
        }
        RemoteJobState::Cancelled => {
            if raw.node_id.is_some() {
                return Err("remote_job state cancelled must not have node_id".to_string());
            }
            forbid_timers(raw, "cancelled")?;
            Ok(RemoteJobProgress::Cancelled)
        }
    }
}

fn decode_completed_progress(raw: &mut RawRemoteJob) -> Result<RemoteJobProgress, String> {
    forbid_timers(raw, "completed")?;
    let node_id = require_non_empty(raw.node_id.as_deref(), "node_id", "completed")?.to_string();
    let finished_at_ms = require_field(raw.finished_at_ms, "finished_at_ms", "completed")?;
    let result = require_field(raw.result.take(), "result", "completed")?;
    if !result.is_object() {
        return Err("remote_job state completed requires result JSON object".to_string());
    }
    let result_sha256 =
        require_non_empty(raw.result_sha256.as_deref(), "result_sha256", "completed")?.to_string();
    let log_sha256 =
        require_non_empty(raw.log_sha256.as_deref(), "log_sha256", "completed")?.to_string();
    let log_bytes = require_field(raw.log_bytes, "log_bytes", "completed")?;
    if !(0..=MAX_REMOTE_LOG_BYTES).contains(&log_bytes) {
        return Err(format!(
            "remote_job state completed log_bytes {log_bytes} out of range 0..={MAX_REMOTE_LOG_BYTES}"
        ));
    }
    Ok(RemoteJobProgress::Completed {
        node_id,
        leased_at_ms: raw.leased_at_ms,
        completion: RemoteJobResult {
            finished_at_ms,
            exit_code: raw.exit_code,
            result,
            result_sha256,
            log_sha256,
            log_bytes,
        },
    })
}

impl TryFrom<RawRemoteJob> for RemoteJob {
    type Error = String;
    fn try_from(mut raw: RawRemoteJob) -> Result<Self, String> {
        if raw.attempts < 0 {
            return Err(format!(
                "remote_job attempts {} must be non-negative",
                raw.attempts
            ));
        }
        if raw.max_attempts < 1 {
            return Err(format!(
                "remote_job max_attempts {} must be at least 1",
                raw.max_attempts
            ));
        }
        if raw.lease_epoch < 0 {
            return Err(format!(
                "remote_job lease_epoch {} must be non-negative",
                raw.lease_epoch
            ));
        }
        if raw.node_id.as_deref() == Some("") {
            return Err("remote_job node_id must not be empty".to_string());
        }
        let progress = decode_remote_job_progress(&mut raw)?;
        Ok(Self {
            job_id: raw.job_id,
            cell_id: raw.cell_id,
            kind: raw.kind,
            priority: raw.priority,
            judging_id: raw.judging_id,
            mission_id: raw.mission_id,
            task_id: raw.task_id,
            spec: raw.spec,
            requires: raw.requires,
            cost: raw.cost,
            base_commit: raw.base_commit,
            attended_on: raw.attended_on,
            excluded_nodes: raw.excluded_nodes,
            fault_nodes: raw.fault_nodes,
            lease_epoch: raw.lease_epoch,
            attempts: raw.attempts,
            max_attempts: raw.max_attempts,
            enqueued_at_ms: raw.enqueued_at_ms,
            progress,
        })
    }
}

/// Role of a filesystem reported in `beat.disks`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeDiskRole {
    /// Filesystem mounted at `/`.
    Root,
    /// Writable local data filesystem.
    Data,
    /// Sized RAM-backed `tmpfs`/`ramfs` filesystem.
    Memory,
    /// Any other physical/boot mount.
    Other,
}

/// One mounted filesystem entry from `beat.disks`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeDisk {
    /// Absolute mount point path.
    pub mount_point: String,
    /// Filesystem type.
    pub fs_type: String,
    /// Placement role.
    pub role: NodeDiskRole,
    /// Whether the mount is read-only.
    #[serde(default)]
    pub read_only: bool,
    /// Total capacity in bytes.
    pub total_bytes: u64,
    /// Available space in bytes.
    pub avail_bytes: u64,
    /// Used percentage (`0..=100`).
    pub used_pct: u8,
}

/// Whether `node.lost` was recorded for the node's current outage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NodeOutage {
    /// No outage recorded.
    #[default]
    Clear,
    /// `node.lost` recorded; cleared by the next accepted beat.
    LostRecorded,
}

/// Checks derived from the node's last beat.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NodeBeatCheck {
    /// Whether the last beat's `spec_sha256` matches the ledger's.
    pub spec_matched: bool,
    /// Whether the last beat carried a root-disk misuse advisory.
    pub root_disk_misuse: bool,
}

/// A v1 node as the ledger holds it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NodeV1 {
    /// Unique node name.
    pub name: String,
    /// SHA-256 hex of its Ed25519 key; none before enrollment.
    pub node_id: Option<String>,
    /// Scheduling cell identifier.
    pub cell_id: String,
    /// Enrollment/lifecycle status.
    pub status: NodeStatus,
    /// Whether drained from new leases.
    pub drained: bool,
    /// Degraded by consecutive strikes.
    pub degraded: bool,
    /// Outage bookkeeping (`lost_recorded` column).
    pub outage: NodeOutage,
    /// Consecutive host-fault strikes.
    pub host_fault_strikes: i32,
    /// Node boot identifier.
    pub boot_id: Option<String>,
    /// Last monotonic heartbeat sequence.
    pub beat_seq: i64,
    /// Timestamp of last heartbeat in epoch ms.
    pub last_beat_ms: Option<i64>,
    /// SHA-256 hex digest of advertised spec.
    pub spec_sha256: Option<String>,
    /// Node capability spec JSON object.
    pub spec: Option<Value>,
    /// Warmly cached base commits.
    pub warm_bases: Vec<String>,
    /// Power/thermal telemetry, if reported.
    pub power: Option<Value>,
    /// Daemon build commit SHA from last beat.
    pub build_sha: Option<String>,
    /// Daemon version from last beat.
    pub node_version: Option<String>,
    /// 1-minute load average * 1000.
    pub load1_milli: Option<u64>,
    /// True host CPU busy utilization in tenths of a percent (`0..=1000`).
    pub cpu_pct_tenths: Option<u16>,
    /// Available memory in MiB.
    pub mem_available_mb: Option<u64>,
    /// Total memory in bytes.
    pub mem_total_bytes: Option<u64>,
    /// Available memory in bytes.
    pub mem_avail_bytes: Option<u64>,
    /// Free tmpfs budget in MiB.
    pub tmpfs_free_mb: Option<u64>,
    /// Total tmpfs budget in MiB.
    pub tmpfs_total_mb: Option<u64>,
    /// Available capacity pools map.
    pub capacities: Option<Value>,
    /// Last-beat checks (`spec_matched`, `root_disk_misuse`).
    pub beat_check: NodeBeatCheck,
    /// Last beat state, if present.
    pub beat_state: Option<String>,
    /// Sorted distinct reasons the node takes no new grant.
    pub unready_reasons: Vec<String>,
    /// Free scratch budget in MiB.
    pub scratch_free_mb: Option<u64>,
    /// Total scratch budget in MiB.
    pub scratch_total_mb: Option<u64>,
    /// Ephemeral RAM workspace budget in bytes.
    pub ephemeral_ram_budget_bytes: Option<u64>,
    /// Discovered filesystems from `beat.disks`.
    pub disks: Vec<NodeDisk>,
    /// Auto-upgrade progress from last beat.
    pub upgrade: Option<NodeUpgrade>,
    /// Optional per-node guardian status from `beat.guardian`.
    pub guardian: Option<Value>,
    /// Optional gate toolchain status from `beat.gate_toolchain`.
    pub gate_toolchain: Option<NodeGateToolchainBeat>,
    /// Zero-secret per-profile local CLI quota readings from `beat.local_quotas`.
    pub local_quotas: Vec<NodeLocalQuota>,
}

/// Projection of one `beat.local_quotas` entry (zero-secret numeric quota).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NodeLocalQuota {
    /// CLI engine (`"agy"` or `"codex"`).
    pub engine: String,
    /// Local profile slug.
    pub profile: String,
    /// Model family (`"gemini"|"claude_gpt"|"codex"`).
    pub family: String,
    /// Effective minimum remaining percentage (`0..=100`).
    pub remaining_pct: Option<u8>,
    /// Five-hour remaining percentage.
    pub five_hour_pct: Option<u8>,
    /// Weekly remaining percentage.
    pub weekly_pct: Option<u8>,
    /// Bucket disabled flag.
    pub disabled: bool,
    /// Earliest reset timestamp in Unix epoch ms.
    pub reset_at_ms: Option<i64>,
    /// Five-hour window reset timestamp in Unix epoch ms.
    pub five_hour_reset_at_ms: Option<i64>,
    /// Weekly window reset timestamp in Unix epoch ms.
    pub weekly_reset_at_ms: Option<i64>,
    /// Optional 16-hex cross-machine deduplication fingerprint.
    pub account_fp: Option<String>,
    /// Optional pre-masked short account label (no `@domain`).
    pub account_label: Option<String>,
    /// Probe timestamp in Unix epoch ms.
    pub probed_at_ms: i64,
}

impl NodeV1 {
    /// Whether this node's spec advertises gate sandbox capacity (`capacities_total.gate_sandbox > 0`).
    #[must_use]
    pub fn is_gate_capable(&self) -> bool {
        self.spec
            .as_ref()
            .and_then(|s| s.pointer("/capacities_total/gate_sandbox"))
            .and_then(Value::as_u64)
            .is_some_and(|n| n > 0)
    }
}

impl<'de> Deserialize<'de> for NodeV1 {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{DeserializeOwned, Error};
        fn req<T: DeserializeOwned, E: Error>(
            m: &mut serde_json::Map<String, Value>,
            k: &'static str,
        ) -> Result<T, E> {
            serde_json::from_value(m.remove(k).ok_or_else(|| E::missing_field(k))?)
                .map_err(E::custom)
        }
        fn def<T: DeserializeOwned + Default, E: Error>(
            m: &mut serde_json::Map<String, Value>,
            k: &str,
        ) -> Result<T, E> {
            m.remove(k).map_or_else(
                || Ok(T::default()),
                |v| serde_json::from_value(v).map_err(E::custom),
            )
        }
        let mut m = serde_json::Map::<String, Value>::deserialize(deserializer)?;
        let (status, node_id, host_fault_strikes): (NodeStatus, Option<String>, i32) = (
            req(&mut m, "status")?,
            def(&mut m, "node_id")?,
            req(&mut m, "host_fault_strikes")?,
        );
        if status == NodeStatus::Active && node_id.is_none() {
            return Err(Error::custom("active node missing node_id"));
        }
        if status == NodeStatus::Pending && node_id.is_some() {
            return Err(Error::custom("pending node must not hold node_id"));
        }
        if host_fault_strikes < 0 {
            return Err(Error::custom(format!(
                "node host_fault_strikes {host_fault_strikes} must be non-negative"
            )));
        }
        let outage = if req(&mut m, "lost_recorded")? {
            NodeOutage::LostRecorded
        } else {
            NodeOutage::Clear
        };
        let beat_check = NodeBeatCheck {
            spec_matched: def(&mut m, "spec_matched")?,
            root_disk_misuse: def(&mut m, "root_disk_misuse")?,
        };
        macro_rules! fields {
            (req: $($r:ident),*; def: $($d:ident),*) => {
                Ok(Self { status, node_id, host_fault_strikes, outage, beat_check, $($r: req(&mut m, stringify!($r))?,)* $($d: def(&mut m, stringify!($d))?,)* })
            };
        }
        fields!(
            req: name, cell_id, drained, degraded, beat_seq, warm_bases;
            def: boot_id, last_beat_ms, spec_sha256, spec, power, build_sha, node_version,
                 load1_milli, cpu_pct_tenths, mem_available_mb, mem_total_bytes, mem_avail_bytes, tmpfs_free_mb,
                 tmpfs_total_mb, capacities, beat_state, unready_reasons, scratch_free_mb,
                 scratch_total_mb, ephemeral_ram_budget_bytes, disks, upgrade, guardian,
                 gate_toolchain, local_quotas
        )
    }
}

macro_rules! beat_u18 {
    ($k:literal) => {
        concat!(
            "'",
            $k,
            "', case when jsonb_typeof(n.beat -> '",
            $k,
            "') = 'number' and (n.beat ->> '",
            $k,
            "') ~ '^[0-9]{1,18}$' then n.beat -> '",
            $k,
            "' end"
        )
    };
    ($out:literal, $path:literal) => {
        concat!(
            "'",
            $out,
            "', case when jsonb_typeof(n.beat #> '",
            $path,
            "') = 'number' and (n.beat #>> '",
            $path,
            "') ~ '^[0-9]{1,18}$' then n.beat #> '",
            $path,
            "' end"
        )
    };
}

const NODE_V1_BEAT_FIELDS: &str = concat!(
    "jsonb_build_object(
      'power', case when jsonb_typeof(n.beat -> 'power') = 'object' then n.beat -> 'power' end,
      'build_sha', case when jsonb_typeof(n.beat -> 'build_sha') = 'string' and n.beat ->> 'build_sha' ~ '^[0-9a-f]{7,64}$' then n.beat -> 'build_sha' end,
      'node_version', case when jsonb_typeof(n.beat -> 'node_version') = 'string' and n.beat ->> 'node_version' ~ '^[\x20-\x7e]{1,64}$' then n.beat -> 'node_version' end, ",
    beat_u18!("load1_milli"), ", ",
    "'cpu_pct_tenths', case when jsonb_typeof(n.beat -> 'cpu_pct_tenths') = 'number' and (n.beat ->> 'cpu_pct_tenths') ~ '^[0-9]{1,4}$' and (n.beat ->> 'cpu_pct_tenths')::int <= 1000 then n.beat -> 'cpu_pct_tenths' end, ",
    beat_u18!("mem_available_mb"), ", ", beat_u18!("mem_total_bytes"), ", ",
    beat_u18!("mem_avail_bytes"), ", ", beat_u18!("ephemeral_ram_budget_bytes"), ", ",
    beat_u18!("tmpfs_free_mb", "{tmpfs_budget_mb,free}"), ", ", beat_u18!("tmpfs_total_mb", "{tmpfs_budget_mb,total}"), ", ",
    "'capacities', case when jsonb_typeof(n.beat -> 'capacities') = 'object' then n.beat -> 'capacities' end) || jsonb_build_object(",
    beat_u18!("scratch_free_mb", "{scratch_budget_mb,free}"), ", ", beat_u18!("scratch_total_mb", "{scratch_budget_mb,total}"), ", ",
    "'disks', case when jsonb_typeof(n.beat -> 'disks') = 'array' then coalesce((
        select jsonb_agg(jsonb_build_object('mount_point', e.elem -> 'mount_point', 'fs_type', e.elem -> 'fs_type', 'role', e.elem -> 'role',
          'read_only', coalesce(jsonb_typeof(e.elem -> 'read_only') = 'boolean' and (e.elem ->> 'read_only') = 'true', false),
          'total_bytes', e.elem -> 'total_bytes', 'avail_bytes', e.elem -> 'avail_bytes', 'used_pct', e.elem -> 'used_pct') order by e.ord)
        from jsonb_array_elements(n.beat -> 'disks') with ordinality as e(elem, ord)
        where jsonb_typeof(e.elem) = 'object' and jsonb_typeof(e.elem -> 'mount_point') = 'string' and (e.elem ->> 'mount_point') ~ '^/' and length(e.elem ->> 'mount_point') <= 256
          and jsonb_typeof(e.elem -> 'fs_type') = 'string' and (e.elem ->> 'fs_type') ~ '^[A-Za-z0-9._-]{1,32}$'
          and jsonb_typeof(e.elem -> 'role') = 'string' and (e.elem ->> 'role') in ('root', 'data', 'memory', 'other')
          and case when jsonb_typeof(e.elem -> 'total_bytes') = 'number' and jsonb_typeof(e.elem -> 'avail_bytes') = 'number'
                        and (e.elem ->> 'total_bytes') ~ '^[0-9]{1,18}$' and (e.elem ->> 'avail_bytes') ~ '^[0-9]{1,18}$'
                   then (e.elem ->> 'avail_bytes')::bigint <= (e.elem ->> 'total_bytes')::bigint else false end
          and case when jsonb_typeof(e.elem -> 'used_pct') = 'number' and (e.elem ->> 'used_pct') ~ '^[0-9]{1,3}$'
                   then (e.elem ->> 'used_pct')::int <= 100 else false end), '[]'::jsonb) else '[]'::jsonb end,
      'spec_matched', coalesce(jsonb_typeof(n.beat) = 'object' and n.spec_sha256 is not distinct from (n.beat ->> 'spec_sha256'), false),
      'beat_state', case when jsonb_typeof(n.beat) = 'object' then case when jsonb_typeof(n.beat -> 'state') = 'string' and n.beat ->> 'state' ~ '^[a-z][a-z0-9_]{0,31}$' then n.beat -> 'state' else to_jsonb('unknown'::text) end end,
      'unready_reasons', case when jsonb_typeof(n.beat -> 'unready_reasons') = 'array' then coalesce((select jsonb_agg(r.reason order by r.reason) from (select distinct e.elem #>> '{}' as reason from jsonb_array_elements(n.beat -> 'unready_reasons') as e(elem) where jsonb_typeof(e.elem) = 'string' and (e.elem #>> '{}') ~ '^[a-z][a-z0-9_]{0,31}$') as r), '[]'::jsonb) else '[]'::jsonb end,
      'root_disk_misuse', coalesce(jsonb_typeof(n.beat -> 'root_disk_misuse') = 'object', false))
    || jsonb_build_object('upgrade', case when jsonb_typeof(n.beat -> 'upgrade') = 'object'
        and jsonb_typeof(n.beat -> 'upgrade' -> 'seq') = 'number' and (n.beat -> 'upgrade' ->> 'seq') ~ '^[0-9]{1,16}$'
        and ((n.beat -> 'upgrade' ->> 'seq')::numeric between 1 and 9007199254740991)
        and jsonb_typeof(n.beat -> 'upgrade' -> 'state') = 'string' and (n.beat -> 'upgrade' ->> 'state') in ('upgrading', 'rolled_back')
        and jsonb_typeof(n.beat -> 'upgrade' -> 'build_sha') = 'string' and (n.beat -> 'upgrade' ->> 'build_sha') ~ '^[0-9a-f]{7,64}$'
        and ((n.beat -> 'upgrade' ->> 'state') = 'upgrading' or (jsonb_typeof(n.beat -> 'upgrade' -> 'reason') = 'string' and (n.beat -> 'upgrade' ->> 'reason') in ('fetch_failed', 'verify_failed', 'crash_loop', 'no_beat')))
        and (n.beat -> 'upgrade' -> 'reason' is null or (jsonb_typeof(n.beat -> 'upgrade' -> 'reason') = 'string' and (n.beat -> 'upgrade' ->> 'reason') in ('fetch_failed', 'verify_failed', 'crash_loop', 'no_beat')))
      then jsonb_build_object('seq', (n.beat -> 'upgrade' ->> 'seq')::bigint, 'state', n.beat -> 'upgrade' -> 'state', 'build_sha', n.beat -> 'upgrade' -> 'build_sha',
        'reason', case when jsonb_typeof(n.beat -> 'upgrade' -> 'reason') = 'string' and (n.beat -> 'upgrade' ->> 'reason') in ('fetch_failed', 'verify_failed', 'crash_loop', 'no_beat') then n.beat -> 'upgrade' -> 'reason' end) end,
      'guardian', case when jsonb_typeof(n.beat -> 'guardian') = 'object' then n.beat -> 'guardian' end,
      'gate_toolchain', case when jsonb_typeof(n.beat -> 'gate_toolchain') = 'object'
        and jsonb_typeof(n.beat -> 'gate_toolchain' -> 'state') = 'string'
        and (n.beat -> 'gate_toolchain' ->> 'state') in ('ready', 'syncing', 'failed')
      then jsonb_build_object(
        'version', case when jsonb_typeof(n.beat -> 'gate_toolchain' -> 'version') = 'string' then n.beat -> 'gate_toolchain' -> 'version' end,
        'sha256', case when jsonb_typeof(n.beat -> 'gate_toolchain' -> 'sha256') = 'string' then n.beat -> 'gate_toolchain' -> 'sha256' end,
        'state', n.beat -> 'gate_toolchain' -> 'state',
        'seq', case when jsonb_typeof(n.beat -> 'gate_toolchain' -> 'seq') = 'number' and (n.beat -> 'gate_toolchain' ->> 'seq') ~ '^[0-9]{1,16}$' then (n.beat -> 'gate_toolchain' ->> 'seq')::bigint end,
        'probe_sha256', case when jsonb_typeof(n.beat -> 'gate_toolchain' -> 'probe_sha256') = 'string' then n.beat -> 'gate_toolchain' -> 'probe_sha256' end,
        'reason', case when jsonb_typeof(n.beat -> 'gate_toolchain' -> 'reason') = 'string' and (n.beat -> 'gate_toolchain' ->> 'reason') in ('download_failed', 'hash_mismatch', 'extract_failed', 'probe_failed', 'drift_detected') then n.beat -> 'gate_toolchain' -> 'reason' end,
        'attempts', coalesce(case when jsonb_typeof(n.beat -> 'gate_toolchain' -> 'attempts') = 'number' and (n.beat -> 'gate_toolchain' ->> 'attempts') ~ '^[0-9]{1,5}$' then (n.beat -> 'gate_toolchain' ->> 'attempts')::bigint end, 0)) end,
      'local_quotas', case when jsonb_typeof(n.beat -> 'local_quotas') = 'array' then coalesce((select jsonb_agg(jsonb_build_object(
        'engine', e.elem -> 'engine', 'profile', e.elem -> 'profile', 'family', e.elem -> 'family', 'probed_at_ms', e.elem -> 'probed_at_ms',
        'remaining_pct', case when (e.elem ->> 'remaining_pct') ~ '^[0-9]{1,3}$' and (e.elem ->> 'remaining_pct')::int <= 100 then e.elem -> 'remaining_pct' end,
        'five_hour_pct', case when (e.elem ->> 'five_hour_pct') ~ '^[0-9]{1,3}$' and (e.elem ->> 'five_hour_pct')::int <= 100 then e.elem -> 'five_hour_pct' end,
        'weekly_pct', case when (e.elem ->> 'weekly_pct') ~ '^[0-9]{1,3}$' and (e.elem ->> 'weekly_pct')::int <= 100 then e.elem -> 'weekly_pct' end,
        'disabled', coalesce((e.elem ->> 'disabled') = 'true', false), 'reset_at_ms', case when (e.elem ->> 'reset_at_ms') ~ '^[0-9]{1,18}$' then e.elem -> 'reset_at_ms' end,
        'five_hour_reset_at_ms', case when (e.elem ->> 'five_hour_reset_at_ms') ~ '^[0-9]{1,18}$' then e.elem -> 'five_hour_reset_at_ms' end,
        'weekly_reset_at_ms', case when (e.elem ->> 'weekly_reset_at_ms') ~ '^[0-9]{1,18}$' then e.elem -> 'weekly_reset_at_ms' end,
        'account_fp', case when (e.elem ->> 'account_fp') ~ '^[0-9a-f]{16}$' then e.elem -> 'account_fp' end,
        'account_label', case when (e.elem ->> 'account_label') ~ '^[A-Za-z0-9_.*-]{1,32}$' then e.elem -> 'account_label' end) order by e.ord)
        from jsonb_array_elements(n.beat -> 'local_quotas') with ordinality as e(elem, ord) where e.ord <= 8 and jsonb_typeof(e.elem) = 'object' and (e.elem ->> 'engine') in ('agy', 'codex') and (e.elem ->> 'profile') ~ '^[A-Za-z0-9_-]{1,64}$' and (e.elem ->> 'family') in ('gemini', 'claude_gpt', 'codex') and (e.elem ->> 'probed_at_ms') ~ '^[0-9]{1,18}$'), '[]'::jsonb) else '[]'::jsonb end)"
);

/// Arguments for `POST /node/v1/enroll`.
#[derive(Clone, Copy, Debug)]
pub struct NodeEnroll<'a> {
    /// SHA-256 digest of the enrollment token.
    pub token_sha256: &'a [u8; 32],
    /// 32-byte Ed25519 public key.
    pub pubkey: &'a [u8; 32],
    /// Node boot identifier.
    pub boot_id: &'a str,
    /// SHA-256 hex digest of `spec`.
    pub spec_sha256: &'a str,
    /// Node capability specification JSON payload.
    pub spec: &'a Value,
}

/// Gateway call answer and commit status.
#[derive(Clone, Debug, PartialEq)]
pub struct Committed<T> {
    /// Decoded SQL function response.
    pub answer: T,
    /// True if verification passed and the transaction committed.
    pub committed: bool,
}

/// Owner admin action on a v1 node (`spawn_node_admin`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeAction {
    /// Stop granting new remote jobs.
    Drain,
    /// Resume grants and clear degraded/strikes.
    Undrain,
    /// Fence all leases and permanently revoke the node.
    Revoke,
}

impl NodeAction {
    fn as_str(self) -> &'static str {
        match self {
            Self::Drain => "drain",
            Self::Undrain => "undrain",
            Self::Revoke => "revoke",
        }
    }
}

/// Read-only preflight verdict for a node result upload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultPreflight {
    /// Already completed with this exact result.
    Acked,
    /// Lease held; store and complete result.
    Accept,
    /// Already completed with a different result.
    Conflict,
    /// Lease not held by this node.
    Fenced,
}

impl ResultPreflight {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "acked" => Some(Self::Acked),
            "accept" => Some(Self::Accept),
            "conflict" => Some(Self::Conflict),
            "fenced" => Some(Self::Fenced),
            _ => None,
        }
    }
}

/// Destination state after judging a job fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FaultNext {
    /// Re-queued excluding the faulted node.
    Queued,
    /// Reassigned to run locally on primary.
    FallbackLocal,
    /// Moved to terminal dead-letter state.
    DeadLetter,
    /// Row stays completed.
    Keep,
}

impl FaultNext {
    fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::FallbackLocal => "fallback_local",
            Self::DeadLetter => "dead_letter",
            Self::Keep => "keep",
        }
    }
}

/// Positive strike count recorded by an applied [`FaultOutcome`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FaultStrike {
    strikes: i32,
}

impl FaultStrike {
    /// Consecutive strikes required to mark a node degraded.
    pub const DEGRADED_THRESHOLD: i32 = 3;
    /// Construct a validated strike count (`strikes >= 1`).
    pub const fn new(strikes: i32) -> Option<Self> {
        if strikes >= 1 {
            Some(Self { strikes })
        } else {
            None
        }
    }
    /// Positive strike count after this fault.
    pub const fn strikes(self) -> i32 {
        self.strikes
    }
    /// Whether this strike count crossed [`Self::DEGRADED_THRESHOLD`].
    pub const fn degraded(self) -> bool {
        self.strikes >= Self::DEGRADED_THRESHOLD
    }
}

/// Default silent-node threshold (ms).
pub const DEFAULT_NODE_LOST_MS: i64 = 30_000;
/// Default remote-job lease duration (ms).
pub const DEFAULT_NODE_LEASE_TTL_MS: i64 = 30_000;
/// Default `result_pending` grace window (ms).
pub const DEFAULT_NODE_GRACE_MS: i64 = 30_000;
/// Minimum allowed `lost_ms` bound (ms).
pub const MIN_NODE_LOST_MS: i64 = 10_000;
/// Minimum allowed `lease_ttl_ms` bound (ms).
pub const MIN_NODE_LEASE_TTL_MS: i64 = 15_000;
/// Minimum allowed `grace_ms` bound (ms).
pub const MIN_NODE_GRACE_MS: i64 = 5_000;
/// Maximum allowed bound for any node failover timer (ms).
pub const MAX_NODE_FAILOVER_MS: i64 = 300_000;

/// Fleet-wide failover timers read by beat and sweep SQL functions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeFailoverPolicy {
    /// Heartbeat silence window before `node.lost` (ms).
    pub lost_ms: i64,
    /// Remote-job lease duration (ms).
    pub lease_ttl_ms: i64,
    /// `result_pending` grace window (ms).
    pub grace_ms: i64,
    /// Epoch ms when last updated.
    #[serde(default)]
    pub updated_at_ms: i64,
}

impl Default for NodeFailoverPolicy {
    fn default() -> Self {
        Self {
            lost_ms: DEFAULT_NODE_LOST_MS,
            lease_ttl_ms: DEFAULT_NODE_LEASE_TTL_MS,
            grace_ms: DEFAULT_NODE_GRACE_MS,
            updated_at_ms: 0,
        }
    }
}

/// Node auto-upgrade phase reported in its latest beat.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeUpgradeState {
    /// Fetching, verifying, staging, or installing the release.
    Upgrading,
    /// Upgrade failed; back on the previous build.
    RolledBack,
}

/// Closed failure reason vocabulary for a rolled-back upgrade.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeUpgradeReason {
    /// Fetching release assets failed.
    FetchFailed,
    /// Checksum verification failed.
    VerifyFailed,
    /// New binary crashed repeatedly.
    CrashLoop,
    /// Upgrading node stopped beating within 120 s.
    NoBeat,
}

impl NodeUpgradeReason {
    /// Snake-case wire word.
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::FetchFailed => "fetch_failed",
            Self::VerifyFailed => "verify_failed",
            Self::CrashLoop => "crash_loop",
            Self::NoBeat => "no_beat",
        }
    }

    /// Human-readable description for fleet visibility.
    pub fn human(self) -> &'static str {
        match self {
            Self::FetchFailed => "fetch failed",
            Self::VerifyFailed => "verify failed",
            Self::CrashLoop => "crash loop",
            Self::NoBeat => "no beat within 120 s",
        }
    }
}

/// Strict projection of a beat's optional `upgrade` block.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeUpgrade {
    /// Monotonic release sequence.
    pub seq: u64,
    /// Current upgrade phase.
    pub state: NodeUpgradeState,
    /// Target release build SHA (7..=64 lowercase hex).
    pub build_sha: String,
    /// Closed failure reason (required for `rolled_back`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<NodeUpgradeReason>,
}

/// Gate toolchain lifecycle state reported in a node's latest beat.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeGateToolchainState {
    /// Target toolchain installed and passing probe checks.
    Ready,
    /// Downloading, verifying, or activating an offered toolchain.
    Syncing,
    /// Last sync or probe failed.
    Failed,
}

impl NodeGateToolchainState {
    /// Snake-case wire word.
    #[must_use]
    pub const fn as_wire(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Syncing => "syncing",
            Self::Failed => "failed",
        }
    }
}

/// Closed failure reason vocabulary for a node's gate toolchain beat.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeGateToolchainReason {
    /// Downloading the toolchain tarball failed.
    DownloadFailed,
    /// Checksum or byte size mismatched the offer.
    HashMismatch,
    /// Extracting or activating the tarball failed.
    ExtractFailed,
    /// Pre-activation or live probe failed.
    ProbeFailed,
    /// Installed toolchain drifted from the target digest.
    DriftDetected,
}

impl NodeGateToolchainReason {
    /// Snake-case wire word.
    #[must_use]
    pub const fn as_wire(self) -> &'static str {
        match self {
            Self::DownloadFailed => "download_failed",
            Self::HashMismatch => "hash_mismatch",
            Self::ExtractFailed => "extract_failed",
            Self::ProbeFailed => "probe_failed",
            Self::DriftDetected => "drift_detected",
        }
    }
}

/// Projection of a beat's optional `gate_toolchain` block.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeGateToolchainBeat {
    /// Installed or attempted toolchain version tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Installed tarball SHA-256 (64 lowercase hex).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Current toolchain lifecycle state.
    pub state: NodeGateToolchainState,
    /// Offered toolchain sequence number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    /// Latest probe digest (64 lowercase hex).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_sha256: Option<String>,
    /// Closed failure reason when failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<NodeGateToolchainReason>,
    /// Consecutive failed attempts reported by the node.
    #[serde(default)]
    pub attempts: u64,
}

/// Platform bundle asset entry in `spawn_node_gate_toolchain.assets`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeGateToolchainAsset {
    /// HTTP(S) download URL (`<= 512` bytes).
    pub url: String,
    /// Expected tarball SHA-256 (64 lowercase hex).
    pub sha256: String,
    /// Expected tarball size in bytes (`1..=4 GiB`).
    pub size: u64,
}

/// Per-node backoff/syncing tracking entry in `spawn_node_gate_toolchain.backoff`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeGateToolchainBackoff {
    /// Control-plane recorded failure count for this target.
    #[serde(default)]
    pub attempts: u64,
    /// Earliest Unix ms at which the next offer may be emitted.
    #[serde(default)]
    pub next_offer_ms: i64,
    /// Latest failure reason reported by the node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reason: Option<String>,
    /// Unix ms when the current in-flight sync began.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub syncing_since_ms: Option<i64>,
}

/// Active control-plane gate toolchain target row (`spawn_node_gate_toolchain`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeGateToolchain {
    /// Monotonic toolchain target sequence.
    pub seq: i64,
    /// Target toolchain version tag (`<= 64` tag chars).
    pub version: String,
    /// Canonical platform (`os/arch`) to bundle asset descriptor.
    pub assets: BTreeMap<String, NodeGateToolchainAsset>,
    /// Per-node backoff and sync progress map keyed by `node_id`.
    #[serde(default)]
    pub backoff: BTreeMap<String, NodeGateToolchainBackoff>,
    /// Epoch ms of last update.
    #[serde(default)]
    pub updated_at_ms: i64,
}

fn validate_gate_toolchain_inputs(
    version: &str,
    assets: &BTreeMap<String, NodeGateToolchainAsset>,
) -> Result<(), StoreError> {
    if !is_release_token(version) {
        return Err(StoreError::Backend(format!(
            "gate toolchain version {version:?} must match ^[A-Za-z0-9._-]{{1,64}}$"
        )));
    }
    if !(1..=16).contains(&assets.len()) {
        return Err(StoreError::Backend(
            "gate toolchain assets must contain 1..=16 platform entries".to_string(),
        ));
    }
    for (platform, asset) in assets {
        let mut parts = platform.split('/');
        let (Some(os), Some(arch), None) = (parts.next(), parts.next(), parts.next()) else {
            return Err(StoreError::Backend(format!(
                "gate toolchain platform {platform:?} must be `os/arch`"
            )));
        };
        if !is_release_token(os) || !is_release_token(arch) {
            return Err(StoreError::Backend(format!(
                "gate toolchain platform {platform:?} has an invalid os/arch token"
            )));
        }
        let host_ok = asset
            .url
            .strip_prefix("https://")
            .or_else(|| asset.url.strip_prefix("http://"))
            .and_then(|rest| rest.split(['/', '?', '#']).next())
            .is_some_and(|h| !h.is_empty());
        if !host_ok
            || asset.url.len() > 512
            || asset.url.bytes().any(|b| b <= b' ' || b == 0x7f)
            || asset.url.chars().any(char::is_whitespace)
        {
            return Err(StoreError::Backend(format!(
                "gate toolchain asset {platform} url is invalid"
            )));
        }
        if !is_lower_hex_range(&asset.sha256, 64..=64) {
            return Err(StoreError::Backend(format!(
                "gate toolchain asset {platform} sha256 must be 64 lowercase hex"
            )));
        }
        if !(1..=(4_u64 << 30)).contains(&asset.size) {
            return Err(StoreError::Backend(format!(
                "gate toolchain asset {platform} size must be in 1..=4 GiB"
            )));
        }
    }
    Ok(())
}

/// Active fleet release row (`spawn_node_release`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeRelease {
    /// Monotonic release sequence.
    pub seq: i64,
    /// Release tag (`^v?[A-Za-z0-9._-]{1,64}$`).
    pub tag: String,
    /// Release build SHA (7..=64 lowercase hex).
    pub build_sha: String,
    /// Platform key to `sha256:<64 hex>` asset digest.
    pub assets: BTreeMap<String, String>,
    /// Epoch ms of last update.
    #[serde(default)]
    pub updated_at_ms: i64,
}

impl NodeRelease {
    /// Every referenced asset digest (`sha256:<hex>`).
    pub fn asset_digests(&self) -> impl Iterator<Item = &str> {
        self.assets.values().map(String::as_str)
    }
}

fn is_release_token(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_lower_hex_range(s: &str, range: std::ops::RangeInclusive<usize>) -> bool {
    range.contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn validate_node_release_inputs(
    tag: &str,
    build_sha: &str,
    assets: &BTreeMap<String, String>,
) -> Result<(), StoreError> {
    if !is_release_token(tag.strip_prefix('v').unwrap_or(tag)) {
        return Err(StoreError::Backend(format!(
            "release tag {tag:?} must match ^v?[A-Za-z0-9._-]{{1,64}}$"
        )));
    }
    if !is_lower_hex_range(build_sha, 7..=64) {
        return Err(StoreError::Backend(
            "release build_sha must be 7..=64 lowercase hex".to_string(),
        ));
    }
    if !(1..=16).contains(&assets.len()) {
        return Err(StoreError::Backend(
            "release assets must contain 1..=16 platform entries".to_string(),
        ));
    }
    for (platform, digest) in assets {
        let mut parts = platform.split('/');
        let (Some(os), Some(arch), None) = (parts.next(), parts.next(), parts.next()) else {
            return Err(StoreError::Backend(format!(
                "release asset platform {platform:?} must be `os/arch`"
            )));
        };
        if !is_release_token(os) || !is_release_token(arch) {
            return Err(StoreError::Backend(format!(
                "release asset platform {platform:?} has an invalid os/arch token"
            )));
        }
        let Some(hex) = digest.strip_prefix("sha256:") else {
            return Err(StoreError::Backend(format!(
                "release asset {platform} digest must start with `sha256:`"
            )));
        };
        if !is_lower_hex_range(hex, 64..=64) {
            return Err(StoreError::Backend(format!(
                "release asset {platform} digest must be sha256:<64 lowercase hex>"
            )));
        }
    }
    Ok(())
}

/// Closed outcome of judging a completed remote job as a host fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultOutcome {
    /// Job was not completed at that lease epoch or already judged.
    NotApplied,
    /// Fault judging applied cleanly.
    Applied {
        /// Destination state.
        next: FaultNext,
        /// True when a prior node already faulted on the same job.
        poison: bool,
        /// Strike state recorded for this fault, if any.
        strike: Option<FaultStrike>,
    },
}

impl FaultOutcome {
    /// Destination state after an applied fault.
    pub const fn next(self) -> Option<FaultNext> {
        match self {
            Self::NotApplied => None,
            Self::Applied { next, .. } => Some(next),
        }
    }
    /// Strike state recorded for the faulted node, if any.
    pub const fn strike(self) -> Option<FaultStrike> {
        match self {
            Self::NotApplied => None,
            Self::Applied { strike, .. } => strike,
        }
    }
}

impl<'de> Deserialize<'de> for FaultOutcome {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{DeserializeOwned, Error};
        const ALLOWED: &[&str] = &["ok", "next", "poison", "strikes", "degraded"];
        fn opt<T: DeserializeOwned, E: Error>(
            m: &mut serde_json::Map<String, Value>,
            k: &str,
        ) -> Result<Option<T>, E> {
            m.remove(k)
                .map(|v| serde_json::from_value::<Option<T>>(v).map_err(E::custom))
                .transpose()
                .map(Option::flatten)
        }
        let mut m = serde_json::Map::<String, Value>::deserialize(deserializer)?;
        if let Some(unknown) = m.keys().find(|k| !ALLOWED.contains(&k.as_str())) {
            return Err(Error::unknown_field(unknown, ALLOWED));
        }
        let ok: bool =
            serde_json::from_value(m.remove("ok").ok_or_else(|| Error::missing_field("ok"))?)
                .map_err(Error::custom)?;
        let (next, poison, strikes, degraded) = (
            opt::<FaultNext, _>(&mut m, "next")?,
            opt::<bool, _>(&mut m, "poison")?,
            opt::<i32, _>(&mut m, "strikes")?,
            opt::<bool, _>(&mut m, "degraded")?,
        );
        if !ok {
            return if next.is_some() || poison.is_some() || strikes.is_some() || degraded.is_some()
            {
                Err(Error::custom(
                    "fault outcome ok=false must not carry next, poison, strikes, or degraded",
                ))
            } else {
                Ok(Self::NotApplied)
            };
        }
        let next = next.ok_or_else(|| Error::custom("fault outcome ok=true missing next"))?;
        let poison = poison.ok_or_else(|| Error::custom("fault outcome ok=true missing poison"))?;
        let degraded =
            degraded.ok_or_else(|| Error::custom("fault outcome ok=true missing degraded"))?;
        if poison {
            if next == FaultNext::Queued {
                return Err(Error::custom(
                    "poison fault outcome must not transition to queued",
                ));
            }
            if strikes.is_some() || degraded {
                return Err(Error::custom(
                    "poison fault outcome must not carry strikes or degraded",
                ));
            }
            return Ok(Self::Applied {
                next,
                poison: true,
                strike: None,
            });
        }
        let strike = match strikes {
            Some(count) => {
                let s = FaultStrike::new(count).ok_or_else(|| {
                    Error::custom(format!(
                        "applied fault outcome strikes {count} must be positive"
                    ))
                })?;
                if degraded != s.degraded() {
                    return Err(Error::custom(format!(
                        "fault outcome degraded={degraded} inconsistent with strikes={count}"
                    )));
                }
                Some(s)
            }
            None if degraded => {
                return Err(Error::custom(
                    "applied fault outcome without strikes must not report degraded=true",
                ));
            }
            None => None,
        };
        Ok(Self::Applied {
            next,
            poison: false,
            strike,
        })
    }
}

/// Summary counts from a node sweep pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct SweepOutcome {
    /// Leases transitioned to `result_pending`.
    pub waiting: i64,
    /// Expired leases fenced after grace.
    pub fenced: i64,
    /// Invalid queued jobs cancelled.
    #[serde(default)]
    pub cancelled: i64,
    /// Nodes marked `lost`.
    pub lost: i64,
    /// Active nodes deferred under restart grace.
    #[serde(default)]
    pub restart_grace: i64,
}

fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, StoreError> {
    serde_json::from_value(value).map_err(|error| StoreError::Backend(error.to_string()))
}

const HOME_REMOTE_AGENTS: &str = r"select coalesce(jsonb_agg(jsonb_build_object(
  'job_id', j.job_id, 'state', j.state, 'vouch', l.vouch,
  'as_of_ms', (extract(epoch from statement_timestamp()) * 1000)::bigint,
  'session_id', coalesce(nullif(mt.session_id, ''), j.spec ->> 'session_id'),
  'agent_id', coalesce(nullif(mt.agent_id, ''), j.spec ->> 'agent_id'),
  'node', n.name, 'node_id', j.node_id, 'engine', jsonb_extract_path_text(j.spec, 'inputs', 'engine'),
  'model', jsonb_extract_path_text(j.spec, 'inputs', 'model'), 'leased_at_ms', j.leased_at_ms,
  'enqueued_at_ms', j.enqueued_at_ms, 'lease_expires_ms', j.lease_expires_ms, 'queue_deadline_ms', j.queue_deadline_ms,
  'mission_id', j.mission_id, 'task_id', j.task_id, 'task_kind', mt.kind, 'task_state', mt.state,
  'task_brief', mt.brief, 'task_objective', mt.objective, 'mission_text', mm.text, 'mission_sources', mm.sources,
  'resident_name', mr.name) order by j.state, coalesce(j.leased_at_ms, j.enqueued_at_ms), j.job_id), '[]'::jsonb)
  from spawn_remote_jobs j
  left join spawn_agent_leases l on l.job_id = j.job_id
  left join spawn_node_state n on n.node_id = j.node_id
  left join mission_tasks mt on mt.id = j.task_id
  left join mission_missions mm on mm.id = j.mission_id
  left join mission_residents mr on mr.agent_id = coalesce(nullif(mt.agent_id, ''), nullif(j.spec ->> 'agent_id', ''))
 where j.kind = 'agent' and (j.state = 'leased' or exists (select 1 from spawn_remote_queue q where q.job_id = j.job_id and q.cancelled_reason is null))";

const HOME_TASK_JOBS: &str = r"select coalesce(jsonb_agg(jsonb_build_object(
  'task', r.task, 'kind', r.kind, 'job', r.job, 'state', r.job_state, 'attempts', r.attempts, 'max_attempts', r.max_attempts,
  'node', r.node, 'enqueued_at_ms', r.enqueued_at_ms, 'leased_at_ms', r.leased_at_ms, 'lease_expires_ms', r.lease_expires_ms,
  'grace_until_ms', r.grace_until_ms, 'queue_deadline_ms', r.queue_deadline_ms, 'finished_at_ms', r.finished_at_ms, 'timeout_ms', r.timeout_ms)
  order by r.task, r.kind), '[]'::jsonb) from (
  select k.id as task, 'agent' as kind, j.job_id as job, j.state as job_state, j.attempts, j.max_attempts, coalesce(n.name, j.node_id) as node,
         j.enqueued_at_ms, j.leased_at_ms, j.lease_expires_ms, j.grace_until_ms, j.queue_deadline_ms, j.finished_at_ms,
         case when jsonb_typeof(j.spec -> 'timeout_s') = 'number' then (j.spec ->> 'timeout_s')::bigint * 1000 end as timeout_ms
    from mission_tasks k cross join lateral (select spawn_task_remote_job(k.id) as job_id) c
    join spawn_remote_jobs j on j.job_id = c.job_id and j.kind = 'agent' left join spawn_node_state n on n.node_id = j.node_id
   where k.state not in ('landed', 'cancelled')
  union all
  select k.id, 'gate', g.job_id, g.state, g.attempts, g.max_attempts, coalesce(n.name, g.node_id),
         g.enqueued_at_ms, g.leased_at_ms, g.lease_expires_ms, g.grace_until_ms, g.queue_deadline_ms, g.finished_at_ms,
         case when jsonb_typeof(g.spec -> 'timeout_s') = 'number' then (g.spec ->> 'timeout_s')::bigint * 1000 end
    from mission_tasks k cross join lateral (select j.* from spawn_remote_jobs j where j.task_id = k.id and j.kind in ('gate', 'gate_shadow') order by j.enqueued_at_ms desc, j.job_id desc limit 1) g
    left join spawn_node_state n on n.node_id = g.node_id
   where k.state not in ('landed', 'cancelled')) r";
macro_rules! gw_methods {
    ($(
        $(#[$meta:meta])*
        pub fn $name:ident(&self $(, $arg:ident : $ty:ty)*) -> $ret:ty {
            $sql:expr $(, $($param:expr),* $(,)?)?
        }
    )*) => {
        $(
            $(#[$meta])*
            pub fn $name(
                &self,
                $($arg : $ty,)*
                commit: impl FnOnce(&$ret) -> bool,
            ) -> Result<Committed<$ret>, StoreError> {
                self.gateway_call($sql, &[$($($param),*)?], commit)
            }
        )*
    };
}

fn job_kind_str(kind: RemoteJobKind) -> &'static str {
    match kind {
        RemoteJobKind::Gate => "gate",
        RemoteJobKind::GateShadow => "gate_shadow",
        RemoteJobKind::Build => "build",
        RemoteJobKind::DeBatch => "de_batch",
        RemoteJobKind::Agent => "agent",
    }
}

impl PostgresStore {
    fn gateway_call<T: for<'a> postgres::types::FromSql<'a>>(
        &self,
        sql: &str,
        params: &crate::Params<'_>,
        commit: impl FnOnce(&T) -> bool,
    ) -> Result<Committed<T>, StoreError> {
        let mut client = self.lock();
        let mut tx = client.transaction().map_err(|e| backend(&e))?;
        let answer: T = tx.query_one(sql, params).map_err(|e| backend(&e))?.get(0);
        let committed = commit(&answer);
        if committed {
            tx.commit()
        } else {
            tx.rollback()
        }
        .map_err(|e| backend(&e))?;
        Ok(Committed { answer, committed })
    }

    fn query_decode_backend<T: serde::de::DeserializeOwned>(
        &self,
        sql: &str,
        params: &crate::Params<'_>,
    ) -> Result<T, StoreError> {
        decode(self.query_json(sql, params)?)
    }

    fn query_opt_decode_backend<T: serde::de::DeserializeOwned>(
        &self,
        sql: &str,
        params: &crate::Params<'_>,
    ) -> Result<Option<T>, StoreError> {
        self.query_opt_json(sql, params)?.map(decode).transpose()
    }

    gw_methods! {
        /// `POST /node/v1/enroll` (`spawn_node_gw_enroll`).
        pub fn node_gw_enroll(&self, enroll: &NodeEnroll<'_>) -> Value {
            "select spawn_node_gw_enroll($1, $2, $3, $4, $5)", &enroll.token_sha256.as_slice(), &enroll.pubkey.as_slice(), &enroll.boot_id, &enroll.spec_sha256, enroll.spec
        }
        /// `POST /node/v1/heartbeat` (`spawn_node_gw_beat`).
        pub fn node_gw_beat(&self, node_id: &str, boot_id: &str, seq: i64, beat: &Value) -> Value {
            "select spawn_node_gw_beat($1, $2, $3, $4)", &node_id, &boot_id, &seq, beat
        }
        /// `POST /node/v1/spec` (`spawn_node_gw_spec`).
        pub fn node_gw_spec(&self, node_id: &str, boot_id: &str, spec_sha256: &str, spec: &Value) -> Value {
            "select spawn_node_gw_spec($1, $2, $3, $4)", &node_id, &boot_id, &spec_sha256, spec
        }
        /// `POST /node/v1/jobs/<job_id>/result` (`spawn_node_gw_result`).
        pub fn node_gw_result(&self, node_id: &str, job_id: &str, lease_epoch: i64, result: &Value) -> bool {
            "select spawn_node_gw_result($1, $2, $3, $4)", &node_id, &job_id, &lease_epoch, result
        }
        /// `POST /node/v1/agent-events` (`spawn_node_gw_agent_events`).
        pub fn node_gw_agent_events(&self, node_id: &str, boot_id: &str, terminal: &str, payload: &Value) -> Value {
            "select spawn_node_gw_agent_events($1, $2, $3, $4)", &node_id, &boot_id, &terminal, payload
        }
        /// `POST /node/v1/usage` (`spawn_node_gw_usage`).
        pub fn node_gw_usage(&self, node_id: &str, boot_id: &str, rows: &Value, prices: &Value) -> Value {
            "select spawn_node_gw_usage($1, $2, $3, $4)", &node_id, &boot_id, rows, prices
        }
        /// CAS sync authorization (`spawn_node_gw_cas_auth`).
        pub fn node_gw_cas_auth(&self, node_id: &str, boot_id: &str, job_id: &str, lease_epoch: i64, write: bool) -> Value {
            "select spawn_node_gw_cas_auth($1, $2, $3, $4, $5)", &node_id, &boot_id, &job_id, &lease_epoch, &write
        }
        /// `POST /node/v1/jobs/<job_id>/checkpoint` (`spawn_node_gw_checkpoint`).
        pub fn node_gw_checkpoint(&self, node_id: &str, boot_id: &str, job_id: &str, lease_epoch: i64, checkpoint: &Value) -> Value {
            "select spawn_node_gw_checkpoint($1, $2, $3, $4, $5)", &node_id, &boot_id, &job_id, &lease_epoch, checkpoint
        }
        /// `POST /node/v1/raw-sessions/segments` (`spawn_node_gw_raw_session_segment`).
        pub fn node_gw_raw_session_segment(&self, node_id: &str, boot_id: &str, meta: &Value) -> Value {
            "select spawn_node_gw_raw_session_segment($1, $2, $3)", &node_id, &boot_id, meta
        }
    }

    pg_methods! {
        /// Store a one-time node enrollment token digest and return its expiry.
        pub fn node_enroll_token(&self, name: &str, cell_id: Option<&str>, token_sha256: &[u8; 32], ttl_ms: i64) -> Result<i64, StoreError> {
            query_scalar("select spawn_node_enroll_token($1, $2, $3, $4)", &name, &cell_id, &token_sha256.as_slice(), &ttl_ms)
        }
        /// Drain, undrain, or revoke a v1 node.
        pub fn node_admin(&self, name: &str, action: NodeAction) -> Result<bool, StoreError> {
            query_scalar("select spawn_node_admin($1, $2)", &name, &action.as_str())
        }
        /// Level-triggered sweep of expired leases and silent nodes.
        pub fn node_sweep(&self) -> Result<SweepOutcome, StoreError> { query_decode_backend("select spawn_node_sweep()") }
        /// Controlled auto-recovery of degraded nodes (`spawn_node_auto_undegrade`).
        pub fn node_auto_undegrade(&self, cooldown_ms: i64) -> Result<Value, StoreError> {
            query_json("select spawn_node_auto_undegrade($1)", &cooldown_ms)
        }
        /// Repair signals for bounded auto-resume of an abort-streak-halted mission.
        pub fn mission_auto_resume_signals(&self, mission_id: i64, halt_at_ms: i64) -> Result<Value, StoreError> {
            query_json("select spawn_mission_auto_resume_signals($1, $2)", &mission_id, &halt_at_ms)
        }
        /// Active node failover policy row (`id = 1`), falling back to 30s defaults.
        pub fn node_failover_policy(&self) -> Result<NodeFailoverPolicy, StoreError> {
            query_decode_backend(
                "select coalesce((select jsonb_build_object('lost_ms', lost_ms, 'lease_ttl_ms', lease_ttl_ms, 'grace_ms', grace_ms, 'updated_at_ms', updated_at_ms) from spawn_node_failover_policy where id = 1), jsonb_build_object('lost_ms', 30000, 'lease_ttl_ms', 30000, 'grace_ms', 30000, 'updated_at_ms', 0))"
            )
        }
        /// Active node release row (`id = 1`), or `None`.
        pub fn node_release(&self) -> Result<Option<NodeRelease>, StoreError> {
            query_opt_decode_backend("select jsonb_build_object('seq', seq, 'tag', tag, 'build_sha', build_sha, 'assets', assets, 'updated_at_ms', updated_at_ms) from spawn_node_release where id = 1")
        }
        /// Active control-plane gate toolchain target row (`id = 1`), or `None`.
        pub fn get_node_gate_toolchain(&self) -> Result<Option<NodeGateToolchain>, StoreError> {
            query_opt_decode_backend("select jsonb_build_object('seq', seq, 'version', version, 'assets', assets, 'backoff', backoff, 'updated_at_ms', updated_at_ms) from spawn_node_gate_toolchain where id = 1")
        }
        /// Take back a queued remote job to run locally (`FALLBACK_LOCAL`).
        pub fn remote_job_take_local(&self, job_id: &str, lease_epoch: i64) -> Result<bool, StoreError> {
            query_scalar("select spawn_remote_job_take_local($1, $2)", &job_id, &lease_epoch)
        }
        /// Completed unjudged remote agent jobs, oldest first.
        pub fn remote_agent_jobs_completed(&self) -> Result<Vec<RemoteAgentCompleted>, StoreError> {
            query_decode_backend(
                "select coalesce(jsonb_agg(jsonb_build_object('job_id', j.job_id, 'lease_epoch', j.lease_epoch, 'task_id', j.task_id, 'node', coalesce(n.name, j.node_id)) order by j.finished_at_ms, j.job_id), '[]'::jsonb) \
                 from spawn_remote_jobs j left join spawn_node_state n on n.node_id = j.node_id \
                 where j.kind = 'agent' and j.state = 'completed' and j.result ->> 'lease_epoch' = j.lease_epoch::text"
            )
        }
        /// Auto-bounce an unattended `delivered` remote task whose report was refused.
        pub fn task_remote_report_refused(&self, task: i64, job_id: &str, reason: &str, max_revisions: i32, quality: bool, refusal_kind: &str) -> Result<RemoteReportRefusedOutcome, StoreError> {
            query_decode_backend("select spawn_task_remote_report_refused($1, $2, $3, $4, $5, $6)", &task, &job_id, &crate::missions::masked(reason), &max_revisions, &quality, &refusal_kind)
        }
        /// Whether `mission_id` is still open/active and neither paused nor halted.
        pub fn mission_remote_dispatch_open(&self, mission_id: i64) -> Result<bool, StoreError> {
            query_scalar("select exists(select 1 from mission_missions m where m.id = $1 and m.state in ('open', 'active') and m.pause_event is null and m.halted is null)", &mission_id)
        }
        /// Task facts for remote delivery and collection, or `None`.
        pub fn task_remote_facts(&self, task: i64) -> Result<Option<Value>, StoreError> {
            query_scalar(
                "select (select jsonb_build_object('id', k.id, 'mission_id', k.mission_id, 'state', k.state, 'revisions', k.revisions, 'review_note', k.review_note, 'brief', k.brief, 'agent_id', k.agent_id, 'session_id', k.session_id, 'source', m.sources ->> 0, 'node_labels', to_jsonb(m.node_labels), 'placement', coalesce(k.placement, m.objectives ->> 'placement', 'local'), 'remote_job', spawn_task_remote_job(k.id), 'contracted', exists (select 1 from coord_contracts c where c.task = k.id), 'draft_only', case when k.state = 'revise' then exists (select 1 from spawn_events e where e.session_id = 'session_control' and e.event_name = 'control.recorded' and e.kind #>> '{detail,record,type}' = 'task.reviewed' and e.kind #>> '{detail,record,id}' = k.id::text and e.kind #>> '{detail,record,quality}' = 'false' and coalesce(e.kind #>> '{detail,record,refusal_kind}', 'draft_only') = 'draft_only' and e.kind #>> '{detail,record,revision}' = (k.revisions - 1)::text) else false end) from mission_tasks k join mission_missions m on m.id = k.mission_id where k.id = $1)",
                &task
            )
        }
        /// Bounded accepted prose reports from the same unattended resident and placement.
        pub fn resident_remote_reports(&self, task: i64, agent: &str, labels: &[String]) -> Result<Option<Value>, StoreError> {
            query_scalar(
                "select jsonb_agg(row_to_json(r) order by r.id desc) from (select p.id, left(p.report, 2048) as summary from mission_tasks k join mission_tasks p on p.mission_id = k.mission_id and p.agent_id = k.agent_id join spawn_remote_jobs j on j.job_id = spawn_task_remote_job(p.id) where k.id = $1 and k.kind = 'resident' and k.agent_id = $2 and p.id < k.id and p.report_contract is null and p.report is not null and p.state in ('accepted', 'landed') and j.state = 'completed' and j.attended_on is null and j.required_labels = $3 order by p.id desc limit 1) r",
                &task, &agent, &labels
            )
        }
        /// Active nodes in `cell`/`pool`/`labels` with capability version support.
        pub fn native_resume_nodes(&self, cell: &str, pool: &str, labels: &[String], capability: &str, version: &str) -> Result<Value, StoreError> {
            query_json(
                "select coalesce(jsonb_agg(jsonb_build_object('node_id', n.node_id, 'capable', coalesce(n.spec -> 'versions' ->> $4, '') = $5) order by n.name), '[]'::jsonb) from spawn_node_state n where n.node_id is not null and n.status = 'active' and not n.lost_recorded and coalesce(n.cell_id, 'c0') = $1 and coalesce((n.spec -> 'capacities_total' ->> $2)::bigint, 0) > 0 and coalesce(n.spec #>> '{versions,agent-runtime}', '') = '2' and coalesce(n.spec #>> '{versions,agent-jail}', '') <> '' and coalesce(n.spec -> 'labels', '[]'::jsonb) ? 'sandbox:namespace' and (cardinality($3::text[]) = 0 or (jsonb_typeof(n.spec -> 'labels') = 'array' and (n.spec -> 'labels') ?& $3::text[]))",
                &cell, &pool, &labels, &capability, &version
            )
        }
        /// Resident agent's latest completed unattended remote job in `task`'s mission.
        pub fn resident_native_job(&self, task: i64, agent: &str) -> Result<Option<Value>, StoreError> {
            query_scalar(
                "select (select jsonb_build_object('node_id', j.node_id, 'inputs', j.spec -> 'inputs', 'result', j.result) from mission_tasks k join mission_tasks p on p.mission_id = k.mission_id and p.agent_id = k.agent_id join spawn_remote_jobs j on j.task_id = p.id where k.id = $1 and k.kind = 'resident' and k.agent_id = $2 and p.id < k.id and j.kind = 'agent' and j.state = 'completed' and j.attended_on is null and j.result is not null order by j.finished_at_ms desc nulls last, j.job_id desc limit 1)",
                &task, &agent
            )
        }
        /// Mark a task's remote return publication reservation uncertain before pushing.
        pub fn remote_return_uncertain(&self, task: i64, job_id: &str, lease_epoch: i64, writer: &ReturnWriter) -> Result<bool, StoreError> {
            query_scalar("select spawn_task_remote_return_uncertain($1, $2, $3, $4)", &task, &job_id, &lease_epoch, &writer.fence)
        }
        /// Settle and release a task's remote return publication reservation.
        pub fn remote_return_settled(&self, task: i64, job_id: &str, lease_epoch: i64, writer: &ReturnWriter) -> Result<bool, StoreError> {
            query_scalar("select spawn_task_remote_return_settled($1, $2, $3, $4)", &task, &job_id, &lease_epoch, &writer.fence)
        }
        /// Release a task's `publishing` return reservation.
        pub fn remote_return_release(&self, task: i64, job_id: &str, lease_epoch: i64, writer: &ReturnWriter) -> Result<bool, StoreError> {
            query_scalar("select spawn_task_remote_return_release($1, $2, $3, $4)", &task, &job_id, &lease_epoch, &writer.fence)
        }
        /// Active remote agent jobs for Home and Fleet views.
        pub fn home_remote_agents(&self) -> Result<Value, StoreError> { query_json(HOME_REMOTE_AGENTS) }
        /// Open tasks' canonical remote agent and latest gate jobs.
        pub fn home_task_jobs(&self) -> Result<Value, StoreError> { query_json(HOME_TASK_JOBS) }
        /// One remote job by id, or `None`.
        pub fn remote_job(&self, job_id: &str) -> Result<Option<RemoteJob>, StoreError> {
            query_opt_decode_backend("select to_jsonb(j) from spawn_remote_jobs j where j.job_id = $1", &job_id)
        }
        /// Atomically fence `old_job_id`, load its checkpoint, and enqueue `new_job_id`.
        pub fn remote_job_recover(&self, old_job_id: &str, new_job_id: &str, target_node_id: Option<&str>, recovery_spec: &Value) -> Result<Value, StoreError> {
            query_json("select spawn_remote_job_recover($1, $2, $3, $4)", &old_job_id, &new_job_id, &target_node_id, recovery_spec)
        }
        /// Canonical recovery successor of `old_job_id`, if already inserted.
        pub fn remote_job_recovery_successor(&self, old_job_id: &str) -> Result<Option<RemoteJob>, StoreError> {
            query_opt_decode_backend("select to_jsonb(j) from spawn_remote_jobs j where (j.spec ->> 'recovered_from_job_id') = $1 limit 1", &old_job_id)
        }
    }

    /// Preflight check for a node result upload (`spawn_node_gw_result_preflight`).
    pub fn node_gw_result_preflight(
        &self,
        node_id: &str,
        job_id: &str,
        lease_epoch: i64,
        result_sha256: &str,
    ) -> Result<ResultPreflight, StoreError> {
        let answer: String = self.query_scalar(
            "select spawn_node_gw_result_preflight($1, $2, $3, $4)",
            &[&node_id, &job_id, &lease_epoch, &result_sha256],
        )?;
        ResultPreflight::parse(&answer)
            .ok_or_else(|| StoreError::Corrupt(format!("result preflight {answer:?}")))
    }

    /// Closed admission blockers for overdue zero-attempt queued agent jobs.
    pub fn queue_admission_blockers(&self) -> Result<Vec<Value>, StoreError> {
        let value = self.query_json("select spawn_remote_queue_blockers()", &[])?;
        Ok(value.as_array().cloned().unwrap_or_default())
    }

    /// Tune the fleet-wide node failover policy after local bounds validation.
    pub fn set_node_failover_policy(
        &self,
        lost_ms: i64,
        lease_ttl_ms: i64,
        grace_ms: i64,
    ) -> Result<NodeFailoverPolicy, StoreError> {
        match spawn_lease_fence_validate_failover_policy(lost_ms, lease_ttl_ms, grace_ms) {
            SpawnLeaseFenceFailoverPolicyStatus::Valid => {}
            SpawnLeaseFenceFailoverPolicyStatus::InvalidLostMs => {
                return Err(StoreError::Backend(format!(
                    "lost_ms ({lost_ms}) must be within {MIN_NODE_LOST_MS}..={MAX_NODE_FAILOVER_MS}"
                )));
            }
            SpawnLeaseFenceFailoverPolicyStatus::InvalidLeaseTtlMs => {
                return Err(StoreError::Backend(format!(
                    "lease_ttl_ms ({lease_ttl_ms}) must be within {MIN_NODE_LEASE_TTL_MS}..={MAX_NODE_FAILOVER_MS}"
                )));
            }
            SpawnLeaseFenceFailoverPolicyStatus::InvalidGraceMs => {
                return Err(StoreError::Backend(format!(
                    "grace_ms ({grace_ms}) must be within {MIN_NODE_GRACE_MS}..={MAX_NODE_FAILOVER_MS}"
                )));
            }
        }
        self.query_decode_backend(
            "select spawn_node_set_failover_policy($1, $2, $3)",
            &[&lost_ms, &lease_ttl_ms, &grace_ms],
        )
    }

    /// Publish or replace the active node release.
    pub fn set_node_release(
        &self,
        tag: &str,
        build_sha: &str,
        assets: &BTreeMap<String, String>,
    ) -> Result<NodeRelease, StoreError> {
        validate_node_release_inputs(tag, build_sha, assets)?;
        let assets_json =
            serde_json::to_value(assets).map_err(|e| StoreError::Backend(e.to_string()))?;
        self.query_decode_backend(
            "select spawn_node_set_release($1, $2, $3)",
            &[&tag, &build_sha, &assets_json],
        )
    }

    /// Clear the active node release, returning its cleared sequence if any.
    pub fn clear_node_release(&self) -> Result<Option<i64>, StoreError> {
        Ok(self
            .query_json("select spawn_node_clear_release()", &[])?
            .get("seq")
            .and_then(Value::as_i64))
    }

    /// Arm or replace the active control-plane gate toolchain target.
    pub fn set_node_gate_toolchain(
        &self,
        version: &str,
        assets: &BTreeMap<String, NodeGateToolchainAsset>,
    ) -> Result<NodeGateToolchain, StoreError> {
        validate_gate_toolchain_inputs(version, assets)?;
        let assets_json =
            serde_json::to_value(assets).map_err(|e| StoreError::Backend(e.to_string()))?;
        self.query_decode_backend(
            "select spawn_node_set_gate_toolchain($1, $2)",
            &[&version, &assets_json],
        )
    }

    /// Disarm the active control-plane gate toolchain target, returning its cleared sequence if any.
    pub fn clear_node_gate_toolchain(&self) -> Result<Option<i64>, StoreError> {
        Ok(self
            .query_json("select spawn_node_clear_gate_toolchain()", &[])?
            .get("seq")
            .and_then(Value::as_i64))
    }

    /// Queue a remote job and return its id.
    pub fn remote_job_enqueue(&self, job: &RemoteJobSpec) -> Result<String, StoreError> {
        let job = serde_json::to_value(job).map_err(|e| StoreError::Backend(e.to_string()))?;
        self.query_scalar("select spawn_remote_job_enqueue($1)", &[&job])
    }

    /// Judge a completed remote job as a node fault.
    pub fn remote_job_fault(
        &self,
        job_id: &str,
        lease_epoch: i64,
        evidence: &str,
        strike: bool,
        next: FaultNext,
    ) -> Result<FaultOutcome, StoreError> {
        let outcome = self.query_json(
            "select spawn_remote_job_fault($1, $2, $3, $4, $5)",
            &[&job_id, &lease_epoch, &evidence, &strike, &next.as_str()],
        )?;
        refuse_reserved(&outcome, job_id)?;
        decode(outcome)
    }

    /// Judge a completed remote job valid.
    pub fn remote_job_valid(&self, job_id: &str, lease_epoch: i64) -> Result<bool, StoreError> {
        let outcome = self.query_json(
            "select spawn_remote_job_valid($1, $2)",
            &[&job_id, &lease_epoch],
        )?;
        refuse_reserved(&outcome, job_id)?;
        Ok(outcome.get("ok").and_then(Value::as_bool).unwrap_or(false))
    }

    /// Deliver `task` to a remote agent fenced on full [`RemoteDeliveryFence`].
    pub fn task_delivered_remote_as_built(
        &self,
        task: i64,
        fence: &DeliveryFence<'_>,
        job: &RemoteJobSpec,
        built: &RemoteDeliveryFence<'_>,
    ) -> Result<bool, StoreError> {
        let job = serde_json::to_value(job).map_err(|e| StoreError::Backend(e.to_string()))?;
        self.query_scalar(
            "select spawn_task_delivered_remote($1, $2, $3, $4, $5, $6, $7, $8, $9)",
            &[
                &task,
                &fence.revisions,
                &fence.agent_id,
                &fence.session_id,
                &job,
                &built.returned_gen,
                &built.contract_digest,
                &built.handoff_seq,
                &built.auto,
            ],
        )
    }

    /// Dead-lettered agent jobs whose delivered task still waits on them (`(job_id, task)`).
    pub fn remote_agent_jobs_dead_waiting(&self) -> Result<Vec<(String, i64)>, StoreError> {
        self.query_map(
            "select j.job_id, k.id from spawn_remote_jobs j join mission_tasks k on k.id = j.task_id \
             where j.kind = 'agent' and j.state = 'dead_letter' and k.state = 'delivered' \
               and spawn_task_remote_job(k.id) = j.job_id order by j.job_id",
            &[],
            |row| (row.get(0), row.get(1)),
        )
    }

    /// Open remote-agent alerts no longer describing a live wait.
    pub fn stale_dead_letter_alerts(&self) -> Result<Vec<DeadLetterAlert>, StoreError> {
        self.query_map(
            "with blockers as materialized (select value as b from jsonb_array_elements(spawn_remote_queue_blockers())) \
             select a.key, a.kind, a.subject, a.evidence from spawn_alerts a \
             cross join lateral (select coalesce(nullif(a.evidence ->> 'job_id', ''), substring(a.key from '^remote_queue_blocked:([^:]+):')) as qjob) q where a.state = 'open' and (\
              (a.kind in ('remote_agent_dead_letter', 'remote_agent_unreported') and jsonb_typeof(a.evidence -> 'task') = 'number' \
                and (not exists (select 1 from mission_tasks t where t.id = (a.evidence ->> 'task')::bigint and t.state = 'delivered') \
                  or spawn_task_remote_job((a.evidence ->> 'task')::bigint) is distinct from coalesce(nullif(a.evidence ->> 'job_id', ''), \
                    case a.kind when 'remote_agent_dead_letter' then substring(a.key from '^remote_agent_dead:(.+)$') else substring(a.key from '^remote_agent_unreported:(.+)$') end))) \
              or (a.kind = 'remote_queue_admission_blocked' and (\
                not exists (select 1 from spawn_remote_jobs j where j.job_id = q.qjob and j.kind = 'agent' and j.state = 'queued' and j.attempts = 0) \
                or (jsonb_typeof(a.evidence -> 'task') = 'number' and (not exists (select 1 from mission_tasks t where t.id = (a.evidence ->> 'task')::bigint and t.state = 'delivered') \
                  or spawn_task_remote_job((a.evidence ->> 'task')::bigint) is distinct from q.qjob)) \
                or not exists (select 1 from blockers \
                  where b ->> 'job_id' = q.qjob \
                    and b -> 'blocker' is not null and b -> 'blocker' <> 'null'::jsonb and b -> 'blocker' ->> 'kind' is distinct from 'ready' \
                    and (a.evidence -> 'blocker' is null or b -> 'blocker' = a.evidence -> 'blocker'))))) order by a.key",
            &[],
            |row| DeadLetterAlert { key: row.get(0), kind: row.get(1), subject: row.get(2), evidence: row.get(3) },
        )
    }

    /// Unattended remote `revise` tasks eligible for automatic re-dispatch.
    ///
    /// Covers: (1) completed unattended agent jobs, (2) remote-placement revise tasks with no
    /// prior job, and (3) unattended terminal non-running agent jobs (`cancelled`, `dead_letter`,
    /// `fallback_local`) excluding `task_terminal`/`mission_terminal` cancellations, gated by
    /// [`terminal_job_backoff_ms`] (30s/60s/120s from `finished_at_ms`) and capped at
    /// [`MAX_TERMINAL_JOB_RETRIES`] per `(task, revision)`. Active jobs (`queued`, `leased`,
    /// `result_pending`) are never selected.
    pub fn remote_agent_revisions_waiting(&self) -> Result<Vec<RemoteAgentRevision>, StoreError> {
        let backoff_1 = terminal_job_backoff_ms(1);
        let backoff_2 = terminal_job_backoff_ms(2);
        let backoff_3 = terminal_job_backoff_ms(3);
        self.query_map(
            "select k.id, k.mission_id, k.revisions, k.updated_at_ms, \
                    coalesce(j.spec->'inputs'->>'engine', k.engine, gp.engine_label), \
                    coalesce(j.spec->'inputs'->>'model', nullif(btrim(k.model_label), ''), nullif(btrim(gp.model_label), '')), \
                    (j.spec->>'timeout_s')::bigint, \
                    j.state, tr.finished_at_ms, tr.attempts, tr.now_ms \
               from mission_tasks k join mission_missions m on m.id = k.mission_id \
               left join spawn_remote_jobs j on j.job_id = spawn_task_remote_job(k.id) \
               left join grading_presets gp on gp.preset_id = k.preset_id \
               left join lateral ( \
                   select e.session_seq, e.recorded_at_ms \
                     from spawn_events e \
                    where j.kind = 'agent' \
                      and j.state in ('cancelled', 'dead_letter', 'fallback_local') \
                      and e.session_id = 'session_control' \
                      and e.event_name = 'control.recorded' \
                      and e.kind -> 'detail' -> 'record' ->> 'id' = k.id::text \
                      and ((e.kind -> 'detail' -> 'record' ->> 'type' = 'task.gated' \
                            and e.kind -> 'detail' -> 'record' ->> 'verdict' in ('rejected', 'conflict', 'incompatible')) \
                        or (e.kind -> 'detail' -> 'record' ->> 'type' = 'task.reviewed' \
                            and e.kind -> 'detail' -> 'record' ->> 'accepted' = 'false')) \
                      and (e.kind -> 'detail' -> 'record' ->> 'revision' is null \
                        or e.kind -> 'detail' -> 'record' ->> 'revision' = (k.revisions - 1)::text) \
                    order by e.session_seq desc limit 1 \
               ) rev on true \
               left join lateral ( \
                   select greatest( \
                       (select count(*)::integer \
                          from mission_task_stage_facts f \
                         where f.task_id = k.id \
                           and f.event_type = 'task.delivered' \
                           and f.session_seq > coalesce(rev.session_seq, 0)), \
                       (select count(*)::integer \
                          from spawn_remote_jobs j2 \
                         where j2.task_id = k.id \
                           and j2.kind = 'agent' \
                           and j2.state in ('cancelled', 'dead_letter', 'fallback_local') \
                           and j2.attended_on is null \
                           and coalesce(j2.result ->> 'cancelled_reason', '') not in ('task_terminal', 'mission_terminal') \
                           and not exists ( \
                               select 1 from spawn_remote_jobs r \
                                where r.task_id = k.id and r.kind = 'agent' \
                                  and (r.spec ->> 'recovered_from_job_id') = j2.job_id) \
                           and (rev.recorded_at_ms is null or j2.enqueued_at_ms > rev.recorded_at_ms)) \
                   ) as attempts, \
                   coalesce(j.finished_at_ms, j.enqueued_at_ms) as finished_at_ms, \
                   (extract(epoch from statement_timestamp()) * 1000)::bigint as now_ms \
                   where j.kind = 'agent' \
                     and j.state in ('cancelled', 'dead_letter', 'fallback_local') \
               ) tr on true \
              where k.state = 'revise' and m.state in ('open', 'active') and m.pause_event is null and m.halted is null \
                and ((j.kind = 'agent' and j.state = 'completed' and j.attended_on is null) \
                  or (j.job_id is null and coalesce(k.placement, m.objectives ->> 'placement', 'local') = 'remote') \
                  or (j.kind = 'agent' \
                      and j.state in ('cancelled', 'dead_letter', 'fallback_local') \
                      and j.attended_on is null \
                      and coalesce(j.result ->> 'cancelled_reason', '') not in ('task_terminal', 'mission_terminal') \
                      and tr.attempts <= $1::integer \
                      and tr.now_ms - tr.finished_at_ms >= case \
                            when tr.attempts <= 1 then $2::bigint \
                            when tr.attempts = 2 then $3::bigint \
                            else $4::bigint \
                          end)) \
                and not exists (select 1 from spawn_remote_return_locks l where l.task_id = k.id) \
                and not exists (select 1 from mission_tasks sib where sib.session_id = k.session_id and sib.id <> k.id and sib.state = 'delivered') \
                and not (coalesce(k.review_note, '') like '%ends as blocked (%' \
                  and coalesce(k.report_contract, '') <> '' \
                  and k.report_contract = (select c.digest from coord_contracts c where c.task = k.id order by c.revision desc limit 1)) \
              order by k.updated_at_ms asc, k.id asc",
            &[&MAX_TERMINAL_JOB_RETRIES, &backoff_1, &backoff_2, &backoff_3],
            |row| RemoteAgentRevision {
                task_id: row.get(0),
                mission_id: row.get(1),
                revisions: row.get::<_, i32>(2),
                updated_at_ms: row.get(3),
                engine: row.get(4),
                model: row.get(5),
                timeout_s: row.get::<_, Option<i64>>(6).and_then(|v| u64::try_from(v).ok()),
                prior_job: decode_prior_job(row.get(7), row.get(8), row.get(9), row.get(10)),
            },
        )
    }

    /// Assigned remote-placement tasks waiting for their first delivery.
    pub fn remote_placement_assigned_waiting(
        &self,
    ) -> Result<Vec<RemotePlacementTask>, StoreError> {
        self.query_map(
            "select k.id, k.mission_id, k.revisions, k.updated_at_ms, coalesce(k.engine, gp.engine_label), coalesce(k.model_label, gp.model_label), k.model::text \
               from mission_tasks k join mission_missions m on m.id = k.mission_id left join grading_presets gp on gp.preset_id = k.preset_id \
              where k.state = 'assigned' and m.state in ('open', 'active') and m.pause_event is null and m.halted is null \
                and coalesce(k.placement, m.objectives ->> 'placement', 'local') = 'remote' \
                and not exists (select 1 from spawn_remote_return_locks l where l.task_id = k.id) \
                and not exists (select 1 from mission_tasks sib join mission_missions sm on sm.id = sib.mission_id where sib.session_id = k.session_id and sib.id <> k.id and (sib.state in ('delivered', 'reported', 'landing') or (sib.state = 'accepted' and sm.gate is not null))) \
              order by k.updated_at_ms asc, k.id asc",
            &[],
            |row| RemotePlacementTask {
                task_id: row.get(0),
                mission_id: row.get(1),
                revisions: row.get::<_, i32>(2),
                updated_at_ms: row.get(3),
                engine: row.get(4),
                model_label: row.get(5),
                model: row.get(6),
            },
        )
    }

    /// Reserve publication of `job_id`'s return for `task`.
    pub fn remote_return_reserve(
        &self,
        task: i64,
        job_id: &str,
        lease_epoch: i64,
        head: &str,
        writer: &ReturnWriter,
    ) -> Result<Reservation, StoreError> {
        let hold = i64::try_from(writer.hold.as_millis()).unwrap_or(i64::MAX);
        let said: String = self.query_scalar(
            "select spawn_task_remote_return_reserve($1, $2, $3, $4, $5, $6, $7)",
            &[
                &task,
                &job_id,
                &lease_epoch,
                &head,
                &writer.writer,
                &writer.fence,
                &hold,
            ],
        )?;
        match said.as_str() {
            "busy" => Ok(Reservation::Busy),
            "stale" => Ok(Reservation::Stale),
            other => ReturnState::parse(other)
                .map(Reservation::Reserved)
                .ok_or_else(|| StoreError::Backend(format!("reserve returned {other}"))),
        }
    }

    /// Whether `agent` ever ran remote work.
    pub fn agent_ran_remote_work(&self, agent: &str) -> Result<bool, StoreError> {
        Ok(self
            .query_opt_scalar(
                "select spawn_agent_remote_return_gen($1) > 0 \
                     or exists (select 1 from spawn_remote_return_locks l join mission_tasks k on k.id = l.task_id where k.agent_id = $1) \
                     or exists (select 1 from mission_tasks k join spawn_events e on e.session_id = 'session_control' and e.event_name = 'control.recorded' and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.delivered' and e.kind -> 'detail' -> 'record' ->> 'id' = k.id::text where k.agent_id = $1 and coalesce(e.kind -> 'detail' -> 'record' ->> 'remote_job', '') <> '')",
                &[&agent],
            )?
            .unwrap_or(false))
    }

    /// Newest node-returned `(event_id, commit)` for `agent`, or `None`.
    pub fn agent_remote_return_head(
        &self,
        agent: &str,
    ) -> Result<Option<(i64, String)>, StoreError> {
        let Some(row) = self.query_opt(
            "select e.id, e.kind -> 'detail' -> 'artifact' ->> 'commit' from spawn_events e \
              where e.agent_id = $1 and e.event_name = 'artifact.committed' \
                and e.kind -> 'detail' ->> 'reason' = 'node_returned' order by e.id desc limit 1",
            &[&agent],
        )?
        else {
            return Ok(None);
        };
        let commit: Option<String> = row.get(1);
        commit
            .map(|c| (row.get(0), c))
            .ok_or_else(|| {
                StoreError::Backend(format!(
                    "{agent}'s work returned from a node names no commit"
                ))
            })
            .map(Some)
    }

    /// Active remote return publication reservation for `task`, or `None`.
    pub fn remote_return_reservation(&self, task: i64) -> Result<Option<HeldReturn>, StoreError> {
        let Some(row) = self.query_opt(
            "select job_id, lease_epoch, head, state, expired from spawn_task_remote_return_reservation($1)",
            &[&task],
        )?
        else {
            return Ok(None);
        };
        let state: String = row.get(3);
        let state = ReturnState::parse(&state)
            .ok_or_else(|| StoreError::Corrupt(format!("a reservation's state {state}")))?;
        Ok(Some(HeldReturn {
            job_id: row.get(0),
            lease_epoch: row.get(1),
            head: row.get(2),
            state,
            expired: row.get(4),
        }))
    }

    /// Commit a published node return checkpoint, report, and reservation release atomically.
    pub fn remote_return_commit(
        &self,
        returned: NodeReturn<'_>,
    ) -> Result<Publication, StoreError> {
        let NodeReturn {
            task,
            job_id,
            lease_epoch,
            report,
            handoff,
            writer,
            ..
        } = returned;
        let sealed = handoff.map(crate::coord::handoff_args).transpose();
        let text = match handoff {
            Some(packet) => packet.summary.as_str().to_string(),
            None => crate::missions::masked(report),
        };
        let fence = writer.fence.as_str();
        let head = returned.artifact.commit.as_str().to_string();
        let mut event = node_return_event(
            returned.agent,
            returned.session,
            returned.job_id,
            returned.lease_epoch,
            returned.artifact,
        )?;
        spawn_core::redact::redact_event(&mut event.kind);
        let kind =
            serde_json::to_value(&event.kind).map_err(|e| StoreError::Backend(e.to_string()))?;
        let mut client = self.lock();
        let mut tx = client.transaction().map_err(|e| backend(&e))?;
        let reserved: bool = tx
            .query_one(
                "select spawn_task_remote_return_held($1, $2, $3, $4, $5)",
                &[&task, &job_id, &lease_epoch, &head, &fence],
            )
            .map_err(|e| backend(&e))?
            .get(0);
        if !reserved {
            return unheld(tx, task, job_id, lease_epoch, fence);
        }
        // Lock order: L3(session_control) via `spawn_task_reported_remote` before L3(agent) via `APPEND`.
        let reported = match sealed {
            Err(refused) => Err(refused),
            Ok(sealed) => {
                let (packet, digest) = sealed.unzip();
                let mut sp = tx.transaction().map_err(|e| backend(&e))?;
                match sp.query_one(
                    "select spawn_task_reported_remote($1, $2, $3, $4, $5, $6)",
                    &[&task, &job_id, &text, &head, &packet, &digest],
                ) {
                    Ok(row) => {
                        sp.commit().map_err(|e| backend(&e))?;
                        Ok(row.get(0))
                    }
                    Err(e) => {
                        sp.rollback().map_err(|e| backend(&e))?;
                        Err(backend(&e))
                    }
                }
            }
        };
        tx.query_one(
            crate::event_log::APPEND,
            &[
                &event.agent_id.as_str(),
                &event.session_id.as_str(),
                &event
                    .execution_id
                    .as_ref()
                    .map(spawn_core::id::ExecutionId::as_str),
                &event.source.as_str(),
                &event.source_event_id,
                &kind,
            ],
        )
        .map_err(|e| backend(&e))?;
        tx.execute(
            "select spawn_task_remote_return_settled($1, $2, $3, $4)",
            &[&task, &job_id, &lease_epoch, &fence],
        )
        .map_err(|e| backend(&e))?;
        tx.commit().map_err(|e| backend(&e))?;
        Ok(Publication::Recorded(reported))
    }

    /// All v1 nodes by name (keys and token digests omitted).
    pub fn nodes_v1(&self) -> Result<Vec<NodeV1>, StoreError> {
        self.query_decode_backend(
            &format!(
                "select coalesce(jsonb_agg(((to_jsonb(n) - 'pubkey' - 'enroll_token_sha256') || {NODE_V1_BEAT_FIELDS} || jsonb_build_object('host_fault_strikes', greatest(n.host_fault_strikes, n.gate_fault_strikes))) order by n.name), '[]'::jsonb) from spawn_node_state n"
            ),
            &[],
        )
    }

    /// Queued remote jobs of `kind`, oldest first.
    pub fn remote_jobs_queued(&self, kind: RemoteJobKind) -> Result<Vec<RemoteJob>, StoreError> {
        self.query_decode_backend(
            "select coalesce(jsonb_agg(to_jsonb(j) order by j.enqueued_at_ms, j.job_id), '[]'::jsonb) from spawn_remote_jobs j where j.state = 'queued' and j.kind = $1",
            &[&job_kind_str(kind)],
        )
    }

    /// One v1 node by name, or `None`.
    pub fn node_v1(&self, name: &str) -> Result<Option<NodeV1>, StoreError> {
        self.query_opt_decode_backend(
            &format!(
                "select (to_jsonb(n) - 'pubkey' - 'enroll_token_sha256') || {NODE_V1_BEAT_FIELDS} || jsonb_build_object('host_fault_strikes', greatest(n.host_fault_strikes, n.gate_fault_strikes)) from spawn_node_state n where n.name = $1"
            ),
            &[&name],
        )
    }

    /// Latest durable checkpoint for `job_id`, or `None`.
    pub fn remote_job_latest_checkpoint(
        &self,
        job_id: &str,
    ) -> Result<Option<RemoteCheckpointRow>, StoreError> {
        self.query_scalar::<Option<Value>>(
            "select spawn_remote_job_latest_checkpoint($1)",
            &[&job_id],
        )?
        .map(decode)
        .transpose()
    }

    /// Recent remote jobs of `kind`, newest first, bounded to `1..=200`.
    pub fn remote_jobs_recent(
        &self,
        kind: RemoteJobKind,
        limit: i64,
    ) -> Result<Vec<RemoteJob>, StoreError> {
        let clamped = limit.clamp(1, 200);
        self.query_decode_backend(
            "select coalesce(jsonb_agg(t.j order by t.enqueued_at_ms desc, t.job_id desc), '[]'::jsonb) \
               from (select to_jsonb(j) as j, j.enqueued_at_ms, j.job_id from spawn_remote_jobs j \
                      where j.kind = $1 order by j.enqueued_at_ms desc, j.job_id desc limit $2) t",
            &[&job_kind_str(kind), &clamped],
        )
    }

    /// Recent finished `gate`/`gate_shadow` tmpfs samples for `repo` (14d window, `1..=50`).
    pub fn recent_gate_tmpfs_samples(
        &self,
        repo: &str,
        limit: i64,
    ) -> Result<Vec<GateTmpfsSample>, StoreError> {
        const WINDOW_MS: i64 = 14 * 24 * 60 * 60 * 1_000;
        let clamped = limit.clamp(1, 50);
        self.query_map(
            "select case when jsonb_typeof(result -> 'tmpfs_peak_mb') = 'number' and (result ->> 'tmpfs_peak_mb') ~ '^[1-9][0-9]{0,17}$' then (result ->> 'tmpfs_peak_mb')::bigint end, \
                    coalesce(case when jsonb_typeof(cost -> 'tmpfs_mb') = 'number' and (cost ->> 'tmpfs_mb') ~ '^[1-9][0-9]{0,17}$' then (cost ->> 'tmpfs_mb')::bigint end, \
                             case when jsonb_typeof(cost -> 'scratch_mb') = 'number' and (cost ->> 'scratch_mb') ~ '^[1-9][0-9]{0,17}$' then (cost ->> 'scratch_mb')::bigint end, 0::bigint), \
                    coalesce(result ->> 'wrapper_error' = 'tmpfs_budget_exceeded', false) or (cost ? 'scratch_mb') \
               from spawn_remote_jobs \
              where kind in ('gate', 'gate_shadow') and state in ('completed', 'fallback_local', 'dead_letter', 'cancelled') \
                and spec -> 'inputs' ->> 'repo' = $1 and finished_at_ms is not null and finished_at_ms >= spawn_now_ms() - $2 \
                and (result is not null or (cost ? 'scratch_mb')) \
              order by finished_at_ms desc, job_id desc limit $3",
            &[&repo, &WINDOW_MS, &clamped],
            |row| GateTmpfsSample {
                peak_mb: row.get(0),
                requested_mb: row.get(1),
                overflowed: row.get(2),
            },
        )
    }

    /// Maximum advertised `l0_headroom_mb` across active gate-capable nodes (default 4096 MiB).
    pub fn active_gate_l0_headroom_mb(&self) -> Result<i64, StoreError> {
        self.query_scalar(
            "select coalesce(max(case when jsonb_typeof(spec -> 'l0_headroom_mb') = 'number' \
                                           and (spec ->> 'l0_headroom_mb') ~ '^[0-9]{1,18}$' \
                                      then (spec ->> 'l0_headroom_mb')::bigint end), 4096::bigint) \
               from spawn_node_state \
              where status = 'active' and not drained and not degraded \
                and coalesce((spec -> 'capacities_total' ->> 'gate_sandbox')::bigint, 0) > 0",
            &[],
        )
    }

    /// Per-repo L0->L1 spill and `fallback_local` counts for finished remote gates in `window_ms`.
    pub fn recent_gate_degradation(
        &self,
        window_ms: i64,
    ) -> Result<Vec<GateDegradationRow>, StoreError> {
        let clamped = window_ms.clamp(60_000, 7 * 24 * 60 * 60 * 1_000);
        self.query_map(
            "select spec -> 'inputs' ->> 'repo', \
                    count(*) filter (where cost ? 'scratch_mb'), \
                    count(*) filter (where state = 'fallback_local') \
               from spawn_remote_jobs \
              where kind in ('gate', 'gate_shadow') \
                and state in ('completed', 'fallback_local', 'dead_letter', 'cancelled') \
                and coalesce(finished_at_ms, enqueued_at_ms) >= spawn_now_ms() - $1 \
                and spec -> 'inputs' ->> 'repo' is not null \
              group by 1 \
             having count(*) filter (where cost ? 'scratch_mb') > 0 \
                 or count(*) filter (where state = 'fallback_local') > 0 \
              order by 1",
            &[&clamped],
            |row| GateDegradationRow {
                repo: row.get(0),
                spilled: row.get(1),
                fallback_local: row.get(2),
            },
        )
    }
}

impl PostgresStore {
    /// Process one operation from an authenticated structured bridge.
    pub fn node_gw_runtime(
        &self,
        node: &str,
        boot: &str,
        frame: &Value,
    ) -> Result<Value, StoreError> {
        self.query_json(
            "select spawn_node_gw_runtime($1,$2,$3)",
            &[&node, &boot, frame],
        )
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{
        FaultNext, FaultOutcome, FaultStrike, NodeBeatCheck, NodeDiskRole, NodeStatus, NodeV1,
        RemoteJob, RemoteJobProgress, RemoteJobState,
    };

    fn patch(mut base: Value, fields: &[(&str, Value)]) -> Value {
        for (k, v) in fields {
            base[*k] = v.clone();
        }
        base
    }

    fn base_node_json() -> Value {
        json!({
            "name": "n252", "node_id": "a".repeat(64), "cell_id": "c0", "status": "active",
            "drained": false, "degraded": false, "lost_recorded": false, "host_fault_strikes": 0,
            "boot_id": "0".repeat(32), "beat_seq": 1, "last_beat_ms": 1_000_000,
            "spec_sha256": "b".repeat(64), "spec": null, "warm_bases": [], "power": null,
            "build_sha": null, "node_version": null, "load1_milli": null,
            "mem_available_mb": null, "mem_total_bytes": null, "mem_avail_bytes": null,
            "tmpfs_free_mb": null, "tmpfs_total_mb": null, "capacities": null, "seq_hi": 1
        })
    }

    fn base_job_json() -> Value {
        json!({
            "job_id": "gate-00000001", "cell_id": "c0", "kind": "gate", "state": "queued",
            "priority": 0, "judging_id": null, "mission_id": 1, "task_id": 2,
            "spec": {}, "requires": {}, "cost": {}, "base_commit": null,
            "excluded_nodes": [], "fault_nodes": [], "node_id": null, "boot_id": null,
            "lease_epoch": 0, "lease_expires_ms": null, "grace_until_ms": null, "grant_seq": null,
            "attempts": 0, "max_attempts": 2, "enqueued_at_ms": 1_000, "queue_deadline_ms": 31_000,
            "leased_at_ms": null, "finished_at_ms": null, "exit_code": null, "result": null,
            "result_sha256": null, "log_sha256": null, "log_bytes": null
        })
    }

    #[test]
    fn node_status_serde_and_node_v1_invariants() {
        for (status, wire) in [
            (NodeStatus::Pending, "\"pending\""),
            (NodeStatus::Active, "\"active\""),
            (NodeStatus::Revoked, "\"revoked\""),
        ] {
            assert_eq!(serde_json::to_string(&status).unwrap(), wire);
            assert_eq!(serde_json::from_str::<NodeStatus>(wire).unwrap(), status);
            assert_eq!(format!("\"{}\"", status.as_str()), wire);
        }
        let active: NodeV1 = serde_json::from_value(base_node_json()).unwrap();
        assert_eq!(
            (
                active.status,
                active.load1_milli,
                active.mem_available_mb,
                active.mem_total_bytes,
                active.mem_avail_bytes
            ),
            (NodeStatus::Active, None, None, None, None)
        );
        let parsed: NodeV1 = serde_json::from_value(patch(
            base_node_json(),
            &[
                ("load1_milli", json!(2450)),
                ("cpu_pct_tenths", json!(235)),
                ("mem_available_mb", json!(18_432)),
                ("mem_total_bytes", json!(34_359_738_368_u64)),
                ("mem_avail_bytes", json!(19_327_352_832_u64)),
                ("tmpfs_free_mb", json!(4096)),
                ("tmpfs_total_mb", json!(8192)),
                (
                    "capacities",
                    json!({"gate_sandbox": {"free": 3, "total": 4}}),
                ),
            ],
        ))
        .unwrap();
        assert_eq!(
            (
                parsed.load1_milli,
                parsed.cpu_pct_tenths,
                parsed.mem_available_mb,
                parsed.mem_total_bytes,
                parsed.mem_avail_bytes,
                parsed.tmpfs_free_mb,
                parsed.tmpfs_total_mb
            ),
            (
                Some(2450),
                Some(235),
                Some(18_432),
                Some(34_359_738_368),
                Some(19_327_352_832),
                Some(4096),
                Some(8192)
            )
        );
        assert_eq!(
            parsed.capacities,
            Some(json!({"gate_sandbox": {"free": 3, "total": 4}}))
        );
        assert!(
            parsed.unready_reasons.is_empty()
                && parsed.beat_state.is_none()
                && parsed.beat_check == NodeBeatCheck::default()
        );
        assert_eq!(
            (
                parsed.scratch_free_mb,
                parsed.scratch_total_mb,
                parsed.ephemeral_ram_budget_bytes
            ),
            (None, None, None)
        );
        assert!(parsed.disks.is_empty());
        assert_node_v1_readiness_and_disks();

        for (st, expected) in [
            ("pending", NodeStatus::Pending),
            ("revoked", NodeStatus::Revoked),
        ] {
            let v = patch(
                base_node_json(),
                &[("status", json!(st)), ("node_id", Value::Null)],
            );
            assert_eq!(
                serde_json::from_value::<NodeV1>(v).unwrap().status,
                expected
            );
        }
        for (field, val) in [
            ("status", json!("lost")),
            ("node_id", Value::Null),
            ("host_fault_strikes", json!(-1)),
            ("status", json!("pending")),
        ] {
            let v = patch(base_node_json(), &[(field, val)]);
            assert!(serde_json::from_value::<NodeV1>(v).is_err(), "{field}");
        }
    }

    fn assert_node_v1_readiness_and_disks() {
        let parsed: NodeV1 = serde_json::from_value(patch(
            base_node_json(),
            &[
                ("beat_state", json!("draining")),
                ("spec_matched", json!(true)),
                ("unready_reasons", json!(["disk_low_root", "mem_low"])),
                ("root_disk_misuse", json!(true)),
                ("scratch_free_mb", json!(7)),
                ("scratch_total_mb", json!(9)),
                ("ephemeral_ram_budget_bytes", json!(1_600_000_000_000_u64)),
                (
                    "disks",
                    json!([
                        {"mount_point": "/", "fs_type": "ext4", "role": "root", "total_bytes": 100_000, "avail_bytes": 45_000, "used_pct": 55},
                        {"mount_point": "/data01", "fs_type": "xfs", "role": "data", "read_only": false, "total_bytes": 3_500_000, "avail_bytes": 3_000_000, "used_pct": 15}
                    ]),
                ),
            ],
        ))
        .unwrap();
        assert_eq!(parsed.unready_reasons, ["disk_low_root", "mem_low"]);
        assert_eq!(parsed.beat_state.as_deref(), Some("draining"));
        assert!(parsed.beat_check.spec_matched && parsed.beat_check.root_disk_misuse);
        assert_eq!(
            (
                parsed.scratch_free_mb,
                parsed.scratch_total_mb,
                parsed.ephemeral_ram_budget_bytes
            ),
            (Some(7), Some(9), Some(1_600_000_000_000))
        );
        assert_eq!(parsed.disks.len(), 2);
        assert_eq!(
            (
                parsed.disks[0].role,
                parsed.disks[1].role,
                parsed.disks[1].mount_point.as_str()
            ),
            (NodeDiskRole::Root, NodeDiskRole::Data, "/data01")
        );
    }

    #[test]
    fn fault_outcome_decodes_closed_variants_and_rejects_contradictions() {
        for (input, expected) in [
            (json!({"ok": false}), FaultOutcome::NotApplied),
            (
                json!({"ok": true, "next": "queued", "poison": false, "strikes": 1, "degraded": false}),
                FaultOutcome::Applied {
                    next: FaultNext::Queued,
                    poison: false,
                    strike: FaultStrike::new(1),
                },
            ),
            (
                json!({"ok": true, "next": "fallback_local", "poison": false, "strikes": 3, "degraded": true}),
                FaultOutcome::Applied {
                    next: FaultNext::FallbackLocal,
                    poison: false,
                    strike: FaultStrike::new(3),
                },
            ),
            (
                json!({"ok": true, "next": "fallback_local", "poison": true, "strikes": null, "degraded": false}),
                FaultOutcome::Applied {
                    next: FaultNext::FallbackLocal,
                    poison: true,
                    strike: None,
                },
            ),
            (
                json!({"ok": true, "next": "keep", "poison": false, "strikes": null, "degraded": false}),
                FaultOutcome::Applied {
                    next: FaultNext::Keep,
                    poison: false,
                    strike: None,
                },
            ),
        ] {
            assert_eq!(
                serde_json::from_value::<FaultOutcome>(input).unwrap(),
                expected
            );
        }
        for invalid in [
            json!({"ok": false, "next": "queued"}),
            json!({"ok": false, "poison": false}),
            json!({"ok": false, "strikes": 1}),
            json!({"ok": false, "degraded": true}),
            json!({"ok": true, "next": "queued", "poison": false}),
            json!({"ok": true, "next": "queued", "poison": true, "strikes": null, "degraded": false}),
            json!({"ok": true, "next": "fallback_local", "poison": true, "strikes": 1, "degraded": false}),
            json!({"ok": true, "next": "fallback_local", "poison": true, "strikes": null, "degraded": true}),
            json!({"ok": true, "next": "queued", "poison": false, "strikes": 0, "degraded": false}),
            json!({"ok": true, "next": "queued", "poison": false, "strikes": 2, "degraded": true}),
            json!({"ok": true, "next": "queued", "poison": false, "strikes": 3, "degraded": false}),
            json!({"ok": true, "next": "queued", "poison": false, "strikes": null, "degraded": true}),
            json!({"ok": false, "unexpected": 1}),
        ] {
            assert!(
                serde_json::from_value::<FaultOutcome>(invalid.clone()).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn remote_job_decodes_all_valid_states() {
        let queued: RemoteJob = serde_json::from_value(base_job_json()).unwrap();
        assert_eq!(queued.state(), RemoteJobState::Queued);
        assert!(matches!(
            queued.progress,
            RemoteJobProgress::Queued {
                queue_deadline_ms: Some(31_000)
            }
        ));

        let leased = patch(
            base_job_json(),
            &[
                ("state", json!("leased")),
                ("node_id", json!("n1")),
                ("leased_at_ms", json!(2_000)),
                ("lease_expires_ms", json!(92_000)),
                ("lease_epoch", json!(1)),
                ("attempts", json!(1)),
            ],
        );
        assert_eq!(
            serde_json::from_value::<RemoteJob>(leased.clone())
                .unwrap()
                .node_id(),
            Some("n1")
        );
        assert_eq!(
            serde_json::from_value::<RemoteJob>(patch(
                leased,
                &[
                    ("state", json!("result_pending")),
                    ("grace_until_ms", json!(272_000))
                ]
            ))
            .unwrap()
            .state(),
            RemoteJobState::ResultPending
        );

        let completed = patch(
            base_job_json(),
            &[
                ("state", json!("completed")),
                ("node_id", json!("n1")),
                ("finished_at_ms", json!(5_000)),
                ("result", json!({"exit_code": null})),
                ("result_sha256", json!("c".repeat(64))),
                ("log_sha256", json!("d".repeat(64))),
                ("log_bytes", json!(0)),
            ],
        );
        assert_eq!(
            serde_json::from_value::<RemoteJob>(completed.clone())
                .unwrap()
                .completion()
                .unwrap()
                .exit_code,
            None
        );
        for (row, expected) in [
            (
                patch(
                    completed.clone(),
                    &[
                        ("state", json!("queued")),
                        ("node_id", Value::Null),
                        ("excluded_nodes", json!(["n1"])),
                    ],
                ),
                RemoteJobState::Queued,
            ),
            (
                patch(
                    base_job_json(),
                    &[
                        ("state", json!("fallback_local")),
                        ("finished_at_ms", json!(6_000)),
                    ],
                ),
                RemoteJobState::FallbackLocal,
            ),
            (
                patch(
                    completed,
                    &[
                        ("state", json!("dead_letter")),
                        ("excluded_nodes", json!(["n1"])),
                    ],
                ),
                RemoteJobState::DeadLetter,
            ),
            (
                patch(base_job_json(), &[("state", json!("cancelled"))]),
                RemoteJobState::Cancelled,
            ),
        ] {
            assert_eq!(
                serde_json::from_value::<RemoteJob>(row).unwrap().state(),
                expected
            );
        }
    }

    #[test]
    fn remote_job_rejects_illegal_cross_field_rows() {
        let l_base = patch(
            base_job_json(),
            &[
                ("state", json!("leased")),
                ("leased_at_ms", json!(2_000)),
                ("lease_expires_ms", json!(92_000)),
            ],
        );
        let c_base = patch(
            base_job_json(),
            &[
                ("state", json!("completed")),
                ("node_id", json!("n1")),
                ("finished_at_ms", json!(5_000)),
                ("result", json!({})),
                ("log_sha256", json!("d".repeat(64))),
                ("log_bytes", json!(0)),
            ],
        );
        for (label, row) in [
            (
                "queued with node_id",
                patch(base_job_json(), &[("node_id", json!("n1"))]),
            ),
            (
                "queued with lease_expires_ms",
                patch(base_job_json(), &[("lease_expires_ms", json!(10))]),
            ),
            (
                "queued unexcluded with result",
                patch(base_job_json(), &[("result", json!({}))]),
            ),
            ("leased without node_id", l_base.clone()),
            (
                "leased with grace_until_ms",
                patch(
                    l_base.clone(),
                    &[("node_id", json!("n1")), ("grace_until_ms", json!(100_000))],
                ),
            ),
            (
                "result_pending without grace_until_ms",
                patch(
                    l_base,
                    &[("state", json!("result_pending")), ("node_id", json!("n1"))],
                ),
            ),
            ("completed missing result_sha256", c_base.clone()),
            (
                "completed with lease_expires_ms",
                patch(
                    c_base,
                    &[
                        ("result_sha256", json!("c".repeat(64))),
                        ("lease_expires_ms", json!(9_000)),
                    ],
                ),
            ),
            (
                "fallback_local with unexcluded node",
                patch(
                    base_job_json(),
                    &[("state", json!("fallback_local")), ("node_id", json!("n1"))],
                ),
            ),
            (
                "cancelled with node_id",
                patch(
                    base_job_json(),
                    &[("state", json!("cancelled")), ("node_id", json!("n1"))],
                ),
            ),
        ] {
            assert!(serde_json::from_value::<RemoteJob>(row).is_err(), "{label}");
        }
    }
}
