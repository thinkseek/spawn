//! What a task's checkpoint means for its leases: the paths it changed

use std::collections::{BTreeMap, BTreeSet};

use super::lease::{FileLockLease, LeaseMode, LeasePath, leases_conflict};
use super::path::RepoPath;

/// What one checkpoint does to its task's leases ([`extension`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Extension {
    /// The uncovered paths no other task holds exclusively: each becomes a
    pub extend: BTreeSet<RepoPath>,
    /// The uncovered paths another open task holds exclusively, by that
    pub blocked: BTreeMap<i64, BTreeSet<RepoPath>>,
}

impl Extension {
    /// The leases of the task's next revision: `leases` with a shared file
    pub fn extended(&self, leases: &BTreeSet<FileLockLease>) -> Option<BTreeSet<FileLockLease>> {
        if self.extend.is_empty() {
            return None;
        }
        let mut next = leases.clone();
        next.extend(self.extend.iter().map(|path| shared_file(path.clone())));
        Some(next)
    }
}

fn shared_file(path: RepoPath) -> FileLockLease {
    FileLockLease {
        path: LeasePath::File(path),
        mode: LeaseMode::Shared,
    }
}

/// What a checkpoint whose `touched` paths a task holding `leases` changed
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
