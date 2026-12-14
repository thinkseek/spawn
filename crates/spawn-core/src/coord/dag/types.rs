//! Algebraic types of one coordination DAG, and the checks a value can fail
//! before any node runs.
//!
//! Every serialized struct and enum variant refuses unknown fields, so a later
//! schema cannot smuggle state into a record this version already accepted.

use std::fmt;

use serde::{Deserialize, Serialize};

use super::super::digest::Sha256;
use super::super::lease::{FileLockLease, LeaseMode, LeasePath};
use super::super::path::RepoPath;
use crate::id::CommitId;

/// Wire name of this DAG schema.
pub const DAG_SCHEMA_VERSION: &str = "spawn-dag-v1";
/// Most bytes of a plan or node identifier.
pub const DAG_ID_CAP: usize = 64;
/// Most bytes of a worker name.
pub const DAG_WORKER_CAP: usize = 128;
/// Most bytes of a reason string.
pub const DAG_REASON_CAP: usize = 200;
/// Deepest layer a plan may name. Layers count from 1.
pub const MAX_DAG_DEPTH: u32 = 7;
/// Most children one node may fan out to.
pub const MAX_DAG_FANOUT: usize = 64;
/// Most nodes one plan may hold.
pub const MAX_DAG_NODES: usize = 256;
/// Most times one node may be reworked after a rejection.
pub const MAX_DAG_REWORK: u32 = 8;

/// Most bytes of a commit identifier this module accepts.
const COMMIT_ID_CAP: usize = 256;

/// Why a DAG value, transition or rollup is refused. Every variant has one
/// stable [`DagError::wire_code`], so a caller can match the refusal without
/// parsing its message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DagError {
    /// A token, path or commit is empty, padded, oversized or not printable.
    #[error("{what} refused: {reason}")]
    InvalidInput {
        /// What was checked: a node id, a path, a commit.
        what: &'static str,
        /// What is wrong with it.
        reason: String,
    },
    /// An event's digest does not follow from the previous one.
    #[error("event chain is broken: {reason}")]
    BrokenChain {
        /// Where the chain stopped agreeing.
        reason: String,
    },
    /// Two nodes of one plan share an identifier.
    #[error("node {node_id} is declared twice")]
    DuplicateNode {
        /// The repeated identifier.
        node_id: String,
    },
    /// A dependency, parent or event names a node the plan does not hold.
    #[error("node {node_id} is not in the plan")]
    UnknownNode {
        /// The missing identifier.
        node_id: String,
    },
    /// The plan's shape is not a DAG of the declared layers.
    #[error("plan topology refused: {reason}")]
    InvalidTopology {
        /// What breaks the shape.
        reason: String,
    },
    /// A counted limit of the plan's budget is past its cap.
    #[error("{what} is {actual}, over its limit of {limit}")]
    BudgetExceeded {
        /// Which budget was exceeded: depth, fanout, nodes, rework.
        what: &'static str,
        /// The counted amount.
        actual: usize,
        /// The budget's cap.
        limit: usize,
    },
    /// Following dependencies from a node returns to it.
    #[error("node {node_id} is part of a cycle")]
    CycleDetected {
        /// A node on the cycle.
        node_id: String,
    },
    /// A node was advanced while one of its dependencies is still open.
    #[error("node {node_id} still waits on {dep_id}")]
    DependencyUnmet {
        /// The node that was advanced.
        node_id: String,
        /// The dependency that is not verified.
        dep_id: String,
    },
    /// Two leases of one wave cover the same path and one of them is exclusive.
    #[error("leases {left} and {right} conflict")]
    LeaseConflict {
        /// One side of the conflict.
        left: String,
        /// The other side.
        right: String,
    },
    /// A node touched a path its lease does not cover.
    #[error("node {node_id} touched {path} outside its lease")]
    LeaseViolation {
        /// The node that touched the path.
        node_id: String,
        /// The path outside the lease.
        path: String,
    },
    /// An event does not apply to the node's current outcome.
    #[error("node {node_id} refuses the transition: {reason}")]
    InvalidTransition {
        /// The node the event named.
        node_id: String,
        /// Why this outcome cannot take that event.
        reason: &'static str,
    },
    /// An event arrived from a worker other than the one running the node.
    #[error("node {node_id} is run by {expected}, not {actual}")]
    WorkerMismatch {
        /// The node the event named.
        node_id: String,
        /// The worker the running outcome records.
        expected: String,
        /// The worker the event names.
        actual: String,
    },
    /// A node was rejected again after its rework budget was spent.
    #[error("node {node_id} has used its {max_rework} rework attempts")]
    ReworkBudgetExhausted {
        /// The node that can no longer be reworked.
        node_id: String,
        /// The budget it exhausted.
        max_rework: u32,
    },
    /// A wave or rollup names a node whose gate has not passed.
    #[error("node {node_id} has no verified gate")]
    GateNotVerified {
        /// The node that is not verified.
        node_id: String,
    },
    /// Fewer nodes verified than the rollup expected.
    #[error("rollup verified {verified} of {expected} nodes")]
    IncompleteRollup {
        /// How many nodes verified.
        verified: usize,
        /// How many the rollup required.
        expected: usize,
    },
    /// The recorded rollup count is not the count the plan produced.
    #[error("rollup expected {expected} verified nodes, found {actual}")]
    RollupMismatch {
        /// The count the rollup event recorded.
        expected: u32,
        /// The count the fold produced.
        actual: u32,
    },
}

impl DagError {
    /// Stable snake-case code of this refusal, one per variant.
    pub const fn wire_code(&self) -> &'static str {
        match self {
            Self::InvalidInput { .. } => "invalid_input",
            Self::BrokenChain { .. } => "broken_chain",
            Self::DuplicateNode { .. } => "duplicate_node",
            Self::UnknownNode { .. } => "unknown_node",
            Self::InvalidTopology { .. } => "invalid_topology",
            Self::BudgetExceeded { .. } => "budget_exceeded",
            Self::CycleDetected { .. } => "cycle_detected",
            Self::DependencyUnmet { .. } => "dependency_unmet",
            Self::LeaseConflict { .. } => "lease_conflict",
            Self::LeaseViolation { .. } => "lease_violation",
            Self::InvalidTransition { .. } => "invalid_transition",
            Self::WorkerMismatch { .. } => "worker_mismatch",
            Self::ReworkBudgetExhausted { .. } => "rework_budget_exhausted",
            Self::GateNotVerified { .. } => "gate_not_verified",
            Self::IncompleteRollup { .. } => "incomplete_rollup",
            Self::RollupMismatch { .. } => "rollup_mismatch",
        }
    }
}

/// `raw` as an owned token: non-empty, no surrounding whitespace, every byte
/// printable ASCII (`0x20..=0x7e`), and at most `cap` bytes. `what` names the
/// token in the [`DagError::InvalidInput`] a refusal carries.
pub fn check_ascii_token(what: &'static str, raw: &str, cap: usize) -> Result<String, DagError> {
    let invalid = |reason: String| DagError::InvalidInput { what, reason };
    if raw.is_empty() {
        return Err(invalid("empty".to_owned()));
    }
    if raw.trim() != raw {
        return Err(invalid("leading or trailing whitespace".to_owned()));
    }
    if !raw.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) {
        return Err(invalid("byte outside printable ASCII".to_owned()));
    }
    if raw.len() > cap {
        return Err(invalid(format!("{cap} byte cap exceeded")));
    }
    Ok(raw.to_owned())
}

/// `commit` as a token this module accepts: non-empty, trimmed, printable
/// ASCII, and at most 256 bytes. `what` names it in a refusal.
pub fn validate_commit_id(what: &'static str, commit: &CommitId) -> Result<(), DagError> {
    check_ascii_token(what, commit.as_str(), COMMIT_ID_CAP)?;
    Ok(())
}

/// The four caps of one plan. Each must sit inside the module's hard range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DagBudget {
    /// Deepest layer the plan may use, in `1..=7`.
    pub max_depth: u32,
    /// Widest fan-out the plan may use, in `1..=64`.
    pub max_fanout: usize,
    /// Most nodes the plan may hold, in `1..=256`.
    pub max_nodes: usize,
    /// Most rework attempts one node may spend, in `1..=8`.
    pub max_rework: u32,
}

/// One budget cap must sit in `1..=limit`. `limit` is anything that prints, so a
/// `u32` cap and a `usize` cap share one check without a cast between them.
fn check_range(what: &'static str, ok: bool, limit: impl fmt::Display) -> Result<(), DagError> {
    if ok {
        Ok(())
    } else {
        Err(DagError::InvalidInput {
            what,
            reason: format!("outside 1..={limit}"),
        })
    }
}

impl DagBudget {
    /// Whether every cap is inside its hard range.
    pub fn validate(&self) -> Result<(), DagError> {
        check_range(
            "max_depth",
            (1..=MAX_DAG_DEPTH).contains(&self.max_depth),
            MAX_DAG_DEPTH,
        )?;
        check_range(
            "max_fanout",
            (1..=MAX_DAG_FANOUT).contains(&self.max_fanout),
            MAX_DAG_FANOUT,
        )?;
        check_range(
            "max_nodes",
            (1..=MAX_DAG_NODES).contains(&self.max_nodes),
            MAX_DAG_NODES,
        )?;
        check_range(
            "max_rework",
            (1..=MAX_DAG_REWORK).contains(&self.max_rework),
            MAX_DAG_REWORK,
        )?;
        Ok(())
    }
}

/// What a node contributes to the plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    /// The plan's root contract.
    ContractRoot,
    /// A domain core the leaves implement.
    DomainCore,
    /// One leaf unit of work.
    LeafUnit,
    /// The node that lands verified leaves together.
    Integrator,
    /// A gate the plan must pass before it rolls up.
    GateCheck,
}

/// Whether a lease names one file or a directory tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DagLeaseKind {
    /// One file, and only it.
    File,
    /// A directory and everything below it.
    Dir,
}

/// A lease as a plan records it, before it becomes a [`FileLockLease`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DagLeaseSpec {
    /// Repository path the lease is rooted at.
    pub path: String,
    /// Whether `path` is a file or a directory.
    pub kind: DagLeaseKind,
    /// How the lease is held.
    pub mode: LeaseMode,
}

impl DagLeaseSpec {
    /// This spec as a file-lock lease, or [`DagError::InvalidInput`] when
    /// `path` is not a [`RepoPath`].
    pub fn to_file_lock_lease(&self) -> Result<FileLockLease, DagError> {
        let path = RepoPath::new(&self.path).map_err(|_| DagError::InvalidInput {
            what: "lease path",
            reason: "not a repository path".to_owned(),
        })?;
        let path = match self.kind {
            DagLeaseKind::File => LeasePath::File(path),
            DagLeaseKind::Dir => LeasePath::Dir(path),
        };
        Ok(FileLockLease {
            path,
            mode: self.mode,
        })
    }
}

/// One node of a plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeSpec {
    /// Identifier, unique inside its plan.
    pub id: String,
    /// The node this one hangs from, absent only for the root.
    pub parent: Option<String>,
    /// Layer, counting from 1 at the root.
    pub layer: u32,
    /// What the node contributes.
    pub kind: NodeKind,
    /// Nodes that must be verified before this one starts.
    pub depends_on: Vec<String>,
    /// Paths this node may change.
    pub leases: Vec<DagLeaseSpec>,
    /// Commit the node starts from.
    pub base_commit: CommitId,
}

/// A whole plan: its budget and every node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DagPlan {
    /// [`DAG_SCHEMA_VERSION`] for a plan this module accepts.
    pub schema_version: String,
    /// Identifier of this plan.
    pub plan_id: String,
    /// Commit every node is rooted at.
    pub root_base: CommitId,
    /// Caps the plan must fit inside.
    pub budget: DagBudget,
    /// The nodes, in plan order.
    pub nodes: Vec<NodeSpec>,
}

/// One wave of a schedule: nodes that may run together.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlannedWave {
    /// Wave number, counting from 0.
    pub wave: u32,
    /// Nodes of this wave, in plan order.
    pub nodes: Vec<String>,
}

/// A plan folded into waves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WaveSchedule {
    /// [`DAG_SCHEMA_VERSION`] for a schedule this module accepts.
    pub schema_version: String,
    /// Plan this schedule was folded from.
    pub plan_id: String,
    /// How many nodes the plan holds.
    pub node_count: usize,
    /// How many waves the fold produced.
    pub wave_count: usize,
    /// Most nodes any one wave holds.
    pub max_wave_width: usize,
    /// Nodes on the longest dependency chain.
    pub critical_path_len: usize,
    /// The waves, in order.
    pub waves: Vec<PlannedWave>,
}

/// Evidence one gate produced. `passed` is derived, never stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum GateEvidence {
    /// `cargo fmt`, clippy and the test suite.
    FmtClippyTest {
        /// Clippy warnings. Zero is clean.
        clippy_warnings: u32,
        /// Tests that passed.
        tests_passed: u32,
        /// Tests that failed.
        tests_failed: u32,
        /// Digest of the diagnostic the gate printed.
        diagnostic_digest: Sha256,
        /// Why the gate failed, absent when it passed.
        reason: Option<String>,
    },
    /// The module-boundary guard.
    BoundaryGuard {
        /// Boundary violations. Zero is clean.
        violations: u32,
        /// Digest of the diagnostic the guard printed.
        diagnostic_digest: Sha256,
        /// Why the guard failed, absent when it passed.
        reason: Option<String>,
    },
    /// A blind vector suite: every vector must pass.
    BlindVectorSuite {
        /// Vectors that passed.
        passed: u32,
        /// Vectors that ran.
        total: u32,
        /// Digest of the diagnostic the suite printed.
        diagnostic_digest: Sha256,
        /// Why the suite failed, absent when it passed.
        reason: Option<String>,
    },
}

impl GateEvidence {
    /// Digest of the diagnostic this gate printed.
    pub const fn diagnostic_digest(&self) -> &Sha256 {
        match self {
            Self::FmtClippyTest {
                diagnostic_digest, ..
            }
            | Self::BoundaryGuard {
                diagnostic_digest, ..
            }
            | Self::BlindVectorSuite {
                diagnostic_digest, ..
            } => diagnostic_digest,
        }
    }

    /// Why the gate failed, if it said.
    pub fn reason(&self) -> Option<&str> {
        let reason = match self {
            Self::FmtClippyTest { reason, .. }
            | Self::BoundaryGuard { reason, .. }
            | Self::BlindVectorSuite { reason, .. } => reason,
        };
        reason.as_deref()
    }

    /// Whether the gate's own counts say it passed.
    ///
    /// `FmtClippyTest` passes with no clippy warning, no failed test and at
    /// least one passing test. `BoundaryGuard` passes with no violation.
    /// `BlindVectorSuite` passes when every vector of a non-empty run passed.
    pub const fn passed(&self) -> bool {
        match self {
            Self::FmtClippyTest {
                clippy_warnings,
                tests_passed,
                tests_failed,
                ..
            } => *clippy_warnings == 0 && *tests_failed == 0 && *tests_passed > 0,
            Self::BoundaryGuard { violations, .. } => *violations == 0,
            Self::BlindVectorSuite { passed, total, .. } => *total > 0 && *passed == *total,
        }
    }
}

/// Where one node stands. The phases are closed: a node is pending, running,
/// rejected, verified or escalated, and each phase carries only its own facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum NodeOutcome {
    /// Not started.
    Pending {},
    /// Started, on its `attempt`, by `worker`.
    Running {
        /// Which attempt this run is, counting from 1.
        attempt: u32,
        /// Worker that holds the node.
        worker: String,
    },
    /// Its gate refused it.
    GateRejected {
        /// Attempts spent, including the rejected one.
        attempts_used: u32,
        /// Digest of the diagnostic the gate printed.
        diagnostic_digest: Sha256,
        /// Why the gate refused it.
        reason: String,
    },
    /// Its gate passed.
    Verified {
        /// Attempts spent to reach the pass.
        attempts: u32,
        /// Commit the passing attempt produced.
        head_commit: CommitId,
        /// Digest of the passing gate.
        gate_digest: Sha256,
    },
    /// Given up: a person has to look at it.
    Escalated {
        /// Attempts spent before it was given up.
        attempts_used: u32,
        /// Why it was given up.
        reason: String,
    },
}

impl NodeOutcome {
    /// Wire name of this phase.
    pub const fn status_name(&self) -> &'static str {
        match self {
            Self::Pending {} => "pending",
            Self::Running { .. } => "running",
            Self::GateRejected { .. } => "gate_rejected",
            Self::Verified { .. } => "verified",
            Self::Escalated { .. } => "escalated",
        }
    }

    /// Attempts recorded against this node: none while it is pending.
    pub const fn attempts(&self) -> u32 {
        match self {
            Self::Pending {} => 0,
            Self::Running { attempt, .. } => *attempt,
            Self::GateRejected { attempts_used, .. } | Self::Escalated { attempts_used, .. } => {
                *attempts_used
            }
            Self::Verified { attempts, .. } => *attempts,
        }
    }
}

/// One event of a plan's log, chained to the event before it by digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DagEventEnvelope {
    /// Position in the log, counting from 1.
    pub seq: u64,
    /// Digest of the previous envelope, absent for the first.
    pub prev_digest: Option<Sha256>,
    /// Digest of this envelope.
    pub event_digest: Sha256,
    /// What happened.
    pub kind: DagEventKind,
}

impl DagEventEnvelope {
    /// Construct an envelope whose [`Self::event_digest`] commits to `seq`,
    /// `prev_digest`, and `kind` using [`super::proof::compute_event_digest`].
    pub fn sealed(seq: u64, prev_digest: Option<Sha256>, kind: DagEventKind) -> Self {
        let event_digest = super::proof::compute_event_digest(seq, prev_digest.as_ref(), &kind);
        Self {
            seq,
            prev_digest,
            event_digest,
            kind,
        }
    }
}

/// What one log event does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum DagEventKind {
    /// A worker takes a pending node.
    StartNode {
        /// The node it takes.
        node_id: String,
        /// The worker that takes it.
        worker: String,
    },
    /// A worker reports the gate result of a node it ran.
    RecordGate {
        /// The node the gate covers.
        node_id: String,
        /// The worker that ran it.
        worker: String,
        /// Commit the attempt produced.
        head_commit: CommitId,
        /// Paths the attempt changed.
        touched_paths: Vec<String>,
        /// What the gate reported.
        gate: GateEvidence,
    },
    /// A node is given up.
    EscalateNode {
        /// The node that is given up.
        node_id: String,
        /// Why.
        reason: String,
    },
    /// A wave's nodes all verified.
    VerifyWave {
        /// The wave.
        wave: u32,
        /// The nodes that verified.
        node_ids: Vec<String>,
    },
    /// The plan's rollup is closed.
    FinalizeRollup {
        /// How many nodes must be verified for the rollup to hold.
        expected_verified_count: u32,
    },
}
