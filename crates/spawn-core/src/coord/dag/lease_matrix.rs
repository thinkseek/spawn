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

#[cfg(test)]
mod tests {
    use super::super::super::lease::LeaseMode;
    use super::super::super::path::RepoPath;
    use super::super::types::{DagError, DagLeaseKind, DagLeaseSpec, NodeKind, NodeSpec};
    use super::{
        compile_node_leases, exclusive_lease_covers_path, find_wave_lease_conflict,
        nodes_leases_conflict,
    };
    use crate::id::CommitId;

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

    fn lease(path: &str, kind: DagLeaseKind, mode: LeaseMode) -> DagLeaseSpec {
        DagLeaseSpec {
            path: path.to_owned(),
            kind,
            mode,
        }
    }

    fn file(path: &str, mode: LeaseMode) -> DagLeaseSpec {
        lease(path, DagLeaseKind::File, mode)
    }

    fn dir(path: &str, mode: LeaseMode) -> DagLeaseSpec {
        lease(path, DagLeaseKind::Dir, mode)
    }

    #[test]
    fn exact_file_conflict_and_shared_shared_do_not() {
        let exclusive = node("left", vec![file("a/b.rs", LeaseMode::Exclusive)]);
        let other = node("right", vec![file("a/b.rs", LeaseMode::Shared)]);
        assert!(nodes_leases_conflict(&exclusive, &other).expect("pair"));

        let shared_left = node("left", vec![file("a/b.rs", LeaseMode::Shared)]);
        let shared_right = node("right", vec![file("a/b.rs", LeaseMode::Shared)]);
        assert!(!nodes_leases_conflict(&shared_left, &shared_right).expect("shared"));
    }

    #[test]
    fn directory_covers_a_file_inside_it_but_not_a_string_prefix() {
        let directory = node("dir", vec![dir("a/b", LeaseMode::Exclusive)]);
        let inside = node("file", vec![file("a/b/c.rs", LeaseMode::Shared)]);
        assert!(nodes_leases_conflict(&directory, &inside).expect("contained"));

        let prefix = node("prefix", vec![file("a/bc", LeaseMode::Exclusive)]);
        assert!(
            !nodes_leases_conflict(&directory, &prefix).expect("prefix"),
            "a/bc is not under a/b"
        );
    }

    #[test]
    fn wave_reports_the_first_colliding_pair_in_slice_order() {
        let quiet = node("a", vec![file("x.rs", LeaseMode::Exclusive)]);
        let left = node("b", vec![dir("src", LeaseMode::Shared)]);
        let right = node("c", vec![file("src/lib.rs", LeaseMode::Exclusive)]);
        let later = node("d", vec![file("src/lib.rs", LeaseMode::Exclusive)]);
        let nodes = [&quiet, &left, &right, &later];
        let conflict = find_wave_lease_conflict(&nodes).expect("wave");
        assert_eq!(conflict, Some(("b".to_owned(), "c".to_owned())));
    }

    #[test]
    fn exclusive_coverage_ignores_a_shared_lease_on_the_same_path() {
        let holder = node(
            "holder",
            vec![
                dir("src", LeaseMode::Shared),
                file("src/lib.rs", LeaseMode::Exclusive),
            ],
        );
        let covered = RepoPath::new("src/lib.rs").expect("path");
        assert!(exclusive_lease_covers_path(&holder, &covered).expect("cover"));
        let sibling = RepoPath::new("src/main.rs").expect("path");
        assert!(!exclusive_lease_covers_path(&holder, &sibling).expect("miss"));
        assert_eq!(compile_node_leases(&holder).expect("leases").len(), 2);
    }

    #[test]
    fn a_parent_segment_refuses_the_lease() {
        let bad = node("bad", vec![file("a/../b.rs", LeaseMode::Exclusive)]);
        assert!(matches!(
            compile_node_leases(&bad),
            Err(DagError::InvalidInput {
                what: "lease path",
                ..
            })
        ));
        let wave = find_wave_lease_conflict(&[&bad]);
        assert!(matches!(wave, Err(DagError::InvalidInput { .. })));
    }
}
