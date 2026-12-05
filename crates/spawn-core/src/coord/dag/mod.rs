//! Frozen root types and Layer 1 domain cores of a coordination DAG:
//! topology validation, lease conflict algebra, node lifecycle ledger, and
//! deterministic proof/rollup digests.
//!
//! Pure values only. Callers read trees and the control log and hand this
//! module strings and digests; nothing here touches a filesystem, a clock, a
//! network or another spawn crate.

pub mod lease_matrix;
pub mod lifecycle;
pub mod proof;
pub mod topology;
pub mod types;

pub use lease_matrix::{
    compile_node_leases, exclusive_lease_covers_path, find_wave_lease_conflict,
    nodes_leases_conflict,
};
pub use lifecycle::DagLedger;
pub use proof::{compute_node_digest, compute_rollup_digest, compute_wave_digest};
pub use topology::{node_dependencies, validate_plan_topology};
pub use types::{
    DAG_ID_CAP, DAG_REASON_CAP, DAG_SCHEMA_VERSION, DAG_WORKER_CAP, DagBudget, DagError,
    DagEventEnvelope, DagEventKind, DagLeaseKind, DagLeaseSpec, DagPlan, GateEvidence,
    MAX_DAG_DEPTH, MAX_DAG_FANOUT, MAX_DAG_NODES, MAX_DAG_REWORK, NodeKind, NodeOutcome, NodeSpec,
    PlannedWave, RollupAttestation, WaveSchedule, check_ascii_token, validate_commit_id,
};
