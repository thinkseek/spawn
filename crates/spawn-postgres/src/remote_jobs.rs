//! spawn-node v1's ledger (issue #96; design "spawn-node v1 and
//! host-adaptive storage" §§4–5): the v1 nodes (`spawn_node_state`) and the
//! remote jobs they are leased (`spawn_remote_jobs`), both written only
//! through the SQL functions of `sql/schema.sql`.
//!
//! Two callers, two logins:
//!
//! - the gateway (`spawn-node-gateway`), logged in as this database's
//!   `spawn_node_gateway` login, calls the four `spawn_node_gw_*` functions
//!   and nothing else. Each call runs in a transaction of its own and is
//!   *verify-then-commit*: the function's answer carries the node's public
//!   key, the gateway checks the request's signature against it, and the
//!   transaction commits only when the check passes
//!   ([`PostgresStore::node_gw_beat`] and its kin take that check as a
//!   closure);
//! - the owner (the integrator, `spawn node …`) enrolls, drains, sweeps,
//!   enqueues, takes a job back and judges a node's fault.
//!
//! A beat is a row update and never an event; transitions are recorded as
//! `node.recorded` records of the control session with `"proto":"node-v1"`,
//! outside every fold.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use spawn_core::port::StoreError;

use crate::{PostgresStore, backend};

/// The base name of the gateway's login (`spawn_login_role` makes this
/// database's own of it).
pub(crate) const GATEWAY_LOGIN: &str = "spawn_node_gateway";

/// The gateway login's defaults (design §4.2 step 6): one call never holds
/// a row, or the append lock, for long.
const GATEWAY_TIMEOUTS: [(&str, &str); 3] = [
    ("statement_timeout", "5s"),
    ("lock_timeout", "2s"),
    ("idle_in_transaction_session_timeout", "5s"),
];

/// This database's gateway login, by name.
fn gateway_role(client: &mut impl postgres::GenericClient) -> Result<String, postgres::Error> {
    Ok(client
        .query_one("select spawn_login_role($1)", &[&GATEWAY_LOGIN])?
        .get(0))
}

/// A migration without the owner's password turns the gateway's login off
/// too (`spawn_logins_off` does the other three).
pub(crate) fn gateway_login_off(
    client: &mut impl postgres::GenericClient,
) -> Result<(), postgres::Error> {
    let role = gateway_role(client)?;
    // The role is spawn_login_role's: [a-z0-9_], nothing to quote.
    client.batch_execute(&format!("alter role \"{role}\" with nologin password null"))
}

/// Set the gateway login's timeouts as its role defaults, on every
/// migration (idempotent).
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
    /// A gate whose verdict may be believed (M3); never dead-lettered.
    Gate,
    /// A gate judged again on a node, deciding nothing (M2).
    GateShadow,
    /// A build.
    Build,
    /// A batch of DE work.
    DeBatch,
    /// A remote agent session (AR-5C, `docs/ar-5b-remote-agent-contract.md`):
    /// the wire's `JobKind::Agent`, placed only on a node that may run it
    /// (`spawn_node_place`, owner decision 5A) and dead-lettered when it runs
    /// out of attempts.
    Agent,
}

/// Where a remote job is (design §6.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteJobState {
    /// Waiting for a node.
    Queued,
    /// Leased to a node at its `lease_epoch`.
    Leased,
    /// Its lease ended (finished, or past its time); a result may still come
    /// within the grace.
    ResultPending,
    /// A node's result is stored.
    Completed,
    /// The primary runs it itself.
    FallbackLocal,
    /// A build or batch that ran out of attempts.
    DeadLetter,
    /// A shadow gate that ran out of attempts.
    Cancelled,
}

/// A job to queue (`spawn_remote_job_enqueue`). `requires` is what a node
/// must hold, key by key (`registry`, `web_lock`, `toolchain`, `pg`);
/// `cost` what it takes of the node's free capacity pools and `tmpfs_mb`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RemoteJobSpec {
    /// `^[a-z0-9][a-z0-9._-]{7,63}$`.
    pub job_id: String,
    /// What it runs.
    pub kind: RemoteJobKind,
    /// The cell (`c0` when none).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cell_id: Option<String>,
    /// Higher first (0 when none).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<i32>,
    /// The judging it serves, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub judging_id: Option<String>,
    /// The mission, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mission_id: Option<i64>,
    /// The task, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<i64>,
    /// What the node is granted (a JSON object, at most 64 KiB).
    pub spec: Value,
    /// What a node must hold to be leased it.
    pub requires: BTreeMap<String, String>,
    /// What it takes of a node.
    pub cost: BTreeMap<String, i64>,
    /// The base commit (40 hex), when a node may need its baseline.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
    /// Leases it may take (2 when none).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_attempts: Option<i32>,
    /// How long it may wait for a lease (30 000 when none).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_wait_ms: Option<i64>,
    /// An agent job only: the node whose operator watches it, the only
    /// node it runs on; none for an unattended job, which needs the jail.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attended_on: Option<String>,
    /// The labels a node's `spec.labels` must hold to be leased it (its
    /// mission's `node_labels`); none: any node.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_labels: Vec<String>,
}

/// The task a remote delivery read (AR-5C `spawn task remote`): its
/// revision count and its worker. The delivery is recorded only while the
/// task is still this one, under the mission's lock
/// ([`PostgresStore::task_delivered_remote`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeliveryFence<'a> {
    /// `mission_tasks.revisions` when it was read.
    pub revisions: i32,
    /// Its worker's agent.
    pub agent_id: &'a str,
    /// Its worker's session.
    pub session_id: &'a str,
}

/// What a remote delivery of a task was built from, which the ledger
/// checks is still so before it queues the job. Each `None` asks nothing
/// of that one, so a caller fences only what it read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RemoteDeliveryFence<'a> {
    /// The agent's returned-work generation, read before the job's base
    /// was published ([`PostgresStore::agent_remote_return_gen`]): a
    /// return recorded since leaves the base behind that work (AR-5C).
    pub returned_gen: Option<i64>,
    /// The digest of the task's latest contract when its context pack was
    /// built (`Some("")` when it read none): a contract revised or
    /// attached since would leave the pack stale. A contracted task
    /// delivered without one named at all is refused (22023), so it is
    /// never delivered unfenced (Phase 2A).
    pub contract_digest: Option<&'a str>,
    /// The agent's sealed-handoff generation when its resident memory was
    /// folded (`spawn_agent_handoff_gen`): a handoff a local sibling
    /// sealed since would leave that memory stale (Phase 2A).
    pub handoff_seq: Option<i64>,
    /// Whether this delivery is an automatic re-dispatch (the unattended
    /// revise pass, `DispatchMode::Auto`). When true,
    /// `spawn_task_delivered_remote` re-checks under the mission lock that
    /// the mission is still open/active and not paused/halted (#483); a
    /// manual operator delivery leaves this false.
    pub auto: bool,
}

/// A node's return of an agent job, as
/// [`PostgresStore::remote_return_commit`] records it.
#[derive(Debug)]
pub struct NodeReturn<'a> {
    /// The task the job is delivered as.
    pub task: i64,
    /// The task's worker's agent.
    pub agent: &'a str,
    /// The task's worker's session.
    pub session: &'a str,
    /// The job.
    pub job_id: &'a str,
    /// The epoch the job's result was stored at.
    pub lease_epoch: i64,
    /// The returned head on the agent's branch.
    pub artifact: spawn_core::event::ArtifactRef,
    /// The agent's report: prose, for a task without a contract.
    pub report: &'a str,
    /// The handoff sealed from the returned commit, for a contracted task
    /// (Phase 2A): the report is then its summary, never `report`.
    pub handoff: Option<&'a spawn_core::coord::HandoffPacket>,
    /// The collector that reserved the publication.
    pub writer: &'a ReturnWriter,
}

/// A collector publishing nodes' returns (AR-5C, `spawn_remote_return_locks`):
/// `writer` names it for a person reading a reservation, `fence` is the
/// token only it knows (a reservation is released or recorded by it
/// alone), and `hold` how long no other collector takes a reservation of
/// it over: past its push's bound and a margin (the ledger takes no less
/// than 90 s).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReturnWriter {
    /// Who it is, for the row's reader.
    pub writer: String,
    /// Its fence.
    pub fence: String,
    /// Its reservations' hold.
    pub hold: std::time::Duration,
}

/// What a branch without a publication's head proves
/// (`spawn_remote_return_locks.state`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReturnState {
    /// No push of the head was ever started (one is marked
    /// [`Self::Uncertain`] before it starts): the branch alone settles it.
    Publishing,
    /// A push was or may have been started (a collector that dies mid-push
    /// leaves its git running; a source elsewhere runs a receiving side no
    /// kill here reaches), which may still take the head: only the branch
    /// holding it, a push refused while the branch lacks it, or the first
    /// push's own refusal by the receiving side settles it.
    Uncertain,
}

impl ReturnState {
    /// The state as the ledger names it, or `None` for any other text.
    fn parse(text: &str) -> Option<Self> {
        match text {
            "publishing" => Some(Self::Publishing),
            "uncertain" => Some(Self::Uncertain),
            _ => None,
        }
    }
}

/// What [`PostgresStore::remote_return_reserve`] came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reservation {
    /// Reserved for the writer, in its state: made, renewed, or taken over
    /// from a writer whose hold is past its deadline.
    Reserved(ReturnState),
    /// Another writer's hold on the task's publication is live, or an
    /// uncertain push of another job or head waits to be settled: nothing
    /// changed; tried again on a later pass.
    Busy,
    /// The return is no longer current (the task moved on, or the job's
    /// epoch did): nothing reserved.
    Stale,
}

/// A task's publication reservation as it stands
/// ([`PostgresStore::remote_return_reservation`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldReturn {
    /// The job being published.
    pub job_id: String,
    /// The epoch its result was stored at.
    pub lease_epoch: i64,
    /// The head being pushed.
    pub head: String,
    /// What a branch without the head proves.
    pub state: ReturnState,
    /// Whether its writer's hold is past its deadline.
    pub expired: bool,
}

/// What [`PostgresStore::remote_return_commit`] came to.
#[derive(Debug)]
pub enum Publication {
    /// The writer no longer holds the publication's reservation, or the
    /// return is no longer current: nothing recorded, and the writer's
    /// reservation released.
    Stale,
    /// Another writer took the publication over (this one's hold ran past
    /// its deadline): nothing recorded; that writer settles it.
    Busy,
    /// The return recorded as the agent's checkpoint and the reservation
    /// released; the report's own outcome (`spawn_task_reported_remote`'s:
    /// taken, not taken, or refused and rolled back alone).
    Recorded(Result<bool, StoreError>),
}

/// A judging (`spawn_remote_job_fault`, `spawn_remote_job_valid`) the
/// ledger refused because a publication of agent job `job_id`'s return is
/// reserved (`outcome` names `reserved`): an error, so its caller keeps the
/// job's result and judges it once the publication settles, never taking
/// it as judged.
fn refuse_reserved(outcome: &Value, job_id: &str) -> Result<(), StoreError> {
    if outcome.get("reserved").and_then(Value::as_bool) == Some(true) {
        return Err(StoreError::Rejected(format!(
            "a publication of {job_id}'s return is under way: judged once it settles"
        )));
    }
    Ok(())
}

/// The end of a publication's commit whose writer no longer holds its
/// reservation, or whose return is no longer current
/// ([`PostgresStore::remote_return_commit`]): nothing recorded, this
/// writer's `publishing` reservation of `task`'s job `job_id` at
/// `lease_epoch` (by `fence`) released (an uncertain one stays), and
/// whether a writer holds the publication now.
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

/// The `artifact.committed` (reason `node_returned`) of agent job `job_id`
/// at `lease_epoch`, under `agent`'s `session` and the job's execution
/// (`exec_<job_id>`), keyed `node-return:<job_id>:<lease_epoch>`.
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
    /// Peak tmpfs usage in MiB reported by the node watchdog, when positive.
    pub peak_mb: Option<i64>,
    /// Tmpfs or spilled scratch reservation in MiB from the job's `cost`.
    pub requested_mb: i64,
    /// True when the job ended with `wrapper_error = "tmpfs_budget_exceeded"`.
    pub overflowed: bool,
}

/// An `agent` job a node completed and nobody has consumed yet
/// ([`PostgresStore::remote_agent_jobs_completed`]): its result waits in
/// `<results>/<job_id>.<lease_epoch>/`, since judging it valid or a fault
/// moves the epoch.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct RemoteAgentCompleted {
    /// The job (its terminal and execution id).
    pub job_id: String,
    /// The epoch its result was stored at.
    pub lease_epoch: i64,
    /// The task it was delivered for, if any.
    pub task_id: Option<i64>,
    /// The node that ran it, by name.
    pub node: String,
}

/// A remote `revise` task the integrator may automatically re-dispatch
/// ([`PostgresStore::remote_agent_revisions_waiting`]): the task and its
/// revision round, ordered oldest first, with the engine/model/timeout of
/// the completed unattended job its latest delivery named so the
/// re-dispatch preserves them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteAgentRevision {
    /// The task waiting for another remote delivery.
    pub task_id: i64,
    /// Its mission.
    pub mission_id: i64,
    /// How many times it was sent back (the revision round).
    pub revisions: i32,
    /// The task's last update time (milliseconds since the epoch), the
    /// ordering key.
    pub updated_at_ms: i64,
    /// The prior job's engine (`spec.inputs.engine`), when recorded.
    pub engine: Option<String>,
    /// The prior job's model (`spec.inputs.model`), when recorded.
    pub model: Option<String>,
    /// The prior job's timeout in seconds (`spec.timeout_s`), when recorded.
    pub timeout_s: Option<u64>,
}

/// An open remote-agent alert that no longer describes a live condition
/// ([`PostgresStore::stale_dead_letter_alerts`], covering
/// `remote_agent_dead_letter`, `remote_agent_unreported`, and
/// `remote_queue_admission_blocked`): the task left `delivered`, reached a
/// terminal state, moved onto a fresh canonical job, or the queued job's
/// admission blocker cleared. The integrator clears each with an
/// `alert.cleared` record so resolved remote-agent failures never linger open
/// for the fleet's lifetime.
#[derive(Clone, Debug)]
pub struct DeadLetterAlert {
    /// The alert key (`remote_agent_dead:<job_id>`,
    /// `remote_agent_unreported:<job_id>`, or `remote_queue_blocked:<job_id>:...`).
    pub key: String,
    /// The alert kind (`remote_agent_dead_letter`, `remote_agent_unreported`,
    /// or `remote_queue_admission_blocked`).
    pub kind: String,
    /// The alert subject (`task #N` or `remote job <id>`).
    pub subject: String,
    /// The fired evidence (`{job_id, task, reason, ...}`).
    pub evidence: Value,
}

/// Outcome of auto-bouncing an unattended remote task whose report was refused
/// for good (`spawn_task_remote_report_refused`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum RemoteReportRefusedOutcome {
    /// Unattended `delivered` task below the auto-revision cap: bounced to
    /// `revise` via `task.reviewed` (`revisions` incremented).
    Bounced {
        /// New task revision counter after the bounce.
        revisions: i32,
    },
    /// Task is already terminal (`cancelled`, `accepted`, `landed`, or missing).
    Terminal {
        /// Task state observed under the mission lock.
        state: String,
    },
    /// Task is no longer `delivered` on `job_id`.
    NotCurrent {
        /// Task state observed under the mission lock.
        state: String,
    },
    /// Job was attended (`attended_on` set): needs owner attention, not auto-revise.
    Attended {
        /// Current task revision counter.
        revisions: i32,
    },
    /// Automatic revision cap reached (`revisions >= max_revisions`).
    CapExhausted {
        /// Current task revision counter.
        revisions: i32,
    },
    /// Mission or resident closure rule forbids moving to `revise`.
    CannotRevise {
        /// Current task revision counter.
        revisions: i32,
    },
}

/// An assigned task its mission places on a node
/// (`objectives.placement` `remote`, Phase 3) that no node holds yet
/// ([`PostgresStore::remote_placement_assigned_waiting`]), oldest first:
/// its first delivery is a node's, so nothing on this host delivers it,
/// and the integrator dispatches it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemotePlacementTask {
    /// The task waiting for its first remote delivery.
    pub task_id: i64,
    /// Its mission.
    pub mission_id: i64,
    /// Its revision round (`0`: this is its first delivery).
    pub revisions: i32,
    /// The task's last update time (milliseconds since the epoch), the
    /// ordering key.
    pub updated_at_ms: i64,
    /// The engine its own override or its graded preset names
    /// (`mission_tasks.engine`, else `grading_presets.engine_label`);
    /// `None` for the default engine.
    pub engine: Option<String>,
    /// The model label its own override or its preset names
    /// (`mission_tasks.model_label`, else `grading_presets.model_label`);
    /// `None` to read [`Self::model`] as a profile.
    pub model_label: Option<String>,
    /// Its model profile (`mission_tasks.model`: `default` or `cheap`).
    pub model: String,
}

/// Stored node enrollment/lifecycle state in `spawn_node_state.status`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeStatus {
    /// Enrolled by token only; waiting for node key registration.
    Pending,
    /// Key pinned and eligible for heartbeats and grants (subject to drain/degraded flags).
    Active,
    /// Permanently revoked by owner admin action.
    Revoked,
}

impl NodeStatus {
    /// Canonical lowercase wire/SQL representation (`pending`, `active`, `revoked`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Active => "active",
            Self::Revoked => "revoked",
        }
    }
}

/// Completion artifacts and exit metadata recorded once a remote job finishes on a node.
#[derive(Clone, Debug, PartialEq)]
pub struct RemoteJobResult {
    /// Completion timestamp in epoch milliseconds.
    pub finished_at_ms: i64,
    /// Remote process exit code (`None` when terminated by signal or timeout without exit status).
    pub exit_code: Option<i32>,
    /// The node's result metadata object, as uploaded.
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
        /// Queue deadline timestamp in epoch milliseconds, if bounded.
        queue_deadline_ms: Option<i64>,
    },
    /// Actively leased to a node until `lease_expires_ms`.
    Leased {
        /// Node holding the current lease.
        node_id: String,
        /// Timestamp when the current attempt was leased, in epoch milliseconds.
        leased_at_ms: i64,
        /// Timestamp when the current lease expires, in epoch milliseconds.
        lease_expires_ms: i64,
    },
    /// Lease expired or node finished execution; awaiting late result upload until `grace_until_ms`.
    ResultPending {
        /// Node holding the expired lease within grace.
        node_id: String,
        /// Timestamp when the current attempt was leased, in epoch milliseconds.
        leased_at_ms: i64,
        /// Original lease expiry timestamp in epoch milliseconds.
        lease_expires_ms: i64,
        /// Grace deadline timestamp in epoch milliseconds.
        grace_until_ms: i64,
    },
    /// Completed on a node with verified result artifacts.
    Completed {
        /// Node that finished the run.
        node_id: String,
        /// Timestamp when the completed attempt was leased, if recorded.
        leased_at_ms: Option<i64>,
        /// Uploaded result metadata and artifact digests.
        completion: RemoteJobResult,
    },
    /// Taken back or routed to run locally on the primary host.
    FallbackLocal,
    /// Exhausted all attempts for a build or batch job.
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
    /// Remote job identifier owning this checkpoint.
    pub job_id: String,
    /// Monotonic lease epoch active when recorded.
    pub lease_epoch: i64,
    /// Monotonic turn sequence within `(job_id, lease_epoch)`.
    pub turn_seq: i64,
    /// Originating node identifier (`SHA-256` hex).
    pub node_id: String,
    /// Root `spawn-snapshot-v1` CAS digest (`sha256:<64hex>`).
    pub snapshot_digest: String,
    /// Verified root `spawn-tree-v1` CAS digest (`sha256:<64hex>`).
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
    /// Idempotency key preventing duplicate checkpoint writes.
    pub idempotency_key: String,
    /// Checkpoint reason (`periodic`, `pre_drain`, `preempt`, `turn_end`, `final`, `manual`).
    pub reason: String,
    /// Optional human-readable progress summary.
    #[serde(default)]
    pub summary: Option<String>,
    /// Optional delta bytes transferred for this checkpoint.
    #[serde(default)]
    pub delta_bytes: Option<i64>,
    /// Gateway Unix millisecond timestamp when committed.
    pub recorded_at_ms: i64,
}

/// A remote job as the ledger holds it.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(try_from = "RawRemoteJob")]
pub struct RemoteJob {
    /// Unique job identifier (`spawn_remote_jobs.job_id`).
    pub job_id: String,
    /// Scheduling cell identifier (`c0` by default).
    pub cell_id: String,
    /// Kind of work performed (`gate`, `gate_shadow`, `build`, `de_batch`).
    pub kind: RemoteJobKind,
    /// Dispatch priority (higher executes first).
    pub priority: i32,
    /// Associated judging identifier, if any.
    pub judging_id: Option<String>,
    /// Associated mission id, if any.
    pub mission_id: Option<i64>,
    /// Associated task id, if any.
    pub task_id: Option<i64>,
    /// Job specification payload passed to the worker node.
    pub spec: Value,
    /// Required node capabilities/tags map.
    pub requires: Value,
    /// Estimated resource cost deducted from node capacity pools.
    pub cost: Value,
    /// Baseline Git commit OID, if needed by the remote job.
    pub base_commit: Option<String>,
    /// The operator node name an attended agent job is pinned to (AR-5C);
    /// `None` for unattended jobs that run under the namespace jail.
    pub attended_on: Option<String>,
    /// Nodes that may not be leased it again.
    pub excluded_nodes: Vec<String>,
    /// Nodes it faulted on.
    pub fault_nodes: Vec<String>,
    /// Moves at every grant and every fence: only the current epoch's
    /// result is believed.
    pub lease_epoch: i64,
    /// Total execution attempts used so far.
    pub attempts: i32,
    /// Maximum attempts permitted before fallback or dead-lettering.
    pub max_attempts: i32,
    /// Timestamp when the job was first enqueued, in epoch milliseconds.
    pub enqueued_at_ms: i64,
    /// Closed lifecycle stage and stage-owned timestamps, node holder, and result.
    pub progress: RemoteJobProgress,
}

impl RemoteJob {
    /// Current lifecycle state tag derived from [`Self::progress`].
    pub const fn state(&self) -> RemoteJobState {
        self.progress.state()
    }

    /// Holder or finishing `node_id` derived from [`Self::progress`].
    pub fn node_id(&self) -> Option<&str> {
        self.progress.node_id()
    }

    /// Completion artifacts when [`Self::progress`] is [`RemoteJobProgress::Completed`].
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

fn raw_has_completion_fields(raw: &RawRemoteJob) -> bool {
    raw.finished_at_ms.is_some()
        || raw.exit_code.is_some()
        || raw.result.is_some()
        || raw.result_sha256.is_some()
        || raw.log_sha256.is_some()
        || raw.log_bytes.is_some()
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

fn forbid_active_lease_timers(raw: &RawRemoteJob, state: &str) -> Result<(), String> {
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

fn decode_remote_job_progress(raw: &mut RawRemoteJob) -> Result<RemoteJobProgress, String> {
    let prior_exclusions = !raw.excluded_nodes.is_empty();
    let has_completion = raw_has_completion_fields(raw);
    match raw.state {
        RemoteJobState::Queued => {
            if raw.node_id.is_some() {
                return Err("remote_job state queued must not have node_id".to_string());
            }
            forbid_active_lease_timers(raw, "queued")?;
            if !prior_exclusions && has_completion {
                return Err(
                    "remote_job state queued without excluded_nodes must not have completion fields"
                        .to_string(),
                );
            }
            Ok(RemoteJobProgress::Queued {
                queue_deadline_ms: raw.queue_deadline_ms,
            })
        }
        RemoteJobState::Leased => {
            if raw.grace_until_ms.is_some() {
                return Err("remote_job state leased must not have grace_until_ms".to_string());
            }
            if !prior_exclusions && has_completion {
                return Err(
                    "remote_job state leased without excluded_nodes must not have completion fields"
                        .to_string(),
                );
            }
            let node_id =
                require_non_empty(raw.node_id.as_deref(), "node_id", "leased")?.to_string();
            let leased_at_ms = raw
                .leased_at_ms
                .ok_or_else(|| "remote_job state leased requires leased_at_ms".to_string())?;
            let lease_expires_ms = raw
                .lease_expires_ms
                .ok_or_else(|| "remote_job state leased requires lease_expires_ms".to_string())?;
            Ok(RemoteJobProgress::Leased {
                node_id,
                leased_at_ms,
                lease_expires_ms,
            })
        }
        RemoteJobState::ResultPending => {
            if !prior_exclusions && has_completion {
                return Err(
                    "remote_job state result_pending without excluded_nodes must not have completion fields"
                        .to_string(),
                );
            }
            let node_id =
                require_non_empty(raw.node_id.as_deref(), "node_id", "result_pending")?.to_string();
            let leased_at_ms = raw.leased_at_ms.ok_or_else(|| {
                "remote_job state result_pending requires leased_at_ms".to_string()
            })?;
            let lease_expires_ms = raw.lease_expires_ms.ok_or_else(|| {
                "remote_job state result_pending requires lease_expires_ms".to_string()
            })?;
            let grace_until_ms = raw.grace_until_ms.ok_or_else(|| {
                "remote_job state result_pending requires grace_until_ms".to_string()
            })?;
            Ok(RemoteJobProgress::ResultPending {
                node_id,
                leased_at_ms,
                lease_expires_ms,
                grace_until_ms,
            })
        }
        RemoteJobState::Completed => decode_completed_progress(raw),
        RemoteJobState::FallbackLocal | RemoteJobState::DeadLetter => {
            let label = match raw.state {
                RemoteJobState::FallbackLocal => "fallback_local",
                _ => "dead_letter",
            };
            forbid_active_lease_timers(raw, label)?;
            if raw.node_id.is_some() && !prior_exclusions {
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
            forbid_active_lease_timers(raw, "cancelled")?;
            Ok(RemoteJobProgress::Cancelled)
        }
    }
}

fn decode_completed_progress(raw: &mut RawRemoteJob) -> Result<RemoteJobProgress, String> {
    forbid_active_lease_timers(raw, "completed")?;
    let node_id = require_non_empty(raw.node_id.as_deref(), "node_id", "completed")?.to_string();
    let finished_at_ms = raw
        .finished_at_ms
        .ok_or_else(|| "remote_job state completed requires finished_at_ms".to_string())?;
    let result = raw
        .result
        .take()
        .ok_or_else(|| "remote_job state completed requires result".to_string())?;
    if !result.is_object() {
        return Err("remote_job state completed requires result JSON object".to_string());
    }
    let result_sha256 =
        require_non_empty(raw.result_sha256.as_deref(), "result_sha256", "completed")?.to_string();
    let log_sha256 =
        require_non_empty(raw.log_sha256.as_deref(), "log_sha256", "completed")?.to_string();
    let log_bytes = raw
        .log_bytes
        .ok_or_else(|| "remote_job state completed requires log_bytes".to_string())?;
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

/// Role of a filesystem reported in a v1 node heartbeat (`beat.disks`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeDiskRole {
    /// Filesystem mounted at `/`.
    Root,
    /// Writable local data filesystem (`/data*`, `/mnt/*`, `/srv/*`, or roomy volume).
    Data,
    /// Sized RAM-backed `tmpfs`/`ramfs` filesystem (`L0`).
    Memory,
    /// Any other physical/boot mount.
    Other,
}

impl NodeDiskRole {
    /// Canonical lowercase role label matching the wire protocol and JSON API.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Root => "root",
            Self::Data => "data",
            Self::Memory => "memory",
            Self::Other => "other",
        }
    }
}

/// One mounted filesystem entry projected out of a v1 node's latest heartbeat (`beat.disks`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeDisk {
    /// Absolute mount point path (e.g. `/`, `/data00`, `/data01`).
    pub mount_point: String,
    /// Filesystem type (e.g. `ext4`, `xfs`, `tmpfs`, `apfs`).
    pub fs_type: String,
    /// Placement role (`root`, `data`, `memory`, `other`).
    pub role: NodeDiskRole,
    /// Whether the mount is read-only.
    #[serde(default)]
    pub read_only: bool,
    /// Total filesystem capacity in bytes.
    pub total_bytes: u64,
    /// Unprivileged available space in bytes.
    pub avail_bytes: u64,
    /// Used percentage (`0..=100`, matching `df` capacity semantics).
    pub used_pct: u8,
}

/// A v1 node as the ledger holds it (its key and token digest left out).
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(try_from = "RawNodeV1")]
// Each flag is its own ledger column or beat fact, set and read apart
// (no two of them make one state), so they stay plain booleans.
#[allow(clippy::struct_excessive_bools)]
pub struct NodeV1 {
    /// Human-readable unique node name.
    pub name: String,
    /// SHA-256 of its Ed25519 key, in hex; none before enrollment.
    pub node_id: Option<String>,
    /// Scheduling cell identifier (`c0` by default).
    pub cell_id: String,
    /// `pending`, `active` or `revoked`.
    pub status: NodeStatus,
    /// Whether an administrator drained this node from receiving new leases.
    pub drained: bool,
    /// Three strikes: no grants until an undrain.
    pub degraded: bool,
    /// Whether the sweeper recorded a `node.lost` alert transition for the current outage.
    pub lost_recorded: bool,
    /// Consecutive host-fault strikes accumulated by this node.
    pub host_fault_strikes: i32,
    /// Node boot identifier sent on enrollment/heartbeat.
    pub boot_id: Option<String>,
    /// Last monotonic heartbeat sequence number observed.
    pub beat_seq: i64,
    /// Timestamp of the last heartbeat in epoch milliseconds.
    pub last_beat_ms: Option<i64>,
    /// SHA-256 hex digest of the node's advertised capability specification.
    pub spec_sha256: Option<String>,
    /// Node capability specification JSON object.
    pub spec: Option<Value>,
    /// Base commits cached warmly on this node.
    pub warm_bases: Vec<String>,
    /// Power/thermal telemetry reported in heartbeats, if available.
    #[serde(default)]
    pub power: Option<Value>,
    /// The commit the node's daemon was built at, from its last beat's
    /// `build_sha` (7 to 64 lowercase hex); none from a daemon that does
    /// not send it, or before its first beat.
    #[serde(default)]
    pub build_sha: Option<String>,
    /// The node's daemon version, from its last beat's `node_version`
    /// (printable ASCII, at most 64 bytes); none when not sent.
    #[serde(default)]
    pub node_version: Option<String>,
    /// 1-minute host load average scaled by 1000 (`beat.load1_milli`), if reported.
    #[serde(default)]
    pub load1_milli: Option<u64>,
    /// Available host memory in MiB (`beat.mem_available_mb`), if reported.
    #[serde(default)]
    pub mem_available_mb: Option<u64>,
    /// The host's total memory in bytes as the node measured it
    /// (`beat.mem_total_bytes`), if reported.
    #[serde(default)]
    pub mem_total_bytes: Option<u64>,
    /// The host's available memory in bytes as the node measured it
    /// (`beat.mem_avail_bytes`, sent together with `mem_total_bytes`), if reported.
    #[serde(default)]
    pub mem_avail_bytes: Option<u64>,
    /// Free ephemeral tmpfs budget in MiB (`beat.tmpfs_budget_mb.free`), if reported.
    #[serde(default)]
    pub tmpfs_free_mb: Option<u64>,
    /// Total ephemeral tmpfs budget in MiB (`beat.tmpfs_budget_mb.total`), if reported.
    #[serde(default)]
    pub tmpfs_total_mb: Option<u64>,
    /// Available capacity pools map (`beat.capacities`), if reported.
    #[serde(default)]
    pub capacities: Option<Value>,
    /// Whether the last beat's `spec_sha256` is the ledger's: false while
    /// the node owes a new spec, when it is granted nothing.
    #[serde(default)]
    pub spec_matched: bool,
    /// The last beat's `state` (`idle`, `draining`, ...; `unknown` when the
    /// beat names none); `None` when the node has no beat object at all.
    #[serde(default)]
    pub beat_state: Option<String>,
    /// Why the node takes no new grant (`beat.unready_reasons`), sorted
    /// and distinct; empty while it is ready. Only snake-case words of at
    /// most 32 bytes are read.
    #[serde(default)]
    pub unready_reasons: Vec<String>,
    /// Whether its last beat carried a root-disk placement advisory
    /// (`beat.root_disk_misuse`, an object).
    #[serde(default)]
    pub root_disk_misuse: bool,
    /// Free agent scratch budget in MiB (`beat.scratch_budget_mb.free`), if reported.
    #[serde(default)]
    pub scratch_free_mb: Option<u64>,
    /// Total agent scratch budget in MiB (`beat.scratch_budget_mb.total`), if reported.
    #[serde(default)]
    pub scratch_total_mb: Option<u64>,
    /// Ephemeral RAM workspace budget in bytes (`beat.ephemeral_ram_budget_bytes`), if reported.
    #[serde(default)]
    pub ephemeral_ram_budget_bytes: Option<u64>,
    /// Filesystems discovered and reported in `beat.disks`, empty if unreported.
    #[serde(default)]
    pub disks: Vec<NodeDisk>,
    /// The node's auto-upgrade progress from its last beat's `upgrade`
    /// block (issue #350); `None` when the beat carries no well-formed one.
    #[serde(default)]
    pub upgrade: Option<NodeUpgrade>,
}

#[derive(Deserialize)]
// The row as stored: the same independent flags as `NodeV1`.
#[allow(clippy::struct_excessive_bools)]
struct RawNodeV1 {
    name: String,
    node_id: Option<String>,
    cell_id: String,
    status: NodeStatus,
    drained: bool,
    degraded: bool,
    lost_recorded: bool,
    host_fault_strikes: i32,
    boot_id: Option<String>,
    beat_seq: i64,
    last_beat_ms: Option<i64>,
    spec_sha256: Option<String>,
    spec: Option<Value>,
    warm_bases: Vec<String>,
    #[serde(default)]
    power: Option<Value>,
    #[serde(default)]
    build_sha: Option<String>,
    #[serde(default)]
    node_version: Option<String>,
    #[serde(default)]
    load1_milli: Option<u64>,
    #[serde(default)]
    mem_available_mb: Option<u64>,
    #[serde(default)]
    mem_total_bytes: Option<u64>,
    #[serde(default)]
    mem_avail_bytes: Option<u64>,
    #[serde(default)]
    tmpfs_free_mb: Option<u64>,
    #[serde(default)]
    tmpfs_total_mb: Option<u64>,
    #[serde(default)]
    capacities: Option<Value>,
    #[serde(default)]
    spec_matched: bool,
    #[serde(default)]
    beat_state: Option<String>,
    #[serde(default)]
    unready_reasons: Vec<String>,
    #[serde(default)]
    root_disk_misuse: bool,
    #[serde(default)]
    scratch_free_mb: Option<u64>,
    #[serde(default)]
    scratch_total_mb: Option<u64>,
    #[serde(default)]
    ephemeral_ram_budget_bytes: Option<u64>,
    #[serde(default)]
    disks: Vec<NodeDisk>,
    #[serde(default)]
    upgrade: Option<NodeUpgrade>,
}

impl TryFrom<RawNodeV1> for NodeV1 {
    type Error = String;

    fn try_from(raw: RawNodeV1) -> Result<Self, String> {
        if raw.status == NodeStatus::Active && raw.node_id.is_none() {
            return Err("active node missing node_id".to_string());
        }
        if raw.status == NodeStatus::Pending && raw.node_id.is_some() {
            return Err("pending node must not hold node_id".to_string());
        }
        if raw.host_fault_strikes < 0 {
            return Err(format!(
                "node host_fault_strikes {} must be non-negative",
                raw.host_fault_strikes
            ));
        }
        Ok(Self {
            name: raw.name,
            node_id: raw.node_id,
            cell_id: raw.cell_id,
            status: raw.status,
            drained: raw.drained,
            degraded: raw.degraded,
            lost_recorded: raw.lost_recorded,
            host_fault_strikes: raw.host_fault_strikes,
            boot_id: raw.boot_id,
            beat_seq: raw.beat_seq,
            last_beat_ms: raw.last_beat_ms,
            spec_sha256: raw.spec_sha256,
            spec: raw.spec,
            warm_bases: raw.warm_bases,
            power: raw.power,
            build_sha: raw.build_sha,
            node_version: raw.node_version,
            load1_milli: raw.load1_milli,
            mem_available_mb: raw.mem_available_mb,
            mem_total_bytes: raw.mem_total_bytes,
            mem_avail_bytes: raw.mem_avail_bytes,
            tmpfs_free_mb: raw.tmpfs_free_mb,
            tmpfs_total_mb: raw.tmpfs_total_mb,
            capacities: raw.capacities,
            spec_matched: raw.spec_matched,
            beat_state: raw.beat_state,
            unready_reasons: raw.unready_reasons,
            root_disk_misuse: raw.root_disk_misuse,
            scratch_free_mb: raw.scratch_free_mb,
            scratch_total_mb: raw.scratch_total_mb,
            ephemeral_ram_budget_bytes: raw.ephemeral_ram_budget_bytes,
            disks: raw.disks,
            upgrade: raw.upgrade,
        })
    }
}

/// The fields `nodes_v1`/`node_v1` read out of a node's last beat
/// (`spawn_node_state.beat`), each null unless well formed: `power` an
/// object, `build_sha` 7 to 64 lowercase hex, `node_version` 1 to 64
/// printable ASCII characters, non-negative integer telemetry fields
/// (`load1_milli`, `mem_available_mb`, `mem_total_bytes`, `mem_avail_bytes`,
/// `ephemeral_ram_budget_bytes`, `tmpfs_free_mb`, `tmpfs_total_mb`,
/// `scratch_free_mb`, `scratch_total_mb`), `disks` (validated array of
/// filesystem objects), and `capacities` object; `spec_matched` whether
/// there is a beat object and it names the spec the ledger holds (the
/// grant's own `v_need_spec` test, negated; never true for a node that
/// never beat, whose spec and beat are both null);
/// `beat_state` the beat's `state` (a snake-case
/// word, `unknown` when the beat holds none) and null only when there is
/// no beat object at all; `unready_reasons` always an array (its JSON
/// string elements that are snake-case words, sorted and distinct; empty
/// unless an array) and `root_disk_misuse` always a boolean (whether the
/// beat holds the object). The gateway refuses a beat with a malformed
/// one; the checks here keep a row written another way from reaching the
/// readers.
const NODE_V1_BEAT_FIELDS: &str = "jsonb_build_object(
        'power',
        case when jsonb_typeof(n.beat -> 'power') = 'object' then n.beat -> 'power' end,
        'build_sha',
        case when jsonb_typeof(n.beat -> 'build_sha') = 'string'
                  and n.beat ->> 'build_sha' ~ '^[0-9a-f]{7,64}$'
             then n.beat -> 'build_sha' end,
        'node_version',
        case when jsonb_typeof(n.beat -> 'node_version') = 'string'
                  and n.beat ->> 'node_version' ~ '^[\x20-\x7e]{1,64}$'
             then n.beat -> 'node_version' end,
        'load1_milli',
        case when jsonb_typeof(n.beat -> 'load1_milli') = 'number'
                  and (n.beat ->> 'load1_milli') ~ '^[0-9]{1,18}$'
             then n.beat -> 'load1_milli' end,
        'mem_available_mb',
        case when jsonb_typeof(n.beat -> 'mem_available_mb') = 'number'
                  and (n.beat ->> 'mem_available_mb') ~ '^[0-9]{1,18}$'
             then n.beat -> 'mem_available_mb' end,
        'mem_total_bytes',
        case when jsonb_typeof(n.beat -> 'mem_total_bytes') = 'number'
                  and (n.beat ->> 'mem_total_bytes') ~ '^[0-9]{1,18}$'
             then n.beat -> 'mem_total_bytes' end,
        'mem_avail_bytes',
        case when jsonb_typeof(n.beat -> 'mem_avail_bytes') = 'number'
                  and (n.beat ->> 'mem_avail_bytes') ~ '^[0-9]{1,18}$'
             then n.beat -> 'mem_avail_bytes' end,
        'ephemeral_ram_budget_bytes',
        case when jsonb_typeof(n.beat -> 'ephemeral_ram_budget_bytes') = 'number'
                  and (n.beat ->> 'ephemeral_ram_budget_bytes') ~ '^[0-9]{1,18}$'
             then n.beat -> 'ephemeral_ram_budget_bytes' end,
        'tmpfs_free_mb',
        case when jsonb_typeof(n.beat #> '{tmpfs_budget_mb,free}') = 'number'
                  and (n.beat #>> '{tmpfs_budget_mb,free}') ~ '^[0-9]{1,18}$'
             then n.beat #> '{tmpfs_budget_mb,free}' end,
        'tmpfs_total_mb',
        case when jsonb_typeof(n.beat #> '{tmpfs_budget_mb,total}') = 'number'
                  and (n.beat #>> '{tmpfs_budget_mb,total}') ~ '^[0-9]{1,18}$'
             then n.beat #> '{tmpfs_budget_mb,total}' end,
        'capacities',
        case when jsonb_typeof(n.beat -> 'capacities') = 'object'
             then n.beat -> 'capacities' end)
     || jsonb_build_object(
        'scratch_free_mb',
        case when jsonb_typeof(n.beat #> '{scratch_budget_mb,free}') = 'number'
                  and (n.beat #>> '{scratch_budget_mb,free}') ~ '^[0-9]{1,18}$'
             then n.beat #> '{scratch_budget_mb,free}' end,
        'scratch_total_mb',
        case when jsonb_typeof(n.beat #> '{scratch_budget_mb,total}') = 'number'
                  and (n.beat #>> '{scratch_budget_mb,total}') ~ '^[0-9]{1,18}$'
             then n.beat #> '{scratch_budget_mb,total}' end,
        'disks',
        case when jsonb_typeof(n.beat -> 'disks') = 'array'
             then coalesce(
                    (select jsonb_agg(
                              jsonb_build_object(
                                'mount_point', e.elem -> 'mount_point',
                                'fs_type', e.elem -> 'fs_type',
                                'role', e.elem -> 'role',
                                'read_only', coalesce(
                                    jsonb_typeof(e.elem -> 'read_only') = 'boolean'
                                    and (e.elem ->> 'read_only') = 'true',
                                    false
                                ),
                                'total_bytes', e.elem -> 'total_bytes',
                                'avail_bytes', e.elem -> 'avail_bytes',
                                'used_pct', e.elem -> 'used_pct'
                              )
                              order by e.ord)
                       from jsonb_array_elements(n.beat -> 'disks') with ordinality as e(elem, ord)
                      where jsonb_typeof(e.elem) = 'object'
                        and jsonb_typeof(e.elem -> 'mount_point') = 'string'
                        and (e.elem ->> 'mount_point') ~ '^/'
                        and length(e.elem ->> 'mount_point') <= 256
                        and jsonb_typeof(e.elem -> 'fs_type') = 'string'
                        and (e.elem ->> 'fs_type') ~ '^[A-Za-z0-9._-]{1,32}$'
                        and jsonb_typeof(e.elem -> 'role') = 'string'
                        and (e.elem ->> 'role') in ('root', 'data', 'memory', 'other')
                        and case when jsonb_typeof(e.elem -> 'total_bytes') = 'number'
                                      and jsonb_typeof(e.elem -> 'avail_bytes') = 'number'
                                      and (e.elem ->> 'total_bytes') ~ '^[0-9]{1,18}$'
                                      and (e.elem ->> 'avail_bytes') ~ '^[0-9]{1,18}$'
                                 then (e.elem ->> 'avail_bytes')::bigint <= (e.elem ->> 'total_bytes')::bigint
                                 else false end
                        and case when jsonb_typeof(e.elem -> 'used_pct') = 'number'
                                      and (e.elem ->> 'used_pct') ~ '^[0-9]{1,3}$'
                                 then (e.elem ->> 'used_pct')::int <= 100
                                 else false end),
                    '[]'::jsonb)
             else '[]'::jsonb end,
        'spec_matched',
        coalesce(jsonb_typeof(n.beat) = 'object'
                 and n.spec_sha256 is not distinct from (n.beat ->> 'spec_sha256'),
                 false),
        'beat_state',
        case when jsonb_typeof(n.beat) = 'object'
             then case when jsonb_typeof(n.beat -> 'state') = 'string'
                            and n.beat ->> 'state' ~ '^[a-z][a-z0-9_]{0,31}$'
                       then n.beat -> 'state'
                       else to_jsonb('unknown'::text) end end,
        'unready_reasons',
        case when jsonb_typeof(n.beat -> 'unready_reasons') = 'array'
             then coalesce(
                    (select jsonb_agg(r.reason order by r.reason)
                       from (select distinct e.elem #>> '{}' as reason
                               from jsonb_array_elements(n.beat -> 'unready_reasons') as e(elem)
                              where jsonb_typeof(e.elem) = 'string'
                                and (e.elem #>> '{}') ~ '^[a-z][a-z0-9_]{0,31}$') as r),
                    '[]'::jsonb)
             else '[]'::jsonb end,
        'root_disk_misuse',
        coalesce(jsonb_typeof(n.beat -> 'root_disk_misuse') = 'object', false)
    )
    || jsonb_build_object(
        'upgrade',
        case when jsonb_typeof(n.beat -> 'upgrade') = 'object'
              and jsonb_typeof(n.beat -> 'upgrade' -> 'seq') = 'number'
              and (n.beat -> 'upgrade' ->> 'seq') ~ '^[0-9]{1,16}$'
              and ((n.beat -> 'upgrade' ->> 'seq')::numeric between 1 and 9007199254740991)
              and jsonb_typeof(n.beat -> 'upgrade' -> 'state') = 'string'
              and (n.beat -> 'upgrade' ->> 'state') in ('upgrading', 'rolled_back')
              and jsonb_typeof(n.beat -> 'upgrade' -> 'build_sha') = 'string'
              and (n.beat -> 'upgrade' ->> 'build_sha') ~ '^[0-9a-f]{7,64}$'
              and (
                    (n.beat -> 'upgrade' ->> 'state') = 'upgrading'
                 or (jsonb_typeof(n.beat -> 'upgrade' -> 'reason') = 'string'
                     and (n.beat -> 'upgrade' ->> 'reason')
                         in ('fetch_failed', 'verify_failed', 'crash_loop', 'no_beat'))
              )
              and (
                    n.beat -> 'upgrade' -> 'reason' is null
                 or (jsonb_typeof(n.beat -> 'upgrade' -> 'reason') = 'string'
                     and (n.beat -> 'upgrade' ->> 'reason')
                         in ('fetch_failed', 'verify_failed', 'crash_loop', 'no_beat'))
              )
           then jsonb_build_object(
                  'seq', (n.beat -> 'upgrade' ->> 'seq')::bigint,
                  'state', n.beat -> 'upgrade' -> 'state',
                  'build_sha', n.beat -> 'upgrade' -> 'build_sha',
                  'reason', case when jsonb_typeof(n.beat -> 'upgrade' -> 'reason') = 'string'
                                    and (n.beat -> 'upgrade' ->> 'reason')
                                        in ('fetch_failed', 'verify_failed', 'crash_loop', 'no_beat')
                               then n.beat -> 'upgrade' -> 'reason' end)
        end)";

/// `POST /node/v1/enroll`'s call: the token's digest, the node's new key,
/// its boot id and its spec (hashed by the gateway).
#[derive(Clone, Copy, Debug)]
pub struct NodeEnroll<'a> {
    /// SHA-256 digest of the single-use enrollment token presented by the node.
    pub token_sha256: &'a [u8; 32],
    /// 32-byte Ed25519 public key to bind to the enrolled node.
    pub pubkey: &'a [u8; 32],
    /// Boot identifier reported by the enrolling node process.
    pub boot_id: &'a str,
    /// SHA-256 hex digest of `spec`.
    pub spec_sha256: &'a str,
    /// Node capability specification JSON payload.
    pub spec: &'a Value,
}

/// A gateway call's answer, and whether its transaction committed (the
/// caller's check of the answer passed).
#[derive(Clone, Debug, PartialEq)]
pub struct Committed<T> {
    /// Decoded SQL function response returned prior to signature verification.
    pub answer: T,
    /// True if the verify closure passed and the database transaction committed.
    pub committed: bool,
}

/// An owner's change of a v1 node (`spawn_node_admin`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeAction {
    /// Stop granting new remote jobs while allowing in-flight leases to drain.
    Drain,
    /// Also clears `degraded` and the strikes.
    Undrain,
    /// Fences everything it holds; the name is never enrolled again.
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

/// What a node's result comes to before the gateway stores a byte of it
/// (`spawn_node_gw_result_preflight`, read only).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultPreflight {
    /// The node completed the job at that epoch with this very result
    /// (judged since or not): answered as it was, nothing stored.
    Acked,
    /// The node holds that epoch's lease: the result is stored, then
    /// completed.
    Accept,
    /// The node completed that epoch with another result: refused once its
    /// body checks, nothing stored.
    Conflict,
    /// The lease is not the node's (moved, requeued, another node's, no
    /// such job, the node not active): refused, nothing stored.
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

/// Where a job judged a node's fault goes (`spawn_remote_job_fault`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FaultNext {
    /// To another node (this one excluded), while attempts remain.
    Queued,
    /// Reassigned to run locally on the primary host.
    FallbackLocal,
    /// Exhausted all retry attempts; moved to terminal dead-letter state.
    DeadLetter,
    /// The row stays completed.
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

/// Strike count recorded by a non-poison applied [`FaultOutcome`] (`>= 1`).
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

    /// Positive strike count after this fault was applied.
    pub const fn strikes(self) -> i32 {
        self.strikes
    }

    /// Whether this strike count crossed [`Self::DEGRADED_THRESHOLD`].
    pub const fn degraded(self) -> bool {
        self.strikes >= Self::DEGRADED_THRESHOLD
    }
}

/// Default silent-node threshold before recording `node.lost` (ms).
pub const DEFAULT_NODE_LOST_MS: i64 = 30_000;
/// Default remote-job lease duration (ms).
pub const DEFAULT_NODE_LEASE_TTL_MS: i64 = 30_000;
/// Default `result_pending` grace window after lease expiry (ms).
pub const DEFAULT_NODE_GRACE_MS: i64 = 30_000;
/// Minimum allowed `lost_ms` failover policy bound (ms).
pub const MIN_NODE_LOST_MS: i64 = 10_000;
/// Minimum allowed `lease_ttl_ms` failover policy bound (ms).
pub const MIN_NODE_LEASE_TTL_MS: i64 = 15_000;
/// Minimum allowed `grace_ms` failover policy bound (ms).
pub const MIN_NODE_GRACE_MS: i64 = 5_000;
/// Maximum allowed bound for any node failover policy timer (ms).
pub const MAX_NODE_FAILOVER_MS: i64 = 300_000;

/// Fleet-wide failover timers read by `spawn_node_gw_beat` and `spawn_node_sweep`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeFailoverPolicy {
    /// Heartbeat silence window before `spawn_node_sweep` emits `node.lost` (ms).
    pub lost_ms: i64,
    /// Remote-job lease duration issued and renewed by `spawn_node_gw_beat` (ms).
    pub lease_ttl_ms: i64,
    /// `result_pending` grace window before `spawn_node_sweep` fences an overdue lease (ms).
    pub grace_ms: i64,
    /// Epoch ms when row `id = 1` was last updated (`0` for the schema seed).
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

/// A node's auto-upgrade phase as its latest beat reports it (issue #350).
/// The wire words are the protocol's closed vocabulary
/// (`spawn_node_proto::heartbeat::UpgradeState`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeUpgradeState {
    /// The node is fetching, verifying, staging or installing the offer.
    Upgrading,
    /// The upgrade failed and the node is back on (or staying on) the old build.
    RolledBack,
}

/// The closed failure-reason vocabulary of a rolled-back upgrade.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeUpgradeReason {
    /// Fetching the release assets failed.
    FetchFailed,
    /// A checksum verification failed.
    VerifyFailed,
    /// The new binary crashed repeatedly.
    CrashLoop,
    /// The upgrading node stopped beating within the 120 s window.
    NoBeat,
}

impl NodeUpgradeReason {
    /// The snake-case wire word used in beats and the ledger.
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::FetchFailed => "fetch_failed",
            Self::VerifyFailed => "verify_failed",
            Self::CrashLoop => "crash_loop",
            Self::NoBeat => "no_beat",
        }
    }

    /// The exact human text for fleet visibility; `no_beat` expands to
    /// `no beat within 120 s` (the brief's contract string).
    pub fn human(self) -> &'static str {
        match self {
            Self::FetchFailed => "fetch failed",
            Self::VerifyFailed => "verify failed",
            Self::CrashLoop => "crash loop",
            Self::NoBeat => "no beat within 120 s",
        }
    }
}

/// The strict projection of a beat's optional `upgrade` block:
/// [`NODE_V1_BEAT_FIELDS`] cleans it with the same grammar as
/// `spawn_node_beat_valid`, so a malformed block reads as `None`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeUpgrade {
    /// The monotonic release sequence this upgrade belongs to.
    pub seq: u64,
    /// The node's current upgrade phase.
    pub state: NodeUpgradeState,
    /// The target release's build SHA (7..=64 lowercase hex).
    pub build_sha: String,
    /// The closed failure reason; the ledger requires one for `rolled_back`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<NodeUpgradeReason>,
}

/// The single active fleet release row (`spawn_node_release`, singleton
/// `id = 1`), written only by the owner through `spawn_node_set_release`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeRelease {
    /// Monotonic sequence from `spawn_node_release_seq`; never reused,
    /// even after `spawn_node_clear_release`.
    pub seq: i64,
    /// Release tag matching `^v?[A-Za-z0-9._-]{1,64}$`.
    pub tag: String,
    /// Release build SHA: 7..=64 lowercase hex.
    pub build_sha: String,
    /// Platform key (`linux/amd64`, `linux/arm64`, `darwin/arm64`) to
    /// `sha256:<64 lowercase hex>` asset digest.
    pub assets: BTreeMap<String, String>,
    /// Epoch milliseconds of the last set.
    #[serde(default)]
    pub updated_at_ms: i64,
}

impl NodeRelease {
    /// The staged digest for a canonical platform key, e.g. `linux/amd64`.
    pub fn platform_digest(&self, platform: &str) -> Option<&str> {
        self.assets.get(platform).map(String::as_str)
    }

    /// Every referenced asset digest (`sha256:<hex>`), for GC protection.
    pub fn asset_digests(&self) -> impl Iterator<Item = &str> {
        self.assets.values().map(String::as_str)
    }
}

/// Local validation of an owner release publish, mirroring
/// `spawn_node_set_release` so the CLI fails before touching the ledger.
fn validate_node_release_inputs(
    tag: &str,
    build_sha: &str,
    assets: &BTreeMap<String, String>,
) -> Result<(), StoreError> {
    let tag_body = tag.strip_prefix('v').unwrap_or(tag);
    let tag_ok = (1..=64).contains(&tag_body.len())
        && tag_body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !tag_ok {
        return Err(StoreError::Backend(format!(
            "release tag {tag:?} must match ^v?[A-Za-z0-9._-]{{1,64}}$"
        )));
    }
    let sha_ok = (7..=64).contains(&build_sha.len())
        && build_sha
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'));
    if !sha_ok {
        return Err(StoreError::Backend(
            "release build_sha must be 7..=64 lowercase hex".to_string(),
        ));
    }
    if !(1..=16).contains(&assets.len()) {
        return Err(StoreError::Backend(
            "release assets must contain 1..=16 platform entries".to_string(),
        ));
    }
    let token_ok = |part: &str| {
        (1..=64).contains(&part.len())
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    for (platform, digest) in assets {
        let mut parts = platform.split('/');
        let (Some(os), Some(arch), None) = (parts.next(), parts.next(), parts.next()) else {
            return Err(StoreError::Backend(format!(
                "release asset platform {platform:?} must be `os/arch`"
            )));
        };
        if !token_ok(os) || !token_ok(arch) {
            return Err(StoreError::Backend(format!(
                "release asset platform {platform:?} has an invalid os/arch token"
            )));
        }
        let Some(hex) = digest.strip_prefix("sha256:") else {
            return Err(StoreError::Backend(format!(
                "release asset {platform} digest must start with `sha256:`"
            )));
        };
        let digest_ok = hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'));
        if !digest_ok {
            return Err(StoreError::Backend(format!(
                "release asset {platform} digest must be sha256:<64 lowercase hex>"
            )));
        }
    }
    Ok(())
}

/// Closed outcome of judging a completed remote job as a host fault (`spawn_remote_job_fault`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultOutcome {
    /// Job was not completed at that lease epoch or had already been judged.
    NotApplied,
    /// Fault judging applied cleanly at the requested epoch.
    Applied {
        /// Where the job transitioned next (`queued`, `fallback_local`, `dead_letter`, or `keep`).
        next: FaultNext,
        /// True when a prior node already faulted on the same job (earlier strikes refunded).
        poison: bool,
        /// Strike state if this fault recorded a strike (`None` when `strike == false` or `poison`).
        strike: Option<FaultStrike>,
    },
}

impl FaultOutcome {
    /// Whether this fault judgement applied at the requested lease epoch.
    pub const fn is_applied(self) -> bool {
        matches!(self, Self::Applied { .. })
    }

    /// Destination state after an applied fault, or `None` when not applied.
    pub const fn next(self) -> Option<FaultNext> {
        match self {
            Self::NotApplied => None,
            Self::Applied { next, .. } => Some(next),
        }
    }

    /// Whether the fault was classified as a poison-pill job.
    pub const fn is_poison(self) -> bool {
        matches!(self, Self::Applied { poison: true, .. })
    }

    /// Strike state recorded for the faulted node, if any.
    pub const fn strike(self) -> Option<FaultStrike> {
        match self {
            Self::NotApplied => None,
            Self::Applied { strike, .. } => strike,
        }
    }
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum FaultOutcomeField {
    Ok,
    Next,
    Poison,
    Strikes,
    Degraded,
}

fn decode_fault_outcome(
    ok: bool,
    next: Option<FaultNext>,
    poison: Option<bool>,
    strikes: Option<i32>,
    degraded: Option<bool>,
) -> Result<FaultOutcome, String> {
    if !ok {
        if next.is_some() || poison.is_some() || strikes.is_some() || degraded.is_some() {
            return Err(
                "fault outcome ok=false must not carry next, poison, strikes, or degraded"
                    .to_string(),
            );
        }
        return Ok(FaultOutcome::NotApplied);
    }
    let next = next.ok_or_else(|| "fault outcome ok=true missing next".to_string())?;
    let poison = poison.ok_or_else(|| "fault outcome ok=true missing poison".to_string())?;
    let degraded = degraded.ok_or_else(|| "fault outcome ok=true missing degraded".to_string())?;
    if poison {
        if next == FaultNext::Queued {
            return Err("poison fault outcome must not transition to queued".to_string());
        }
        if strikes.is_some() || degraded {
            return Err("poison fault outcome must not carry strikes or degraded".to_string());
        }
        return Ok(FaultOutcome::Applied {
            next,
            poison: true,
            strike: None,
        });
    }
    if let Some(count) = strikes {
        let strike = FaultStrike::new(count)
            .ok_or_else(|| format!("applied fault outcome strikes {count} must be positive"))?;
        if degraded != strike.degraded() {
            return Err(format!(
                "fault outcome degraded={degraded} inconsistent with strikes={count}"
            ));
        }
        Ok(FaultOutcome::Applied {
            next,
            poison: false,
            strike: Some(strike),
        })
    } else {
        if degraded {
            return Err(
                "applied fault outcome without strikes must not report degraded=true".to_string(),
            );
        }
        Ok(FaultOutcome::Applied {
            next,
            poison: false,
            strike: None,
        })
    }
}

struct FaultOutcomeVisitor;

impl<'de> serde::de::Visitor<'de> for FaultOutcomeVisitor {
    type Value = FaultOutcome;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a fault outcome JSON object")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        use serde::de;
        let mut ok: Option<bool> = None;
        let mut next: Option<Option<FaultNext>> = None;
        let mut poison: Option<Option<bool>> = None;
        let mut strikes: Option<Option<i32>> = None;
        let mut degraded: Option<Option<bool>> = None;
        while let Some(field) = map.next_key::<FaultOutcomeField>()? {
            match field {
                FaultOutcomeField::Ok if ok.is_none() => ok = Some(map.next_value()?),
                FaultOutcomeField::Next if next.is_none() => next = Some(map.next_value()?),
                FaultOutcomeField::Poison if poison.is_none() => poison = Some(map.next_value()?),
                FaultOutcomeField::Strikes if strikes.is_none() => {
                    strikes = Some(map.next_value()?);
                }
                FaultOutcomeField::Degraded if degraded.is_none() => {
                    degraded = Some(map.next_value()?);
                }
                FaultOutcomeField::Ok => return Err(de::Error::duplicate_field("ok")),
                FaultOutcomeField::Next => return Err(de::Error::duplicate_field("next")),
                FaultOutcomeField::Poison => return Err(de::Error::duplicate_field("poison")),
                FaultOutcomeField::Strikes => return Err(de::Error::duplicate_field("strikes")),
                FaultOutcomeField::Degraded => return Err(de::Error::duplicate_field("degraded")),
            }
        }
        let ok = ok.ok_or_else(|| de::Error::missing_field("ok"))?;
        decode_fault_outcome(
            ok,
            next.flatten(),
            poison.flatten(),
            strikes.flatten(),
            degraded.flatten(),
        )
        .map_err(de::Error::custom)
    }
}

impl<'de> Deserialize<'de> for FaultOutcome {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(FaultOutcomeVisitor)
    }
}

/// What a sweep did: leases now waiting for a result, leases fenced after
/// their grace, nodes recorded lost, and a correlated fleet cohort deferred
/// inside the gateway-restart grace band (Stream A4 Scenario 6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct SweepOutcome {
    /// Leases transitioned to `result_pending` awaiting grace completion.
    pub waiting: i64,
    /// Expired leases fenced after their grace period elapsed.
    pub fenced: i64,
    /// Nodes marked `lost` after missing their heartbeat threshold.
    pub lost: i64,
    /// Active nodes in a correlated stale cohort deferred this pass because
    /// the stall matches a brief control-plane/gateway restart rather than
    /// independent crashes (the SQL `node.restart_grace` event carries the
    /// cohort detail).
    #[serde(default)]
    pub restart_grace: i64,
}

fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, StoreError> {
    serde_json::from_value(value).map_err(|error| StoreError::Backend(error.to_string()))
}

/// Every active agent job Home's and Fleet's agent views need
/// ([`PostgresStore::home_remote_agents`]): `leased` jobs always show because
/// they hold a node slot; a `queued` job shows only when it names no task or
/// its task is still executable (`assigned`/`delivered`/`revise`), so an
/// orphan queue entry whose task was cancelled/landed is not drawn as a
/// zombie "queued" thread (#748). Home's board reads these sessions from
/// nowhere else: a remote worker has no local fleet row, so without them it
/// is invisible while it works. The authoritative agent and session are the
/// mission task's (`mission_tasks.agent_id/session_id`): a task delivery's job
/// spec does not carry them, so reading only `spec ->> 'agent_id'` left the
/// resident behind an empty `agent_id`. The mission and task text come along
/// so the serve layer names them with the same label rules as the board;
/// `resident_name` is set when the task's agent is a registered resident.
const HOME_REMOTE_AGENTS: &str = r"
select coalesce(jsonb_agg(jsonb_build_object(
           'job_id', j.job_id,
           'state', j.state,
           'session_id', coalesce(nullif(mt.session_id, ''), j.spec ->> 'session_id'),
           'agent_id', coalesce(nullif(mt.agent_id, ''), j.spec ->> 'agent_id'),
           'node', n.name,
           'node_id', j.node_id,
           'engine', jsonb_extract_path_text(j.spec, 'inputs', 'engine'),
           'model', jsonb_extract_path_text(j.spec, 'inputs', 'model'),
           'leased_at_ms', j.leased_at_ms,
           'enqueued_at_ms', j.enqueued_at_ms,
           'lease_expires_ms', j.lease_expires_ms,
           'queue_deadline_ms', j.queue_deadline_ms,
           'mission_id', j.mission_id,
           'task_id', j.task_id,
           'task_kind', mt.kind,
           'task_state', mt.state,
           'task_brief', mt.brief,
           'task_objective', mt.objective,
           'mission_text', mm.text,
           'mission_sources', mm.sources,
           'resident_name', mr.name
       ) order by j.state, coalesce(j.leased_at_ms, j.enqueued_at_ms), j.job_id), '[]'::jsonb)
  from spawn_remote_jobs j
  left join spawn_node_state n on n.node_id = j.node_id
  left join mission_tasks mt on mt.id = j.task_id
  left join mission_missions mm on mm.id = j.mission_id
  left join mission_residents mr
    on mr.agent_id = coalesce(nullif(mt.agent_id, ''), nullif(j.spec ->> 'agent_id', ''))
 where j.kind = 'agent'
   and (j.state = 'leased'
        or (j.state = 'queued'
            and (mt.state is null or mt.state in ('assigned', 'delivered', 'revise'))))";

/// The remote job each open task waits on now
/// ([`PostgresStore::home_task_jobs`]): the delivery's canonical agent job
/// (`spawn_task_remote_job`, which walks recovery successors) and the
/// latest gate job of the task, each with the lease, retry time and node
/// Home needs to tell "being worked on" from "nobody will pick it up".
/// Only open tasks are read; a landed or cancelled task's dead letter is
/// history. Whether the task is even a stall is the board's to say: its task
/// state and its mission's halt/pause are already on `/api/missions`.
const HOME_TASK_JOBS: &str = r"
select coalesce(jsonb_agg(jsonb_build_object(
         'task', r.task, 'kind', r.kind, 'job', r.job,
         'state', r.job_state, 'attempts', r.attempts, 'max_attempts', r.max_attempts,
         'node', r.node, 'enqueued_at_ms', r.enqueued_at_ms,
         'leased_at_ms', r.leased_at_ms, 'lease_expires_ms', r.lease_expires_ms,
         'grace_until_ms', r.grace_until_ms, 'queue_deadline_ms', r.queue_deadline_ms,
         'finished_at_ms', r.finished_at_ms, 'timeout_ms', r.timeout_ms)
       order by r.task, r.kind), '[]'::jsonb)
  from (
      select k.id as task, 'agent' as kind, j.job_id as job, j.state as job_state,
             j.attempts, j.max_attempts, coalesce(n.name, j.node_id) as node,
             j.enqueued_at_ms, j.leased_at_ms, j.lease_expires_ms, j.grace_until_ms,
             j.queue_deadline_ms, j.finished_at_ms,
             case when jsonb_typeof(j.spec -> 'timeout_s') = 'number'
                  then (j.spec ->> 'timeout_s')::bigint * 1000 end as timeout_ms
        from mission_tasks k
        cross join lateral (select spawn_task_remote_job(k.id) as job_id) c
        join spawn_remote_jobs j on j.job_id = c.job_id and j.kind = 'agent'
        left join spawn_node_state n on n.node_id = j.node_id
       where k.state not in ('landed', 'cancelled')
      union all
      select k.id, 'gate', g.job_id, g.state,
             g.attempts, g.max_attempts, coalesce(n.name, g.node_id),
             g.enqueued_at_ms, g.leased_at_ms, g.lease_expires_ms, g.grace_until_ms,
             g.queue_deadline_ms, g.finished_at_ms,
             case when jsonb_typeof(g.spec -> 'timeout_s') = 'number'
                  then (g.spec ->> 'timeout_s')::bigint * 1000 end
        from mission_tasks k
        cross join lateral (
            select j.* from spawn_remote_jobs j
             where j.task_id = k.id and j.kind in ('gate', 'gate_shadow')
             order by j.enqueued_at_ms desc, j.job_id desc limit 1) g
        left join spawn_node_state n on n.node_id = g.node_id
       where k.state not in ('landed', 'cancelled')
  ) r";
impl PostgresStore {
    /// One gateway function in a transaction of its own, verify-then-commit
    /// (design §4.2 step 7): `commit` sees the answer; true commits, false
    /// (a bad signature) rolls everything the call did back.
    fn gateway_call<T>(
        &self,
        sql: &str,
        params: &crate::Params<'_>,
        commit: impl FnOnce(&T) -> bool,
    ) -> Result<Committed<T>, StoreError>
    where
        T: for<'a> postgres::types::FromSql<'a>,
    {
        let mut client = self.lock();
        let mut transaction = client.transaction().map_err(|error| backend(&error))?;
        let answer: T = transaction
            .query_one(sql, params)
            .map_err(|error| backend(&error))?
            .get(0);
        let committed = commit(&answer);
        if committed {
            transaction.commit()
        } else {
            transaction.rollback()
        }
        .map_err(|error| backend(&error))?;
        Ok(Committed { answer, committed })
    }

    /// `POST /node/v1/enroll` (`spawn_node_gw_enroll`): consumes the token
    /// and pins the key. The answer: `{ok, name, node_id, cell_id,
    /// server_time_ms}` or `{ok: false, error}` (`bad_request`,
    /// `bad_token`, `key_in_use`).
    pub fn node_gw_enroll(
        &self,
        enroll: &NodeEnroll<'_>,
        commit: impl FnOnce(&Value) -> bool,
    ) -> Result<Committed<Value>, StoreError> {
        self.gateway_call(
            "select spawn_node_gw_enroll($1, $2, $3, $4, $5)",
            &[
                &enroll.token_sha256.as_slice(),
                &enroll.pubkey.as_slice(),
                &enroll.boot_id,
                &enroll.spec_sha256,
                enroll.spec,
            ],
            commit,
        )
    }

    /// `POST /node/v1/heartbeat` (`spawn_node_gw_beat`): renews, fences and
    /// grants (at most two a beat). The answer carries `pubkey` (standard
    /// base64) whenever the node is known, for the signature check.
    pub fn node_gw_beat(
        &self,
        node_id: &str,
        boot_id: &str,
        seq: i64,
        beat: &Value,
        commit: impl FnOnce(&Value) -> bool,
    ) -> Result<Committed<Value>, StoreError> {
        self.gateway_call(
            "select spawn_node_gw_beat($1, $2, $3, $4)",
            &[&node_id, &boot_id, &seq, beat],
            commit,
        )
    }

    /// `POST /node/v1/spec` (`spawn_node_gw_spec`): `{ok, changed, pubkey}`
    /// or `{ok: false, error}` (`beat_first` when the boot is not the
    /// node's current one).
    pub fn node_gw_spec(
        &self,
        node_id: &str,
        boot_id: &str,
        spec_sha256: &str,
        spec: &Value,
        commit: impl FnOnce(&Value) -> bool,
    ) -> Result<Committed<Value>, StoreError> {
        self.gateway_call(
            "select spawn_node_gw_spec($1, $2, $3, $4)",
            &[&node_id, &boot_id, &spec_sha256, spec],
            commit,
        )
    }

    /// `POST /node/v1/jobs/<job_id>/result` (`spawn_node_gw_result`): true
    /// when this call, or an identical earlier one, completed the job at
    /// `lease_epoch`; false when the lease moved (`409 lease_fenced`).
    pub fn node_gw_result(
        &self,
        node_id: &str,
        job_id: &str,
        lease_epoch: i64,
        result: &Value,
        commit: impl FnOnce(&bool) -> bool,
    ) -> Result<Committed<bool>, StoreError> {
        self.gateway_call(
            "select spawn_node_gw_result($1, $2, $3, $4)",
            &[&node_id, &job_id, &lease_epoch, result],
            commit,
        )
    }

    /// What node `node_id`'s result for `job_id` at `lease_epoch`, its
    /// metadata line hashing to `result_sha256`, comes to
    /// (`spawn_node_gw_result_preflight`, read only): the gateway asks
    /// before it takes spool room or writes a file.
    pub fn node_gw_result_preflight(
        &self,
        node_id: &str,
        job_id: &str,
        lease_epoch: i64,
        result_sha256: &str,
    ) -> Result<ResultPreflight, StoreError> {
        let answer: String = self
            .query_one(
                "select spawn_node_gw_result_preflight($1, $2, $3, $4)",
                &[&node_id, &job_id, &lease_epoch, &result_sha256],
            )?
            .get(0);
        ResultPreflight::parse(&answer)
            .ok_or_else(|| StoreError::Corrupt(format!("result preflight {answer:?}")))
    }

    /// `POST /node/v1/agent-events` (`spawn_node_gw_agent_events`): idempotent
    /// incremental `agent.observed` ingest for a remote node's local terminal,
    /// authoritatively prefixed with `<node_name>/<terminal>`.
    pub fn node_gw_agent_events(
        &self,
        node_id: &str,
        boot_id: &str,
        terminal: &str,
        payload: &Value,
        commit: impl FnOnce(&Value) -> bool,
    ) -> Result<Committed<Value>, StoreError> {
        self.gateway_call(
            "select spawn_node_gw_agent_events($1, $2, $3, $4)",
            &[&node_id, &boot_id, &terminal, payload],
            commit,
        )
    }

    /// CAS sync authorization (`spawn_node_gw_cas_auth`): verify node identity,
    /// current boot id, and active lease ownership `(job_id, lease_epoch)`.
    pub fn node_gw_cas_auth(
        &self,
        node_id: &str,
        boot_id: &str,
        job_id: &str,
        lease_epoch: i64,
        write: bool,
        commit: impl FnOnce(&Value) -> bool,
    ) -> Result<Committed<Value>, StoreError> {
        self.gateway_call(
            "select spawn_node_gw_cas_auth($1, $2, $3, $4, $5)",
            &[&node_id, &boot_id, &job_id, &lease_epoch, &write],
            commit,
        )
    }

    /// `POST /node/v1/jobs/<job_id>/checkpoint` (`spawn_node_gw_checkpoint`):
    /// verify-then-commit durable workspace checkpoint fenced on `(job_id, lease_epoch)`.
    pub fn node_gw_checkpoint(
        &self,
        node_id: &str,
        boot_id: &str,
        job_id: &str,
        lease_epoch: i64,
        checkpoint: &Value,
        commit: impl FnOnce(&Value) -> bool,
    ) -> Result<Committed<Value>, StoreError> {
        self.gateway_call(
            "select spawn_node_gw_checkpoint($1, $2, $3, $4, $5)",
            &[&node_id, &boot_id, &job_id, &lease_epoch, checkpoint],
            commit,
        )
    }

    /// `spawn node enroll-token <name>` (owner only): store a one-time
    /// token's digest, good `ttl_ms` (1 s to 10 min). Returns when it
    /// expires. Refused for a P1-joined or a revoked name.
    pub fn node_enroll_token(
        &self,
        name: &str,
        cell_id: Option<&str>,
        token_sha256: &[u8; 32],
        ttl_ms: i64,
    ) -> Result<i64, StoreError> {
        Ok(self
            .query_one(
                "select spawn_node_enroll_token($1, $2, $3, $4)",
                &[&name, &cell_id, &token_sha256.as_slice(), &ttl_ms],
            )?
            .get(0))
    }

    /// `spawn node drain|undrain|revoke` of a v1 node (owner only): false
    /// when it was so already.
    pub fn node_admin(&self, name: &str, action: NodeAction) -> Result<bool, StoreError> {
        Ok(self
            .query_one(
                "select spawn_node_admin($1, $2)",
                &[&name, &action.as_str()],
            )?
            .get(0))
    }

    /// The level-triggered sweep (owner only), from the integrator's pass.
    pub fn node_sweep(&self) -> Result<SweepOutcome, StoreError> {
        decode(self.query_json("select spawn_node_sweep()", &[])?)
    }

    /// The closed admission blockers for Queued agent jobs with zero attempts
    /// that have passed their `queue_deadline_ms` (Stream A4 Scenario 6).
    /// Each row is the SQL `spawn_remote_queue_blockers()` report: the job
    /// facts plus a `blocker` object shaped as the Rust
    /// `QueueAdmissionBlocker` ADT (`kind` tag + variant fields) and a
    /// human `detail`. The CLI maps the `blocker` value into the ADT and
    /// raises a deduped alert naming the exact missing capability instead of
    /// a generic `task_stalled`.
    pub fn queue_admission_blockers(&self) -> Result<Vec<Value>, StoreError> {
        let value = self.query_json("select spawn_remote_queue_blockers()", &[])?;
        Ok(value.as_array().cloned().unwrap_or_default())
    }

    /// Controlled, auditable auto-recovery of degraded nodes
    /// (`spawn_node_auto_undegrade`, owner only), driven once per loop /
    /// integrator pass with the healthy-cooldown in milliseconds
    /// (`SPAWN_NODE_DEGRADED_COOLDOWN_SECS`, default 900 s). Clears
    /// `degraded` + strikes for a node whose build/spec changed since the
    /// degradation flip (condition A) or whose fresh ready beats persisted
    /// through the cooldown with no loss (condition B), and records a
    /// `node.auto_undegraded` event per recovery. Returns the raw jsonb
    /// `{ok, recovered: [{name, node_id, reason}], count}` for the caller's
    /// log lines.
    pub fn node_auto_undegrade(&self, cooldown_ms: i64) -> Result<Value, StoreError> {
        self.query_json("select spawn_node_auto_undegrade($1)", &[&cooldown_ms])
    }

    /// The control-stream watermark the dispatcher decides from: the max
    /// `spawn_events.id` of `control.recorded` events only. The global
    /// [`PostgresStore::watermark_status`] frontier also advances on the
    /// high-frequency `node.recorded` heartbeats (a node beats every ~5 s,
    /// and against a remote PG each statement is a ~194 ms RTT), which made
    /// the idle dispatch pass run its ~33 serial reads every loop interval
    /// for nothing (production `loop: slow pass … dispatch 6403 ms`). The
    /// dispatch Step gates on this frontier instead; node heartbeats alone no
    /// longer wake the heavy planning pass.
    pub fn control_watermark(&self) -> Result<i64, StoreError> {
        Ok(self
            .query_one(
                "select coalesce(max(id), 0) from spawn_events \
                 where event_name = 'control.recorded'",
                &[],
            )?
            .get(0))
    }

    /// Repair signals for the integrator's bounded auto-resume of an
    /// abort-streak-halted mission (`spawn_mission_auto_resume_signals`):
    /// `{source, source_moved, node_recovered, runnable_nodes}` counting only
    /// events after `halt_at_ms` plus current active runnable nodes.
    pub fn mission_auto_resume_signals(
        &self,
        mission_id: i64,
        halt_at_ms: i64,
    ) -> Result<Value, StoreError> {
        self.query_json(
            "select spawn_mission_auto_resume_signals($1, $2)",
            &[&mission_id, &halt_at_ms],
        )
    }

    /// Read the active node failover policy row (`id = 1`), falling back to
    /// compressed defaults (`30s / 30s / 30s`) if the singleton row is absent.
    pub fn node_failover_policy(&self) -> Result<NodeFailoverPolicy, StoreError> {
        decode(self.query_json(
            "select coalesce( \
                 (select jsonb_build_object( \
                      'lost_ms', lost_ms, \
                      'lease_ttl_ms', lease_ttl_ms, \
                      'grace_ms', grace_ms, \
                      'updated_at_ms', updated_at_ms) \
                    from spawn_node_failover_policy where id = 1), \
                 jsonb_build_object( \
                     'lost_ms', 30000, \
                     'lease_ttl_ms', 30000, \
                     'grace_ms', 30000, \
                     'updated_at_ms', 0))",
            &[],
        )?)
    }

    /// Tune the fleet-wide node failover policy (owner only). Validates local
    /// bounds before invoking `spawn_node_set_failover_policy`.
    pub fn set_node_failover_policy(
        &self,
        lost_ms: i64,
        lease_ttl_ms: i64,
        grace_ms: i64,
    ) -> Result<NodeFailoverPolicy, StoreError> {
        if !(MIN_NODE_LOST_MS..=MAX_NODE_FAILOVER_MS).contains(&lost_ms) {
            return Err(StoreError::Backend(format!(
                "lost_ms ({lost_ms}) must be within {MIN_NODE_LOST_MS}..={MAX_NODE_FAILOVER_MS}"
            )));
        }
        if !(MIN_NODE_LEASE_TTL_MS..=MAX_NODE_FAILOVER_MS).contains(&lease_ttl_ms) {
            return Err(StoreError::Backend(format!(
                "lease_ttl_ms ({lease_ttl_ms}) must be within {MIN_NODE_LEASE_TTL_MS}..={MAX_NODE_FAILOVER_MS}"
            )));
        }
        if !(MIN_NODE_GRACE_MS..=MAX_NODE_FAILOVER_MS).contains(&grace_ms) {
            return Err(StoreError::Backend(format!(
                "grace_ms ({grace_ms}) must be within {MIN_NODE_GRACE_MS}..={MAX_NODE_FAILOVER_MS}"
            )));
        }
        decode(self.query_json(
            "select spawn_node_set_failover_policy($1, $2, $3)",
            &[&lost_ms, &lease_ttl_ms, &grace_ms],
        )?)
    }

    /// Read the active node release ledger row (`id = 1`), or `None` when
    /// the owner has never published one or has cleared it (`release off`).
    pub fn node_release(&self) -> Result<Option<NodeRelease>, StoreError> {
        self.query_opt_json(
            "select jsonb_build_object('seq', seq, 'tag', tag, 'build_sha', build_sha, \
             'assets', assets, 'updated_at_ms', updated_at_ms) \
               from spawn_node_release where id = 1",
            &[],
        )?
        .map(decode)
        .transpose()
    }

    /// Publish or replace the active node release (owner only). Local
    /// validation mirrors the SQL setter; `spawn_node_set_release` is the
    /// authority and stamps the next monotonic sequence. The CLI stages all
    /// asset bytes before calling this, so the ledger row is the last thing
    /// that becomes visible.
    pub fn set_node_release(
        &self,
        tag: &str,
        build_sha: &str,
        assets: &BTreeMap<String, String>,
    ) -> Result<NodeRelease, StoreError> {
        validate_node_release_inputs(tag, build_sha, assets)?;
        let assets_json =
            serde_json::to_value(assets).map_err(|error| StoreError::Backend(error.to_string()))?;
        decode(self.query_json(
            "select spawn_node_set_release($1, $2, $3)",
            &[&tag, &build_sha, &assets_json],
        )?)
    }

    /// Clear the active node release (owner only). Returns the cleared
    /// row's sequence, or `None` when no row existed. The sequence itself is
    /// never reset, so stale `rolled_back` beats cannot collide with a
    /// future release of the same number.
    pub fn clear_node_release(&self) -> Result<Option<i64>, StoreError> {
        let value = self.query_json("select spawn_node_clear_release()", &[])?;
        Ok(value.get("seq").and_then(Value::as_i64))
    }

    /// Queue a remote job (owner only). Returns its id.
    pub fn remote_job_enqueue(&self, job: &RemoteJobSpec) -> Result<String, StoreError> {
        let job =
            serde_json::to_value(job).map_err(|error| StoreError::Backend(error.to_string()))?;
        Ok(self
            .query_one("select spawn_remote_job_enqueue($1)", &[&job])?
            .get(0))
    }

    /// `FALLBACK_LOCAL` (owner only): take back a job still queued at
    /// `lease_epoch`. Of this and a node's grant, exactly one wins.
    pub fn remote_job_take_local(
        &self,
        job_id: &str,
        lease_epoch: i64,
    ) -> Result<bool, StoreError> {
        Ok(self
            .query_one(
                "select spawn_remote_job_take_local($1, $2)",
                &[&job_id, &lease_epoch],
            )?
            .get(0))
    }

    /// Judge a completed job's run the node's fault (owner only): a strike
    /// when `strike`, three make the node degraded; the poison rule gives
    /// strikes back. Judged once per completion. An error, nothing judged,
    /// while a publication of the agent job's return is reserved
    /// (`refuse_reserved`).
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

    /// Judge a completed job's run valid (owner only): the node's strikes
    /// go back to 0, `degraded` stays (only an undrain clears it). Judged
    /// once per completion: false when the job is not completed at
    /// `lease_epoch`, was judged already, or its node was excluded. An
    /// error, nothing judged, while a publication of the agent job's return
    /// is reserved (`refuse_reserved`).
    pub fn remote_job_valid(&self, job_id: &str, lease_epoch: i64) -> Result<bool, StoreError> {
        let outcome = self.query_json(
            "select spawn_remote_job_valid($1, $2)",
            &[&job_id, &lease_epoch],
        )?;
        refuse_reserved(&outcome, job_id)?;
        Ok(outcome.get("ok").and_then(Value::as_bool).unwrap_or(false))
    }

    /// Deliver task `task` to a remote agent (owner only, atomic): the
    /// checks of a delivery, then `job` (an `agent` job of this task)
    /// queued and `task.delivered` recorded naming it. False, with nothing
    /// queued, when the task is not `assigned` or `revise`, or is no longer
    /// the task `fence` read (its revision, its worker). A contracted task
    /// is refused (22023): it goes only through
    /// [`Self::task_delivered_remote_as_built`], which names the contract
    /// its context pack was built from.
    pub fn task_delivered_remote(
        &self,
        task: i64,
        fence: &DeliveryFence<'_>,
        job: &RemoteJobSpec,
    ) -> Result<bool, StoreError> {
        self.task_delivered_remote_fenced(task, fence, job, None)
    }

    /// [`Self::task_delivered_remote`], fenced on the agent's work returned
    /// from a node too (AR-5C): false, with nothing queued, while a
    /// publication of such work of the agent's is reserved, or when
    /// `returned_gen` (its [`Self::agent_remote_return_gen`] read before
    /// the job's base was published) is no longer current, since the base
    /// would be behind that work. `None` asks only the first. A contracted
    /// task is refused here too (22023).
    pub fn task_delivered_remote_fenced(
        &self,
        task: i64,
        fence: &DeliveryFence<'_>,
        job: &RemoteJobSpec,
        returned_gen: Option<i64>,
    ) -> Result<bool, StoreError> {
        self.task_delivered_remote_as_built(
            task,
            fence,
            job,
            &RemoteDeliveryFence {
                returned_gen,
                ..RemoteDeliveryFence::default()
            },
        )
    }

    /// [`Self::task_delivered_remote`] fenced on everything the delivery
    /// was built from ([`RemoteDeliveryFence`]): false, with nothing
    /// queued, when any of it has moved since, so a job never goes with a
    /// stale pack or a stale memory.
    pub fn task_delivered_remote_as_built(
        &self,
        task: i64,
        fence: &DeliveryFence<'_>,
        job: &RemoteJobSpec,
        built: &RemoteDeliveryFence<'_>,
    ) -> Result<bool, StoreError> {
        let job =
            serde_json::to_value(job).map_err(|error| StoreError::Backend(error.to_string()))?;
        Ok(self
            .query_one(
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
            )?
            .get(0))
    }

    /// Every `agent` job completed and not yet judged, oldest first: the
    /// ones whose results the integrator collects, each still at the epoch
    /// its result was stored at (judging it valid or a fault moves the
    /// epoch), so its files are `<results>/<job_id>.<lease_epoch>/`.
    pub fn remote_agent_jobs_completed(&self) -> Result<Vec<RemoteAgentCompleted>, StoreError> {
        decode(self.query_json(
            "select coalesce(jsonb_agg(jsonb_build_object(
                        'job_id', j.job_id, 'lease_epoch', j.lease_epoch, 'task_id', j.task_id,
                        'node', coalesce(n.name, j.node_id))
                        order by j.finished_at_ms, j.job_id), '[]'::jsonb)
               from spawn_remote_jobs j
               left join spawn_node_state n on n.node_id = j.node_id
              where j.kind = 'agent' and j.state = 'completed'
                -- Judged (valid or a kept fault) moves the epoch past the result's.
                and j.result ->> 'lease_epoch' = j.lease_epoch::text",
            &[],
        )?)
    }

    /// Every dead-lettered agent job its task still waits on (the task is
    /// delivered and its latest delivery names the job), as `(job_id,
    /// task)`: the jobs whose alert the integrator raises (AR-5C).
    pub fn remote_agent_jobs_dead_waiting(&self) -> Result<Vec<(String, i64)>, StoreError> {
        Ok(self
            .query(
                "select j.job_id, k.id
                   from spawn_remote_jobs j
                   join mission_tasks k on k.id = j.task_id
                  where j.kind = 'agent' and j.state = 'dead_letter'
                    and k.state = 'delivered'
                    and spawn_task_remote_job(k.id) = j.job_id
                  order by j.job_id",
                &[],
            )?
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect())
    }

    /// Open remote-agent alerts that no longer describe a live wait across all
    /// three remote-agent alert kinds (`remote_agent_dead_letter`,
    /// `remote_agent_unreported`, and `remote_queue_admission_blocked`):
    /// - `remote_agent_dead_letter` / `remote_agent_unreported`: their
    ///   evidence names a numeric task that is missing, no longer `delivered`
    ///   (terminal, reported, or bounced to `revise`), or whose canonical
    ///   remote job (`spawn_task_remote_job`) moved onto a fresh job; job-only
    ///   dead-letter alerts without a numeric task stay open for a person;
    /// - `remote_queue_admission_blocked`: the named job is no longer a
    ///   zero-attempt `queued` agent job, its task moved off `delivered` or
    ///   onto another job, or `spawn_remote_queue_blockers()` no longer reports
    ///   the same admission blocker for that job.
    pub fn stale_dead_letter_alerts(&self) -> Result<Vec<DeadLetterAlert>, StoreError> {
        Ok(self
            .query(
                "select a.key, a.kind, a.subject, a.evidence
                   from spawn_alerts a
                  where a.state = 'open'
                    and (
                      (
                        a.kind in ('remote_agent_dead_letter', 'remote_agent_unreported')
                        and jsonb_typeof(a.evidence -> 'task') = 'number'
                        and (
                          not exists (select 1 from mission_tasks t
                                       where t.id = (a.evidence ->> 'task')::bigint
                                         and t.state = 'delivered')
                          or spawn_task_remote_job((a.evidence ->> 'task')::bigint)
                             is distinct from coalesce(
                               nullif(a.evidence ->> 'job_id', ''),
                               case a.kind
                                 when 'remote_agent_dead_letter'
                                   then substring(a.key from '^remote_agent_dead:(.+)$')
                                 else substring(a.key from '^remote_agent_unreported:(.+)$')
                               end
                             )
                        )
                      )
                      or (
                        a.kind = 'remote_queue_admission_blocked'
                        and (
                          not exists (select 1 from spawn_remote_jobs j
                                       where j.job_id = coalesce(
                                               nullif(a.evidence ->> 'job_id', ''),
                                               substring(a.key from '^remote_queue_blocked:([^:]+):')
                                             )
                                         and j.kind = 'agent'
                                         and j.state = 'queued'
                                         and j.attempts = 0)
                          or (
                            jsonb_typeof(a.evidence -> 'task') = 'number'
                            and (
                              not exists (select 1 from mission_tasks t
                                           where t.id = (a.evidence ->> 'task')::bigint
                                             and t.state = 'delivered')
                              or spawn_task_remote_job((a.evidence ->> 'task')::bigint)
                                 is distinct from coalesce(
                                   nullif(a.evidence ->> 'job_id', ''),
                                   substring(a.key from '^remote_queue_blocked:([^:]+):')
                                 )
                            )
                          )
                          or not exists (
                            select 1
                              from jsonb_array_elements(spawn_remote_queue_blockers()) b
                             where b ->> 'job_id' = coalesce(
                                     nullif(a.evidence ->> 'job_id', ''),
                                     substring(a.key from '^remote_queue_blocked:([^:]+):')
                                   )
                               and b -> 'blocker' is not null
                               and b -> 'blocker' <> 'null'::jsonb
                               and b -> 'blocker' ->> 'kind' is distinct from 'ready'
                               and (
                                 a.evidence -> 'blocker' is null
                                 or b -> 'blocker' = a.evidence -> 'blocker'
                               )
                          )
                        )
                      )
                    )
                  order by a.key",
                &[],
            )?
            .iter()
            .map(|row| DeadLetterAlert {
                key: row.get(0),
                kind: row.get(1),
                subject: row.get(2),
                evidence: row.get::<_, Value>(3),
            })
            .collect())
    }

    /// Auto-bounce an unattended `delivered` remote task whose report was
    /// refused for good (`spawn_task_remote_report_refused`) back to `revise`
    /// when `revisions < max_revisions`, returning the closed outcome. With
    /// `quality` false the bounce counts a revision but no quality
    /// rejection, and `refusal_kind` says why no work was judged:
    /// `"draft_only"` (refused for its handoff draft alone, the work having
    /// kept its contract) makes the task's facts say `draft_only` while it
    /// stays at that revision, so its re-dispatch asks for the handoff
    /// alone; `"classifier_trip"` (a safety classifier stopped the run
    /// before it committed) keeps that false, so it is re-dispatched with
    /// the whole brief ([`Self::task_remote_facts`]).
    pub fn task_remote_report_refused(
        &self,
        task: i64,
        job_id: &str,
        reason: &str,
        max_revisions: i32,
        quality: bool,
        refusal_kind: &str,
    ) -> Result<RemoteReportRefusedOutcome, StoreError> {
        let masked = crate::missions::masked(reason);
        decode(self.query_json(
            "select spawn_task_remote_report_refused($1, $2, $3, $4, $5, $6)",
            &[
                &task,
                &job_id,
                &masked,
                &max_revisions,
                &quality,
                &refusal_kind,
            ],
        )?)
    }

    /// Every unattended remote `revise` task the integrator may
    /// automatically re-dispatch, oldest `updated_at_ms` first (then id).
    ///
    /// The predicates are the work order's exact set, over existing tables
    /// only (no schema change): the task is `revise` in an open, active,
    /// non-paused, non-halted mission, contracted or not (Phase 2A: a
    /// contracted task goes back to a node with its context pack, its
    /// handoff sealed from the returned commit); its latest delivery's job
    /// (`spawn_task_remote_job`) is an
    /// `agent` job that `completed` and was unattended (`attended_on is
    /// null`); no return publication lock is open for it (a collection is
    /// still publishing its last return); and no sibling task of the same
    /// session is currently `delivered` (one remote session per task
    /// chain). The engine/model/timeout come from that completed job's spec
    /// so the re-dispatch preserves the prior run's shape.
    pub fn remote_agent_revisions_waiting(&self) -> Result<Vec<RemoteAgentRevision>, StoreError> {
        Ok(self
            .query(
                "select k.id, k.mission_id, k.revisions, k.updated_at_ms,
                        j.spec->'inputs'->>'engine',
                        j.spec->'inputs'->>'model',
                        (j.spec->>'timeout_s')::bigint
                   from mission_tasks k
                   join mission_missions m on m.id = k.mission_id
                   join spawn_remote_jobs j on j.job_id = spawn_task_remote_job(k.id)
                  where k.state = 'revise'
                    and m.state in ('open', 'active')
                    and m.pause_event is null
                    and m.halted is null
                    and j.kind = 'agent'
                    and j.state = 'completed'
                    and j.attended_on is null
                    and not exists (select 1 from spawn_remote_return_locks l
                                     where l.task_id = k.id)
                    and not exists (select 1 from mission_tasks sib
                                     where sib.session_id = k.session_id
                                       and sib.id <> k.id
                                       and sib.state = 'delivered')
                  order by k.updated_at_ms asc, k.id asc",
                &[],
            )?
            .iter()
            .map(|row| {
                let timeout_s: Option<i64> = row.get(6);
                RemoteAgentRevision {
                    task_id: row.get(0),
                    mission_id: row.get(1),
                    revisions: row.get::<_, i32>(2),
                    updated_at_ms: row.get(3),
                    engine: row.get(4),
                    model: row.get(5),
                    timeout_s: timeout_s.and_then(|value| u64::try_from(value).ok()),
                }
            })
            .collect())
    }

    /// Every assigned task whose mission places it on a node
    /// (`objectives.placement` `remote`, Phase 3) and that no node holds
    /// yet, oldest `updated_at_ms` first (then id): the first deliveries
    /// the integrator dispatches, since nothing on this host delivers a
    /// task placed remotely.
    ///
    /// The predicates, over existing tables only: the task is `assigned`
    /// in an open, active, non-paused, non-halted mission, placed `remote`
    /// by its own `placement` or else its mission's;
    /// no return publication lock is open for it; and no sibling task of
    /// the same session is still being worked (`delivered`, `reported`,
    /// `landing`, or `accepted` with a gate to land through), so one
    /// remote session runs one task of a chain at a time. No agent job of
    /// its own is asked for: this is its first delivery.
    ///
    /// A contracted task is among them: a delivery carries its contract as
    /// its context pack and ends on the handoff footer, and seals the
    /// handoff from what it returns (Phase 2A, `agent_jobs::dispatch`).
    /// Excluding it would strand it, since nothing on this host delivers a
    /// task its mission places on a node.
    ///
    /// The engine and model come from its own override, else its graded
    /// preset; its `model` profile is given for a task that names neither.
    /// Read-only.
    pub fn remote_placement_assigned_waiting(
        &self,
    ) -> Result<Vec<RemotePlacementTask>, StoreError> {
        Ok(self
            .query(
                "select k.id, k.mission_id, k.revisions, k.updated_at_ms,
                        coalesce(k.engine, gp.engine_label),
                        coalesce(k.model_label, gp.model_label),
                        k.model::text
                   from mission_tasks k
                   join mission_missions m on m.id = k.mission_id
                   left join grading_presets gp on gp.preset_id = k.preset_id
                  where k.state = 'assigned'
                    and m.state in ('open', 'active')
                    and m.pause_event is null
                    and m.halted is null
                    and coalesce(k.placement, m.objectives ->> 'placement', 'local') = 'remote'
                    and not exists (select 1 from spawn_remote_return_locks l
                                     where l.task_id = k.id)
                    and not exists (select 1 from mission_tasks sib
                                     join mission_missions sm on sm.id = sib.mission_id
                                    where sib.session_id = k.session_id
                                      and sib.id <> k.id
                                      and (sib.state in ('delivered', 'reported', 'landing')
                                           or (sib.state = 'accepted' and sm.gate is not null)))
                  order by k.updated_at_ms asc, k.id asc",
                &[],
            )?
            .iter()
            .map(|row| RemotePlacementTask {
                task_id: row.get(0),
                mission_id: row.get(1),
                revisions: row.get::<_, i32>(2),
                updated_at_ms: row.get(3),
                engine: row.get(4),
                model_label: row.get(5),
                model: row.get(6),
            })
            .collect())
    }

    /// Whether mission `mission_id` is still live for a remote dispatch at
    /// the exact pre-delivery point: its state is `open` or `active` and
    /// neither a pause event nor a halt is recorded. This is the CLI-half
    /// recheck for automatic re-dispatch (the waiting query filters the
    /// same predicates at pass-read time; this closes the preparation
    /// window between that read and the fenced delivery). Pure read over
    /// existing tables; the atomic lock-check half is tracked separately.
    pub fn mission_remote_dispatch_open(&self, mission_id: i64) -> Result<bool, StoreError> {
        Ok(self
            .query_one(
                "select exists(select 1 from mission_missions m
                                where m.id = $1
                                  and m.state in ('open', 'active')
                                  and m.pause_event is null
                                  and m.halted is null)",
                &[&mission_id],
            )?
            .get(0))
    }

    /// What a remote delivery of `task` and the collection of its agent's
    /// return read (owner only, AR-5C): `{id, mission_id, state,
    /// revisions, review_note, brief, agent_id, session_id, source,
    /// node_labels, remote_job, contracted, draft_only}` (`source` the
    /// mission's first, or null; `node_labels` the mission's; `remote_job` the job its latest
    /// `task.delivered` names, or null; `contracted` whether it has a
    /// contract, whose handoff the collection seals from the returned
    /// commit; `draft_only` whether it is `revise` because the
    /// `task.reviewed` that made its current revision refused its handoff
    /// draft alone, `quality: false` and `refusal_kind: "draft_only"` (a
    /// safety classifier's stop is `quality: false` too but
    /// `refusal_kind: "classifier_trip"`, an empty exit with no work to
    /// rewrite; every send-back moves `revisions`, so any later one leaves
    /// it false), or `None` when there is no such task.
    pub fn task_remote_facts(&self, task: i64) -> Result<Option<Value>, StoreError> {
        Ok(self
            .query_one(
                "select (select jsonb_build_object(
                            'id', k.id, 'mission_id', k.mission_id, 'state', k.state,
                            'revisions', k.revisions, 'review_note', k.review_note,
                            'brief', k.brief, 'agent_id', k.agent_id,
                            'session_id', k.session_id, 'source', m.sources ->> 0,
                            'node_labels', to_jsonb(m.node_labels),
                            'remote_job', spawn_task_remote_job(k.id),
                            'contracted', exists (select 1 from coord_contracts c
                                                   where c.task = k.id),
                            'draft_only', case when k.state = 'revise' then exists (
                                select 1 from spawn_events e
                                 where e.session_id = 'session_control'
                                   and e.event_name = 'control.recorded'
                                   and e.kind #>> '{detail,record,type}' = 'task.reviewed'
                                   and e.kind #>> '{detail,record,id}' = k.id::text
                                   and e.kind #>> '{detail,record,quality}' = 'false'
                                   and coalesce(e.kind #>> '{detail,record,refusal_kind}',
                                                'draft_only') = 'draft_only'
                                   and e.kind #>> '{detail,record,revision}'
                                       = (k.revisions - 1)::text)
                            else false end)
                           from mission_tasks k
                           join mission_missions m on m.id = k.mission_id
                          where k.id = $1)",
                &[&task],
            )?
            .get(0))
    }

    /// Bounded, accepted prose from the same unattended resident and placement.
    /// Sealed reports already travel as canonical handoffs in the context pack.
    pub fn resident_remote_reports(
        &self,
        task: i64,
        agent: &str,
        labels: &[String],
    ) -> Result<Option<Value>, StoreError> {
        Ok(self
            .query_one(
                "select jsonb_agg(row_to_json(r) order by r.id desc) from (
                select p.id, left(p.report, 2048) as summary
                  from mission_tasks k
                  join mission_tasks p on p.mission_id = k.mission_id and p.agent_id = k.agent_id
                  join spawn_remote_jobs j on j.job_id = spawn_task_remote_job(p.id)
                 where k.id = $1 and k.kind = 'resident' and k.agent_id = $2
                   and p.id < k.id and p.report_contract is null and p.report is not null
                   and p.state in ('accepted', 'landed') and j.state = 'completed'
                   and j.attended_on is null and j.required_labels = $3
                 order by p.id desc limit 4
             ) r",
                &[&task, &agent, &labels],
            )?
            .get(0))
    }

    /// The active nodes of `cell` that could be leased an unattended agent
    /// job of `pool` advertising `labels`, each with whether it declares
    /// `capability` at `version`: `[{node_id, capable}]` (owner only). A
    /// delivery reads it to decide whether the node that takes the job can
    /// honour the inputs it would carry. It over-approximates what
    /// `spawn_node_admits` places (drained, degraded, engine-model and
    /// availability filters narrow it further), so it can only make a
    /// delivery decline a resume, never hand one to a node that refuses it.
    pub fn native_resume_nodes(
        &self,
        cell: &str,
        pool: &str,
        labels: &[String],
        capability: &str,
        version: &str,
    ) -> Result<Value, StoreError> {
        Ok(self
            .query_one(
                "select coalesce(jsonb_agg(jsonb_build_object(
                            'node_id', n.node_id,
                            'capable', coalesce(n.spec -> 'versions' ->> $4, '') = $5)
                          order by n.name), '[]'::jsonb)
                   from spawn_node_state n
                  where n.node_id is not null
                    and n.status = 'active'
                    and not n.lost_recorded
                    and coalesce(n.cell_id, 'c0') = $1
                    and coalesce((n.spec -> 'capacities_total' ->> $2)::bigint, 0) > 0
                    and coalesce(n.spec #>> '{versions,agent-runtime}', '') = '2'
                    and coalesce(n.spec #>> '{versions,agent-jail}', '') <> ''
                    and coalesce(n.spec -> 'labels', '[]'::jsonb) ? 'sandbox:namespace'
                    and (cardinality($3::text[]) = 0
                         or (jsonb_typeof(n.spec -> 'labels') = 'array'
                             and (n.spec -> 'labels') ?& $3::text[]))",
                &[&cell, &pool, &labels, &capability, &version],
            )?
            .get(0))
    }

    /// The resident agent's latest completed unattended agent job of an
    /// earlier task in `task`'s mission: `{node_id, inputs, result}`, the
    /// node it ran on, the inputs it was given and the metadata line it
    /// returned (its `native_session` candidate among it), or `None` (owner
    /// only). A delivery reads it to resume the session such a job captured.
    pub fn resident_native_job(&self, task: i64, agent: &str) -> Result<Option<Value>, StoreError> {
        Ok(self
            .query_one(
                "select (select jsonb_build_object(
                            'node_id', j.node_id, 'inputs', j.spec -> 'inputs',
                            'result', j.result)
                           from mission_tasks k
                           join mission_tasks p
                             on p.mission_id = k.mission_id and p.agent_id = k.agent_id
                           join spawn_remote_jobs j on j.task_id = p.id
                          where k.id = $1 and k.kind = 'resident' and k.agent_id = $2
                            and p.id < k.id
                            and j.kind = 'agent' and j.state = 'completed'
                            and j.attended_on is null and j.result is not null
                          order by j.finished_at_ms desc nulls last, j.job_id desc
                          limit 1)",
                &[&task, &agent],
            )?
            .get(0))
    }

    /// Record the work a node returned for agent job `job_id` at
    /// `lease_epoch` as the agent's checkpoint (owner only, AR-5C):
    /// `artifact.committed` with reason `node_returned`, under the agent's
    /// session and the job's execution (`exec_<job_id>`, the execution the
    /// node's agent events and the cost fold name), keyed
    /// `node-return:<job_id>:<lease_epoch>` so a collection that runs again
    /// records it once. Appended as every event is
    /// ([`spawn_core::port::EventLog::append`]), so the typed readers read
    /// it back. True when it was recorded now.
    pub fn node_return_record(
        &self,
        agent: &str,
        session: &str,
        job_id: &str,
        lease_epoch: i64,
        artifact: spawn_core::event::ArtifactRef,
    ) -> Result<bool, StoreError> {
        use spawn_core::port::EventLog as _;
        let event = node_return_event(agent, session, job_id, lease_epoch, artifact)?;
        Ok(self.append(event)?.inserted)
    }

    /// Reserve the publication of agent job `job_id`'s return (`head`,
    /// stored at `lease_epoch`) for `task` as `writer` (owner only, AR-5C,
    /// `spawn_task_remote_return_reserve`), in a short transaction of its
    /// own. Reserved while the return is current (the ledger holds the job
    /// completed at that epoch, the task still delivered as it and
    /// reportable) and no other writer's hold is live; busy while one is;
    /// stale otherwise. While reserved, a cancel, a reassign, a close or a
    /// retirement of the task is refused (55000). No git runs under it: the
    /// push comes after, outside any transaction.
    pub fn remote_return_reserve(
        &self,
        task: i64,
        job_id: &str,
        lease_epoch: i64,
        head: &str,
        writer: &ReturnWriter,
    ) -> Result<Reservation, StoreError> {
        let hold = i64::try_from(writer.hold.as_millis()).unwrap_or(i64::MAX);
        let said: String = self
            .query_one(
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
            )?
            .get(0);
        match said.as_str() {
            "busy" => Ok(Reservation::Busy),
            "stale" => Ok(Reservation::Stale),
            other => ReturnState::parse(other)
                .map(Reservation::Reserved)
                .ok_or_else(|| StoreError::Backend(format!("reserve returned {other}"))),
        }
    }

    /// Mark `task`'s publication reservation of `job_id` at `lease_epoch`
    /// that `writer` holds uncertain (owner only,
    /// `spawn_task_remote_return_uncertain`), before its head is first
    /// pushed, to any source: from then on only the branch holding the
    /// head, a push refused while the branch lacks it, or the first push's
    /// own refusal by the receiving side settles it
    /// ([`Self::remote_return_settled`]). True when the writer holds it.
    pub fn remote_return_uncertain(
        &self,
        task: i64,
        job_id: &str,
        lease_epoch: i64,
        writer: &ReturnWriter,
    ) -> Result<bool, StoreError> {
        Ok(self
            .query_one(
                "select spawn_task_remote_return_uncertain($1, $2, $3, $4)",
                &[&task, &job_id, &lease_epoch, &writer.fence],
            )?
            .get(0))
    }

    /// Release `task`'s publication reservation of `job_id` at
    /// `lease_epoch` that `writer` holds, whatever its state (owner only,
    /// `spawn_task_remote_return_settled`): only on positive evidence that
    /// its head never lands (a push of it refused while the source's branch
    /// lacks it). True when it was released.
    pub fn remote_return_settled(
        &self,
        task: i64,
        job_id: &str,
        lease_epoch: i64,
        writer: &ReturnWriter,
    ) -> Result<bool, StoreError> {
        Ok(self
            .query_one(
                "select spawn_task_remote_return_settled($1, $2, $3, $4)",
                &[&task, &job_id, &lease_epoch, &writer.fence],
            )?
            .get(0))
    }

    /// Release `task`'s `publishing` reservation of `job_id` at
    /// `lease_epoch` that `writer` holds (owner only,
    /// `spawn_task_remote_return_release`): its push is known not to have
    /// landed. True when it was released; another writer's, or an
    /// uncertain one, is never.
    pub fn remote_return_release(
        &self,
        task: i64,
        job_id: &str,
        lease_epoch: i64,
        writer: &ReturnWriter,
    ) -> Result<bool, StoreError> {
        Ok(self
            .query_one(
                "select spawn_task_remote_return_release($1, $2, $3, $4)",
                &[&task, &job_id, &lease_epoch, &writer.fence],
            )?
            .get(0))
    }

    /// Whether `agent` ever had work go to a node (AR-5C): its branch here
    /// may lack work collected onto the source's `spawn/<agent>`, so a
    /// local delivery reconciles it first. Read from what no sweep prunes
    /// (`spawn_gc_sweep` deletes settled `spawn_remote_jobs` rows): a
    /// return recorded ([`Self::agent_remote_return_gen`]), a publication
    /// of one reserved, or any `task.delivered` record of one of its tasks
    /// that names a node's job. An agent that never had one is never asked.
    pub fn agent_ran_remote_work(&self, agent: &str) -> Result<bool, StoreError> {
        let rows = self.query(
            "select spawn_agent_remote_return_gen($1) > 0
                 or exists (select 1 from spawn_remote_return_locks l
                              join mission_tasks k on k.id = l.task_id
                             where k.agent_id = $1)
                 or exists (select 1 from mission_tasks k
                              join spawn_events e
                                on e.session_id = 'session_control'
                               and e.event_name = 'control.recorded'
                               and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.delivered'
                               and e.kind -> 'detail' -> 'record' ->> 'id' = k.id::text
                             where k.agent_id = $1
                               and coalesce(e.kind -> 'detail' -> 'record' ->> 'remote_job', '')
                                   <> '')",
            &[&agent],
        )?;
        Ok(rows.first().is_some_and(|row| row.get::<_, bool>(0)))
    }

    /// The generation of `agent`'s work returned from a node and recorded
    /// here (AR-5C, `spawn_agent_remote_return_gen`): the id of its newest
    /// `artifact.committed` with reason `node_returned`, 0 when it has none.
    /// Read from the event log, so no sweep resets it; a local delivery
    /// fenced on it ([`Self::task_delivery_submit_fenced`]) is refused once
    /// a newer return is recorded.
    pub fn agent_remote_return_gen(&self, agent: &str) -> Result<i64, StoreError> {
        Ok(self
            .query_one("select spawn_agent_remote_return_gen($1)", &[&agent])?
            .get(0))
    }

    /// `agent`'s newest work returned from a node and recorded here
    /// (AR-5C): the id of its `artifact.committed` with reason
    /// `node_returned` (its generation, as [`Self::agent_remote_return_gen`]
    /// reads it) and the commit it names, or `None` when it has none. A
    /// branch here brought up to the agent's collected work must hold that
    /// commit before local work is admitted onto it.
    pub fn agent_remote_return_head(
        &self,
        agent: &str,
    ) -> Result<Option<(i64, String)>, StoreError> {
        let rows = self.query(
            "select e.id, e.kind -> 'detail' -> 'artifact' ->> 'commit'
               from spawn_events e
              where e.agent_id = $1 and e.event_name = 'artifact.committed'
                and e.kind -> 'detail' ->> 'reason' = 'node_returned'
              order by e.id desc limit 1",
            &[&agent],
        )?;
        rows.first()
            .map(|row| {
                let commit: Option<String> = row.get(1);
                commit.map(|commit| (row.get(0), commit)).ok_or_else(|| {
                    StoreError::Backend(format!(
                        "{agent}'s work returned from a node names no commit"
                    ))
                })
            })
            .transpose()
    }

    /// The publication reservation `task` holds, or `None` (owner only,
    /// `spawn_task_remote_return_reservation`): read before a collection
    /// judges a job whose task may hold one.
    pub fn remote_return_reservation(&self, task: i64) -> Result<Option<HeldReturn>, StoreError> {
        let rows = self.query(
            "select job_id, lease_epoch, head, state, expired
               from spawn_task_remote_return_reservation($1)",
            &[&task],
        )?;
        let Some(row) = rows.first() else {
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

    /// Record a published return (`returned`, its head on the agent's
    /// branch already), in one short transaction (owner only, AR-5C): under
    /// the lock every delivery and report of the task takes, only while
    /// the writer still holds this publication's reservation and the return
    /// is current ([`Self::remote_return_reserve`]), the return is recorded as the
    /// agent's checkpoint ([`Self::node_return_record`]'s event), the report
    /// (`spawn_task_reported_remote`: prose, or the sealed handoff of a
    /// contracted task, whose summary is the report) in a savepoint of its
    /// own, and the
    /// reservation released whatever its state (its head is recorded), all
    /// committed together, the job's ledger row held meanwhile so no
    /// judging moves its epoch: a report refused
    /// leaves the task free to move on, its work recorded on its branch.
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
        // A handoff the store refuses (credential-shaped text) is the
        // report's refusal, never the publication's: the checkpoint and the
        // release are recorded whatever the report comes to.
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
        let kind = serde_json::to_value(&event.kind)
            .map_err(|error| StoreError::Backend(error.to_string()))?;
        let mut client = self.lock();
        let mut tx = client.transaction().map_err(|error| backend(&error))?;
        let reserved: bool = tx
            .query_one(
                "select spawn_task_remote_return_held($1, $2, $3, $4, $5)",
                &[&task, &job_id, &lease_epoch, &head, &fence],
            )
            .map_err(|error| backend(&error))?
            .get(0);
        if !reserved {
            return unheld(tx, task, job_id, lease_epoch, fence);
        }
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
        .map_err(|error| backend(&error))?;
        let reported = match sealed {
            Err(refused) => Err(refused),
            Ok(sealed) => {
                let (packet, digest) = sealed.unzip();
                let mut savepoint = tx.transaction().map_err(|error| backend(&error))?;
                let reported = savepoint.query_one(
                    "select spawn_task_reported_remote($1, $2, $3, $4, $5, $6)",
                    &[&task, &job_id, &text, &head, &packet, &digest],
                );
                match reported {
                    Ok(row) => {
                        savepoint.commit().map_err(|error| backend(&error))?;
                        Ok(row.get(0))
                    }
                    Err(error) => {
                        savepoint.rollback().map_err(|error| backend(&error))?;
                        Err(backend(&error))
                    }
                }
            }
        };
        tx.execute(
            "select spawn_task_remote_return_settled($1, $2, $3, $4)",
            &[&task, &job_id, &lease_epoch, &fence],
        )
        .map_err(|error| backend(&error))?;
        tx.commit().map_err(|error| backend(&error))?;
        Ok(Publication::Recorded(reported))
    }

    /// The active agent jobs (`kind = 'agent'`, `state` `leased` or
    /// `queued`), for Home's and Fleet's agent views: each job's authoritative
    /// agent and session (its mission task's, else the spec's), the node it
    /// is leased to, the engine and model its grant carries, its timing, the
    /// mission task it serves with its text, and the resident name when its
    /// agent is a registered resident (#748).
    pub fn home_remote_agents(&self) -> Result<Value, StoreError> {
        self.query_json(HOME_REMOTE_AGENTS, &[])
    }

    /// Each open task's canonical remote agent job and latest gate job, with
    /// its lease, retry and owner facts ([`HOME_TASK_JOBS`]): `/api/missions`
    /// carries them as the task's `remote`, where Home and the task detail
    /// tell work in progress from a dead letter no successor replaces.
    pub fn home_task_jobs(&self) -> Result<Value, StoreError> {
        self.query_json(HOME_TASK_JOBS, &[])
    }

    /// One remote job, or `None`.
    pub fn remote_job(&self, job_id: &str) -> Result<Option<RemoteJob>, StoreError> {
        self.query_opt_json(
            "select to_jsonb(j) from spawn_remote_jobs j where j.job_id = $1",
            &[&job_id],
        )?
        .map(decode)
        .transpose()
    }

    /// Every v1 node, by name (their keys and token digests left out):
    /// `spawn node list` beside the P1 nodes (PR S4).
    pub fn nodes_v1(&self) -> Result<Vec<NodeV1>, StoreError> {
        decode(self.query_json(
            &format!(
                "select coalesce(jsonb_agg(
                                  (to_jsonb(n) - 'pubkey' - 'enroll_token_sha256') || {NODE_V1_BEAT_FIELDS}
                                  order by n.name), '[]'::jsonb)
                   from spawn_node_state n"
            ),
            &[],
        )?)
    }

    /// The jobs of `kind` still queued, oldest first: the integrator takes
    /// back the shadows a predecessor queued and no longer waits for
    /// (PR S4).
    pub fn remote_jobs_queued(&self, kind: RemoteJobKind) -> Result<Vec<RemoteJob>, StoreError> {
        let kind =
            serde_json::to_value(kind).map_err(|error| StoreError::Backend(error.to_string()))?;
        let kind = kind.as_str().unwrap_or_default().to_string();
        decode(self.query_json(
            "select coalesce(jsonb_agg(to_jsonb(j) order by j.enqueued_at_ms, j.job_id),
                             '[]'::jsonb)
               from spawn_remote_jobs j where j.state = 'queued' and j.kind = $1",
            &[&kind],
        )?)
    }

    /// One v1 node by name, or `None`.
    pub fn node_v1(&self, name: &str) -> Result<Option<NodeV1>, StoreError> {
        self.query_opt_json(
            &format!(
                "select (to_jsonb(n) - 'pubkey' - 'enroll_token_sha256') || {NODE_V1_BEAT_FIELDS}
                   from spawn_node_state n where n.name = $1"
            ),
            &[&name],
        )?
        .map(decode)
        .transpose()
    }

    /// Latest durable checkpoint for `job_id`, or `None` when none has committed (owner only).
    pub fn remote_job_latest_checkpoint(
        &self,
        job_id: &str,
    ) -> Result<Option<RemoteCheckpointRow>, StoreError> {
        let value: Option<Value> = self
            .query_one("select spawn_remote_job_latest_checkpoint($1)", &[&job_id])?
            .get(0);
        value.map(decode).transpose()
    }

    /// Atomically fence `old_job_id`, load its latest checkpoint, and enqueue
    /// `new_job_id` pinned to optional `target_node_id` (owner only).
    pub fn remote_job_recover(
        &self,
        old_job_id: &str,
        new_job_id: &str,
        target_node_id: Option<&str>,
        recovery_spec: &Value,
    ) -> Result<Value, StoreError> {
        self.query_json(
            "select spawn_remote_job_recover($1, $2, $3, $4)",
            &[&old_job_id, &new_job_id, &target_node_id, recovery_spec],
        )
    }

    /// The canonical recovery successor of `old_job_id`, if one was already
    /// inserted (the partial unique index
    /// `spawn_remote_jobs_recovered_from_unique` guarantees at most one). The
    /// CLI checks this BEFORE planning so a lost-response retry — even one
    /// naming a different `--target-node` — prints the canonical successor's
    /// pin and plan instead of driving a second recovery.
    pub fn remote_job_recovery_successor(
        &self,
        old_job_id: &str,
    ) -> Result<Option<RemoteJob>, StoreError> {
        self.query_opt_json(
            "select to_jsonb(j) from spawn_remote_jobs j \
              where (j.spec ->> 'recovered_from_job_id') = $1 limit 1",
            &[&old_job_id],
        )?
        .map(decode)
        .transpose()
    }

    /// Recent remote jobs of `kind`, newest first, bounded by `limit`.
    pub fn remote_jobs_recent(
        &self,
        kind: RemoteJobKind,
        limit: i64,
    ) -> Result<Vec<RemoteJob>, StoreError> {
        let kind =
            serde_json::to_value(kind).map_err(|error| StoreError::Backend(error.to_string()))?;
        let kind = kind.as_str().unwrap_or_default().to_string();
        let clamped = limit.clamp(1, 200);
        decode(self.query_json(
            "select coalesce(jsonb_agg(t.j order by t.enqueued_at_ms desc, t.job_id desc), '[]'::jsonb)
               from (
                   select to_jsonb(j) as j, j.enqueued_at_ms, j.job_id
                     from spawn_remote_jobs j
                    where j.kind = $1
                    order by j.enqueued_at_ms desc, j.job_id desc
                    limit $2
               ) t",
            &[&kind, &clamped],
        )?)
    }

    /// Most recent finished `gate`/`gate_shadow` tmpfs samples for `repo`
    /// within the last 14 days, newest first, bounded to `1..=50`.
    pub fn recent_gate_tmpfs_samples(
        &self,
        repo: &str,
        limit: i64,
    ) -> Result<Vec<GateTmpfsSample>, StoreError> {
        const WINDOW_MS: i64 = 14 * 24 * 60 * 60 * 1_000;
        let clamped = limit.clamp(1, 50);
        let rows = self.query(
            "select case when jsonb_typeof(result -> 'tmpfs_peak_mb') = 'number'
                              and (result ->> 'tmpfs_peak_mb') ~ '^[1-9][0-9]{0,17}$'
                         then (result ->> 'tmpfs_peak_mb')::bigint
                         else null end as peak_mb,
                    coalesce(
                        case when jsonb_typeof(cost -> 'tmpfs_mb') = 'number'
                                  and (cost ->> 'tmpfs_mb') ~ '^[1-9][0-9]{0,17}$'
                             then (cost ->> 'tmpfs_mb')::bigint end,
                        case when jsonb_typeof(cost -> 'scratch_mb') = 'number'
                                  and (cost ->> 'scratch_mb') ~ '^[1-9][0-9]{0,17}$'
                             then (cost ->> 'scratch_mb')::bigint end,
                        0::bigint
                    ) as requested_mb,
                    coalesce(result ->> 'wrapper_error' = 'tmpfs_budget_exceeded', false) as overflowed
               from spawn_remote_jobs
              where kind in ('gate', 'gate_shadow')
                and state in ('completed', 'fallback_local', 'dead_letter', 'cancelled')
                and spec -> 'inputs' ->> 'repo' = $1
                and finished_at_ms is not null
                and finished_at_ms >= spawn_now_ms() - $2
                and result is not null
              order by finished_at_ms desc, job_id desc
              limit $3",
            &[&repo, &WINDOW_MS, &clamped],
        )?;
        Ok(rows
            .into_iter()
            .map(|row| GateTmpfsSample {
                peak_mb: row.get(0),
                requested_mb: row.get(1),
                overflowed: row.get(2),
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{
        FaultNext, FaultOutcome, FaultStrike, NodeDiskRole, NodeStatus, NodeV1, RemoteJob,
        RemoteJobProgress, RemoteJobState,
    };

    fn base_node_json() -> Value {
        json!({
            "name": "n252",
            "node_id": "a".repeat(64),
            "cell_id": "c0",
            "status": "active",
            "drained": false,
            "degraded": false,
            "lost_recorded": false,
            "host_fault_strikes": 0,
            "boot_id": "0".repeat(32),
            "beat_seq": 1,
            "last_beat_ms": 1_000_000,
            "spec_sha256": "b".repeat(64),
            "spec": null,
            "warm_bases": [],
            "power": null,
            "build_sha": null,
            "node_version": null,
            "load1_milli": null,
            "mem_available_mb": null,
            "mem_total_bytes": null,
            "mem_avail_bytes": null,
            "tmpfs_free_mb": null,
            "tmpfs_total_mb": null,
            "capacities": null,
            "seq_hi": 1
        })
    }

    fn base_job_json() -> Value {
        json!({
            "job_id": "gate-00000001",
            "cell_id": "c0",
            "kind": "gate",
            "state": "queued",
            "priority": 0,
            "judging_id": null,
            "mission_id": 1,
            "task_id": 2,
            "spec": {},
            "requires": {},
            "cost": {},
            "base_commit": null,
            "excluded_nodes": [],
            "fault_nodes": [],
            "node_id": null,
            "boot_id": null,
            "lease_epoch": 0,
            "lease_expires_ms": null,
            "grace_until_ms": null,
            "grant_seq": null,
            "attempts": 0,
            "max_attempts": 2,
            "enqueued_at_ms": 1_000,
            "queue_deadline_ms": 31_000,
            "leased_at_ms": null,
            "finished_at_ms": null,
            "exit_code": null,
            "result": null,
            "result_sha256": null,
            "log_sha256": null,
            "log_bytes": null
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
        assert_eq!(active.status, NodeStatus::Active);
        assert_eq!(active.load1_milli, None);
        assert_eq!(active.mem_available_mb, None);
        assert_eq!(
            (active.mem_total_bytes, active.mem_avail_bytes),
            (None, None)
        );

        let mut with_telemetry = base_node_json();
        with_telemetry["load1_milli"] = json!(2450);
        with_telemetry["mem_available_mb"] = json!(18_432);
        with_telemetry["mem_total_bytes"] = json!(34_359_738_368_u64);
        with_telemetry["mem_avail_bytes"] = json!(19_327_352_832_u64);
        with_telemetry["tmpfs_free_mb"] = json!(4096);
        with_telemetry["tmpfs_total_mb"] = json!(8192);
        with_telemetry["capacities"] = json!({"gate_sandbox": {"free": 3, "total": 4}});
        let parsed: NodeV1 = serde_json::from_value(with_telemetry).unwrap();
        assert_eq!(parsed.load1_milli, Some(2450));
        assert_eq!(parsed.mem_available_mb, Some(18_432));
        assert_eq!(parsed.mem_total_bytes, Some(34_359_738_368));
        assert_eq!(parsed.mem_avail_bytes, Some(19_327_352_832));
        assert_eq!(parsed.tmpfs_free_mb, Some(4096));
        assert_eq!(parsed.tmpfs_total_mb, Some(8192));
        assert_eq!(
            parsed.capacities,
            Some(json!({"gate_sandbox": {"free": 3, "total": 4}}))
        );
        // Readiness and disk fields default when a row predates them.
        assert!(parsed.unready_reasons.is_empty());
        assert_eq!(parsed.beat_state, None);
        assert!(!parsed.spec_matched);
        assert!(!parsed.root_disk_misuse);
        assert_eq!(
            (parsed.scratch_free_mb, parsed.scratch_total_mb),
            (None, None)
        );
        assert_eq!(parsed.ephemeral_ram_budget_bytes, None);
        assert!(parsed.disks.is_empty());
        assert_node_v1_readiness_and_disks();

        let mut pending_json = base_node_json();
        pending_json["status"] = json!("pending");
        pending_json["node_id"] = Value::Null;
        assert_eq!(
            serde_json::from_value::<NodeV1>(pending_json)
                .unwrap()
                .status,
            NodeStatus::Pending
        );

        let mut revoked_unenrolled = base_node_json();
        revoked_unenrolled["status"] = json!("revoked");
        revoked_unenrolled["node_id"] = Value::Null;
        assert_eq!(
            serde_json::from_value::<NodeV1>(revoked_unenrolled)
                .unwrap()
                .status,
            NodeStatus::Revoked
        );

        for (field, val) in [
            ("status", json!("lost")),
            ("node_id", Value::Null),
            ("host_fault_strikes", json!(-1)),
        ] {
            let mut bad = base_node_json();
            bad[field] = val;
            assert!(serde_json::from_value::<NodeV1>(bad).is_err(), "{field}");
        }

        let mut pending_with_id = base_node_json();
        pending_with_id["status"] = json!("pending");
        assert!(serde_json::from_value::<NodeV1>(pending_with_id).is_err());
    }

    fn assert_node_v1_readiness_and_disks() {
        let mut with_readiness = base_node_json();
        with_readiness["beat_state"] = json!("draining");
        with_readiness["spec_matched"] = json!(true);
        with_readiness["unready_reasons"] = json!(["disk_low_root", "mem_low"]);
        with_readiness["root_disk_misuse"] = json!(true);
        with_readiness["scratch_free_mb"] = json!(7);
        with_readiness["scratch_total_mb"] = json!(9);
        with_readiness["ephemeral_ram_budget_bytes"] = json!(1_600_000_000_000_u64);
        with_readiness["disks"] = json!([
            {
                "mount_point": "/",
                "fs_type": "ext4",
                "role": "root",
                "total_bytes": 100_000,
                "avail_bytes": 45_000,
                "used_pct": 55
            },
            {
                "mount_point": "/data01",
                "fs_type": "xfs",
                "role": "data",
                "read_only": false,
                "total_bytes": 3_500_000,
                "avail_bytes": 3_000_000,
                "used_pct": 15
            }
        ]);
        let parsed: NodeV1 = serde_json::from_value(with_readiness).unwrap();
        assert_eq!(parsed.unready_reasons, ["disk_low_root", "mem_low"]);
        assert_eq!(parsed.beat_state.as_deref(), Some("draining"));
        assert!(parsed.spec_matched);
        assert!(parsed.root_disk_misuse);
        assert_eq!(
            (parsed.scratch_free_mb, parsed.scratch_total_mb),
            (Some(7), Some(9))
        );
        assert_eq!(
            parsed.ephemeral_ram_budget_bytes,
            Some(1_600_000_000_000_u64)
        );
        assert_eq!(parsed.disks.len(), 2);
        assert_eq!(parsed.disks[0].role, NodeDiskRole::Root);
        assert_eq!(parsed.disks[1].role, NodeDiskRole::Data);
        assert_eq!(parsed.disks[1].mount_point, "/data01");
    }

    #[test]
    fn fault_outcome_decodes_closed_variants_and_rejects_contradictions() {
        assert_eq!(
            serde_json::from_value::<FaultOutcome>(json!({"ok": false})).unwrap(),
            FaultOutcome::NotApplied
        );
        assert_eq!(
            serde_json::from_value::<FaultOutcome>(json!({
                "ok": true, "next": "queued", "poison": false, "strikes": 1, "degraded": false
            }))
            .unwrap(),
            FaultOutcome::Applied {
                next: FaultNext::Queued,
                poison: false,
                strike: FaultStrike::new(1),
            }
        );
        assert_eq!(
            serde_json::from_value::<FaultOutcome>(json!({
                "ok": true, "next": "fallback_local", "poison": false, "strikes": 3, "degraded": true
            }))
            .unwrap(),
            FaultOutcome::Applied {
                next: FaultNext::FallbackLocal,
                poison: false,
                strike: FaultStrike::new(3),            }
        );
        assert_eq!(
            serde_json::from_value::<FaultOutcome>(json!({
                "ok": true, "next": "fallback_local", "poison": true, "strikes": null, "degraded": false
            }))
            .unwrap(),
            FaultOutcome::Applied {
                next: FaultNext::FallbackLocal,
                poison: true,
                strike: None,            }
        );
        assert_eq!(
            serde_json::from_value::<FaultOutcome>(json!({
                "ok": true, "next": "keep", "poison": false, "strikes": null, "degraded": false
            }))
            .unwrap(),
            FaultOutcome::Applied {
                next: FaultNext::Keep,
                poison: false,
                strike: None,
            }
        );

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

        let mut leased = base_job_json();
        leased["state"] = json!("leased");
        leased["node_id"] = json!("n1");
        leased["leased_at_ms"] = json!(2_000);
        leased["lease_expires_ms"] = json!(92_000);
        leased["lease_epoch"] = json!(1);
        leased["attempts"] = json!(1);
        let decoded: RemoteJob = serde_json::from_value(leased.clone()).unwrap();
        assert_eq!(decoded.node_id(), Some("n1"));

        leased["state"] = json!("result_pending");
        leased["grace_until_ms"] = json!(272_000);
        assert_eq!(
            serde_json::from_value::<RemoteJob>(leased).unwrap().state(),
            RemoteJobState::ResultPending
        );

        let mut completed = base_job_json();
        completed["state"] = json!("completed");
        completed["node_id"] = json!("n1");
        completed["finished_at_ms"] = json!(5_000);
        completed["result"] = json!({"exit_code": null});
        completed["result_sha256"] = json!("c".repeat(64));
        completed["log_sha256"] = json!("d".repeat(64));
        completed["log_bytes"] = json!(0);
        let done: RemoteJob = serde_json::from_value(completed.clone()).unwrap();
        assert_eq!(done.completion().unwrap().exit_code, None);

        // Fault re-queued with residual prior completion columns stays valid when excluded_nodes is set.
        let mut requeued = completed.clone();
        requeued["state"] = json!("queued");
        requeued["node_id"] = Value::Null;
        requeued["excluded_nodes"] = json!(["n1"]);
        assert_eq!(
            serde_json::from_value::<RemoteJob>(requeued)
                .unwrap()
                .state(),
            RemoteJobState::Queued
        );

        let mut local = base_job_json();
        local["state"] = json!("fallback_local");
        local["finished_at_ms"] = json!(6_000);
        assert_eq!(
            serde_json::from_value::<RemoteJob>(local).unwrap().state(),
            RemoteJobState::FallbackLocal
        );

        let mut dead = completed;
        dead["state"] = json!("dead_letter");
        dead["excluded_nodes"] = json!(["n1"]);
        assert_eq!(
            serde_json::from_value::<RemoteJob>(dead).unwrap().state(),
            RemoteJobState::DeadLetter
        );

        let mut cancelled = base_job_json();
        cancelled["state"] = json!("cancelled");
        assert_eq!(
            serde_json::from_value::<RemoteJob>(cancelled)
                .unwrap()
                .state(),
            RemoteJobState::Cancelled
        );
    }

    #[test]
    fn remote_job_rejects_illegal_cross_field_rows() {
        let mut q_node = base_job_json();
        q_node["node_id"] = json!("n1");
        let mut q_exp = base_job_json();
        q_exp["lease_expires_ms"] = json!(10);
        let mut q_res = base_job_json();
        q_res["result"] = json!({});

        let mut l_no_node = base_job_json();
        l_no_node["state"] = json!("leased");
        l_no_node["leased_at_ms"] = json!(2_000);
        l_no_node["lease_expires_ms"] = json!(92_000);

        let mut l_grace = l_no_node.clone();
        l_grace["node_id"] = json!("n1");
        l_grace["grace_until_ms"] = json!(100_000);

        let mut rp_no_grace = l_no_node.clone();
        rp_no_grace["state"] = json!("result_pending");
        rp_no_grace["node_id"] = json!("n1");

        let mut c_no_sha = base_job_json();
        c_no_sha["state"] = json!("completed");
        c_no_sha["node_id"] = json!("n1");
        c_no_sha["finished_at_ms"] = json!(5_000);
        c_no_sha["result"] = json!({});
        c_no_sha["log_sha256"] = json!("d".repeat(64));
        c_no_sha["log_bytes"] = json!(0);

        let mut c_timer = c_no_sha.clone();
        c_timer["result_sha256"] = json!("c".repeat(64));
        c_timer["lease_expires_ms"] = json!(9_000);

        let mut fb_node_unexcluded = base_job_json();
        fb_node_unexcluded["state"] = json!("fallback_local");
        fb_node_unexcluded["node_id"] = json!("n1");

        let mut cancelled_node = base_job_json();
        cancelled_node["state"] = json!("cancelled");
        cancelled_node["node_id"] = json!("n1");

        for (label, row) in [
            ("queued with node_id", q_node),
            ("queued with lease_expires_ms", q_exp),
            ("queued unexcluded with result", q_res),
            ("leased without node_id", l_no_node),
            ("leased with grace_until_ms", l_grace),
            ("result_pending without grace_until_ms", rp_no_grace),
            ("completed missing result_sha256", c_no_sha),
            ("completed with lease_expires_ms", c_timer),
            ("fallback_local with unexcluded node", fb_node_unexcluded),
            ("cancelled with node_id", cancelled_node),
        ] {
            assert!(serde_json::from_value::<RemoteJob>(row).is_err(), "{label}");
        }
    }
}
