//! Touched-path lease guard for one DAG node.
//!
//! A caller hands this module the paths a node actually changed. Each path
//! must be a [`RepoPath`], and the node must hold an exclusive lease that
//! covers it. Nothing here reads a filesystem, a clock, or the environment.

use super::super::path::RepoPath;
use super::lease_matrix::exclusive_lease_covers_path;
use super::types::{DagError, NodeSpec};

/// Refuse unless every path in `touched_paths` is a repository path covered
/// by an exclusive lease of `node`.
///
/// A path that is not a [`RepoPath`] (empty, absolute, or a `..` component)
/// is [`DagError::InvalidInput`]. A path the node's exclusive leases do not
/// cover, including one held only as a shared lease, is
/// [`DagError::LeaseViolation`].
pub fn verify_touched_paths(node: &NodeSpec, touched_paths: &[String]) -> Result<(), DagError> {
    for raw in touched_paths {
        let path = RepoPath::new(raw).map_err(|err| DagError::InvalidInput {
            what: "touched_path",
            reason: err.to_string(),
        })?;
        if !exclusive_lease_covers_path(node, &path)? {
            return Err(DagError::LeaseViolation {
                node_id: node.id.clone(),
                path: path.as_str().to_string(),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::super::lease::LeaseMode;
    use super::super::types::{DagError, DagLeaseKind, DagLeaseSpec, NodeKind, NodeSpec};
    use super::verify_touched_paths;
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

    fn touched(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|path| (*path).to_owned()).collect()
    }

    #[test]
    fn an_exact_file_exclusive_lease_covers_only_that_file() {
        let holder = node(
            "leaf",
            vec![lease(
                "src/lib.rs",
                DagLeaseKind::File,
                LeaseMode::Exclusive,
            )],
        );
        assert!(verify_touched_paths(&holder, &touched(&["src/lib.rs"])).is_ok());
        assert!(matches!(
            verify_touched_paths(&holder, &touched(&["src/main.rs"])),
            Err(DagError::LeaseViolation { node_id, path })
                if node_id == "leaf" && path == "src/main.rs"
        ));
    }

    #[test]
    fn a_directory_exclusive_lease_covers_a_nested_file() {
        let holder = node(
            "leaf",
            vec![lease("src", DagLeaseKind::Dir, LeaseMode::Exclusive)],
        );
        assert!(verify_touched_paths(&holder, &touched(&["src/dag/leaf.rs"])).is_ok());
    }

    #[test]
    fn a_shared_lease_on_the_same_path_is_a_violation() {
        let holder = node(
            "leaf",
            vec![lease("src/lib.rs", DagLeaseKind::File, LeaseMode::Shared)],
        );
        assert!(matches!(
            verify_touched_paths(&holder, &touched(&["src/lib.rs"])),
            Err(DagError::LeaseViolation { node_id, path })
                if node_id == "leaf" && path == "src/lib.rs"
        ));
    }

    #[test]
    fn a_path_outside_the_lease_is_a_violation() {
        let holder = node(
            "leaf",
            vec![lease("src", DagLeaseKind::Dir, LeaseMode::Exclusive)],
        );
        assert!(matches!(
            verify_touched_paths(&holder, &touched(&["docs/readme.md"])),
            Err(DagError::LeaseViolation { path, .. }) if path == "docs/readme.md"
        ));
    }

    #[test]
    fn a_parent_segment_is_invalid_input() {
        let holder = node(
            "leaf",
            vec![lease("src", DagLeaseKind::Dir, LeaseMode::Exclusive)],
        );
        assert!(matches!(
            verify_touched_paths(&holder, &touched(&["src/../secret"])),
            Err(DagError::InvalidInput {
                what: "touched_path",
                ..
            })
        ));
    }
}
