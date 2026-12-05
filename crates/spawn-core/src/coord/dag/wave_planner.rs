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

#[cfg(test)]
mod tests {
    use super::plan_waves;
    use crate::coord::dag::types::{
        DagBudget, DagError, DagLeaseKind, DagLeaseSpec, DagPlan, NodeKind, NodeSpec,
    };
    use crate::coord::lease::LeaseMode;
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
            schema_version: super::DAG_SCHEMA_VERSION.to_owned(),
            plan_id: "plan-1".to_owned(),
            root_base: commit(),
            budget: budget(),
            nodes,
        }
    }

    fn wave_ids(plan: &DagPlan) -> Vec<Vec<String>> {
        plan_waves(plan)
            .expect("plan")
            .waves
            .into_iter()
            .map(|wave| wave.nodes)
            .collect()
    }

    #[test]
    fn four_layers_follow_the_longest_chain() {
        let plan = plan(vec![
            root(),
            node(
                "core",
                Some("root"),
                1,
                NodeKind::DomainCore,
                &[],
                "crates/core",
                LeaseMode::Exclusive,
            ),
            node(
                "leaf",
                Some("core"),
                2,
                NodeKind::LeafUnit,
                &[],
                "crates/leaf",
                LeaseMode::Exclusive,
            ),
            node(
                "gate",
                Some("leaf"),
                3,
                NodeKind::GateCheck,
                &[],
                "crates/gate",
                LeaseMode::Exclusive,
            ),
        ]);
        let schedule = plan_waves(&plan).expect("chain");
        assert_eq!(schedule.critical_path_len, 4);
        assert_eq!(schedule.wave_count, 4);
        assert_eq!(schedule.node_count, 4);
        assert_eq!(schedule.max_wave_width, 1);
        assert_eq!(schedule.schema_version, super::DAG_SCHEMA_VERSION);
        assert_eq!(
            schedule
                .waves
                .iter()
                .map(|wave| wave.nodes[0].as_str())
                .collect::<Vec<_>>(),
            ["root", "core", "leaf", "gate"]
        );
    }

    #[test]
    fn exclusive_siblings_take_separate_waves() {
        let plan = plan(vec![
            root(),
            node(
                "b",
                Some("root"),
                1,
                NodeKind::LeafUnit,
                &[],
                "crates/shared",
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
        ]);
        let waves = wave_ids(&plan);
        assert_eq!(waves.len(), 3);
        assert_eq!(waves[0], ["root"]);
        assert_eq!(waves[1], ["a"]);
        assert_eq!(waves[2], ["b"]);
    }

    #[test]
    fn shared_siblings_share_one_wave() {
        let plan = plan(vec![
            root(),
            node(
                "b",
                Some("root"),
                1,
                NodeKind::LeafUnit,
                &[],
                "crates/shared",
                LeaseMode::Shared,
            ),
            node(
                "a",
                Some("root"),
                1,
                NodeKind::LeafUnit,
                &[],
                "crates/shared",
                LeaseMode::Shared,
            ),
        ]);
        let schedule = plan_waves(&plan).expect("shared");
        assert_eq!(schedule.wave_count, 2);
        assert_eq!(schedule.max_wave_width, 2);
        assert_eq!(schedule.critical_path_len, 2);
        assert_eq!(schedule.waves[1].nodes, ["a", "b"]);
    }

    #[test]
    fn a_cycle_is_rejected() {
        let looped = plan(vec![
            root(),
            node(
                "b",
                Some("root"),
                1,
                NodeKind::LeafUnit,
                &["a"],
                "crates/b",
                LeaseMode::Exclusive,
            ),
            node(
                "a",
                Some("root"),
                1,
                NodeKind::LeafUnit,
                &["b"],
                "crates/a",
                LeaseMode::Exclusive,
            ),
        ]);
        let error = plan_waves(&looped).expect_err("cycle");
        assert!(matches!(
            error,
            DagError::CycleDetected { node_id } if node_id == "a"
        ));
    }
}
