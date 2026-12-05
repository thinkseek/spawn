//! Adversarial checks of wave packing, the longest path, and change reach.
//!
//! Each fixture is a plan topology already accepts. The assertions pin the
//! schedule, the bottleneck, and the impacted set against a shuffled input,
//! a shared exclusive lease, and a cross-branch `depends_on` edge.

use std::collections::{BTreeMap, BTreeSet};

use crate::coord::LeaseMode;
use crate::coord::dag::*;
use crate::id::CommitId;

const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn commit() -> CommitId {
    CommitId::new(BASE).expect("commit")
}

fn budget() -> DagBudget {
    DagBudget {
        max_depth: 7,
        max_fanout: 64,
        max_nodes: 256,
        max_rework: 8,
    }
}

fn lease(path: &str, mode: LeaseMode) -> DagLeaseSpec {
    DagLeaseSpec {
        path: path.to_owned(),
        kind: DagLeaseKind::Dir,
        mode,
    }
}

fn node(
    id: &str,
    parent: Option<&str>,
    layer: u32,
    kind: NodeKind,
    depends_on: &[&str],
    path: &str,
    mode: LeaseMode,
) -> NodeSpec {
    NodeSpec {
        id: id.to_owned(),
        parent: parent.map(str::to_owned),
        layer,
        kind,
        depends_on: depends_on.iter().map(|dep| (*dep).to_owned()).collect(),
        leases: vec![lease(path, mode)],
        base_commit: commit(),
    }
}

fn root() -> NodeSpec {
    node(
        "root",
        None,
        0,
        NodeKind::ContractRoot,
        &[],
        "crates/root",
        LeaseMode::Exclusive,
    )
}

fn plan(nodes: Vec<NodeSpec>) -> DagPlan {
    DagPlan {
        schema_version: DAG_SCHEMA_VERSION.to_owned(),
        plan_id: "plan-adv".to_owned(),
        root_base: commit(),
        budget: budget(),
        nodes,
    }
}

fn schedule(nodes: Vec<NodeSpec>) -> WaveSchedule {
    plan_waves(&plan(nodes)).expect("plan")
}

fn waves_of(built: &WaveSchedule) -> Vec<Vec<String>> {
    built.waves.iter().map(|wave| wave.nodes.clone()).collect()
}

fn wave_of(waves: &[Vec<String>], id: &str) -> u32 {
    u32::try_from(
        waves
            .iter()
            .position(|wave| wave.iter().any(|node| node == id))
            .expect("node placed"),
    )
    .expect("wave index fits u32")
}

/// Same nodes, root held first, the rest rotated so plan order changes.
fn rotated(nodes: &[NodeSpec], shift: usize) -> Vec<NodeSpec> {
    let (root_node, rest): (Vec<NodeSpec>, Vec<NodeSpec>) = nodes
        .iter()
        .cloned()
        .partition(|node| node.parent.is_none());
    let offset = shift % rest.len();
    root_node
        .into_iter()
        .chain(rest[offset..].iter().cloned())
        .chain(rest[..offset].iter().cloned())
        .collect()
}

#[test]
fn shuffled_non_roots_pack_the_same_waves() {
    let nodes = vec![
        root(),
        node(
            "m",
            Some("root"),
            1,
            NodeKind::LeafUnit,
            &[],
            "crates/m",
            LeaseMode::Exclusive,
        ),
        node(
            "a",
            Some("root"),
            1,
            NodeKind::LeafUnit,
            &[],
            "crates/a",
            LeaseMode::Exclusive,
        ),
        node(
            "z",
            Some("root"),
            1,
            NodeKind::DomainCore,
            &[],
            "crates/z",
            LeaseMode::Exclusive,
        ),
        node(
            "join",
            Some("a"),
            2,
            NodeKind::Integrator,
            &["m", "z"],
            "crates/join",
            LeaseMode::Exclusive,
        ),
    ];
    let expected = schedule(nodes.clone());
    assert_eq!(expected.wave_count, 3);
    assert_eq!(expected.max_wave_width, 3);
    assert_eq!(expected.critical_path_len, 3);
    assert_eq!(
        waves_of(&expected),
        [
            vec!["root".to_owned()],
            vec!["a".to_owned(), "m".to_owned(), "z".to_owned()],
            vec!["join".to_owned()],
        ]
    );
    for shift in 1..4 {
        let packed = schedule(rotated(&nodes, shift));
        assert_eq!(waves_of(&packed), waves_of(&expected));
        assert_eq!(packed.wave_count, expected.wave_count);
        assert_eq!(packed.max_wave_width, expected.max_wave_width);
        assert_eq!(packed.critical_path_len, expected.critical_path_len);
    }
}

#[test]
fn an_exclusive_lease_splits_siblings_in_id_order() {
    let nodes = vec![
        root(),
        node(
            "c",
            Some("root"),
            1,
            NodeKind::LeafUnit,
            &[],
            "crates/shared",
            LeaseMode::Exclusive,
        ),
        node(
            "free",
            Some("root"),
            1,
            NodeKind::LeafUnit,
            &[],
            "crates/free",
            LeaseMode::Exclusive,
        ),
        node(
            "a",
            Some("root"),
            1,
            NodeKind::LeafUnit,
            &[],
            "crates/shared",
            LeaseMode::Exclusive,
        ),
    ];
    let packed = schedule(nodes.clone());
    let waves = waves_of(&packed);
    assert_eq!(
        waves,
        [
            vec!["root".to_owned()],
            vec!["a".to_owned(), "free".to_owned()],
            vec!["c".to_owned()],
        ]
    );
    assert_eq!(packed.wave_count, 3);
    assert_eq!(packed.max_wave_width, 2);
    assert_eq!(wave_of(&waves, "c"), wave_of(&waves, "a") + 1);
    for shift in 1..3 {
        assert_eq!(waves_of(&schedule(rotated(&nodes, shift))), waves);
    }
}

#[test]
fn a_cross_branch_edge_waits_for_every_predecessor() {
    let packed = schedule(vec![
        root(),
        node(
            "left",
            Some("root"),
            1,
            NodeKind::DomainCore,
            &[],
            "crates/left",
            LeaseMode::Exclusive,
        ),
        node(
            "right",
            Some("root"),
            1,
            NodeKind::LeafUnit,
            &[],
            "crates/right",
            LeaseMode::Exclusive,
        ),
        node(
            "deep",
            Some("left"),
            2,
            NodeKind::LeafUnit,
            &[],
            "crates/deep",
            LeaseMode::Exclusive,
        ),
        node(
            "join",
            Some("right"),
            2,
            NodeKind::Integrator,
            &["deep"],
            "crates/join",
            LeaseMode::Exclusive,
        ),
    ]);
    let waves = waves_of(&packed);
    let join = wave_of(&waves, "join");
    for predecessor in ["root", "left", "right", "deep"] {
        assert!(wave_of(&waves, predecessor) < join);
    }
    assert_eq!(packed.critical_path_len, 4);
    assert_eq!(packed.wave_count, 4);
}

#[test]
fn one_root_is_a_path_of_length_one() {
    let report = analyze_critical_path(&plan(vec![root()])).expect("root");
    assert_eq!(report.critical_path_len, 1);
    assert_eq!(report.max_layer, 0);
    assert_eq!(report.bottleneck_path, ["root"]);
    assert_eq!(report.layer_widths, BTreeMap::from([(0, 1)]));
}

#[test]
fn the_deep_arm_beats_the_wide_shallow_one() {
    let report = analyze_critical_path(&plan(vec![
        root(),
        node(
            "wide-b",
            Some("root"),
            1,
            NodeKind::LeafUnit,
            &[],
            "crates/wide-b",
            LeaseMode::Shared,
        ),
        node(
            "deep",
            Some("root"),
            1,
            NodeKind::DomainCore,
            &[],
            "crates/deep",
            LeaseMode::Exclusive,
        ),
        node(
            "wide-a",
            Some("root"),
            1,
            NodeKind::LeafUnit,
            &[],
            "crates/wide-a",
            LeaseMode::Shared,
        ),
        node(
            "mid",
            Some("deep"),
            2,
            NodeKind::LeafUnit,
            &[],
            "crates/mid",
            LeaseMode::Exclusive,
        ),
        node(
            "sink",
            Some("mid"),
            3,
            NodeKind::GateCheck,
            &[],
            "crates/sink",
            LeaseMode::Exclusive,
        ),
    ]))
    .expect("asymmetric");
    assert_eq!(report.critical_path_len, 4);
    assert_eq!(report.max_layer, 3);
    assert_eq!(report.bottleneck_path, ["root", "deep", "mid", "sink"]);
    assert_eq!(
        report.layer_widths,
        BTreeMap::from([(0, 1), (1, 3), (2, 1), (3, 1)])
    );
}

#[test]
fn tied_longest_paths_keep_the_smaller_id_sequence() {
    let report = analyze_critical_path(&plan(vec![
        root(),
        node(
            "m",
            Some("root"),
            1,
            NodeKind::DomainCore,
            &[],
            "crates/m",
            LeaseMode::Exclusive,
        ),
        node(
            "a",
            Some("root"),
            1,
            NodeKind::DomainCore,
            &[],
            "crates/a",
            LeaseMode::Exclusive,
        ),
        node(
            "z-sink",
            Some("m"),
            2,
            NodeKind::LeafUnit,
            &[],
            "crates/z-sink",
            LeaseMode::Exclusive,
        ),
        node(
            "a-sink",
            Some("a"),
            2,
            NodeKind::LeafUnit,
            &[],
            "crates/a-sink",
            LeaseMode::Exclusive,
        ),
    ]))
    .expect("tie");
    assert_eq!(report.critical_path_len, 3);
    assert_eq!(report.bottleneck_path, ["root", "a", "a-sink"]);
    assert_eq!(
        report.layer_widths,
        BTreeMap::from([(0, 1), (1, 2), (2, 2)])
    );
}

fn set_of(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

fn fan() -> DagPlan {
    plan(vec![
        root(),
        node(
            "left",
            Some("root"),
            1,
            NodeKind::DomainCore,
            &[],
            "crates/left",
            LeaseMode::Exclusive,
        ),
        node(
            "right",
            Some("root"),
            1,
            NodeKind::LeafUnit,
            &[],
            "crates/right",
            LeaseMode::Exclusive,
        ),
        node(
            "deep",
            Some("left"),
            2,
            NodeKind::LeafUnit,
            &["right"],
            "crates/deep",
            LeaseMode::Exclusive,
        ),
        node(
            "tail",
            Some("deep"),
            3,
            NodeKind::GateCheck,
            &[],
            "crates/tail",
            LeaseMode::Exclusive,
        ),
    ])
}

#[test]
fn a_change_follows_parent_and_depends_on_edges() {
    let built = fan();
    let from_right = impacted_nodes(&built, "right").expect("right");
    assert_eq!(from_right.origin, "right");
    assert_eq!(from_right.downstream, set_of(&["deep", "tail"]));
    assert_eq!(from_right.unaffected, set_of(&["root", "left"]));

    let from_left = impacted_nodes(&built, "left").expect("left");
    assert_eq!(from_left.downstream, set_of(&["deep", "tail"]));
    assert_eq!(from_left.unaffected, set_of(&["root", "right"]));

    let from_tail = impacted_nodes(&built, "tail").expect("tail");
    assert!(from_tail.downstream.is_empty());
    assert_eq!(
        from_tail.unaffected,
        set_of(&["root", "left", "right", "deep"])
    );
}

#[test]
fn an_unknown_node_is_refused() {
    let error = impacted_nodes(&fan(), "missing").expect_err("unknown");
    assert!(matches!(
        error,
        DagError::UnknownNode { node_id } if node_id == "missing"
    ));
}
