//! Drift classification: what one move of main means for one open task, as
//! a pure function of path sets the caller has already read from D6.
//!
//! The caller (the integrator inside the landing hold) supplies:
//! - `delta_main`: the paths the move changed, `changed_paths(tree(from),
//!   tree(to))`;
//! - `leases`: the task contract's leases;
//! - `touched`: the paths the task changed since its effective base;
//! - `cited`: each fact whose evidence is a file, by digest, with that file;
//! - `conflicts`: the paths a write-free three-way probe of (effective base,
//!   main after the move, task head) reports conflicting, `predict_conflicts`
//!   in `spawn-host`; a path missing from it merges cleanly. Only a path the
//!   task touched can conflict (an untouched one has head = base), so the
//!   probe's whole answer can be passed: paths outside the overlap are
//!   ignored.
//!
//! A path of `delta_main` overlaps the task when a lease holds it or it
//! nests with ([`RepoPath::nests_with`]) a path the task touched, and it
//! conflicts when it nests with a conflict the probe reported or an
//! exclusive lease holds it. A lease holds the paths it covers
//! ([`LeasePath::covers`](super::LeasePath::covers)) and every strict
//! ancestor of its root, where a change displaces the root; never a path
//! below a file lease's root.
//!
//! Touched paths and conflicts are matched by nesting, not equality: every
//! input is a leaf path of a Merkle diff or a merge, and leaves of
//! different trees nest exactly where one side has a file and the other a
//! directory. Main adding the file `p` while the task adds `p/x` changes
//! `p` on one side and `p/x` on the other, and the merge reports the
//! collision at `p`: compared exactly, none of the three would meet. Cited
//! files are compared exactly (a change above one lists the file itself),
//! and are not reported when paths overlap: the rebase or the new revision
//! hands the worker a new bundle anyway.

use std::collections::{BTreeMap, BTreeSet};

use super::digest::Sha256;
use super::drift::{DriftAction, Replan};
use super::lease::{FileLockLease, LeaseMode};
use super::path::RepoPath;
use super::text::NonEmpty;

/// What a move of main asks of the task, or `None` when it misses the task:
/// - no overlap, and no cited file changed: `None`;
/// - no overlap, but cited files changed: `RefreshFacts` for their facts;
/// - every overlapping path probed clean and none is held exclusively:
///   `Rebase`;
/// - otherwise `Replan`, naming the conflicting or exclusively held paths.
pub fn classify(
    delta_main: &BTreeSet<RepoPath>,
    leases: &BTreeSet<FileLockLease>,
    touched: &BTreeSet<RepoPath>,
    cited: &BTreeMap<Sha256, RepoPath>,
    conflicts: &BTreeSet<RepoPath>,
) -> Option<DriftAction> {
    let mut overlap = BTreeSet::new();
    let mut replan = BTreeSet::new();
    for path in delta_main {
        let mode = strongest_lease(leases, path);
        if mode.is_none() && !nests_with_any(touched, path) {
            continue;
        }
        if mode == Some(LeaseMode::Exclusive) || nests_with_any(conflicts, path) {
            replan.insert(path.clone());
        }
        overlap.insert(path.clone());
    }
    if let Ok(paths) = NonEmpty::new(overlap) {
        return Some(match NonEmpty::new(replan) {
            Ok(conflicts) => DriftAction::Replan(
                Replan::new(paths, conflicts).expect("each replanned path is an overlapping one"),
            ),
            Err(_) => DriftAction::Rebase { paths },
        });
    }
    let stale: BTreeSet<Sha256> = cited
        .iter()
        .filter(|(_, path)| delta_main.contains(*path))
        .map(|(fact, _)| *fact)
        .collect();
    NonEmpty::new(stale)
        .ok()
        .map(|stale| DriftAction::RefreshFacts { stale })
}

/// The strongest mode among the leases holding `path` (`Exclusive` sorts
/// first), or `None` when there is none: every lease covering `path`, and
/// every lease rooted below it, since a change at an ancestor displaces the
/// root (main putting a file at `p` takes the place of a leased `p/x`). A
/// change below a file lease's root is not held: with the directory `p`
/// on both sides, an edit of `p/x` leaves `File(p)` alone.
fn strongest_lease(leases: &BTreeSet<FileLockLease>, path: &RepoPath) -> Option<LeaseMode> {
    leases
        .iter()
        .filter(|lease| lease.path.covers(path) || lease.path.root().is_within(path))
        .map(|lease| lease.mode)
        .min()
}

/// Whether some path of `paths` nests with `path`.
fn nests_with_any(paths: &BTreeSet<RepoPath>, path: &RepoPath) -> bool {
    paths.iter().any(|other| other.nests_with(path))
}
