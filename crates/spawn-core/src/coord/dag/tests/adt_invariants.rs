//! Closed-set wire codes and strict-serde invariants of the coordination DAG.
//!
//! Every [`DagError`] variant owns one stable [`DagError::wire_code`], and the
//! sixteen codes are pairwise distinct. Every serialized enum is internally
//! tagged and refuses a field its variant does not declare, including the empty
//! struct variants serde would otherwise accept as units.

use std::collections::BTreeSet;

use crate::coord::Sha256;
use crate::coord::dag::*;
use crate::id::CommitId;

const CLOSED_WIRE_CODES: [&str; 16] = [
    "invalid_input",
    "broken_chain",
    "duplicate_node",
    "unknown_node",
    "invalid_topology",
    "budget_exceeded",
    "cycle_detected",
    "dependency_unmet",
    "lease_conflict",
    "lease_violation",
    "invalid_transition",
    "worker_mismatch",
    "rework_budget_exhausted",
    "gate_not_verified",
    "incomplete_rollup",
    "rollup_mismatch",
];

fn digest() -> Sha256 {
    Sha256::of(b"adt-invariants")
}

fn commit() -> CommitId {
    CommitId::new("abc123def456").expect("commit")
}

fn input_and_chain_errors() -> [DagError; 2] {
    [
        DagError::InvalidInput {
            what: "node id",
            reason: "empty".to_owned(),
        },
        DagError::BrokenChain {
            reason: "digest gap".to_owned(),
        },
    ]
}

fn topology_errors() -> [DagError; 6] {
    [
        DagError::DuplicateNode {
            node_id: "n".to_owned(),
        },
        DagError::UnknownNode {
            node_id: "missing".to_owned(),
        },
        DagError::InvalidTopology {
            reason: "two roots".to_owned(),
        },
        DagError::BudgetExceeded {
            what: "nodes",
            actual: 3,
            limit: 2,
        },
        DagError::CycleDetected {
            node_id: "loop".to_owned(),
        },
        DagError::DependencyUnmet {
            node_id: "child".to_owned(),
            dep_id: "parent".to_owned(),
        },
    ]
}

fn lease_and_transition_errors() -> [DagError; 4] {
    [
        DagError::LeaseConflict {
            left: "a".to_owned(),
            right: "b".to_owned(),
        },
        DagError::LeaseViolation {
            node_id: "n".to_owned(),
            path: "crates/x.rs".to_owned(),
        },
        DagError::InvalidTransition {
            node_id: "n".to_owned(),
            reason: "pending",
        },
        DagError::WorkerMismatch {
            node_id: "n".to_owned(),
            expected: "alice".to_owned(),
            actual: "bob".to_owned(),
        },
    ]
}

fn rollup_errors() -> [DagError; 4] {
    [
        DagError::ReworkBudgetExhausted {
            node_id: "n".to_owned(),
            max_rework: 8,
        },
        DagError::GateNotVerified {
            node_id: "n".to_owned(),
        },
        DagError::IncompleteRollup {
            verified: 1,
            expected: 2,
        },
        DagError::RollupMismatch {
            expected: 2,
            actual: 1,
        },
    ]
}

fn all_errors() -> [DagError; 16] {
    let [input, chain] = input_and_chain_errors();
    let [duplicate, unknown, topology, budget, cycle, unmet] = topology_errors();
    let [conflict, violation, transition, worker] = lease_and_transition_errors();
    let [rework, gate, incomplete, mismatch] = rollup_errors();
    [
        input, chain, duplicate, unknown, topology, budget, cycle, unmet, conflict, violation,
        transition, worker, rework, gate, incomplete, mismatch,
    ]
}

#[test]
fn dag_error_wire_codes_are_sixteen_and_pairwise_distinct() {
    let errors = all_errors();
    let codes: Vec<&str> = errors.iter().map(DagError::wire_code).collect();
    assert_eq!(codes.len(), CLOSED_WIRE_CODES.len());
    assert_eq!(codes.as_slice(), CLOSED_WIRE_CODES.as_slice());
    let unique: BTreeSet<&str> = codes.iter().copied().collect();
    assert_eq!(unique.len(), CLOSED_WIRE_CODES.len());
    let closed: BTreeSet<&str> = CLOSED_WIRE_CODES.iter().copied().collect();
    assert_eq!(unique, closed);
}

#[test]
fn pending_outcome_rejects_a_smuggled_worker_and_round_trips() {
    let smuggled = serde_json::from_str::<NodeOutcome>(r#"{"status":"pending","worker":"rogue"}"#);
    assert!(smuggled.is_err());

    let pending = serde_json::from_str::<NodeOutcome>(r#"{"status":"pending"}"#).expect("pending");
    assert!(matches!(pending, NodeOutcome::Pending {}));
    let wire = serde_json::to_value(&pending).expect("encode");
    assert_eq!(wire, serde_json::json!({"status": "pending"}));
    let again: NodeOutcome = serde_json::from_value(wire).expect("decode");
    assert_eq!(again, pending);
}

#[test]
fn no_action_rejects_a_smuggled_field_and_round_trips() {
    let smuggled = serde_json::from_str::<ReworkDecision>(r#"{"action":"no_action","extra":1}"#);
    assert!(smuggled.is_err());

    let decision =
        serde_json::from_str::<ReworkDecision>(r#"{"action":"no_action"}"#).expect("no action");
    assert!(matches!(decision, ReworkDecision::NoAction {}));
    let wire = serde_json::to_value(&decision).expect("encode");
    assert_eq!(wire, serde_json::json!({"action": "no_action"}));
    let again: ReworkDecision = serde_json::from_value(wire).expect("decode");
    assert_eq!(again, decision);
}

fn node_outcomes() -> [NodeOutcome; 5] {
    [
        NodeOutcome::Pending {},
        NodeOutcome::Running {
            attempt: 1,
            worker: "w".to_owned(),
        },
        NodeOutcome::GateRejected {
            attempts_used: 2,
            diagnostic_digest: digest(),
            reason: "fmt".to_owned(),
        },
        NodeOutcome::Verified {
            attempts: 1,
            head_commit: commit(),
            gate_digest: digest(),
        },
        NodeOutcome::Escalated {
            attempts_used: 2,
            reason: "needs a person".to_owned(),
        },
    ]
}

fn rework_decisions() -> [ReworkDecision; 4] {
    [
        ReworkDecision::NoAction {},
        ReworkDecision::RetrySameBase { next_attempt: 2 },
        ReworkDecision::EscalateToPlanner {
            attempts_used: 8,
            reason: "still red".to_owned(),
        },
        ReworkDecision::HaltWave {
            reason: "given up".to_owned(),
        },
    ]
}

fn gate_verdicts() -> [GateVerdict; 2] {
    [
        GateVerdict::Passed {
            diagnostic_digest: digest(),
        },
        GateVerdict::Rejected {
            diagnostic_digest: digest(),
            reason: "tests red".to_owned(),
        },
    ]
}

fn gate_evidence() -> [GateEvidence; 3] {
    [
        GateEvidence::FmtClippyTest {
            clippy_warnings: 0,
            tests_passed: 1,
            tests_failed: 0,
            diagnostic_digest: digest(),
            reason: None,
        },
        GateEvidence::BoundaryGuard {
            violations: 0,
            diagnostic_digest: digest(),
            reason: None,
        },
        GateEvidence::BlindVectorSuite {
            passed: 1,
            total: 1,
            diagnostic_digest: digest(),
            reason: None,
        },
    ]
}

fn event_kinds() -> [DagEventKind; 5] {
    [
        DagEventKind::StartNode {
            node_id: "n".to_owned(),
            worker: "w".to_owned(),
        },
        DagEventKind::RecordGate {
            node_id: "n".to_owned(),
            worker: "w".to_owned(),
            head_commit: commit(),
            touched_paths: vec!["crates/x.rs".to_owned()],
            gate: GateEvidence::BoundaryGuard {
                violations: 0,
                diagnostic_digest: digest(),
                reason: None,
            },
        },
        DagEventKind::EscalateNode {
            node_id: "n".to_owned(),
            reason: "stuck".to_owned(),
        },
        DagEventKind::VerifyWave {
            wave: 0,
            node_ids: vec!["n".to_owned()],
        },
        DagEventKind::FinalizeRollup {
            expected_verified_count: 1,
        },
    ]
}

fn round_trip<T>(value: &T)
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let wire = serde_json::to_value(value).expect("encode");
    let again: T = serde_json::from_value(wire.clone()).expect("decode");
    assert_eq!(&again, value);
    let smuggled = smuggle(&wire);
    assert!(
        serde_json::from_value::<T>(smuggled).is_err(),
        "unknown field must be refused: {wire}"
    );
}

fn smuggle(wire: &serde_json::Value) -> serde_json::Value {
    let mut smuggled = wire.clone();
    let object = smuggled.as_object_mut().expect("tagged object");
    object.insert("smuggled".to_owned(), serde_json::json!(1));
    smuggled
}

#[test]
fn node_outcome_keeps_its_tag_and_refuses_unknown_fields() {
    for outcome in &node_outcomes() {
        round_trip(outcome);
        let wire = serde_json::to_value(outcome).expect("encode");
        let tag = wire.get("status").and_then(serde_json::Value::as_str);
        assert_eq!(tag, Some(outcome.status_name()));
    }
}

#[test]
fn rework_decision_keeps_its_tag_and_refuses_unknown_fields() {
    let tags = [
        "no_action",
        "retry_same_base",
        "escalate_to_planner",
        "halt_wave",
    ];
    for (decision, tag) in rework_decisions().iter().zip(tags) {
        round_trip(decision);
        let wire = serde_json::to_value(decision).expect("encode");
        let got = wire.get("action").and_then(serde_json::Value::as_str);
        assert_eq!(got, Some(tag));
    }
}

#[test]
fn gate_verdict_keeps_its_tag_and_refuses_unknown_fields() {
    let tags = ["passed", "rejected"];
    for (verdict, tag) in gate_verdicts().iter().zip(tags) {
        round_trip(verdict);
        let wire = serde_json::to_value(verdict).expect("encode");
        let got = wire.get("verdict").and_then(serde_json::Value::as_str);
        assert_eq!(got, Some(tag));
    }
}

#[test]
fn gate_evidence_keeps_its_tag_and_refuses_unknown_fields() {
    let tags = ["fmt_clippy_test", "boundary_guard", "blind_vector_suite"];
    for (evidence, tag) in gate_evidence().iter().zip(tags) {
        round_trip(evidence);
        let wire = serde_json::to_value(evidence).expect("encode");
        let got = wire.get("kind").and_then(serde_json::Value::as_str);
        assert_eq!(got, Some(tag));
    }
}

#[test]
fn event_kind_keeps_its_tag_and_refuses_unknown_fields() {
    let tags = [
        "start_node",
        "record_gate",
        "escalate_node",
        "verify_wave",
        "finalize_rollup",
    ];
    for (kind, tag) in event_kinds().iter().zip(tags) {
        round_trip(kind);
        let wire = serde_json::to_value(kind).expect("encode");
        let got = wire.get("type").and_then(serde_json::Value::as_str);
        assert_eq!(got, Some(tag));
    }
}

#[test]
fn node_kind_and_lease_kind_refuse_unknown_tags() {
    for (kind, tag) in [
        (NodeKind::ContractRoot, "contract_root"),
        (NodeKind::DomainCore, "domain_core"),
        (NodeKind::LeafUnit, "leaf_unit"),
        (NodeKind::Integrator, "integrator"),
        (NodeKind::GateCheck, "gate_check"),
    ] {
        let wire = serde_json::to_value(kind).expect("encode");
        assert_eq!(wire, serde_json::Value::String(tag.to_owned()));
        let again: NodeKind = serde_json::from_value(wire).expect("decode");
        assert_eq!(again, kind);
    }
    for (kind, tag) in [(DagLeaseKind::File, "file"), (DagLeaseKind::Dir, "dir")] {
        let wire = serde_json::to_value(kind).expect("encode");
        assert_eq!(wire, serde_json::Value::String(tag.to_owned()));
        let again: DagLeaseKind = serde_json::from_value(wire).expect("decode");
        assert_eq!(again, kind);
    }
    assert!(serde_json::from_str::<NodeKind>(r#""not_a_kind""#).is_err());
    assert!(serde_json::from_str::<DagLeaseKind>(r#""not_a_lease""#).is_err());
    assert!(serde_json::from_str::<NodeKind>(r#"{"kind":"leaf_unit","extra":1}"#).is_err());
    assert!(serde_json::from_str::<DagLeaseKind>(r#"{"kind":"file"}"#).is_err());
}
