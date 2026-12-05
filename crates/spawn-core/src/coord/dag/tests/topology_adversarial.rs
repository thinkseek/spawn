//! Adversarial boundaries of [`validate_plan_topology`]: shape, cycles, and
//! every budget cap at its exact limit and one past it.
//!
//! Wired as a submodule of `dag::tests` under `#[cfg(test)]`.

use crate::coord::LeaseMode;
use crate::coord::dag::*;
use crate::id::CommitId;

const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn commit(raw: &str) -> CommitId {
    CommitId::new(raw).expect("commit")
}

fn budget(max_depth: u32, max_fanout: usize, max_nodes: usize) -> DagBudget {
    DagBudget {
        max_depth,
        max_fanout,
        max_nodes,
        max_rework: 1,
    }
}

fn lease() -> DagLeaseSpec {
    DagLeaseSpec {
        path: "src".to_owned(),
        kind: DagLeaseKind::Dir,
        mode: LeaseMode::Exclusive,
    }
}

fn node(
    id: &str,
    parent: Option<&str>,
    layer: u32,
    kind: NodeKind,
    depends_on: &[&str],
    base_commit: &str,
) -> NodeSpec {
    NodeSpec {
        id: id.to_owned(),
        parent: parent.map(str::to_owned),
        layer,
        kind,
        depends_on: depends_on.iter().map(|dep| (*dep).to_owned()).collect(),
        leases: vec![lease()],
        base_commit: commit(base_commit),
    }
}

fn root_node() -> NodeSpec {
    node("root", None, 0, NodeKind::ContractRoot, &[], BASE)
}

fn child(id: &str, parent: &str, layer: u32, depends_on: &[&str]) -> NodeSpec {
    node(
        id,
        Some(parent),
        layer,
        NodeKind::LeafUnit,
        depends_on,
        BASE,
    )
}

fn plan_with(budget: DagBudget, nodes: Vec<NodeSpec>) -> DagPlan {
    DagPlan {
        schema_version: DAG_SCHEMA_VERSION.to_owned(),
        plan_id: "plan-1".to_owned(),
        root_base: commit(BASE),
        budget,
        nodes,
    }
}

fn plan(nodes: Vec<NodeSpec>) -> DagPlan {
    plan_with(budget(MAX_DAG_DEPTH, MAX_DAG_FANOUT, MAX_DAG_NODES), nodes)
}

fn refuse(plan: &DagPlan) -> DagError {
    validate_plan_topology(plan).expect_err("plan must be refused")
}

fn assert_code(error: &DagError, code: &str) {
    assert_eq!(error.wire_code(), code);
}

fn assert_invalid_input(error: &DagError, what: &str) {
    assert_code(error, "invalid_input");
    assert!(
        matches!(error, DagError::InvalidInput { what: got, .. } if *got == what),
        "expected invalid_input on {what}, got {error:?}"
    );
}

fn assert_budget(error: &DagError, what: &str, actual: usize, limit: usize) {
    assert_code(error, "budget_exceeded");
    assert!(
        matches!(
            error,
            DagError::BudgetExceeded {
                what: got,
                actual: got_actual,
                limit: got_limit,
            } if *got == what && *got_actual == actual && *got_limit == limit
        ),
        "expected budget {what} {actual}/{limit}, got {error:?}"
    );
}

/// A legal chain `root -> n1 -> ... -> n{depth}` of `depth` edges.
fn chain(depth: u32) -> Vec<NodeSpec> {
    let mut nodes = vec![root_node()];
    let mut parent = "root".to_owned();
    for layer in 1..=depth {
        let id = format!("n{layer}");
        nodes.push(child(&id, &parent, layer, &[]));
        parent = id;
    }
    nodes
}

/// `width` siblings hanging from `root`.
fn fanout(width: usize) -> Vec<NodeSpec> {
    let mut nodes = vec![root_node()];
    for index in 0..width {
        nodes.push(child(&format!("c{index:02}"), "root", 1, &[]));
    }
    nodes
}

/// A legal 2-level tree of exactly `total` nodes: 1 root, 5 layer-1 parents,
/// and `total - 6` layer-2 children spread round-robin so no parent exceeds
/// [`MAX_DAG_FANOUT`]. `total` must be at least 6.
fn max_cap_tree(total: usize) -> Vec<NodeSpec> {
    const PARENTS: usize = 5;
    assert!(
        total >= 1 + PARENTS,
        "max_cap_tree needs a root and its parents"
    );
    let mut nodes = vec![root_node()];
    let parents: Vec<String> = (0..PARENTS).map(|index| format!("p{index}")).collect();
    for parent in &parents {
        nodes.push(child(parent, "root", 1, &[]));
    }
    for index in 0..(total - 1 - PARENTS) {
        nodes.push(child(
            &format!("l{index:03}"),
            &parents[index % PARENTS],
            2,
            &[],
        ));
    }
    nodes
}

#[test]
fn zero_roots_are_refused() {
    let plan = plan(vec![child("orphan", "missing", 1, &[])]);
    let error = refuse(&plan);
    assert_code(&error, "invalid_topology");
    assert!(matches!(
        &error,
        DagError::InvalidTopology { reason } if reason == "plan has no root"
    ));
}

#[test]
fn multiple_roots_are_refused() {
    let plan = plan(vec![
        root_node(),
        node("other", None, 0, NodeKind::ContractRoot, &[], BASE),
    ]);
    let error = refuse(&plan);
    assert_code(&error, "invalid_topology");
    assert!(matches!(
        &error,
        DagError::InvalidTopology { reason } if reason == "plan has more than one root"
    ));
}

#[test]
fn a_root_off_layer_zero_is_refused() {
    let plan = plan(vec![node(
        "root",
        None,
        1,
        NodeKind::ContractRoot,
        &[],
        BASE,
    )]);
    let error = refuse(&plan);
    assert_code(&error, "invalid_topology");
    assert!(matches!(
        &error,
        DagError::InvalidTopology { reason } if reason.contains("not 0")
    ));
}

#[test]
fn a_root_that_is_not_a_contract_root_is_refused() {
    for kind in [
        NodeKind::DomainCore,
        NodeKind::LeafUnit,
        NodeKind::Integrator,
        NodeKind::GateCheck,
    ] {
        let plan = plan(vec![node("root", None, 0, kind, &[], BASE)]);
        let error = refuse(&plan);
        assert_code(&error, "invalid_topology");
        assert!(
            matches!(&error, DagError::InvalidTopology { reason } if reason.contains("contract root")),
            "{kind:?} must not pass as a root: {error:?}"
        );
    }
}

#[test]
fn a_root_off_the_plan_base_is_refused() {
    let plan = plan(vec![node(
        "root",
        None,
        0,
        NodeKind::ContractRoot,
        &[],
        OTHER,
    )]);
    let error = refuse(&plan);
    assert_code(&error, "invalid_topology");
    assert!(matches!(
        &error,
        DagError::InvalidTopology { reason } if reason.contains("plan base")
    ));
}

#[test]
fn a_missing_parent_is_refused() {
    let plan = plan(vec![root_node(), child("a", "ghost", 1, &[])]);
    let error = refuse(&plan);
    assert_code(&error, "invalid_topology");
    assert!(matches!(
        &error,
        DagError::InvalidTopology { reason } if reason.contains("missing parent")
    ));
}

#[test]
fn a_layer_jump_is_refused() {
    let plan = plan(vec![
        root_node(),
        child("a", "root", 1, &[]),
        child("b", "a", 3, &[]),
    ]);
    let error = refuse(&plan);
    assert_code(&error, "invalid_topology");
    assert!(matches!(
        &error,
        DagError::InvalidTopology { reason } if reason.contains("not one past parent")
    ));
}

#[test]
fn a_layer_that_stays_flat_is_refused() {
    let plan = plan(vec![root_node(), child("a", "root", 0, &[])]);
    assert_code(&refuse(&plan), "invalid_topology");
}

#[test]
fn a_self_parent_is_a_cycle() {
    let plan = plan(vec![
        root_node(),
        node("a", Some("a"), 1, NodeKind::LeafUnit, &[], BASE),
    ]);
    let error = refuse(&plan);
    assert_code(&error, "cycle_detected");
    assert!(matches!(error, DagError::CycleDetected { node_id } if node_id == "a"));
}

#[test]
fn a_duplicate_node_id_is_refused() {
    let plan = plan(vec![
        root_node(),
        child("a", "root", 1, &[]),
        child("a", "root", 1, &[]),
    ]);
    let error = refuse(&plan);
    assert_code(&error, "duplicate_node");
    assert!(matches!(error, DagError::DuplicateNode { node_id } if node_id == "a"));
}

#[test]
fn an_unknown_dependency_is_refused() {
    let plan = plan(vec![root_node(), child("a", "root", 1, &["missing"])]);
    let error = refuse(&plan);
    assert_code(&error, "unknown_node");
    assert!(matches!(error, DagError::UnknownNode { node_id } if node_id == "missing"));
}

#[test]
fn a_self_dependency_is_a_cycle() {
    let plan = plan(vec![root_node(), child("a", "root", 1, &["a"])]);
    let error = refuse(&plan);
    assert_code(&error, "cycle_detected");
    assert!(matches!(error, DagError::CycleDetected { node_id } if node_id == "a"));
}

#[test]
fn a_two_node_dependency_cycle_is_refused() {
    let plan = plan(vec![
        root_node(),
        child("b", "root", 1, &["a"]),
        child("a", "root", 1, &["b"]),
    ]);
    let error = refuse(&plan);
    assert_code(&error, "cycle_detected");
    assert!(matches!(error, DagError::CycleDetected { node_id } if node_id == "a"));
}

#[test]
fn a_three_node_dependency_cycle_is_refused() {
    let plan = plan(vec![
        root_node(),
        child("a", "root", 1, &["c"]),
        child("b", "root", 1, &["a"]),
        child("c", "root", 1, &["b"]),
    ]);
    let error = refuse(&plan);
    assert_code(&error, "cycle_detected");
    assert!(matches!(&error, DagError::CycleDetected { node_id } if node_id == "a"));
}

#[test]
fn a_parent_and_dependency_cycle_is_refused() {
    let plan = plan(vec![
        root_node(),
        child("a", "root", 1, &["c"]),
        child("b", "a", 2, &[]),
        child("c", "b", 3, &[]),
    ]);
    let error = refuse(&plan);
    assert_code(&error, "cycle_detected");
    assert!(matches!(
        &error,
        DagError::CycleDetected { node_id } if node_id == "a" || node_id == "b" || node_id == "c"
    ));
}

#[test]
fn depth_at_the_limit_passes_and_one_past_is_refused() {
    let limit = 3_u32;
    let at = plan_with(budget(limit, 8, 16), chain(limit));
    let order = validate_plan_topology(&at).expect("depth at the limit");
    assert_eq!(order.len(), usize::try_from(limit).expect("limit fits") + 1);

    let over = plan_with(budget(limit, 8, 16), chain(limit + 1));
    assert_budget(
        &refuse(&over),
        "depth",
        usize::try_from(limit + 1).expect("limit fits"),
        usize::try_from(limit).expect("limit fits"),
    );
}

#[test]
fn fanout_at_the_limit_passes_and_one_past_is_refused() {
    let limit = 3;
    let at = plan_with(budget(4, limit, 16), fanout(limit));
    let order = validate_plan_topology(&at).expect("fanout at the limit");
    assert_eq!(order.len(), limit + 1);

    let over = plan_with(budget(4, limit, 16), fanout(limit + 1));
    assert_budget(&refuse(&over), "fanout", limit + 1, limit);
}

#[test]
fn node_count_at_the_limit_passes_and_one_past_is_refused() {
    let limit = 3;
    let at = plan_with(budget(4, 8, limit), fanout(limit - 1));
    let order = validate_plan_topology(&at).expect("node count at the limit");
    assert_eq!(order.len(), limit);

    let over = plan_with(budget(4, 8, limit), fanout(limit));
    assert_budget(&refuse(&over), "nodes", limit + 1, limit);
}

#[test]
fn the_hard_caps_pass_at_their_exact_limit() {
    let nodes = max_cap_tree(MAX_DAG_NODES);
    assert_eq!(nodes.len(), MAX_DAG_NODES);
    let at = plan_with(budget(MAX_DAG_DEPTH, MAX_DAG_FANOUT, MAX_DAG_NODES), nodes);
    let order = validate_plan_topology(&at).expect("hard caps");
    assert_eq!(order.len(), MAX_DAG_NODES);
    assert_eq!(order.first().map(String::as_str), Some("root"));
}

#[test]
fn one_node_past_the_hard_cap_is_refused() {
    let nodes = max_cap_tree(MAX_DAG_NODES + 1);
    assert_eq!(nodes.len(), MAX_DAG_NODES + 1);
    let over = plan_with(budget(MAX_DAG_DEPTH, MAX_DAG_FANOUT, MAX_DAG_NODES), nodes);
    assert_budget(&refuse(&over), "nodes", MAX_DAG_NODES + 1, MAX_DAG_NODES);
}

#[test]
fn a_zero_budget_is_invalid_input() {
    for (bad, what) in [
        (budget(0, 8, 16), "max_depth"),
        (budget(4, 0, 16), "max_fanout"),
        (budget(4, 8, 0), "max_nodes"),
    ] {
        let plan = plan_with(bad, vec![root_node()]);
        assert_invalid_input(&refuse(&plan), what);
    }
    let mut rework = budget(4, 8, 16);
    rework.max_rework = 0;
    let plan = plan_with(rework, vec![root_node()]);
    assert_invalid_input(&refuse(&plan), "max_rework");
}

#[test]
fn a_budget_above_its_hard_cap_is_invalid_input() {
    for (bad, what) in [
        (budget(MAX_DAG_DEPTH + 1, 8, 16), "max_depth"),
        (budget(4, MAX_DAG_FANOUT + 1, 16), "max_fanout"),
        (budget(4, 8, MAX_DAG_NODES + 1), "max_nodes"),
    ] {
        let plan = plan_with(bad, vec![root_node()]);
        assert_invalid_input(&refuse(&plan), what);
    }
    let mut rework = budget(4, 8, 16);
    rework.max_rework = MAX_DAG_REWORK + 1;
    let plan = plan_with(rework, vec![root_node()]);
    assert_invalid_input(&refuse(&plan), "max_rework");
}

#[test]
fn the_wrong_schema_version_is_invalid_input() {
    let mut plan = plan(vec![root_node()]);
    plan.schema_version = "spawn-dag-v0".to_owned();
    assert_invalid_input(&refuse(&plan), "schema_version");
}

#[test]
fn an_empty_node_list_is_invalid_input() {
    assert_invalid_input(&refuse(&plan(vec![])), "nodes");
}

#[test]
fn a_blank_plan_id_is_invalid_input() {
    for raw in ["", " ", " plan-1", "plan-1 "] {
        let mut plan = plan(vec![root_node()]);
        plan.plan_id = raw.to_owned();
        assert_invalid_input(&refuse(&plan), "plan_id");
    }
}

#[test]
fn a_plan_id_with_a_control_byte_is_invalid_input() {
    let mut plan = plan(vec![root_node()]);
    plan.plan_id = "plan\n1".to_owned();
    assert_invalid_input(&refuse(&plan), "plan_id");
}

#[test]
fn a_blank_node_id_is_invalid_input() {
    for raw in ["", " ", " node", "node "] {
        let mut nodes = vec![root_node()];
        nodes[0].id = raw.to_owned();
        assert_invalid_input(&refuse(&plan(nodes)), "node id");
    }
}

#[test]
fn a_node_id_with_a_control_byte_is_invalid_input() {
    let mut nodes = vec![root_node()];
    nodes[0].id = "ro\tot".to_owned();
    assert_invalid_input(&refuse(&plan(nodes)), "node id");
}

#[test]
fn a_single_root_plan_is_accepted() {
    let order = validate_plan_topology(&plan(vec![root_node()])).expect("one root");
    assert_eq!(order, ["root"]);
}
