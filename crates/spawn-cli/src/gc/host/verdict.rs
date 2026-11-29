//! What the host sweep decides, as a closed algebra: what a candidate is
//! ([`GcKind`]), where it was found ([`Site`]), the one decision it gets
//! ([`GcDecision`]), and the closed set of reasons a candidate stays
//! ([`SkipReason`]). Every candidate kept names exactly one reason.

use std::fs;
use std::path::PathBuf;

use serde::Serialize;

/// What a candidate is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::gc) enum GcKind {
    /// A `target`/`target-*` cargo build directory (it holds a
    /// `CACHEDIR.TAG`) at the top of a checkout under the worktree root.
    StaleWorktreeTarget,
    /// A disposable PostgreSQL test cluster, or its socket directory, named
    /// `*-pg*` at the top of a tmp root.
    OrphanPostgresCluster,
    /// A Spawn scratch directory (`spawn-*`, `.spawn-*`) at the top of a
    /// tmp root.
    ExpiredScratchDir,
    /// A Spawn runner's log (`spawn-*.log`, `.spawn-*.log`) at the top of
    /// a tmp root.
    StaleRunnerLog,
    /// A Spawn scratch directory at the top of the RAM root (a tmpfs).
    ExpiredRamScratch,
}

impl GcKind {
    /// What reclaiming a candidate of this kind frees.
    pub(super) fn tier(self) -> Tier {
        match self {
            Self::ExpiredRamScratch => Tier::L0,
            Self::StaleWorktreeTarget
            | Self::OrphanPostgresCluster
            | Self::ExpiredScratchDir
            | Self::StaleRunnerLog => Tier::L1,
        }
    }
}

/// What reclaiming frees, in the order the sweep reclaims: memory first, as
/// it runs out before disk does, and a run cut short (a unit's timeout) has
/// then freed it already.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Tier {
    /// RAM: tmpfs scratch under the RAM root.
    L0,
    /// Disk: everything else.
    L1,
}

/// Why a candidate stays: the closed set, fail-closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::gc) enum SkipReason {
    /// The build directory of a main checkout (its `.git` a directory): the
    /// owner's working copy, never swept.
    ProtectedMainCheckout,
    /// Something in it changed within its TTL.
    WithinTtl,
    /// A cargo build holds its build lock, or (Linux) a cargo-family
    /// process uses a path in it or works in its checkout.
    ActiveCargoProcess,
    /// A `postmaster.pid` or socket lock in it names a process that runs,
    /// or cannot be read.
    LivePostgresPostmaster,
    /// A live process holds it: a pid file or owner record names one, a
    /// lock file in it is held, or (Linux) a process works in it, holds a
    /// file in it open or maps one, holds a lock on one (`/proc/locks`:
    /// POSIX, OFD or flock), or a socket in it is bound; or (Linux) `/proc`
    /// cannot show all of that.
    ActivePidLock,
    /// Not where it was found any more; on, in or around a protected path
    /// (D6's stores, a configured Spawn directory); or a mount point,
    /// holding one, or holding another filesystem.
    OutsideAllowedRoot,
    /// Owned by another user, or something in it is: never this sweep's to
    /// remove.
    NotOwned,
    /// A transcript (`*.jsonl`) is in it: transcripts are never removed.
    HoldsTranscript,
    /// A directory in it could not be opened or read, or an entry in it
    /// stated: what it holds (a transcript, a D6 store, a lock, a recent
    /// change, another filesystem) cannot be told.
    Unreadable,
    /// A symlink: never followed, never removed.
    SymlinkRefused,
    /// Nothing keeps it, but this is a dry run.
    DryRun,
}

/// What the sweep did with one candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::gc) enum GcDecision {
    /// Removed (`--apply`): the bytes freed, its size less what was left
    /// when the removal stopped part way.
    Reclaim { bytes: u64 },
    /// Kept, and why.
    Skip(SkipReason),
}

/// One candidate as reported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::gc) struct GcItem {
    pub(in crate::gc) kind: GcKind,
    pub(in crate::gc) path: String,
    /// The apparent bytes of its regular files when judged: 0 when it was
    /// refused before it was walked.
    pub(in crate::gc) bytes: u64,
    pub(in crate::gc) decision: GcDecision,
}

/// Where a candidate was found, which decides its TTL and what may keep
/// it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Site {
    /// In a linked worktree (`.git` a file): its checkout's cargo-family
    /// processes keep it.
    Worktree { checkout: PathBuf },
    /// In a main checkout (`.git` a directory): never swept.
    MainCheckout,
    /// At the top of a tmp root.
    Tmp,
    /// At the top of the RAM root.
    Ram,
}

/// One entry a sweep found, before it is judged.
#[derive(Debug)]
pub(super) struct Candidate {
    pub(super) kind: GcKind,
    pub(super) site: Site,
    /// The canonical directory it was found in: still its parent when it
    /// is judged, and again when it is removed.
    pub(super) parent: PathBuf,
    /// `parent`'s device and inode when it was listed.
    pub(super) parent_id: (u64, u64),
    /// `parent` joined with its name, never resolved again.
    pub(super) path: PathBuf,
    /// Its own metadata when found (no symlink followed): its type, owner
    /// and identity.
    pub(super) meta: fs::Metadata,
}
