//! The nodes a change at one node reaches, and the nodes it does not.
//!
//! No filesystem, clock, network or process: the plan arrives already parsed,
//! and every refusal is a [`DagError`].

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::super::path::RepoPath;
use super::lease_matrix::compile_node_leases;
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

/// Nodes a change across one or more [`origins`](MultiImpactedSubgraph::origins)
/// reaches, split from the nodes it leaves alone.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MultiImpactedSubgraph {
    /// Nodes directly holding or named by the changed set.
    pub origins: BTreeSet<String>,
    /// Nodes reachable from any origin by a parent or `depends_on` edge, not
    /// including `origins`.
    pub downstream: BTreeSet<String>,
    /// Every other node of the plan: neither in `origins` nor in `downstream`.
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
    let multi = impacted_nodes_multi(plan, &[changed_node_id.to_owned()])?;
    Ok(ImpactedSubgraph {
        origin: changed_node_id.to_owned(),
        downstream: multi.downstream,
        unaffected: multi.unaffected,
    })
}

/// Nodes that follow any node of `changed_node_ids`, plus the nodes those
/// origins leave untouched.
///
/// Validates `plan` topology and ensures every identifier in `changed_node_ids`
/// exists in the plan before computing transitive downstream closure.
pub fn impacted_nodes_multi(
    plan: &DagPlan,
    changed_node_ids: &[String],
) -> Result<MultiImpactedSubgraph, DagError> {
    validate_plan_topology(plan)?;
    let by_id = index_nodes(plan);
    for node_id in changed_node_ids {
        if !by_id.contains_key(node_id.as_str()) {
            return Err(DagError::UnknownNode {
                node_id: node_id.clone(),
            });
        }
    }
    let origins: BTreeSet<String> = changed_node_ids.iter().cloned().collect();
    Ok(multi_from_origins(plan, &by_id, origins))
}

/// Nodes whose leases cover at least one path in `touched`, plus every
/// downstream follower they reach across parent and `depends_on` edges.
///
/// Returns empty `origins` and `downstream` (and all nodes in `unaffected`)
/// when no node's lease covers any path of `touched`.
pub fn impacted_by_paths(
    plan: &DagPlan,
    touched: &[RepoPath],
) -> Result<MultiImpactedSubgraph, DagError> {
    validate_plan_topology(plan)?;
    let by_id = index_nodes(plan);
    let mut origins = BTreeSet::new();
    for node in &plan.nodes {
        let leases = compile_node_leases(node)?;
        if touched
            .iter()
            .any(|path| leases.iter().any(|lease| lease.path.covers(path)))
        {
            origins.insert(node.id.clone());
        }
    }
    Ok(multi_from_origins(plan, &by_id, origins))
}

/// Split `plan` into `origins`, `downstream`, and `unaffected`.
fn multi_from_origins(
    plan: &DagPlan,
    by_id: &BTreeMap<&str, &NodeSpec>,
    origins: BTreeSet<String>,
) -> MultiImpactedSubgraph {
    let downstream = reachable_downstream(by_id, &origins);
    let unaffected = plan
        .nodes
        .iter()
        .map(|node| node.id.clone())
        .filter(|id| !origins.contains(id) && !downstream.contains(id))
        .collect();
    MultiImpactedSubgraph {
        origins,
        downstream,
        unaffected,
    }
}

/// Nodes indexed by id. The topology check already refused a repeated id.
fn index_nodes(plan: &DagPlan) -> BTreeMap<&str, &NodeSpec> {
    plan.nodes
        .iter()
        .map(|node| (node.id.as_str(), node))
        .collect()
}

/// Nodes that name any origin or visited follower as a parent or dependency.
fn reachable_downstream(
    by_id: &BTreeMap<&str, &NodeSpec>,
    origins: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut downstream = BTreeSet::new();
    let mut queue: VecDeque<String> = origins.iter().cloned().collect();
    while let Some(current) = queue.pop_front() {
        for (id, node) in by_id {
            if origins.contains(*id) || downstream.contains(*id) {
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
    use super::super::super::lease::LeaseMode;
    use super::super::super::path::RepoPath;
    use super::super::types::{
        DAG_SCHEMA_VERSION, DagBudget, DagLeaseKind, DagLeaseSpec, DagPlan, NodeKind, NodeSpec,
    };
    use super::{ImpactedSubgraph, impacted_by_paths, impacted_nodes, impacted_nodes_multi};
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
        let multi_err = impacted_nodes_multi(&plan, &["a".to_owned(), "missing".to_owned()])
            .expect_err("multi");
        assert!(
            matches!(multi_err, super::DagError::UnknownNode { node_id } if node_id == "missing")
        );
    }

    #[test]
    fn multi_origin_and_path_coverage_compute_exact_impacted_slice() {
        let mut core = node("core", Some("root"), 1, NodeKind::DomainCore, &[]);
        core.leases = vec![DagLeaseSpec {
            path: "crates/core".to_owned(),
            kind: DagLeaseKind::Dir,
            mode: LeaseMode::Shared,
        }];
        let mut cas = node("cas", Some("root"), 1, NodeKind::DomainCore, &[]);
        cas.leases = vec![DagLeaseSpec {
            path: "crates/cas".to_owned(),
            kind: DagLeaseKind::Dir,
            mode: LeaseMode::Shared,
        }];
        let mut cli = node("cli", Some("root"), 1, NodeKind::DomainCore, &["core"]);
        cli.leases = vec![DagLeaseSpec {
            path: "crates/cli".to_owned(),
            kind: DagLeaseKind::Dir,
            mode: LeaseMode::Shared,
        }];
        let mut root_node = root();
        root_node.leases = vec![];
        let mut plan = plan(vec![root_node, core, cas, cli]);
        let touched = [RepoPath::new("crates/core/src/lib.rs").expect("repo path")];

        let by_path = impacted_by_paths(&plan, &touched).expect("by paths");
        assert_eq!(by_path.origins, ids(&["core"]));
        assert_eq!(by_path.downstream, ids(&["cli"]));
        assert_eq!(by_path.unaffected, ids(&["root", "cas"]));

        let unowned = [RepoPath::new("docs/README.md").expect("doc path")];
        let untouched = impacted_by_paths(&plan, &unowned).expect("unowned");
        assert!(untouched.origins.is_empty());
        assert!(untouched.downstream.is_empty());
        assert_eq!(untouched.unaffected, ids(&["root", "core", "cas", "cli"]));

        plan.nodes
            .push(node("extra", Some("cas"), 2, NodeKind::LeafUnit, &[]));
        let multi = impacted_nodes_multi(&plan, &["core".to_owned(), "cas".to_owned()])
            .expect("multi origins");
        assert_eq!(multi.origins, ids(&["core", "cas"]));
        assert_eq!(multi.downstream, ids(&["cli", "extra"]));
        assert_eq!(multi.unaffected, ids(&["root"]));
    }
}
