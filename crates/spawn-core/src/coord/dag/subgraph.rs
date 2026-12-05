//! The nodes a change at one node reaches, and the nodes it does not.
//!
//! No filesystem, clock, network or process: the plan arrives already parsed,
//! and every refusal is a [`DagError`].

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::topology::{node_dependencies, validate_plan_topology};
use super::types::{DagError, DagPlan, NodeSpec};

/// Nodes a change at [`origin`](ImpactedSubgraph::origin) reaches, split from
/// the nodes it leaves alone.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImpactedSubgraph {
    /// The node the change starts at.
    pub origin: String,
    /// Nodes reachable from `origin` by a parent or `depends_on` edge, not
    /// including `origin`.
    pub downstream: BTreeSet<String>,
    /// Every other node of the plan: neither `origin` nor in `downstream`.
    pub unaffected: BTreeSet<String>,
}

/// Nodes that follow `changed_node_id`, plus the nodes a change there cannot
/// reach.
///
/// The plan must already be a valid topology. `changed_node_id` must name a
/// node of it, or this returns [`DagError::UnknownNode`]. Downstream is the
/// transitive closure of parent and `depends_on` edges that point at a node
/// from a predecessor, excluding the origin itself.
pub fn impacted_nodes(plan: &DagPlan, changed_node_id: &str) -> Result<ImpactedSubgraph, DagError> {
    validate_plan_topology(plan)?;
    let by_id = index_nodes(plan);
    if !by_id.contains_key(changed_node_id) {
        return Err(DagError::UnknownNode {
            node_id: changed_node_id.to_owned(),
        });
    }
    let downstream = reachable_downstream(&by_id, changed_node_id);
    let unaffected = plan
        .nodes
        .iter()
        .map(|node| node.id.clone())
        .filter(|id| id != changed_node_id && !downstream.contains(id))
        .collect();
    Ok(ImpactedSubgraph {
        origin: changed_node_id.to_owned(),
        downstream,
        unaffected,
    })
}

/// Nodes indexed by id. The topology check already refused a repeated id.
fn index_nodes(plan: &DagPlan) -> BTreeMap<&str, &NodeSpec> {
    plan.nodes
        .iter()
        .map(|node| (node.id.as_str(), node))
        .collect()
}

/// Nodes that name `origin` as a parent or a dependency, then their followers.
fn reachable_downstream(by_id: &BTreeMap<&str, &NodeSpec>, origin: &str) -> BTreeSet<String> {
    let mut downstream = BTreeSet::new();
    let mut queue = VecDeque::from([origin.to_owned()]);
    while let Some(current) = queue.pop_front() {
        for (id, node) in by_id {
            if downstream.contains(*id) || *id == origin {
                continue;
            }
            if node_dependencies(node).contains(&current) {
                downstream.insert((*id).to_owned());
                queue.push_back((*id).to_owned());
            }
        }
    }
    downstream
}

#[cfg(test)]
mod tests {
    use super::super::types::{
        DAG_SCHEMA_VERSION, DagBudget, DagLeaseKind, DagLeaseSpec, DagPlan, NodeKind, NodeSpec,
    };
    use super::{ImpactedSubgraph, impacted_nodes};
    use crate::coord::lease::LeaseMode;
    use crate::id::CommitId;

    const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn commit(raw: &str) -> CommitId {
        CommitId::new(raw).expect("commit")
    }

    fn budget() -> DagBudget {
        DagBudget {
            max_depth: 7,
            max_fanout: 64,
            max_nodes: 256,
            max_rework: 8,
        }
    }

    fn node(
        id: &str,
        parent: Option<&str>,
        layer: u32,
        kind: NodeKind,
        depends_on: &[&str],
    ) -> NodeSpec {
        NodeSpec {
            id: id.to_owned(),
            parent: parent.map(str::to_owned),
            layer,
            kind,
            depends_on: depends_on.iter().map(|dep| (*dep).to_owned()).collect(),
            leases: vec![DagLeaseSpec {
                path: "src".to_owned(),
                kind: DagLeaseKind::Dir,
                mode: LeaseMode::Exclusive,
            }],
            base_commit: commit(BASE),
        }
    }

    fn root() -> NodeSpec {
        node("root", None, 0, NodeKind::ContractRoot, &[])
    }

    fn plan(nodes: Vec<NodeSpec>) -> DagPlan {
        DagPlan {
            schema_version: DAG_SCHEMA_VERSION.to_owned(),
            plan_id: "plan-1".to_owned(),
            root_base: commit(BASE),
            budget: budget(),
            nodes,
        }
    }

    fn ids(names: &[&str]) -> std::collections::BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn slice(plan: &DagPlan, origin: &str) -> ImpactedSubgraph {
        impacted_nodes(plan, origin).expect("known node")
    }

    #[test]
    fn a_sibling_change_leaves_the_other_branch() {
        let plan = plan(vec![
            root(),
            node("left", Some("root"), 1, NodeKind::LeafUnit, &[]),
            node("right", Some("root"), 1, NodeKind::LeafUnit, &[]),
            node("leaf", Some("left"), 2, NodeKind::LeafUnit, &[]),
        ]);
        let sliced = slice(&plan, "right");
        assert_eq!(sliced.origin, "right");
        assert!(sliced.downstream.is_empty());
        assert_eq!(sliced.unaffected, ids(&["root", "left", "leaf"]));
    }

    #[test]
    fn the_root_reaches_every_descendant() {
        let plan = plan(vec![
            root(),
            node("a", Some("root"), 1, NodeKind::DomainCore, &[]),
            node("b", Some("root"), 1, NodeKind::LeafUnit, &[]),
            node("c", Some("a"), 2, NodeKind::Integrator, &["b"]),
        ]);
        let sliced = slice(&plan, "root");
        assert_eq!(sliced.downstream, ids(&["a", "b", "c"]));
        assert!(sliced.unaffected.is_empty());
    }

    #[test]
    fn an_unknown_node_is_refused() {
        let plan = plan(vec![
            root(),
            node("a", Some("root"), 1, NodeKind::LeafUnit, &[]),
        ]);
        let error = impacted_nodes(&plan, "missing").expect_err("unknown");
        assert!(matches!(error, super::DagError::UnknownNode { node_id } if node_id == "missing"));
    }
}
