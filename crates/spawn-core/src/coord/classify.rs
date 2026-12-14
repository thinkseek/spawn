//! Drift classification: what one move of main means for one open task, as

use std::collections::{BTreeMap, BTreeSet};

use super::digest::Sha256;
use super::drift::{DriftAction, Replan};
use super::lease::{FileLockLease, LeaseMode};
use super::path::RepoPath;
use super::text::NonEmpty;

/// What a move of main asks of the task, or `None` when it misses the task.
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

fn strongest_lease(leases: &BTreeSet<FileLockLease>, path: &RepoPath) -> Option<LeaseMode> {
    leases
        .iter()
        .filter(|lease| lease.path.covers(path) || lease.path.root().is_within(path))
        .map(|lease| lease.mode)
        .min()
}

fn nests_with_any(paths: &BTreeSet<RepoPath>, path: &RepoPath) -> bool {
    paths.iter().any(|other| other.nests_with(path))
}
