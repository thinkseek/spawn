//! Adversarial coverage of one coordination DAG's node lifecycle and rework.
//!
//! Every refusal here is driven through [`DagLedger`]: a start before a parent
//! or dependency is verified, a second start that agrees or conflicts, a gate
//! recorded from the wrong phase, worker or lease, a rework budget spent one
//! attempt at a time, and an escalation that only a rejected node may take.
//! [`decide_rework`] is checked against all five outcomes, under budgets that
//! still hold an attempt and budgets that do not.

use crate::coord::dag::{
    DAG_SCHEMA_VERSION, DagBudget, DagError, DagLeaseKind, DagLeaseSpec, DagLedger, DagPlan,
    GateEvidence, NodeKind, NodeOutcome, NodeSpec, ReworkDecision, decide_rework,
};
use crate::coord::{LeaseMode, Sha256};
use crate::id::CommitId;

/// A commit id the ledger accepts.
fn commit(raw: &str) -> CommitId {
    CommitId::new(raw).expect("commit id")
}

/// Digest of `bytes`, so two gates differ exactly when their bytes differ.
fn digest(bytes: &[u8]) -> Sha256 {
    Sha256::of(bytes)
}

/// One directory lease rooted at `path`.
fn lease(path: &str, mode: LeaseMode) -> DagLeaseSpec {
    DagLeaseSpec {
        path: path.to_owned(),
        kind: DagLeaseKind::Dir,
        mode,
    }
}

/// One leaf node, layer 1 when it has no parent and layer 2 otherwise.
fn node(id: &str, parent: Option<&str>, deps: &[&str], leases: Vec<DagLeaseSpec>) -> NodeSpec {
    NodeSpec {
        id: id.to_owned(),
        parent: parent.map(str::to_owned),
        layer: if parent.is_none() { 1 } else { 2 },
        kind: NodeKind::LeafUnit,
        depends_on: deps.iter().map(|dep| (*dep).to_owned()).collect(),
        leases,
        base_commit: commit("base"),
    }
}

/// A plan of `nodes` whose only varying cap is the rework budget.
fn plan(nodes: Vec<NodeSpec>, max_rework: u32) -> DagPlan {
    DagPlan {
        schema_version: DAG_SCHEMA_VERSION.to_owned(),
        plan_id: "plan".to_owned(),
        root_base: commit("base"),
        budget: DagBudget {
            max_depth: 3,
            max_fanout: 4,
            max_nodes: 8,
            max_rework,
        },
        nodes,
    }
}

/// A passing boundary guard whose digest is `bytes`.
fn passed(bytes: &[u8]) -> GateEvidence {
    GateEvidence::BoundaryGuard {
        violations: 0,
        diagnostic_digest: digest(bytes),
        reason: None,
    }
}

/// A failing boundary guard, with the reason it gives.
fn failed(bytes: &[u8], reason: Option<&str>) -> GateEvidence {
    GateEvidence::BoundaryGuard {
        violations: 1,
        diagnostic_digest: digest(bytes),
        reason: reason.map(str::to_owned),
    }
}

/// Owned touched paths, in the order given.
fn touch(paths: &[&str]) -> Vec<String> {
    paths.iter().map(|path| (*path).to_owned()).collect()
}

/// A root with an exclusive lease and a child that depends on it.
///
/// `max_rework` is the only thing the rework cases vary.
fn ledger(max_rework: u32) -> DagLedger {
    DagLedger::new(plan(
        vec![
            node(
                "root",
                None,
                &[],
                vec![lease("crates/root", LeaseMode::Exclusive)],
            ),
            node(
                "leaf",
                Some("root"),
                &["root"],
                vec![
                    lease("crates/leaf", LeaseMode::Exclusive),
                    lease("crates/shared", LeaseMode::Shared),
                ],
            ),
        ],
        max_rework,
    ))
}

/// Drive `root` from pending through a passing gate, so a child may start.
fn verify_root(ledger: &mut DagLedger) {
    ledger.start_node("root", "w").expect("start root");
    ledger
        .record_gate(
            "root",
            "w",
            &commit("root-1"),
            &touch(&["crates/root/a.rs"]),
            &passed(b"root"),
        )
        .expect("verify root");
}

/// Record `gate` for the attempt `worker` is running on `root`.
fn record_root(ledger: &mut DagLedger, worker: &str, head: &str, gate: &GateEvidence) {
    ledger
        .record_gate(
            "root",
            worker,
            &commit(head),
            &touch(&["crates/root/a.rs"]),
            gate,
        )
        .expect("record root gate");
}

/// Start `root` and fail its gate once, landing it on the first rejection.
fn reject_root_once(ledger: &mut DagLedger) {
    ledger.start_node("root", "w").expect("start root");
    record_root(ledger, "w", "root-1", &failed(b"no", Some("import cycle")));
}

/// A node that depends on another node without being its child.
fn dependency_ledger() -> DagLedger {
    DagLedger::new(plan(
        vec![
            node(
                "first",
                None,
                &[],
                vec![lease("crates/first", LeaseMode::Exclusive)],
            ),
            node(
                "second",
                None,
                &["first"],
                vec![lease("crates/second", LeaseMode::Exclusive)],
            ),
        ],
        1,
    ))
}

/// Whether `error` is a dependency refusal naming `dep_id`.
fn unmet(error: &DagError, dep_id: &str) -> bool {
    matches!(
        error,
        DagError::DependencyUnmet { dep_id: refused, .. } if refused == dep_id
    )
}

#[test]
fn start_refuses_a_child_until_its_parent_is_verified() {
    let mut ledger = ledger(2);
    let blocked = ledger.start_node("leaf", "w").expect_err("parent pending");
    assert!(unmet(&blocked, "root"));

    ledger.start_node("root", "w").expect("start root");
    let blocked = ledger.start_node("leaf", "w").expect_err("parent running");
    assert!(unmet(&blocked, "root"));

    record_root(&mut ledger, "w", "root-1", &failed(b"no", None));
    let blocked = ledger.start_node("leaf", "w").expect_err("parent rejected");
    assert!(unmet(&blocked, "root"));

    verify_root(&mut ledger);
    ledger.start_node("leaf", "w").expect("parent verified");
    assert!(matches!(
        ledger.outcome("leaf"),
        Some(NodeOutcome::Running { attempt: 1, .. })
    ));
}

#[test]
fn start_refuses_a_node_until_every_dependency_is_verified() {
    let mut ledger = dependency_ledger();
    let blocked = ledger
        .start_node("second", "w")
        .expect_err("dependency pending");
    assert!(unmet(&blocked, "first"));

    ledger.start_node("first", "w").expect("start first");
    ledger
        .record_gate("first", "w", &commit("first-1"), &[], &passed(b"first"))
        .expect("verify first");
    ledger
        .start_node("second", "w")
        .expect("dependency verified");
    assert!(matches!(
        ledger.outcome("second"),
        Some(NodeOutcome::Running { attempt: 1, worker }) if worker == "w"
    ));
}

#[test]
fn start_is_a_noop_for_the_same_worker_and_refused_for_another() {
    let mut ledger = ledger(2);
    ledger.start_node("root", "w").expect("start");
    ledger.start_node("root", "w").expect("same worker");
    assert!(matches!(
        ledger.outcome("root"),
        Some(NodeOutcome::Running { attempt: 1, worker }) if worker == "w"
    ));

    let conflict = ledger.start_node("root", "other").expect_err("other");
    assert!(matches!(conflict, DagError::InvalidTransition { .. }));
    assert_eq!(conflict.wire_code(), "invalid_transition");
    assert!(matches!(
        ledger.outcome("root"),
        Some(NodeOutcome::Running { attempt: 1, .. })
    ));
}

#[test]
fn start_refuses_a_node_that_is_already_verified_or_escalated() {
    let mut verified = ledger(2);
    verify_root(&mut verified);
    assert!(matches!(
        verified.start_node("root", "w"),
        Err(DagError::InvalidTransition { .. })
    ));
    assert!(matches!(
        verified.start_node("root", "other"),
        Err(DagError::InvalidTransition { .. })
    ));

    let mut ledger = ledger(2);
    reject_root_once(&mut ledger);
    ledger
        .escalate_node("root", "needs a person")
        .expect("escalate");
    assert!(matches!(
        ledger.start_node("root", "w"),
        Err(DagError::InvalidTransition { .. })
    ));
    assert!(matches!(
        ledger.outcome("root"),
        Some(NodeOutcome::Escalated {
            attempts_used: 1,
            ..
        })
    ));
}

#[test]
fn record_gate_refuses_a_pending_rejected_or_escalated_node() {
    let head = commit("root-1");
    let gate = passed(b"root");
    let mut ledger = ledger(2);
    assert!(matches!(
        ledger.record_gate("root", "w", &head, &[], &gate),
        Err(DagError::InvalidTransition { .. })
    ));

    reject_root_once(&mut ledger);
    let failing = failed(b"no", None);
    assert!(matches!(
        ledger.record_gate("root", "w", &head, &[], &failing),
        Err(DagError::InvalidTransition { .. })
    ));

    ledger
        .escalate_node("root", "needs a person")
        .expect("escalate");
    assert!(matches!(
        ledger.record_gate("root", "w", &head, &[], &gate),
        Err(DagError::InvalidTransition { .. })
    ));
    assert!(matches!(
        ledger.outcome("root"),
        Some(NodeOutcome::Escalated { .. })
    ));
}

#[test]
fn record_gate_refuses_the_wrong_worker_and_an_uncovered_path() {
    let mut ledger = ledger(2);
    ledger.start_node("root", "w").expect("start");
    let head = commit("root-1");
    let gate = passed(b"root");

    let mismatch = ledger
        .record_gate("root", "other", &head, &[], &gate)
        .expect_err("wrong worker");
    assert!(matches!(
        mismatch,
        DagError::WorkerMismatch { ref expected, ref actual, .. }
            if expected == "w" && actual == "other"
    ));
    assert_eq!(mismatch.wire_code(), "worker_mismatch");

    let uncovered = ledger
        .record_gate("root", "w", &head, &touch(&["crates/leaf/a.rs"]), &gate)
        .expect_err("outside the lease");
    assert!(matches!(
        uncovered,
        DagError::LeaseViolation { ref path, .. } if path == "crates/leaf/a.rs"
    ));
    assert!(matches!(
        ledger.outcome("root"),
        Some(NodeOutcome::Running { attempt: 1, .. })
    ));
}

#[test]
fn record_gate_repeats_the_same_pass_and_refuses_any_other() {
    let mut ledger = ledger(2);
    ledger.start_node("root", "w").expect("start");
    let head = commit("root-1");
    let gate = passed(b"root");
    ledger
        .record_gate("root", "w", &head, &touch(&["crates/root/a.rs"]), &gate)
        .expect("verify");
    ledger
        .record_gate("root", "other", &head, &[], &gate)
        .expect("same pass, any worker");

    assert!(matches!(
        ledger.record_gate("root", "w", &commit("other"), &[], &gate),
        Err(DagError::InvalidTransition { .. })
    ));
    assert!(matches!(
        ledger.record_gate("root", "w", &head, &[], &passed(b"different")),
        Err(DagError::InvalidTransition { .. })
    ));
    assert!(matches!(
        ledger.record_gate("root", "w", &head, &[], &failed(b"root", None)),
        Err(DagError::InvalidTransition { .. })
    ));
    assert!(matches!(
        ledger.outcome("root"),
        Some(NodeOutcome::Verified { attempts: 1, head_commit, .. })
            if head_commit == &head
    ));
}

/// Fail `root` once and assert the rejection records the attempt it spent.
fn assert_first_rejection(ledger: &DagLedger) {
    assert!(matches!(
        ledger.outcome("root"),
        Some(NodeOutcome::GateRejected {
            attempts_used: 1,
            reason,
            ..
        }) if reason == "import cycle"
    ));
}

#[test]
fn one_rework_rejects_once_and_refuses_the_retry() {
    let mut ledger = ledger(1);
    reject_root_once(&mut ledger);
    assert_first_rejection(&ledger);

    let exhausted = ledger.start_node("root", "w2").expect_err("no rework");
    assert!(matches!(
        exhausted,
        DagError::ReworkBudgetExhausted { max_rework: 1, .. }
    ));
    assert_eq!(exhausted.wire_code(), "rework_budget_exhausted");
    assert_first_rejection(&ledger);
}

#[test]
fn two_reworks_let_the_second_attempt_pass() {
    let mut ledger = ledger(2);
    reject_root_once(&mut ledger);
    assert_first_rejection(&ledger);

    ledger.start_node("root", "w2").expect("second attempt");
    assert!(matches!(
        ledger.outcome("root"),
        Some(NodeOutcome::Running { attempt: 2, worker }) if worker == "w2"
    ));
    record_root(&mut ledger, "w2", "root-2", &passed(b"fixed"));
    assert!(matches!(
        ledger.outcome("root"),
        Some(NodeOutcome::Verified { attempts: 2, head_commit, .. })
            if head_commit.as_str() == "root-2"
    ));
    assert_eq!(ledger.verified_count(), 1);
}

#[test]
fn two_reworks_refuse_a_third_attempt_after_two_failures() {
    let mut ledger = ledger(2);
    reject_root_once(&mut ledger);
    ledger.start_node("root", "w2").expect("second attempt");
    record_root(&mut ledger, "w2", "root-2", &failed(b"still", None));
    assert!(matches!(
        ledger.outcome("root"),
        Some(NodeOutcome::GateRejected {
            attempts_used: 2,
            reason,
            ..
        }) if reason == "gate rejected"
    ));

    let exhausted = ledger.start_node("root", "w3").expect_err("spent");
    assert!(matches!(
        exhausted,
        DagError::ReworkBudgetExhausted {
            max_rework: 2,
            ref node_id,
        } if node_id == "root"
    ));
    assert!(matches!(
        ledger.outcome("root"),
        Some(NodeOutcome::GateRejected {
            attempts_used: 2,
            ..
        })
    ));
}

#[test]
fn escalate_repeats_the_same_reason_and_refuses_every_other_move() {
    let mut ledger = ledger(2);
    assert!(matches!(
        ledger.escalate_node("root", "too soon"),
        Err(DagError::InvalidTransition { .. })
    ));

    ledger.start_node("root", "w").expect("start");
    assert!(matches!(
        ledger.escalate_node("root", "still running"),
        Err(DagError::InvalidTransition { .. })
    ));

    reject_root_once(&mut ledger);
    ledger
        .escalate_node("root", "needs a person")
        .expect("escalate");
    ledger
        .escalate_node("root", "needs a person")
        .expect("same reason");
    assert!(matches!(
        ledger.escalate_node("root", "different"),
        Err(DagError::InvalidTransition { .. })
    ));
    assert!(matches!(
        ledger.outcome("root"),
        Some(NodeOutcome::Escalated {
            attempts_used: 1,
            reason,
        }) if reason == "needs a person"
    ));

    let mut verified = ledger(2);
    verify_root(&mut verified);
    assert!(matches!(
        verified.escalate_node("root", "too late"),
        Err(DagError::InvalidTransition { .. })
    ));
}

/// A budget whose only meaningful cap is the rework allowance.
fn budget(max_rework: u32) -> DagBudget {
    DagBudget {
        max_depth: 1,
        max_fanout: 1,
        max_nodes: 1,
        max_rework,
    }
}

/// A rejection that spent `attempts_used` and says `reason`.
fn rejected(attempts_used: u32, reason: &str) -> NodeOutcome {
    NodeOutcome::GateRejected {
        attempts_used,
        diagnostic_digest: digest(b"gate"),
        reason: reason.to_owned(),
    }
}

#[test]
fn decide_rework_leaves_a_pending_running_or_verified_node_alone() {
    let budget = budget(2);
    let pending = NodeOutcome::Pending {};
    let running = NodeOutcome::Running {
        attempt: 1,
        worker: "w".to_owned(),
    };
    let verified = NodeOutcome::Verified {
        attempts: 1,
        head_commit: commit("root-1"),
        gate_digest: digest(b"gate"),
    };
    assert_eq!(
        decide_rework(&pending, &budget),
        ReworkDecision::NoAction {}
    );
    assert_eq!(
        decide_rework(&running, &budget),
        ReworkDecision::NoAction {}
    );
    assert_eq!(
        decide_rework(&verified, &budget),
        ReworkDecision::NoAction {}
    );
}

#[test]
fn decide_rework_retries_then_escalates_and_halts() {
    let budget = budget(2);
    assert_eq!(
        decide_rework(&rejected(1, "fmt"), &budget),
        ReworkDecision::RetrySameBase { next_attempt: 2 }
    );
    assert_eq!(
        decide_rework(&rejected(2, "tests red"), &budget),
        ReworkDecision::EscalateToPlanner {
            attempts_used: 2,
            reason: "tests red".to_owned(),
        }
    );

    let halted = NodeOutcome::Escalated {
        attempts_used: 2,
        reason: "needs a person".to_owned(),
    };
    assert_eq!(
        decide_rework(&halted, &budget),
        ReworkDecision::HaltWave {
            reason: "needs a person".to_owned(),
        }
    );
}

#[test]
fn decide_rework_follows_a_budget_of_one() {
    let budget = budget(1);
    assert_eq!(
        decide_rework(&rejected(1, "fmt"), &budget),
        ReworkDecision::EscalateToPlanner {
            attempts_used: 1,
            reason: "fmt".to_owned(),
        }
    );
    assert_eq!(
        decide_rework(&NodeOutcome::Pending {}, &budget),
        ReworkDecision::NoAction {}
    );
}
