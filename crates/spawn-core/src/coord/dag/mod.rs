//! Frozen root types and Layer 1/Layer 2 domain cores of a coordination DAG:
//! topology validation, lease conflict algebra, node lifecycle ledger, wave
//! planning, critical-path analysis, gate/rework policies, causal folding,
//! wire schemas, and deterministic proof/rollup digests.
//!
//! Pure values only. Callers read trees and the control log and hand this
//! module strings and digests; nothing here touches a filesystem, a clock, a
//! network or another spawn crate.

pub mod critical_path;
pub mod evaluator;
pub mod gate_policy;
pub mod lease_audit;
pub mod lease_guard;
pub mod lease_matrix;
pub mod ledger_fold;
pub mod lifecycle;
pub mod merge_safety;
pub mod proof;
pub mod rework_policy;
pub mod rollup_verifier;
pub mod subgraph;
pub mod summary;
pub mod topology;
pub mod types;
pub mod wave_planner;
pub mod wire_schema;

#[cfg(test)]
mod tests;

pub use critical_path::{CriticalPathReport, analyze_critical_path};
pub use evaluator::{evaluate_dag_json, plan_waves_json};
pub use gate_policy::{GateVerdict, evaluate_gate_evidence};
pub use lease_audit::{LeaseAuditReport, audit_leases};
pub use lease_guard::verify_touched_paths;
pub use lease_matrix::{
    compile_node_leases, exclusive_lease_covers_path, find_wave_lease_conflict,
    nodes_leases_conflict,
};
pub use ledger_fold::{FoldSummary, fold_dag_events, validate_event_chain};
pub use lifecycle::DagLedger;
pub use merge_safety::{WaveMergeCertificate, verify_wave_merge_safe};
pub use proof::{
    compute_event_digest, compute_node_digest, compute_rollup_digest, compute_wave_digest,
};
pub use rework_policy::{ReworkDecision, decide_rework};
pub use rollup_verifier::verify_dag_rollup;
pub use subgraph::{
    ImpactedSubgraph, MultiImpactedSubgraph, impacted_by_paths, impacted_nodes,
    impacted_nodes_multi,
};
pub use summary::render_dag_tree;
pub use topology::{node_dependencies, validate_plan_topology};
pub use types::{
    DAG_ID_CAP, DAG_REASON_CAP, DAG_SCHEMA_VERSION, DAG_WORKER_CAP, DagBudget, DagError,
    DagEventEnvelope, DagEventKind, DagLeaseKind, DagLeaseSpec, DagPlan, GateEvidence,
    MAX_DAG_DEPTH, MAX_DAG_FANOUT, MAX_DAG_NODES, MAX_DAG_REWORK, NodeKind, NodeOutcome, NodeSpec,
    PlannedWave, RollupAttestation, WaveSchedule, check_ascii_token, validate_commit_id,
};
pub use wave_planner::plan_waves;
pub use wire_schema::{
    DagErrorResponse, DagVerifyOkResponse, DagVerifyRequest, NodeStatusView, WavePlanOkResponse,
};
