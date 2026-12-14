//! Deterministic wave planner for one coordination DAG.
//!
//! Packs a validated plan into waves that run together only when every node is
//! past its parent and dependencies and no two hold a conflicting lease.
//! Nothing here reads a filesystem, a clock, the environment, or a process.

use std::collections::{BTreeMap, BTreeSet};

use super::lease_matrix::nodes_leases_conflict;
use super::topology::{node_dependencies, validate_plan_topology};
use super::types::{DAG_SCHEMA_VERSION, DagError, DagPlan, NodeSpec, PlannedWave, WaveSchedule};

/// Fold `plan` into waves that may run together.
///
/// The plan must already be one rooted DAG ([`validate_plan_topology`]). A
/// node enters the earliest wave whose members do not collide with its leases
/// and whose predecessors are all done. Node ids are taken in ascending order,
/// so the same plan always yields the same schedule.
///
/// # Errors
///
/// Returns whatever [`validate_plan_topology`] or [`nodes_leases_conflict`]
/// refuses: a cycle, a broken shape, or a lease path that is not a repository
/// path.
pub fn plan_waves(plan: &DagPlan) -> Result<WaveSchedule, DagError> {
    let topo = validate_plan_topology(plan)?;
    let by_id = index_nodes(plan);
    let critical_path_len = critical_path_len(&topo, &by_id);
    let waves = pack_waves(&by_id)?;
    Ok(schedule_of(plan, critical_path_len, waves))
}

/// Nodes of `plan` keyed by id. Topology already refused a duplicate id.
fn index_nodes(plan: &DagPlan) -> BTreeMap<&str, &NodeSpec> {
    plan.nodes
        .iter()
        .map(|node| (node.id.as_str(), node))
        .collect()
}

/// Longest chain of parent and dependency edges, counted in nodes.
///
/// A plan of one root is `1`. `topo` is a topological order, so each node's
/// predecessors are already scored when it is visited.
fn critical_path_len(topo: &[String], by_id: &BTreeMap<&str, &NodeSpec>) -> usize {
    let mut distance: BTreeMap<&str, usize> = BTreeMap::new();
    for id in topo {
        let Some(node) = by_id.get(id.as_str()) else {
            continue;
        };
        let prior = node_dependencies(node)
            .iter()
            .filter_map(|dep| distance.get(dep.as_str()).copied())
            .max()
            .unwrap_or(0);
        distance.insert(id.as_str(), prior + 1);
    }
    distance.into_values().max().unwrap_or(0)
}

/// Greedy waves: ready nodes in id order, skipping a lease collision.
fn pack_waves(by_id: &BTreeMap<&str, &NodeSpec>) -> Result<Vec<PlannedWave>, DagError> {
    let mut remaining: BTreeMap<&str, &NodeSpec> = by_id.clone();
    let mut completed: BTreeSet<&str> = BTreeSet::new();
    let mut waves = Vec::new();
    let mut wave = 0u32;
    while !remaining.is_empty() {
        let placed = fill_wave(&remaining, &completed)?;
        debug_assert!(
            !placed.is_empty(),
            "an acyclic plan always has a ready node"
        );
        for id in &placed {
            remaining.remove(*id);
            completed.insert(*id);
        }
        waves.push(PlannedWave {
            wave,
            nodes: placed.into_iter().map(str::to_owned).collect(),
        });
        wave += 1;
    }
    Ok(waves)
}

/// Ids that may run now, in ascending id order, with no lease collision.
///
/// Each id borrows that node's own `id`, which outlives the wave. Borrowing
/// the temporary `Vec<String>` would die when the wave takes ownership of it.
fn fill_wave<'a>(
    remaining: &BTreeMap<&str, &'a NodeSpec>,
    completed: &BTreeSet<&str>,
) -> Result<Vec<&'a str>, DagError> {
    let mut placed: Vec<&NodeSpec> = Vec::new();
    for candidate in remaining.values() {
        if !is_ready(candidate, completed) || collides(candidate, &placed)? {
            continue;
        }
        placed.push(*candidate);
    }
    Ok(placed.iter().map(|node| node.id.as_str()).collect())
}

/// Whether every parent and dependency of `node` is already done.
fn is_ready(node: &NodeSpec, completed: &BTreeSet<&str>) -> bool {
    node_dependencies(node)
        .iter()
        .all(|dep| completed.contains(dep.as_str()))
}

/// Whether `candidate` collides with any node already in this wave.
fn collides(candidate: &NodeSpec, placed: &[&NodeSpec]) -> Result<bool, DagError> {
    for resident in placed {
        if nodes_leases_conflict(candidate, resident)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The schedule record for a fold that already succeeded.
fn schedule_of(plan: &DagPlan, critical_path_len: usize, waves: Vec<PlannedWave>) -> WaveSchedule {
    let max_wave_width = waves.iter().map(|wave| wave.nodes.len()).max().unwrap_or(0);
    WaveSchedule {
        schema_version: DAG_SCHEMA_VERSION.to_string(),
        plan_id: plan.plan_id.clone(),
        node_count: plan.nodes.len(),
        wave_count: waves.len(),
        max_wave_width,
        critical_path_len,
        waves,
    }
}
