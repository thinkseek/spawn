//! Longest directed path through a validated coordination plan.
//!
//! No filesystem, clock, network or process: the plan arrives already parsed,
//! topology is checked by [`validate_plan_topology`], and every refusal is a
//! [`DagError`].

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::topology::{node_dependencies, validate_plan_topology};
use super::types::{DagError, DagPlan, NodeSpec};

/// Longest directed path of a plan, counted in nodes, plus how wide each layer is.
///
/// `critical_path_len` is the node count of [`Self::bottleneck_path`]. A
/// `depends_on` edge can make that longer than `max_layer + 1`, because layer
/// numbers follow parent edges only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CriticalPathReport {
    /// Deepest declared layer in the plan. The root is layer 0.
    pub max_layer: u32,
    /// Nodes on [`Self::bottleneck_path`], counting the root and the sink.
    pub critical_path_len: usize,
    /// Node ids of one longest path, root first and the terminal sink last.
    ///
    /// When several paths share that length, this is the lexicographically
    /// smallest sequence of node ids.
    pub bottleneck_path: Vec<String>,
    /// How many nodes declare each layer, keyed by the layer number.
    pub layer_widths: BTreeMap<u32, usize>,
}

/// One node's place on a longest path: how far it sits, and which predecessor
/// extends the lexicographically smallest route to it.
struct Reach {
    /// Nodes on the chosen path from the root through this node.
    length: usize,
    /// Predecessor on that path. Absent only for the root.
    via: Option<String>,
}

/// Index of the plan's nodes, after topology has accepted them.
fn index_nodes<'a>(plan: &'a DagPlan) -> BTreeMap<&'a str, &'a NodeSpec> {
    plan.nodes
        .iter()
        .map(|node| (node.id.as_str(), node))
        .collect()
}

/// Nodes ordered so every predecessor appears before the node that follows it.
fn dependency_order<'a>(
    plan: &'a DagPlan,
    by_id: &BTreeMap<&'a str, &'a NodeSpec>,
) -> Vec<&'a str> {
    let mut pending: BTreeMap<&'a str, BTreeSet<String>> = BTreeMap::new();
    let mut followers: BTreeMap<&'a str, BTreeSet<&'a str>> = BTreeMap::new();
    for node in &plan.nodes {
        let mut predecessors = BTreeSet::new();
        for dependency in node_dependencies(node) {
            let Some((&predecessor, _)) = by_id.get_key_value(dependency.as_str()) else {
                continue;
            };
            followers
                .entry(predecessor)
                .or_default()
                .insert(node.id.as_str());
            predecessors.insert(predecessor.to_owned());
        }
        pending.insert(node.id.as_str(), predecessors);
    }
    let mut ready: BTreeSet<&'a str> = pending
        .iter()
        .filter(|(_, predecessors)| predecessors.is_empty())
        .map(|(&id, _)| id)
        .collect();
    let mut order = Vec::with_capacity(plan.nodes.len());
    while let Some(id) = ready.pop_first() {
        order.push(id);
        for &follower in followers.get(id).into_iter().flatten() {
            let left = pending.get_mut(follower).expect("follower indexed");
            left.remove(id);
            if left.is_empty() {
                ready.insert(follower);
            }
        }
    }
    order
}

/// Longest path to each node. Ties keep the lexicographically smaller id sequence.
fn reach_of<'a>(
    order: &[&'a str],
    by_id: &BTreeMap<&'a str, &'a NodeSpec>,
) -> BTreeMap<String, Reach> {
    let mut reach: BTreeMap<String, Reach> = BTreeMap::new();
    for id in order {
        let mut best: Option<Reach> = None;
        for predecessor in node_dependencies(by_id[id]) {
            let Some(prior) = reach.get(&predecessor) else {
                continue;
            };
            let candidate = Reach {
                length: prior.length + 1,
                via: Some(predecessor),
            };
            best = Some(prefer(best, candidate, &reach));
        }
        reach.insert(
            (*id).to_owned(),
            best.unwrap_or(Reach {
                length: 1,
                via: None,
            }),
        );
    }
    reach
}

/// Keep the longer candidate, or the lexicographically smaller path when lengths tie.
fn prefer(current: Option<Reach>, candidate: Reach, reach: &BTreeMap<String, Reach>) -> Reach {
    let Some(current) = current else {
        return candidate;
    };
    if candidate.length > current.length {
        return candidate;
    }
    if candidate.length < current.length {
        return current;
    }
    if path_ids(&candidate, reach) < path_ids(&current, reach) {
        return candidate;
    }
    current
}

/// Node ids from the root through `end`, following the chosen predecessors.
fn path_ids(end: &Reach, reach: &BTreeMap<String, Reach>) -> Vec<String> {
    let mut path = Vec::with_capacity(end.length);
    let mut cursor = end.via.clone();
    while let Some(id) = cursor {
        path.push(id.clone());
        cursor = reach.get(&id).and_then(|prior| prior.via.clone());
    }
    path.reverse();
    path
}

/// Node ids of the chosen path, root first.
fn bottleneck(sink: &str, reach: &BTreeMap<String, Reach>) -> Vec<String> {
    let Some(end) = reach.get(sink) else {
        return Vec::new();
    };
    let mut path = path_ids(end, reach);
    path.push(sink.to_owned());
    path
}

/// The sink whose chosen path is longest, then lexicographically smallest.
fn terminal_sink(reach: &BTreeMap<String, Reach>) -> Option<String> {
    let mut sink: Option<String> = None;
    for id in reach.keys() {
        let candidate = bottleneck(id, reach);
        let replace = sink.as_ref().is_none_or(|current| {
            let held = bottleneck(current, reach);
            candidate.len() > held.len() || (candidate.len() == held.len() && candidate < held)
        });
        if replace {
            sink = Some(id.clone());
        }
    }
    sink
}

/// How many nodes declare each layer.
fn layer_widths(plan: &DagPlan) -> BTreeMap<u32, usize> {
    let mut widths = BTreeMap::new();
    for node in &plan.nodes {
        *widths.entry(node.layer).or_insert(0) += 1;
    }
    widths
}

/// Longest directed path of `plan`, in node count, after its topology checks.
///
/// `bottleneck_path` runs from the root to one terminal sink. Among longest
/// paths, the lexicographically smallest sequence of node ids wins. `max_layer`
/// is the deepest declared layer, and `layer_widths` counts nodes per layer.
///
/// # Errors
///
/// Returns whatever [`validate_plan_topology`] refuses, including a cycle.
pub fn analyze_critical_path(plan: &DagPlan) -> Result<CriticalPathReport, DagError> {
    validate_plan_topology(plan)?;
    let by_id = index_nodes(plan);
    let reach = reach_of(&dependency_order(plan, &by_id), &by_id);
    let sink = terminal_sink(&reach).ok_or_else(|| DagError::InvalidTopology {
        reason: "plan has no nodes".to_owned(),
    })?;
    let bottleneck_path = bottleneck(&sink, &reach);
    Ok(CriticalPathReport {
        max_layer: plan.nodes.iter().map(|node| node.layer).max().unwrap_or(0),
        critical_path_len: bottleneck_path.len(),
        bottleneck_path,
        layer_widths: layer_widths(plan),
    })
}

#[cfg(test)]
mod tests {
    use super::super::types::{
        DagBudget, DagError, DagLeaseKind, DagLeaseSpec, DagPlan, NodeKind, NodeSpec,
    };
    use super::analyze_critical_path;
    use crate::coord::lease::LeaseMode;
    use crate::id::CommitId;

    const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn commit(raw: &str) -> CommitId {
        CommitId::new(raw).expect("commit")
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

    fn plan(nodes: Vec<NodeSpec>) -> DagPlan {
        DagPlan {
            schema_version: super::super::types::DAG_SCHEMA_VERSION.to_owned(),
            plan_id: "plan-1".to_owned(),
            root_base: commit(BASE),
            budget: DagBudget {
                max_depth: 7,
                max_fanout: 64,
                max_nodes: 256,
                max_rework: 8,
            },
            nodes,
        }
    }

    fn root() -> NodeSpec {
        node("root", None, 0, NodeKind::ContractRoot, &[])
    }

    #[test]
    fn a_linear_chain_is_its_own_critical_path() {
        let plan = plan(vec![
            root(),
            node("a", Some("root"), 1, NodeKind::LeafUnit, &[]),
            node("b", Some("a"), 2, NodeKind::Integrator, &[]),
        ]);
        let report = analyze_critical_path(&plan).expect("chain");
        assert_eq!(report.critical_path_len, 3);
        assert_eq!(report.bottleneck_path, ["root", "a", "b"]);
        assert_eq!(report.max_layer, 2);
        assert_eq!(report.layer_widths.get(&1), Some(&1));
    }

    #[test]
    fn a_wide_fanout_keeps_the_lexicographically_smallest_arm() {
        let plan = plan(vec![
            root(),
            node("m", Some("root"), 1, NodeKind::LeafUnit, &[]),
            node("a", Some("root"), 1, NodeKind::LeafUnit, &[]),
            node("z", Some("root"), 1, NodeKind::LeafUnit, &[]),
        ]);
        let report = analyze_critical_path(&plan).expect("fanout");
        assert_eq!(report.critical_path_len, 2);
        assert_eq!(report.bottleneck_path, ["root", "a"]);
        assert_eq!(report.max_layer, 1);
        assert_eq!(report.layer_widths.get(&1), Some(&3));
    }

    #[test]
    fn a_depends_on_edge_beats_the_deeper_layer() {
        let plan = plan(vec![
            root(),
            node("b", Some("root"), 1, NodeKind::LeafUnit, &[]),
            node("a", Some("root"), 1, NodeKind::LeafUnit, &[]),
            node("deep", Some("a"), 2, NodeKind::LeafUnit, &[]),
            node(
                "join",
                Some("root"),
                1,
                NodeKind::Integrator,
                &["b", "deep"],
            ),
        ]);
        let report = analyze_critical_path(&plan).expect("diamond");
        assert_eq!(report.max_layer, 2);
        assert_eq!(report.critical_path_len, 4);
        assert_eq!(report.bottleneck_path, ["root", "a", "deep", "join"]);
        assert!(report.critical_path_len > usize::try_from(report.max_layer).unwrap_or(0) + 1);
    }

    #[test]
    fn a_cycle_is_refused_before_any_path_is_reported() {
        let looped = plan(vec![
            root(),
            node("b", Some("root"), 1, NodeKind::LeafUnit, &["a"]),
            node("a", Some("root"), 1, NodeKind::LeafUnit, &["b"]),
        ]);
        let error = analyze_critical_path(&looped).expect_err("cycle");
        assert!(matches!(error, DagError::CycleDetected { node_id } if node_id == "a"));
    }
}
