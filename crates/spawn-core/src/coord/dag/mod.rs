//! Frozen root types and Layer 1/Layer 2 domain cores of a coordination DAG:
//! topology validation, lease conflict algebra, node lifecycle ledger, wave
//! planning, critical-path analysis, impacted-subgraph slicing, causal folding,
//! wire schemas, and deterministic event/rollup digests.
//!
//! Pure values only. Callers read trees and the control log and hand this
//! module strings and digests; nothing here touches a filesystem, a clock, a
//! network or another spawn crate.

pub mod critical_path;
pub mod lease_audit;
pub mod lease_matrix;
pub mod ledger_fold;
pub mod lifecycle;
pub mod proof;
pub mod subgraph;
pub mod topology;
pub mod types;
pub mod wave_planner;
pub mod wire_schema;

pub use critical_path::analyze_critical_path;
pub use lease_audit::audit_leases;
pub use ledger_fold::{FoldSummary, fold_dag_events};
pub use lifecycle::DagLedger;
pub use proof::{compute_event_digest, compute_rollup_digest};
pub use subgraph::impacted_by_paths;
pub use subgraph::impacted_nodes;
pub use types::{
    DAG_ID_CAP, DAG_REASON_CAP, DAG_SCHEMA_VERSION, DAG_WORKER_CAP, DagBudget, DagError,
    DagEventEnvelope, DagEventKind, DagLeaseKind, DagLeaseSpec, DagPlan, GateEvidence,
    MAX_DAG_DEPTH, MAX_DAG_FANOUT, MAX_DAG_NODES, MAX_DAG_REWORK, NodeKind, NodeOutcome, NodeSpec,
    PlannedWave, WaveSchedule, check_ascii_token, validate_commit_id,
};
pub use wave_planner::plan_waves;
pub use wire_schema::{
    DagErrorResponse, DagVerifyOkResponse, DagVerifyRequest, WavePlanOkResponse,
};
