//! Longest directed path through a validated coordination plan.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::topology::{index_nodes, node_dependencies, validate_plan_topology};
use super::types::{DagError, DagPlan, NodeSpec};

/// Longest directed path of a plan, counted in nodes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CriticalPathReport {
    /// Nodes on [`Self::bottleneck_path`], counting the root and the sink.
    pub critical_path_len: usize,
    /// Node ids of one longest path, root first and the terminal sink last.
    pub bottleneck_path: Vec<String>,
}

struct Reach {
    /// Nodes on the chosen path from the root through this node.
    length: usize,
    /// Predecessor on that path. Absent only for the root.
    via: Option<String>,
}

fn reach_of(order: &[String], by_id: &BTreeMap<&str, &NodeSpec>) -> BTreeMap<String, Reach> {
    let mut reach: BTreeMap<String, Reach> = BTreeMap::new();
    for id in order {
        let mut best: Option<Reach> = None;
        for predecessor in node_dependencies(by_id[id.as_str()]) {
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
            id.clone(),
            best.unwrap_or(Reach {
                length: 1,
                via: None,
            }),
        );
    }
    reach
}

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

fn bottleneck(sink: &str, reach: &BTreeMap<String, Reach>) -> Vec<String> {
    let Some(end) = reach.get(sink) else {
        return Vec::new();
    };
    let mut path = path_ids(end, reach);
    path.push(sink.to_owned());
    path
}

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

/// Longest directed path of `plan`, in node count, after its topology checks.
pub fn analyze_critical_path(plan: &DagPlan) -> Result<CriticalPathReport, DagError> {
    let topo = validate_plan_topology(plan)?;
    let by_id = index_nodes(plan);
    let reach = reach_of(&topo, &by_id);
    let sink = terminal_sink(&reach).ok_or_else(|| DagError::InvalidTopology {
        reason: "plan has no nodes".to_owned(),
    })?;
    let bottleneck_path = bottleneck(&sink, &reach);
    Ok(CriticalPathReport {
        critical_path_len: bottleneck_path.len(),
        bottleneck_path,
    })
}
