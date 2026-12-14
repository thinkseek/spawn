//! Lease coverage of one DAG plan.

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
pub fn audit_leases(plan: &DagPlan) -> Result<LeaseAuditReport, DagError> {
    let compiled = compile_plan(plan)?;
    Ok(LeaseAuditReport {
        total_leases: count_leases(&compiled),
        exclusive_leases: count_mode(&compiled, LeaseMode::Exclusive),
        shared_leases: count_mode(&compiled, LeaseMode::Shared),
        conflicting_pairs: conflicting_pairs(plan)?,
    })
}

fn compile_plan(plan: &DagPlan) -> Result<Vec<Vec<FileLockLease>>, DagError> {
    plan.nodes.iter().map(compile_node_leases).collect()
}

fn count_leases(compiled: &[Vec<FileLockLease>]) -> usize {
    compiled.iter().map(Vec::len).sum()
}

fn count_mode(compiled: &[Vec<FileLockLease>], mode: LeaseMode) -> usize {
    compiled
        .iter()
        .flat_map(|leases| leases.iter())
        .filter(|lease| lease.mode == mode)
        .count()
}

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

fn ordered_pair(left: &str, right: &str) -> (String, String) {
    if left <= right {
        (left.to_owned(), right.to_owned())
    } else {
        (right.to_owned(), left.to_owned())
    }
}
