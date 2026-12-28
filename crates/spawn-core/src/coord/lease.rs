//! Leases: the paths a task may change, and when two tasks' leases collide.

use serde::{Deserialize, Serialize};

use super::path::RepoPath;

/// A leased path.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeasePath {
    /// One file, and only it.
    File(RepoPath),
    /// A directory: its own path (a file there would replace it) and every
    Dir(RepoPath),
}

/// How a lease is held. `Exclusive` sorts first, so the strongest mode of
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseMode {
    /// No other task may hold an overlapping lease.
    Exclusive,
    /// Other shared holders may overlap it; none may hold it exclusively.
    Shared,
}

/// One lease of a task contract: a path and how it is held.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileLockLease {
    /// The leased path.
    pub path: LeasePath,
    /// How it is held.
    pub mode: LeaseMode,
}

impl LeasePath {
    /// The path the lease is rooted at.
    pub fn root(&self) -> &RepoPath {
        match self {
            Self::File(path) | Self::Dir(path) => path,
        }
    }

    /// Whether `path` falls under this lease: the file itself, or the
    pub fn covers(&self, path: &RepoPath) -> bool {
        match self {
            Self::File(file) => file == path,
            Self::Dir(dir) => path.is_within(dir),
        }
    }

    /// Whether some path falls under both leases. Symmetric; it holds
    pub fn overlaps(&self, other: &Self) -> bool {
        self.covers(other.root()) || other.covers(self.root())
    }
}

/// Whether two leases collide: they overlap and at least one of them is
pub fn leases_conflict(a: &FileLockLease, b: &FileLockLease) -> bool {
    a.path.overlaps(&b.path) && (a.mode == LeaseMode::Exclusive || b.mode == LeaseMode::Exclusive)
}

/// Whether any lease in `left` conflicts with any lease in `right`.
pub fn leases_overlap(left: &[FileLockLease], right: &[FileLockLease]) -> bool {
    left.iter()
        .any(|l| right.iter().any(|r| leases_conflict(l, r)))
}
