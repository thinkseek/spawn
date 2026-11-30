//! What a task's checkpoint means for its leases: the paths it changed
//! outside them either extend its contract or, where another open task
//! holds them exclusively, drift that task.
//!
//! The lease set tracks real edits. At each `artifact.committed` of a
//! contracted task, every touched path no lease of its own covers is
//! uncovered. An uncovered path no other open task holds exclusively is
//! added to the task's contract as a shared file lease (a new revision,
//! `task.contracted`): shared, so it never refuses another shared holder,
//! the way the feature registry is held. An uncovered path another task
//! holds exclusively cannot be added (the contract would collide): that
//! holder is told instead, `task.drifted` with `SiblingTouched`.
//!
//! Pure: the caller reads the touched paths from D6 and the holders from
//! `coord_leases`.

use std::collections::{BTreeMap, BTreeSet};

use super::lease::{FileLockLease, LeaseMode, LeasePath, leases_conflict};
use super::path::RepoPath;

/// What one checkpoint does to its task's leases ([`extension`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Extension {
    /// The uncovered paths no other task holds exclusively: each becomes a
    /// shared file lease of the task's next revision.
    pub extend: BTreeSet<RepoPath>,
    /// The uncovered paths another open task holds exclusively, by that
    /// task: each such holder drifts (`SiblingTouched`).
    pub blocked: BTreeMap<i64, BTreeSet<RepoPath>>,
}

impl Extension {
    /// The leases of the task's next revision: `leases` with a shared file
    /// lease for each path of [`Self::extend`]; none when nothing extends.
    pub fn extended(&self, leases: &BTreeSet<FileLockLease>) -> Option<BTreeSet<FileLockLease>> {
        if self.extend.is_empty() {
            return None;
        }
        let mut next = leases.clone();
        next.extend(self.extend.iter().map(|path| shared_file(path.clone())));
        Some(next)
    }
}

/// A shared lease of the file `path`.
fn shared_file(path: RepoPath) -> FileLockLease {
    FileLockLease {
        path: LeasePath::File(path),
        mode: LeaseMode::Shared,
    }
}

/// What a checkpoint whose `touched` paths a task holding `leases` changed
/// does, given the leases other open tasks on its source hold (`holders`,
/// by task). A touched path is uncovered when no lease of `leases` covers
/// it; it is blocked by each holder whose lease collides with a shared
/// lease of it ([`leases_conflict`]: an exclusive lease overlapping it),
/// and extends the task otherwise.
pub fn extension(
    touched: &BTreeSet<RepoPath>,
    leases: &BTreeSet<FileLockLease>,
    holders: &[(i64, FileLockLease)],
) -> Extension {
    let mut out = Extension::default();
    for path in touched {
        if leases.iter().any(|lease| lease.path.covers(path)) {
            continue;
        }
        let wanted = shared_file(path.clone());
        let mut blocked = false;
        for (holder, lease) in holders {
            if leases_conflict(&wanted, lease) {
                blocked = true;
                out.blocked.entry(*holder).or_default().insert(path.clone());
            }
        }
        if !blocked {
            out.extend.insert(path.clone());
        }
    }
    out
}
