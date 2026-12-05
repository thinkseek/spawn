//! Frozen root types of a coordination DAG: the plan, the wave schedule, the
//! gate evidence a node carries, and the event log that folds into outcomes.
//!
//! Pure values only. Callers read trees and the control log and hand this
//! module strings and digests; nothing here touches a filesystem, a clock, a
//! network or another spawn crate.

mod types;

pub use types::{
    DAG_ID_CAP, DAG_REASON_CAP, DAG_SCHEMA_VERSION, DAG_WORKER_CAP, DagBudget, DagError,
    DagEventEnvelope, DagEventKind, DagLeaseKind, DagLeaseSpec, DagPlan, GateEvidence,
    MAX_DAG_DEPTH, MAX_DAG_FANOUT, MAX_DAG_NODES, MAX_DAG_REWORK, NodeKind, NodeOutcome, NodeSpec,
    PlannedWave, RollupAttestation, WaveSchedule, check_ascii_token, validate_commit_id,
};
