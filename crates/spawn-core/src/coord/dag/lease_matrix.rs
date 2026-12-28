//! Pure lease algebra over a wave of DAG nodes.

use super::super::lease::{FileLockLease, leases_conflict};
use super::types::{DagError, NodeSpec};

/// Every lease of `node` as a file lock, in plan order.
pub fn compile_node_leases(node: &NodeSpec) -> Result<Vec<FileLockLease>, DagError> {
    node.leases
        .iter()
        .map(super::types::DagLeaseSpec::to_file_lock_lease)
        .collect()
}

/// Whether any lease of `left` collides with any lease of `right`.
pub fn nodes_leases_conflict(left: &NodeSpec, right: &NodeSpec) -> Result<bool, DagError> {
    let left_leases = compile_node_leases(left)?;
    let right_leases = compile_node_leases(right)?;
    Ok(pair_conflicts(&left_leases, &right_leases))
}

/// First pair of nodes in `nodes` whose leases collide, as `(left_id, right_id)`.
pub fn find_wave_lease_conflict(nodes: &[&NodeSpec]) -> Result<Option<(String, String)>, DagError> {
    let compiled = compile_wave(nodes)?;
    Ok(first_colliding_pair(&compiled))
}

fn compile_wave<'a>(
    nodes: &[&'a NodeSpec],
) -> Result<Vec<(&'a str, Vec<FileLockLease>)>, DagError> {
    nodes
        .iter()
        .map(|node| Ok((node.id.as_str(), compile_node_leases(node)?)))
        .collect()
}

pub(super) fn pair_conflicts(left: &[FileLockLease], right: &[FileLockLease]) -> bool {
    left.iter().any(|left_lease| {
        right
            .iter()
            .any(|right_lease| leases_conflict(left_lease, right_lease))
    })
}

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
