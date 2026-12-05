//! Adversarial lease cases for the coordination DAG.
//!
//! File against directory, exclusive against shared, paths that climb out of
//! the tree, and waves that merge only when every node is verified and
//! disjoint. Every case goes through the public functions; nothing here
//! touches a filesystem.

use crate::coord::dag::{
    DagBudget, DagError, DagLeaseKind, DagLeaseSpec, DagLedger, DagPlan, GateEvidence,
    LeaseAuditReport, NodeKind, NodeOutcome, NodeSpec, WaveMergeCertificate, audit_leases,
    find_wave_lease_conflict, nodes_leases_conflict, verify_touched_paths, verify_wave_merge_safe,
};
use crate::coord::{LeaseMode, RepoPath, Sha256};
use crate::id::CommitId;

const HEAD: &str = "head";

fn commit(raw: &str) -> CommitId {
    CommitId::new(raw).expect("commit")
}

fn budget() -> DagBudget {
    DagBudget {
        max_depth: 3,
        max_fanout: 4,
        max_nodes: 8,
        max_rework: 2,
    }
}

fn lease(path: &str, kind: DagLeaseKind, mode: LeaseMode) -> DagLeaseSpec {
    DagLeaseSpec {
        path: path.to_owned(),
        kind,
        mode,
    }
}

fn file(path: &str, mode: LeaseMode) -> DagLeaseSpec {
    lease(path, DagLeaseKind::File, mode)
}

fn dir(path: &str, mode: LeaseMode) -> DagLeaseSpec {
    lease(path, DagLeaseKind::Dir, mode)
}

fn node(id: &str, leases: Vec<DagLeaseSpec>) -> NodeSpec {
    NodeSpec {
        id: id.to_owned(),
        parent: None,
        layer: 1,
        kind: NodeKind::LeafUnit,
        depends_on: Vec::new(),
        leases,
        base_commit: commit("base"),
    }
}

fn plan(nodes: Vec<NodeSpec>) -> DagPlan {
    DagPlan {
        schema_version: "spawn-dag-v1".to_owned(),
        plan_id: "plan".to_owned(),
        root_base: commit("base"),
        budget: budget(),
        nodes,
    }
}

fn ids(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

fn gate(node_id: &str) -> GateEvidence {
    GateEvidence::BoundaryGuard {
        violations: 0,
        diagnostic_digest: Sha256::of(node_id.as_bytes()),
        reason: None,
    }
}

fn verify(ledger: &mut DagLedger, node_id: &str, touched: &[&str]) {
    ledger.start_node(node_id, "worker").expect("start");
    let paths = ids(touched);
    ledger
        .record_gate(node_id, "worker", &commit(HEAD), &paths, &gate(node_id))
        .expect("verify");
}

fn conflict(left: &NodeSpec, right: &NodeSpec) -> bool {
    nodes_leases_conflict(left, right).expect("pair")
}

fn wave_conflict(nodes: &[&NodeSpec]) -> Option<(String, String)> {
    find_wave_lease_conflict(nodes).expect("wave")
}

fn audit(nodes: Vec<NodeSpec>) -> LeaseAuditReport {
    audit_leases(&plan(nodes)).expect("audit")
}

fn lease_refused(path: &str) -> bool {
    let holder = node("bad", vec![file(path, LeaseMode::Exclusive)]);
    matches!(
        nodes_leases_conflict(&holder, &holder),
        Err(DagError::InvalidInput {
            what: "lease path",
            ..
        })
    )
}

#[test]
fn exclusive_file_collides_with_exclusive_or_shared_on_the_same_file() {
    let exclusive = node("left", vec![file("src/lib.rs", LeaseMode::Exclusive)]);
    let other = node("right", vec![file("src/lib.rs", LeaseMode::Exclusive)]);
    let shared = node("reader", vec![file("src/lib.rs", LeaseMode::Shared)]);
    assert!(conflict(&exclusive, &other));
    assert!(conflict(&exclusive, &shared));
    assert!(conflict(&shared, &exclusive));
}

#[test]
fn two_shared_leases_of_one_file_do_not_collide() {
    let left = node("left", vec![file("src/lib.rs", LeaseMode::Shared)]);
    let right = node("right", vec![file("src/lib.rs", LeaseMode::Shared)]);
    assert!(!conflict(&left, &right));
    assert_eq!(wave_conflict(&[&left, &right]), None);
}

#[test]
fn distinct_files_never_collide_even_when_both_are_exclusive() {
    let left = node("left", vec![file("src/lib.rs", LeaseMode::Exclusive)]);
    let right = node("right", vec![file("src/main.rs", LeaseMode::Exclusive)]);
    assert!(!conflict(&left, &right));
}

#[test]
fn a_directory_exclusive_covers_a_nested_file_of_either_mode() {
    let directory = node("dir", vec![dir("src", LeaseMode::Exclusive)]);
    let nested_exclusive = node("file", vec![file("src/dag/leaf.rs", LeaseMode::Exclusive)]);
    let nested_shared = node("reader", vec![file("src/lib.rs", LeaseMode::Shared)]);
    assert!(conflict(&directory, &nested_exclusive));
    assert!(conflict(&directory, &nested_shared));
    let wave = wave_conflict(&[&directory, &nested_exclusive]);
    assert_eq!(wave, Some(("dir".to_owned(), "file".to_owned())));
}

#[test]
fn a_nested_file_exclusive_collides_with_a_shared_directory() {
    let directory = node("dir", vec![dir("src", LeaseMode::Shared)]);
    let nested = node("file", vec![file("src/lib.rs", LeaseMode::Exclusive)]);
    assert!(conflict(&directory, &nested));
}

#[test]
fn sibling_directories_do_not_collide_and_a_string_prefix_is_not_containment() {
    let left = node("left", vec![dir("src/dag", LeaseMode::Exclusive)]);
    let right = node("right", vec![dir("src/coord", LeaseMode::Exclusive)]);
    let prefix = node("prefix", vec![file("src/dagger.rs", LeaseMode::Exclusive)]);
    assert!(!conflict(&left, &right));
    assert!(!conflict(&left, &prefix));
}

#[test]
fn nested_shared_directories_do_not_collide() {
    let outer = node("outer", vec![dir("src", LeaseMode::Shared)]);
    let inner = node("inner", vec![dir("src/dag", LeaseMode::Shared)]);
    let same = node("same", vec![file("src/dag/leaf.rs", LeaseMode::Shared)]);
    assert!(!conflict(&outer, &inner));
    assert!(!conflict(&inner, &same));
    assert_eq!(wave_conflict(&[&outer, &inner, &same]), None);
}

#[test]
fn the_wave_names_the_earliest_colliding_pair_and_skips_a_quiet_node() {
    let quiet = node("a", vec![file("docs/readme.md", LeaseMode::Exclusive)]);
    let left = node("b", vec![dir("src", LeaseMode::Exclusive)]);
    let right = node("c", vec![file("src/lib.rs", LeaseMode::Shared)]);
    let later = node("d", vec![file("src/lib.rs", LeaseMode::Exclusive)]);
    let found = wave_conflict(&[&quiet, &left, &right, &later]);
    assert_eq!(found, Some(("b".to_owned(), "c".to_owned())));
}

#[test]
fn a_path_that_climbs_or_is_absolute_or_empty_is_invalid_input() {
    for path in ["../escape", "/leading/slash", "", "a//b", "src/"] {
        assert!(lease_refused(path), "{path} must be refused");
    }
    let bad = node("bad", vec![file("a/../b.rs", LeaseMode::Exclusive)]);
    assert!(matches!(
        find_wave_lease_conflict(&[&bad]),
        Err(DagError::InvalidInput {
            what: "lease path",
            ..
        })
    ));
}

#[test]
fn an_empty_touched_list_passes_and_an_exclusive_file_covers_only_itself() {
    let holder = node("leaf", vec![file("src/lib.rs", LeaseMode::Exclusive)]);
    assert!(verify_touched_paths(&holder, &[]).is_ok());
    assert!(verify_touched_paths(&holder, &ids(&["src/lib.rs"])).is_ok());
    assert!(matches!(
        verify_touched_paths(&holder, &ids(&["src/main.rs"])),
        Err(DagError::LeaseViolation { node_id, path })
            if node_id == "leaf" && path == "src/main.rs"
    ));
}

#[test]
fn an_exclusive_directory_covers_a_nested_file_but_not_a_sibling() {
    let holder = node("leaf", vec![dir("src", LeaseMode::Exclusive)]);
    assert!(verify_touched_paths(&holder, &ids(&["src/dag/leaf.rs"])).is_ok());
    assert!(matches!(
        verify_touched_paths(&holder, &ids(&["docs/readme.md"])),
        Err(DagError::LeaseViolation { node_id, path })
            if node_id == "leaf" && path == "docs/readme.md"
    ));
}

#[test]
fn a_shared_only_lease_is_a_violation_and_a_bad_touched_path_is_invalid() {
    let shared = node("leaf", vec![file("src/lib.rs", LeaseMode::Shared)]);
    assert!(matches!(
        verify_touched_paths(&shared, &ids(&["src/lib.rs"])),
        Err(DagError::LeaseViolation { node_id, path })
            if node_id == "leaf" && path == "src/lib.rs"
    ));
    let holder = node("leaf", vec![dir("src", LeaseMode::Exclusive)]);
    assert!(matches!(
        verify_touched_paths(&holder, &ids(&["src/../secret"])),
        Err(DagError::InvalidInput {
            what: "touched_path",
            ..
        })
    ));
}

#[test]
fn a_disjoint_verified_wave_returns_a_certificate_in_digest_order() {
    let mut ledger = DagLedger::new(plan(vec![
        node("b", vec![file("src/b.rs", LeaseMode::Exclusive)]),
        node("a", vec![file("src/a.rs", LeaseMode::Exclusive)]),
    ]));
    verify(&mut ledger, "b", &["src/b.rs"]);
    verify(&mut ledger, "a", &["src/a.rs"]);
    let certificate = verify_wave_merge_safe(&ledger, 2, &ids(&["b", "a"])).expect("merge");
    assert_eq!(certificate.wave, 2);
    assert_eq!(certificate.ordered_nodes, ids(&["a", "b"]));
    assert_eq!(certificate.wave_digest.as_bytes().len(), 32);
    assert!(matches!(
        ledger.outcome("a"),
        Some(NodeOutcome::Verified { .. })
    ));
    let _typed: WaveMergeCertificate = certificate;
}

#[test]
fn colliding_verified_leases_refuse_the_merge_before_the_gate_is_asked() {
    let mut ledger = DagLedger::new(plan(vec![
        node("left", vec![dir("src", LeaseMode::Exclusive)]),
        node("right", vec![file("src/lib.rs", LeaseMode::Shared)]),
    ]));
    verify(&mut ledger, "left", &["src/lib.rs"]);
    ledger.start_node("right", "worker").expect("start");
    let refused = verify_wave_merge_safe(&ledger, 1, &ids(&["left", "right"]));
    assert!(matches!(
        refused,
        Err(DagError::LeaseConflict { left, right }) if left == "left" && right == "right"
    ));
}

#[test]
fn an_unverified_node_of_a_disjoint_wave_is_gate_not_verified() {
    let mut ledger = DagLedger::new(plan(vec![
        node("ready", vec![file("src/ready.rs", LeaseMode::Exclusive)]),
        node("open", vec![file("src/open.rs", LeaseMode::Exclusive)]),
    ]));
    verify(&mut ledger, "ready", &["src/ready.rs"]);
    let refused = verify_wave_merge_safe(&ledger, 0, &ids(&["ready", "open"]));
    assert!(matches!(
        refused,
        Err(DagError::GateNotVerified { node_id }) if node_id == "open"
    ));
}

#[test]
fn the_audit_counts_every_lease_and_orders_each_colliding_pair() {
    let report = audit(vec![
        node(
            "right",
            vec![
                file("hot.rs", LeaseMode::Exclusive),
                dir("src", LeaseMode::Exclusive),
            ],
        ),
        node("left", vec![file("hot.rs", LeaseMode::Shared)]),
        node("quiet", vec![file("docs/readme.md", LeaseMode::Shared)]),
        node("nested", vec![file("src/lib.rs", LeaseMode::Shared)]),
    ]);
    assert_eq!(report.total_leases, 5);
    assert_eq!(report.exclusive_leases, 2);
    assert_eq!(report.shared_leases, 3);
    assert_eq!(
        report.conflicting_pairs,
        vec![
            ("left".to_owned(), "right".to_owned()),
            ("nested".to_owned(), "right".to_owned()),
        ]
    );
}

#[test]
fn shared_holders_and_sibling_trees_audit_with_no_conflict() {
    let report = audit(vec![
        node("a", vec![dir("src/dag", LeaseMode::Shared)]),
        node("b", vec![dir("src/dag", LeaseMode::Shared)]),
        node("c", vec![dir("src/coord", LeaseMode::Exclusive)]),
    ]);
    assert_eq!(report.total_leases, 3);
    assert_eq!(report.exclusive_leases, 1);
    assert_eq!(report.shared_leases, 2);
    assert!(report.conflicting_pairs.is_empty());
}

#[test]
fn a_malformed_lease_refuses_the_audit_before_any_pair_is_counted() {
    let refused = audit_leases(&plan(vec![node(
        "bad",
        vec![file("a//b", LeaseMode::Exclusive)],
    )]));
    assert!(matches!(
        refused,
        Err(DagError::InvalidInput {
            what: "lease path",
            ..
        })
    ));
}

#[test]
fn a_repository_path_refuses_the_same_shapes_the_lease_does() {
    for path in ["../escape", "/leading/slash", "", "a//b", "src/"] {
        assert!(
            RepoPath::new(path).is_err(),
            "{path} is not a repository path"
        );
    }
    assert_eq!(
        RepoPath::new("src/lib.rs").expect("path").as_str(),
        "src/lib.rs"
    );
}
