//! Adversarial coverage of rollup verification, proof digests and the ASCII tree.
//!
//! [`verify_dag_rollup`] closes only when every node of the plan is verified and
//! the caller counted exactly that many. [`compute_node_digest`],
//! [`compute_wave_digest`] and [`compute_rollup_digest`] are pure SHA-256 of a
//! length-prefixed preimage, so a changed field moves the digest and the order
//! a map was built in never does. [`render_dag_tree`] prints the same tree
//! whatever order the plan stored its nodes, and stops at a node it already
//! printed.

use std::collections::BTreeMap;

use crate::coord::dag::{
    DAG_SCHEMA_VERSION, DagBudget, DagError, DagLeaseKind, DagLeaseSpec, DagLedger, DagPlan,
    GateEvidence, NodeKind, NodeOutcome, NodeSpec, compute_node_digest, compute_rollup_digest,
    compute_wave_digest, render_dag_tree, verify_dag_rollup,
};
use crate::coord::{LeaseMode, Sha256};
use crate::id::CommitId;

/// A commit id the ledger and the digest functions accept.
fn commit(raw: &str) -> CommitId {
    CommitId::new(raw).expect("commit id")
}

/// Digest of `bytes`, so two gates differ exactly when their bytes differ.
fn digest(bytes: &[u8]) -> Sha256 {
    Sha256::of(bytes)
}

/// One exclusive directory lease rooted at `crates/<id>`.
fn lease(id: &str) -> DagLeaseSpec {
    DagLeaseSpec {
        path: format!("crates/{id}"),
        kind: DagLeaseKind::Dir,
        mode: LeaseMode::Exclusive,
    }
}

/// One node of a plan, hanging from `parent` and depending on it when it has one.
fn node(id: &str, parent: Option<&str>, layer: u32) -> NodeSpec {
    NodeSpec {
        id: id.to_owned(),
        parent: parent.map(str::to_owned),
        layer,
        kind: if parent.is_none() {
            NodeKind::ContractRoot
        } else {
            NodeKind::LeafUnit
        },
        depends_on: parent.map(|dep| vec![dep.to_owned()]).unwrap_or_default(),
        leases: vec![lease(id)],
        base_commit: commit("base"),
    }
}

/// A plan of `plan_id` holding exactly `nodes`.
fn plan_of(plan_id: &str, nodes: Vec<NodeSpec>) -> DagPlan {
    DagPlan {
        schema_version: DAG_SCHEMA_VERSION.to_owned(),
        plan_id: plan_id.to_owned(),
        root_base: commit("base"),
        budget: DagBudget {
            max_depth: 7,
            max_fanout: 64,
            max_nodes: 256,
            max_rework: 8,
        },
        nodes,
    }
}

/// A ledger whose every node starts pending, in the order `nodes` names them.
fn pending_ledger(plan_id: &str, nodes: &[(&str, Option<&str>, u32)]) -> DagLedger {
    let specs = nodes
        .iter()
        .map(|(id, parent, layer)| node(id, *parent, *layer))
        .collect();
    DagLedger::new(plan_of(plan_id, specs))
}

/// A passing boundary guard whose diagnostic is the digest of `label`.
fn passing_gate(label: &str) -> GateEvidence {
    GateEvidence::BoundaryGuard {
        violations: 0,
        diagnostic_digest: digest(label.as_bytes()),
        reason: None,
    }
}

/// Drive `id` from pending through a passing gate, so it ends verified.
fn verify_node(ledger: &mut DagLedger, id: &str) {
    ledger.start_node(id, "worker").expect("start");
    ledger
        .record_gate(
            id,
            "worker",
            &commit(id),
            &[format!("crates/{id}/file.rs")],
            &passing_gate(id),
        )
        .expect("verify");
}

/// A verified outcome at `head` judged by `gate`.
fn verified(attempts: u32, head: &str, gate: &[u8]) -> NodeOutcome {
    NodeOutcome::Verified {
        attempts,
        head_commit: commit(head),
        gate_digest: digest(gate),
    }
}

/// `text` is a `sha256:` digest: the prefix and 64 lowercase hex digits.
fn assert_sha256(text: &str) {
    let digits = text
        .strip_prefix("sha256:")
        .unwrap_or_else(|| panic!("{text} has no sha256 prefix"));
    assert_eq!(text.len(), 71, "{text} is not 71 chars");
    assert_eq!(digits.len(), 64, "{text} has no 64 hex digits");
    assert!(
        digits
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()),
        "{text} is not lowercase hex"
    );
}

/// The three-node plan every rollup case starts from.
fn three() -> [(&'static str, Option<&'static str>, u32); 3] {
    [
        ("root", None, 1),
        ("left", Some("root"), 2),
        ("right", Some("root"), 2),
    ]
}

/// A three-node ledger with every node verified.
fn all_verified() -> DagLedger {
    let mut ledger = pending_ledger("plan", &three());
    verify_node(&mut ledger, "root");
    verify_node(&mut ledger, "left");
    verify_node(&mut ledger, "right");
    ledger
}

/// `outcome` is not a verified node.
fn assert_open(outcome: &NodeOutcome) {
    assert!(!matches!(outcome, NodeOutcome::Verified { .. }));
}

#[test]
fn a_pending_node_blocks_the_rollup() {
    let ledger = pending_ledger("plan", &three());
    assert_open(ledger.outcome("left").expect("placed"));
    let error = verify_dag_rollup(&ledger, 3).expect_err("open");
    assert_eq!(
        error,
        DagError::IncompleteRollup {
            verified: 0,
            expected: 3,
        }
    );
}

#[test]
fn a_running_node_blocks_the_rollup() {
    let mut ledger = pending_ledger("plan", &three());
    verify_node(&mut ledger, "root");
    ledger.start_node("left", "worker").expect("start");
    assert_open(ledger.outcome("left").expect("placed"));
    let error = verify_dag_rollup(&ledger, 3).expect_err("running");
    assert_eq!(
        error,
        DagError::IncompleteRollup {
            verified: 1,
            expected: 3,
        }
    );
}

/// Reject `left` after its parent has verified, so it ends gate-rejected.
fn reject_left(ledger: &mut DagLedger) {
    ledger.start_node("left", "worker").expect("start");
    ledger
        .record_gate(
            "left",
            "worker",
            &commit("left"),
            &[String::from("crates/left/file.rs")],
            &GateEvidence::BoundaryGuard {
                violations: 1,
                diagnostic_digest: digest(b"left-rejected"),
                reason: Some(String::from("boundary")),
            },
        )
        .expect("reject");
}

#[test]
fn a_rejected_node_blocks_the_rollup() {
    let mut ledger = pending_ledger("plan", &three());
    verify_node(&mut ledger, "root");
    reject_left(&mut ledger);
    assert_open(ledger.outcome("left").expect("placed"));
    let error = verify_dag_rollup(&ledger, 3).expect_err("rejected");
    assert_eq!(
        error,
        DagError::IncompleteRollup {
            verified: 1,
            expected: 3,
        }
    );
}

#[test]
fn an_escalated_node_blocks_the_rollup() {
    let mut ledger = pending_ledger("plan", &three());
    verify_node(&mut ledger, "root");
    reject_left(&mut ledger);
    ledger.escalate_node("left", "stuck").expect("escalate");
    assert_open(ledger.outcome("left").expect("placed"));
    let error = verify_dag_rollup(&ledger, 3).expect_err("escalated");
    assert_eq!(
        error,
        DagError::IncompleteRollup {
            verified: 1,
            expected: 3,
        }
    );
}

#[test]
fn a_verified_plan_refuses_a_count_that_is_not_its_own() {
    let ledger = all_verified();
    let error = verify_dag_rollup(&ledger, 2).expect_err("short");
    assert_eq!(
        error,
        DagError::RollupMismatch {
            expected: 2,
            actual: 3,
        }
    );
    let error = verify_dag_rollup(&ledger, 4).expect_err("long");
    assert_eq!(
        error,
        DagError::RollupMismatch {
            expected: 4,
            actual: 3,
        }
    );
}

#[test]
fn a_verified_plan_attests_its_own_digest() {
    let ledger = all_verified();
    let attestation = verify_dag_rollup(&ledger, 3).expect("rollup");
    assert_eq!(attestation.plan_id, "plan");
    assert_eq!(attestation.verified_nodes, ledger.plan().nodes.len());
    assert_eq!(
        attestation.rollup_digest,
        compute_rollup_digest(&ledger.plan().plan_id, ledger.outcomes())
    );
    assert_sha256(&attestation.rollup_digest.to_string());
}

#[test]
fn node_digest_is_sha256_and_every_field_moves_it() {
    let base = compute_node_digest("leaf", &commit("head"), &digest(b"gate"));
    assert_sha256(&base.to_string());
    assert_eq!(
        base,
        compute_node_digest("leaf", &commit("head"), &digest(b"gate")),
        "pure"
    );
    let moved = [
        compute_node_digest("root", &commit("head"), &digest(b"gate")),
        compute_node_digest("leaf", &commit("other"), &digest(b"gate")),
        compute_node_digest("leaf", &commit("head"), &digest(b"gait")),
    ];
    for other in &moved {
        assert_ne!(base, *other);
        assert_sha256(&other.to_string());
    }
    assert_ne!(
        base,
        compute_node_digest("lea", &commit("fhead"), &digest(b"gate")),
        "a split field must not hash like a joined one"
    );
}

/// One wave digest built from `entries` in the order they are written.
fn wave_of(plan_id: &str, wave: u32, entries: &[(&str, &[u8])]) -> Sha256 {
    let digests = entries
        .iter()
        .map(|(id, gate)| ((*id).to_owned(), digest(gate)))
        .collect::<BTreeMap<_, _>>();
    compute_wave_digest(plan_id, wave, &digests)
}

#[test]
fn wave_digest_ignores_insertion_order() {
    let forward = [
        ("zeta", &b"one"[..]),
        ("alpha", &b"two"[..]),
        ("mid", &b"three"[..]),
    ];
    let reversed = [
        ("mid", &b"three"[..]),
        ("zeta", &b"one"[..]),
        ("alpha", &b"two"[..]),
    ];
    let forward_digest = wave_of("plan", 1, &forward);
    assert_eq!(forward_digest, wave_of("plan", 1, &reversed));
    assert_sha256(&forward_digest.to_string());
}

#[test]
fn wave_digest_sees_the_plan_the_wave_and_every_node() {
    let entries = [("alpha", &b"two"[..]), ("zeta", &b"one"[..])];
    let base = wave_of("plan", 1, &entries);
    assert_ne!(base, wave_of("plans", 1, &entries), "plan id");
    assert_ne!(base, wave_of("plan", 2, &entries), "wave");
    assert_ne!(
        base,
        wave_of("plan", 1, &[("zeta", b"one")]),
        "a node dropped"
    );
    assert_ne!(
        base,
        wave_of("plan", 1, &[("alpha", b"too"), ("zeta", b"one")]),
        "a node digest"
    );
}

/// One rollup digest built from `entries` in the order they are written.
fn rollup_of(plan_id: &str, entries: &[(&str, NodeOutcome)]) -> Sha256 {
    let outcomes = entries
        .iter()
        .map(|(id, outcome)| ((*id).to_owned(), outcome.clone()))
        .collect::<BTreeMap<_, _>>();
    compute_rollup_digest(plan_id, &outcomes)
}

/// The two outcomes a rollup-order case compares.
fn rollup_pair() -> [(&'static str, NodeOutcome); 2] {
    [
        ("zeta", NodeOutcome::Pending {}),
        ("alpha", verified(1, "head", b"gate")),
    ]
}

#[test]
fn rollup_digest_ignores_insertion_order() {
    let pair = rollup_pair();
    let forward = rollup_of("plan", &pair);
    let reversed = rollup_of("plan", &[pair[1].clone(), pair[0].clone()]);
    assert_eq!(forward, reversed);
    assert_sha256(&forward.to_string());
}

#[test]
fn rollup_digest_sees_the_plan_and_every_outcome() {
    let pair = rollup_pair();
    let base = rollup_of("plan", &pair);
    assert_ne!(base, rollup_of("plans", &pair), "plan id");
    assert_ne!(
        base,
        rollup_of("plan", &[pair[1].clone()]),
        "a node dropped"
    );
    let moved = verified(2, "head", b"gate");
    assert_ne!(
        base,
        rollup_of("plan", &[pair[0].clone(), ("alpha", moved)]),
        "an outcome field"
    );
}

/// The node, wave and rollup domains never share a digest.
#[test]
fn the_three_domains_never_collide() {
    let node_digest = compute_node_digest("plan", &commit("one"), &digest(b"gate"));
    let wave_digest = wave_of("plan", 1, &[("plan", b"gate")]);
    let rollup_digest = rollup_of("plan", &[("plan", verified(1, "one", b"gate"))]);
    assert_ne!(node_digest, wave_digest);
    assert_ne!(node_digest, rollup_digest);
    assert_ne!(wave_digest, rollup_digest);
}

/// A plan of one root and its children, stored in `order`.
fn family(order: &[(&str, Option<&str>, u32)]) -> DagPlan {
    plan_of(
        "plan",
        order
            .iter()
            .map(|(id, parent, layer)| node(id, *parent, *layer))
            .collect(),
    )
}

/// The tree `render_dag_tree` must print for the two-child plan, in any node order.
const FAMILY_TREE: &str = "\
root layer=1 status=pending attempts=0
├─ left layer=2 status=pending attempts=0
└─ right layer=2 status=pending attempts=0
";

#[test]
fn a_shuffled_plan_prints_one_tree() {
    let stored = [
        ("root", None, 1),
        ("right", Some("root"), 2),
        ("left", Some("root"), 2),
    ];
    let children_first = [
        ("right", Some("root"), 2),
        ("left", Some("root"), 2),
        ("root", None, 1),
    ];
    let reversed = [
        ("left", Some("root"), 2),
        ("root", None, 1),
        ("right", Some("root"), 2),
    ];
    for order in [&stored[..], &children_first[..], &reversed[..]] {
        let rendered = render_dag_tree(&family(order), &BTreeMap::new());
        assert_eq!(rendered, FAMILY_TREE);
    }
}

/// Outcomes covering every closed status, keyed by node id.
fn mixed_outcomes() -> BTreeMap<String, NodeOutcome> {
    let mut outcomes = BTreeMap::new();
    outcomes.insert(String::from("root"), NodeOutcome::Pending {});
    outcomes.insert(
        String::from("running"),
        NodeOutcome::Running {
            attempt: 2,
            worker: String::from("worker"),
        },
    );
    outcomes.insert(
        String::from("rejected"),
        NodeOutcome::GateRejected {
            attempts_used: 3,
            diagnostic_digest: digest(b"rejected"),
            reason: String::from("boundary"),
        },
    );
    outcomes.insert(String::from("verified"), verified(4, "head", b"gate"));
    outcomes.insert(
        String::from("escalated"),
        NodeOutcome::Escalated {
            attempts_used: 5,
            reason: String::from("stuck"),
        },
    );
    outcomes
}

/// The tree every status must print on, one child per status.
const STATUS_TREE: &str = "\
root layer=1 status=pending attempts=0
├─ escalated layer=2 status=escalated attempts=5
├─ missing layer=2 status=pending attempts=0
├─ rejected layer=2 status=gate_rejected attempts=3
├─ running layer=2 status=running attempts=2
└─ verified layer=2 status=verified attempts=4
";

#[test]
fn every_status_and_a_missing_entry_print_their_own_line() {
    let stored = family(&[
        ("root", None, 1),
        ("verified", Some("root"), 2),
        ("running", Some("root"), 2),
        ("missing", Some("root"), 2),
        ("escalated", Some("root"), 2),
        ("rejected", Some("root"), 2),
    ]);
    let rendered = render_dag_tree(&stored, &mixed_outcomes());
    assert_eq!(rendered, STATUS_TREE);
}

/// A plan whose parent links loop: `root` owns `looped`, which owns `root` again.
fn cyclic() -> DagPlan {
    plan_of(
        "plan",
        vec![
            node("looped", Some("root"), 2),
            node("root", Some("looped"), 3),
            node("root", None, 1),
        ],
    )
}

#[test]
fn a_cycle_stops_at_the_node_already_printed() {
    let rendered = render_dag_tree(&cyclic(), &BTreeMap::new());
    assert_eq!(
        rendered,
        "\
root layer=1 status=pending attempts=0
└─ looped layer=2 status=pending attempts=0
"
    );
    assert_eq!(rendered.matches("root ").count(), 1, "printed once");
}
