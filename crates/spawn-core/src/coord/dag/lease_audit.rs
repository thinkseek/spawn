//! Lease coverage of one DAG plan.
//!
//! Compiles every node's leases and counts exclusive against shared holders,
//! then records each pair of nodes whose leases collide. Nothing here reads a
//! filesystem, a clock, or the environment: a bad path is
//! [`DagError::InvalidInput`] from the spec's own conversion.

use serde::{Deserialize, Serialize};

use super::super::lease::{FileLockLease, LeaseMode};
use super::lease_matrix::{compile_node_leases, nodes_leases_conflict};
use super::types::{DagError, DagPlan};

/// How a plan's leases are held, and which nodes collide over them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseAuditReport {
    /// Leases across every node, exclusive and shared together.
    pub total_leases: usize,
    /// Leases held exclusively.
    pub exclusive_leases: usize,
    /// Leases held shared.
    pub shared_leases: usize,
    /// Node pairs whose leases collide, `(left, right)` with `left <= right`.
    pub conflicting_pairs: Vec<(String, String)>,
}

/// Count the plan's leases and list every pair of nodes that collide.
///
/// A path that is not a repository path refuses the audit with
/// [`DagError::InvalidInput`] before any pair is recorded. Pairs are ordered
/// so the lexicographically earlier node id is `left`, then sorted and deduped.
pub fn audit_leases(plan: &DagPlan) -> Result<LeaseAuditReport, DagError> {
    let compiled = compile_plan(plan)?;
    Ok(LeaseAuditReport {
        total_leases: count_leases(&compiled),
        exclusive_leases: count_mode(&compiled, LeaseMode::Exclusive),
        shared_leases: count_mode(&compiled, LeaseMode::Shared),
        conflicting_pairs: conflicting_pairs(plan)?,
    })
}

/// Every node's compiled leases, in plan order. One bad path refuses the plan.
fn compile_plan(plan: &DagPlan) -> Result<Vec<Vec<FileLockLease>>, DagError> {
    plan.nodes.iter().map(compile_node_leases).collect()
}

/// Leases across every compiled node.
fn count_leases(compiled: &[Vec<FileLockLease>]) -> usize {
    compiled.iter().map(Vec::len).sum()
}

/// Leases held in `mode` across every compiled node.
fn count_mode(compiled: &[Vec<FileLockLease>], mode: LeaseMode) -> usize {
    compiled
        .iter()
        .flat_map(|leases| leases.iter())
        .filter(|lease| lease.mode == mode)
        .count()
}

/// Every colliding pair, ordered, sorted, and deduped.
fn conflicting_pairs(plan: &DagPlan) -> Result<Vec<(String, String)>, DagError> {
    let mut pairs = Vec::new();
    for (index, left) in plan.nodes.iter().enumerate() {
        for right in &plan.nodes[index + 1..] {
            if nodes_leases_conflict(left, right)? {
                pairs.push(ordered_pair(&left.id, &right.id));
            }
        }
    }
    pairs.sort();
    pairs.dedup();
    Ok(pairs)
}

/// `(left, right)` with `left <= right`, so a pair does not depend on plan order.
fn ordered_pair(left: &str, right: &str) -> (String, String) {
    if left <= right {
        (left.to_owned(), right.to_owned())
    } else {
        (right.to_owned(), left.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::lease::LeaseMode;
    use super::super::types::{
        DagBudget, DagError, DagLeaseKind, DagLeaseSpec, DagPlan, NodeKind, NodeSpec,
    };
    use super::audit_leases;
    use crate::id::CommitId;

    fn budget() -> DagBudget {
        DagBudget {
            max_depth: 7,
            max_fanout: 64,
            max_nodes: 256,
            max_rework: 8,
        }
    }

    fn plan(nodes: Vec<NodeSpec>) -> DagPlan {
        DagPlan {
            schema_version: "spawn-dag-v1".to_owned(),
            plan_id: "plan".to_owned(),
            root_base: CommitId::new("abc").expect("commit"),
            budget: budget(),
            nodes,
        }
    }

    fn node(id: &str, leases: Vec<DagLeaseSpec>) -> NodeSpec {
        NodeSpec {
            id: id.to_owned(),
            parent: None,
            layer: 1,
            kind: NodeKind::LeafUnit,
            depends_on: Vec::new(),
            leases,
            base_commit: CommitId::new("abc").expect("commit"),
        }
    }

    fn file(path: &str, mode: LeaseMode) -> DagLeaseSpec {
        DagLeaseSpec {
            path: path.to_owned(),
            kind: DagLeaseKind::File,
            mode,
        }
    }

    #[test]
    fn disjoint_leases_count_without_a_conflict() {
        let report = audit_leases(&plan(vec![
            node("left", vec![file("a.rs", LeaseMode::Exclusive)]),
            node("right", vec![file("b.rs", LeaseMode::Shared)]),
        ]))
        .expect("audit");
        assert_eq!(report.total_leases, 2);
        assert_eq!(report.exclusive_leases, 1);
        assert_eq!(report.shared_leases, 1);
        assert!(report.conflicting_pairs.is_empty());
    }

    #[test]
    fn an_exclusive_overlap_is_one_ordered_pair() {
        let report = audit_leases(&plan(vec![
            node("right", vec![file("a.rs", LeaseMode::Exclusive)]),
            node("left", vec![file("a.rs", LeaseMode::Shared)]),
        ]))
        .expect("audit");
        assert_eq!(report.exclusive_leases, 1);
        assert_eq!(report.shared_leases, 1);
        assert_eq!(
            report.conflicting_pairs,
            vec![("left".to_owned(), "right".to_owned())]
        );
    }

    #[test]
    fn shared_holders_of_one_path_do_not_conflict() {
        let report = audit_leases(&plan(vec![
            node("a", vec![file("hot.rs", LeaseMode::Shared)]),
            node("b", vec![file("hot.rs", LeaseMode::Shared)]),
        ]))
        .expect("audit");
        assert_eq!(report.total_leases, 2);
        assert_eq!(report.exclusive_leases, 0);
        assert_eq!(report.shared_leases, 2);
        assert!(report.conflicting_pairs.is_empty());
    }

    #[test]
    fn a_parent_segment_refuses_the_audit() {
        let bad = plan(vec![node(
            "bad",
            vec![file("a/../b.rs", LeaseMode::Exclusive)],
        )]);
        assert!(matches!(
            audit_leases(&bad),
            Err(DagError::InvalidInput {
                what: "lease path",
                ..
            })
        ));
    }
}
