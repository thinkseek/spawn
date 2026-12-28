//! Shared constants and lease containment rules for task fission.

use super::lease::{FileLockLease, LeaseMode, LeasePath};

/// Maximum number of parent-to-child rounds below a root resident.
pub const MAX_FISSION_DEPTH: u8 = 2;
/// Maximum number of children in one split proposal.
pub const MAX_CHILDREN_PER_SPLIT: usize = 4;
/// Exact commit-message line that records an unresolved remote merge.
pub const CONFLICT_TRAILER: &str = "Spawn-Remote-Merge: conflicted";

/// Whether `child` is fully contained by `parent` and its mode is no stronger.
pub fn lease_subset_of(child: &FileLockLease, parent: &FileLockLease) -> bool {
    let path_covered = parent.path.covers(child.path.root())
        && !matches!(
            (&parent.path, &child.path),
            (LeasePath::File(_), LeasePath::Dir(_))
        );
    let mode_covered = child.mode == LeaseMode::Shared || parent.mode == LeaseMode::Exclusive;
    path_covered && mode_covered
}
