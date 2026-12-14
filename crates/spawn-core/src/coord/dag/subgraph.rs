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
fn impacted_nodes_multi(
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
