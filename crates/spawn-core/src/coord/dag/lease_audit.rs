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
