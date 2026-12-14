//! Pure lease algebra over a wave of DAG nodes.
//!
//! Compiles each node's [`DagLeaseSpec`] into a [`FileLockLease`] and asks the
//! lease module whether any pair collides. Nothing here reads a filesystem, a
//! clock, or the environment: a bad path is [`DagError::InvalidInput`] from
//! the spec's own conversion.

use super::super::lease::{FileLockLease, LeaseMode, leases_conflict};
use super::super::path::RepoPath;
use super::types::{DagError, NodeSpec};

/// Every lease of `node` as a file lock, in plan order.
///
/// A path that is not a [`RepoPath`] (empty, absolute, or a `..` component)
/// is [`DagError::InvalidInput`] and stops the conversion.
pub fn compile_node_leases(node: &NodeSpec) -> Result<Vec<FileLockLease>, DagError> {
    node.leases
        .iter()
        .map(super::types::DagLeaseSpec::to_file_lock_lease)
        .collect()
}

/// Whether any lease of `left` collides with any lease of `right`.
///
/// Collision is [`leases_conflict`]: the paths overlap and at least one side
/// is exclusive. Two shared leases never collide, even on the same path.
pub fn nodes_leases_conflict(left: &NodeSpec, right: &NodeSpec) -> Result<bool, DagError> {
    let left_leases = compile_node_leases(left)?;
    let right_leases = compile_node_leases(right)?;
    Ok(pair_conflicts(&left_leases, &right_leases))
}

/// First pair of nodes in `nodes` whose leases collide, as `(left_id, right_id)`.
///
/// Pairs are `(i, j)` with `i < j`, so the earlier node in the slice is the
/// left id. Each node's leases are compiled once; an invalid path refuses the
/// whole wave before any later pair is considered.
pub fn find_wave_lease_conflict(nodes: &[&NodeSpec]) -> Result<Option<(String, String)>, DagError> {
    let compiled = compile_wave(nodes)?;
    Ok(first_colliding_pair(&compiled))
}

/// Whether `node` holds an exclusive lease that covers `path`.
///
/// A shared lease on the same path does not count: coverage here is the
/// exclusive claim a wave must not share.
pub fn exclusive_lease_covers_path(node: &NodeSpec, path: &RepoPath) -> Result<bool, DagError> {
    Ok(compile_node_leases(node)?
        .iter()
        .any(|lease| lease.mode == LeaseMode::Exclusive && lease.path.covers(path)))
}

/// Leases of every node, in slice order. One invalid path refuses the wave.
fn compile_wave<'a>(
    nodes: &[&'a NodeSpec],
) -> Result<Vec<(&'a str, Vec<FileLockLease>)>, DagError> {
    nodes
        .iter()
        .map(|node| Ok((node.id.as_str(), compile_node_leases(node)?)))
        .collect()
}

/// Whether any lease of `left` collides with any lease of `right`.
fn pair_conflicts(left: &[FileLockLease], right: &[FileLockLease]) -> bool {
    left.iter().any(|left_lease| {
        right
            .iter()
            .any(|right_lease| leases_conflict(left_lease, right_lease))
    })
}

/// Earliest `(i, j)` with `i < j` whose compiled leases collide.
fn first_colliding_pair(compiled: &[(&str, Vec<FileLockLease>)]) -> Option<(String, String)> {
    compiled
        .iter()
        .enumerate()
        .find_map(|(index, (left_id, left))| {
            compiled[index + 1..]
                .iter()
                .find(|(_, right)| pair_conflicts(left, right))
                .map(|(right_id, _)| ((*left_id).to_owned(), (*right_id).to_owned()))
        })
}
