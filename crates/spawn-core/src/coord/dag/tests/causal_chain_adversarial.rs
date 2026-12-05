//! Adversarial checks of a coordination DAG's causal chain and its fold.
//!
//! A chain is refused before any event is applied: an empty slice, a first
//! envelope that is not sequence 1 or that names a previous digest, a later
//! sequence that repeats or skips, and a `prev_digest` that does not name the
//! envelope before it. Those refusals beat a plan that is already illegal.
//! A wave is refused when it names nothing, names one node twice, names a node
//! the plan does not hold, pairs two exclusive leases, or names a node that is
//! not verified.

use crate::coord::dag::*;
use crate::coord::{LeaseMode, Sha256};
use crate::id::CommitId;

const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HEAD_A: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const HEAD_B: &str = "cccccccccccccccccccccccccccccccccccccccc";
const HEAD_RETRY: &str = "dddddddddddddddddddddddddddddddddddddddd";

fn commit(raw: &str) -> CommitId {
    CommitId::new(raw).expect("commit")
}

fn digest(bytes: &[u8]) -> Sha256 {
    Sha256::of(bytes)
}

fn lease(path: &str, mode: LeaseMode) -> DagLeaseSpec {
    DagLeaseSpec {
        path: path.to_owned(),
        kind: DagLeaseKind::Dir,
        mode,
    }
}

fn budget() -> DagBudget {
    DagBudget {
        max_depth: 7,
        max_fanout: 64,
        max_nodes: 256,
        max_rework: 8,
    }
}

fn node(id: &str, parent: Option<&str>, layer: u32, leases: Vec<DagLeaseSpec>) -> NodeSpec {
    let kind = if parent.is_none() {
        NodeKind::ContractRoot
    } else {
        NodeKind::LeafUnit
    };
    NodeSpec {
        id: id.to_owned(),
        parent: parent.map(str::to_owned),
        layer,
        kind,
        depends_on: Vec::new(),
        leases,
        base_commit: commit(BASE),
    }
}

fn two_node_plan() -> DagPlan {
    DagPlan {
        schema_version: DAG_SCHEMA_VERSION.to_owned(),
        plan_id: "plan-chain".to_owned(),
        root_base: commit(BASE),
        budget: budget(),
        nodes: vec![
            node("root", None, 0, vec![lease("root", LeaseMode::Exclusive)]),
            node(
                "leaf",
                Some("root"),
                1,
                vec![lease("leaf", LeaseMode::Exclusive)],
            ),
        ],
    }
}

fn colliding_plan() -> DagPlan {
    DagPlan {
        schema_version: DAG_SCHEMA_VERSION.to_owned(),
        plan_id: "plan-collide".to_owned(),
        root_base: commit(BASE),
        budget: budget(),
        nodes: vec![
            node("root", None, 0, vec![lease("shared", LeaseMode::Exclusive)]),
            node(
                "leaf",
                Some("root"),
                1,
                vec![lease("shared", LeaseMode::Exclusive)],
            ),
        ],
    }
}

/// Two roots: topology refuses this plan, so a chain defect must win first.
fn two_root_plan() -> DagPlan {
    DagPlan {
        schema_version: DAG_SCHEMA_VERSION.to_owned(),
        plan_id: "plan-two-roots".to_owned(),
        root_base: commit(BASE),
        budget: budget(),
        nodes: vec![
            node("root", None, 0, vec![lease("root", LeaseMode::Exclusive)]),
            node("other", None, 0, vec![lease("other", LeaseMode::Exclusive)]),
        ],
    }
}

fn passed(bytes: &[u8]) -> GateEvidence {
    GateEvidence::BoundaryGuard {
        violations: 0,
        diagnostic_digest: digest(bytes),
        reason: None,
    }
}

fn rejected(bytes: &[u8]) -> GateEvidence {
    GateEvidence::BoundaryGuard {
        violations: 1,
        diagnostic_digest: digest(bytes),
        reason: Some("boundary".to_owned()),
    }
}

fn envelope(seq: u64, prev: Option<Sha256>, kind: DagEventKind) -> DagEventEnvelope {
    DagEventEnvelope::sealed(seq, prev, kind)
}

fn chain(kinds: Vec<DagEventKind>) -> Vec<DagEventEnvelope> {
    let mut events = Vec::new();
    for (index, kind) in kinds.into_iter().enumerate() {
        let seq = u64::try_from(index).unwrap_or(u64::MAX) + 1;
        let prev = events
            .last()
            .map(|event: &DagEventEnvelope| event.event_digest);
        events.push(envelope(seq, prev, kind));
    }
    events
}

fn start(node_id: &str) -> DagEventKind {
    DagEventKind::StartNode {
        node_id: node_id.to_owned(),
        worker: "worker".to_owned(),
    }
}

fn record(node_id: &str, head: &str, path: &str, gate: GateEvidence) -> DagEventKind {
    DagEventKind::RecordGate {
        node_id: node_id.to_owned(),
        worker: "worker".to_owned(),
        head_commit: commit(head),
        touched_paths: vec![format!("{path}/a.rs")],
        gate,
    }
}

fn verify(ids: &[&str]) -> DagEventKind {
    DagEventKind::VerifyWave {
        wave: 1,
        node_ids: ids.iter().map(|id| (*id).to_owned()).collect(),
    }
}

fn rollup(count: u32) -> DagEventKind {
    DagEventKind::FinalizeRollup {
        expected_verified_count: count,
    }
}

fn assert_broken(error: &DagError, reason: &str) {
    match error {
        DagError::BrokenChain { reason: got } => {
            assert_eq!(got, reason);
            assert_eq!(error.wire_code(), "broken_chain");
        }
        other => panic!("expected BrokenChain, got {other:?}"),
    }
}

fn assert_invalid(error: &DagError, what: &str) {
    match error {
        DagError::InvalidInput { what: got, .. } => {
            assert_eq!(*got, what);
            assert_eq!(error.wire_code(), "invalid_input");
        }
        other => panic!("expected InvalidInput, got {other:?}"),
    }
}

#[test]
fn an_empty_chain_names_events() {
    let error = validate_event_chain(&[]).expect_err("empty");
    assert_invalid(&error, "events");
    let folded = fold_dag_events(two_node_plan(), &[]).expect_err("fold empty");
    assert_invalid(&folded, "events");
}

#[test]
fn the_first_envelope_must_be_sequence_one_with_no_digest() {
    let kind = start("root");
    let zero = vec![envelope(0, None, kind.clone())];
    assert_broken(
        &validate_event_chain(&zero).expect_err("seq 0"),
        "sequence 0 does not follow the chain",
    );
    let two = vec![envelope(2, None, kind.clone())];
    assert_broken(
        &validate_event_chain(&two).expect_err("seq 2"),
        "sequence 2 does not follow the chain",
    );
    let named = vec![envelope(1, Some(digest(b"prior")), kind)];
    assert_broken(
        &validate_event_chain(&named).expect_err("first digest"),
        "digest at sequence 1 does not name the previous envelope",
    );
}

#[test]
fn a_repeated_or_gapped_sequence_breaks_before_the_fold() {
    let mut repeated = chain(vec![start("root"), start("leaf")]);
    repeated[1].seq = 1;
    assert_broken(
        &validate_event_chain(&repeated).expect_err("repeat"),
        "sequence 1 does not follow the chain",
    );
    let folded = fold_dag_events(two_node_plan(), &repeated).expect_err("fold repeat");
    assert_broken(&folded, "sequence 1 does not follow the chain");

    let mut gapped = chain(vec![start("root"), start("leaf"), start("root")]);
    gapped[2].seq = 4;
    assert_broken(
        &validate_event_chain(&gapped).expect_err("gap"),
        "sequence 4 does not follow the chain",
    );
}

#[test]
fn a_prev_digest_must_name_the_envelope_before_it() {
    let mut events = chain(vec![start("root"), start("leaf")]);
    events[1].prev_digest = Some(digest(b"tampered"));
    assert_broken(
        &validate_event_chain(&events).expect_err("tamper"),
        "digest at sequence 2 does not name the previous envelope",
    );
    events[1].prev_digest = None;
    assert_broken(
        &fold_dag_events(two_node_plan(), &events).expect_err("missing link"),
        "digest at sequence 2 does not name the previous envelope",
    );
}

#[test]
fn a_broken_chain_is_caught_before_a_plan_or_a_later_event() {
    let mut events = chain(vec![start("root"), verify(&["missing"]), rollup(0)]);
    events[1].prev_digest = Some(digest(b"not-the-prior"));
    let error = fold_dag_events(two_root_plan(), &events).expect_err("chain first");
    assert_broken(
        &error,
        "digest at sequence 2 does not name the previous envelope",
    );

    let mut gapped = chain(vec![start("ghost"), verify(&["ghost"])]);
    gapped[0].seq = 0;
    let gap = fold_dag_events(two_root_plan(), &gapped).expect_err("seq first");
    assert_broken(&gap, "sequence 0 does not follow the chain");
}

#[test]
fn a_wave_names_at_least_one_distinct_known_node() {
    let empty = chain(vec![verify(&[])]);
    assert_invalid(
        &fold_dag_events(two_node_plan(), &empty).expect_err("empty wave"),
        "node_ids",
    );
    let twice = chain(vec![verify(&["root", "root"])]);
    assert_invalid(
        &fold_dag_events(two_node_plan(), &twice).expect_err("duplicate"),
        "node_ids",
    );
    let unknown = chain(vec![verify(&["ghost"])]);
    let error = fold_dag_events(two_node_plan(), &unknown).expect_err("unknown");
    assert!(
        matches!(error, DagError::UnknownNode { ref node_id } if node_id == "ghost"),
        "{error:?}"
    );
    assert_eq!(error.wire_code(), "unknown_node");
}

#[test]
fn a_wave_refuses_a_lease_conflict_between_verified_nodes() {
    let events = chain(vec![
        start("root"),
        record("root", HEAD_A, "shared", passed(b"root")),
        start("leaf"),
        record("leaf", HEAD_B, "shared", passed(b"leaf")),
        verify(&["root", "leaf"]),
    ]);
    let error = fold_dag_events(colliding_plan(), &events).expect_err("conflict");
    assert!(
        matches!(
            error,
            DagError::LeaseConflict { ref left, ref right } if left == "root" && right == "leaf"
        ),
        "{error:?}"
    );
    assert_eq!(error.wire_code(), "lease_conflict");
}

#[test]
fn a_wave_refuses_every_unverified_phase() {
    let pending = chain(vec![verify(&["leaf"])]);
    let pending_error = fold_dag_events(two_node_plan(), &pending).expect_err("pending");
    assert!(
        matches!(pending_error, DagError::GateNotVerified { ref node_id } if node_id == "leaf"),
        "{pending_error:?}"
    );

    let running = chain(vec![start("root"), verify(&["root"])]);
    let running_error = fold_dag_events(two_node_plan(), &running).expect_err("running");
    assert!(matches!(
        running_error,
        DagError::GateNotVerified { ref node_id } if node_id == "root"
    ));

    let rejected_wave = chain(vec![
        start("root"),
        record("root", HEAD_A, "root", rejected(b"no")),
        verify(&["root"]),
    ]);
    let rejected_error = fold_dag_events(two_node_plan(), &rejected_wave).expect_err("rejected");
    assert!(matches!(
        rejected_error,
        DagError::GateNotVerified { ref node_id } if node_id == "root"
    ));

    let escalated = chain(vec![
        start("root"),
        record("root", HEAD_A, "root", rejected(b"no")),
        DagEventKind::EscalateNode {
            node_id: "root".to_owned(),
            reason: "needs a person".to_owned(),
        },
        verify(&["root"]),
    ]);
    let escalated_error = fold_dag_events(two_node_plan(), &escalated).expect_err("escalated");
    assert!(
        matches!(
            escalated_error,
            DagError::GateNotVerified { ref node_id } if node_id == "root"
        ),
        "{escalated_error:?}"
    );
    assert_eq!(escalated_error.wire_code(), "gate_not_verified");
}

fn happy_kinds() -> Vec<DagEventKind> {
    vec![
        start("root"),
        record("root", HEAD_A, "root", rejected(b"first")),
        start("root"),
        record("root", HEAD_RETRY, "root", passed(b"root-pass")),
        start("leaf"),
        record("leaf", HEAD_B, "leaf", passed(b"leaf-pass")),
        verify(&["root", "leaf"]),
        rollup(2),
    ]
}

#[test]
fn a_reject_then_retry_folds_to_one_deterministic_rollup() {
    let events = chain(happy_kinds());
    let summary = fold_dag_events(two_node_plan(), &events).expect("fold");
    assert_eq!(summary.processed_events, 8);
    assert_eq!(summary.ledger.verified_count(), 2);
    assert!(matches!(
        summary.ledger.outcome("root"),
        Some(NodeOutcome::Verified { attempts: 2, .. })
    ));
    assert!(matches!(
        summary.ledger.outcome("leaf"),
        Some(NodeOutcome::Verified { attempts: 1, .. })
    ));
    let again = fold_dag_events(two_node_plan(), &chain(happy_kinds())).expect("replay");
    assert_eq!(again.processed_events, summary.processed_events);
    assert_eq!(
        again.ledger.verified_count(),
        summary.ledger.verified_count()
    );
    assert_eq!(again.rollup_digest, summary.rollup_digest);
    assert_eq!(again.ledger.outcomes(), summary.ledger.outcomes());
}

#[test]
fn a_tampered_payload_or_forged_digest_with_rewritten_link_breaks_the_chain() {
    let mut events = chain(vec![
        start("root"),
        record("root", HEAD_A, "root", passed(b"root")),
        start("leaf"),
    ]);
    events[1].kind = record("root", HEAD_B, "root", passed(b"forged"));
    assert_broken(
        &validate_event_chain(&events).expect_err("payload tampered"),
        "event digest at sequence 2 does not match envelope payload",
    );

    let mut rewritten = chain(vec![
        start("root"),
        record("root", HEAD_A, "root", passed(b"root")),
        start("leaf"),
    ]);
    rewritten[1].event_digest = digest(b"arbitrary-forged-digest");
    rewritten[2].prev_digest = Some(rewritten[1].event_digest);
    assert_broken(
        &fold_dag_events(two_node_plan(), &rewritten).expect_err("forged digest rewritten"),
        "event digest at sequence 2 does not match envelope payload",
    );
}
