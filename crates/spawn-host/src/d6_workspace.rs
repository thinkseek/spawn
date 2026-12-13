//! D6 Phase 4 Step 5 (`#113` Comment #5 & `#95`):
//! Pure-Rust [`D6Workspace`] adapter implementing [`spawn_core::port::WorkspaceStore`]
//! over `CasMerkleStore`, `d6_layer0`, `merkle_merge`, and a generic `L: RefLedger`.
//!
//! Safety invariants:
//! - Strictly `0` forbidden OS/FFI code (`forbid` lint enforced at workspace level).
//! - Strictly `0` database driver imports (depends only on [`RefLedger`]).
//! - Strictly **ZERO `git` subprocess invocations** (`Command` is never imported or called).
//! - Warm Layer 0 baselines under `<root>/.d6/layers/<tree_hex>` never hard-link against
//!   `<cas>/objects`, and mounted writable workspaces are isolated via `clone_or_copy`.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

type ScannedWithMeta = (ScannedEntry, Option<fs::Metadata>);
type FilteredScanWithMeta = (Vec<ScannedWithMeta>, Vec<(TreePath, u64)>);
type BranchAndMain = (Option<LedgerSnapshot>, Option<LedgerSnapshot>);
type FlatTreeMap = Arc<BTreeMap<Vec<u8>, TreeEntry>>;
type ScannedTreeWithBytes = (Digest, Vec<(TreePath, u64)>, Option<Digest>, u64);
type FilteredScanWithBytes = (Vec<ScannedWithMeta>, Vec<(TreePath, u64)>, u64);
type StatCacheKey = (String, PathBuf);

#[cfg(test)]
use spawn_cas::Snapshot;
use spawn_cas::{
    Algo, CommitActor, CommitIntent, CommitObject, CommitOrigin, CommitV2, Digest, ExtraGcRoots,
    GitOid, JournalEntry, TreeEntry, TreeEntryKind, TreeMutation, WorkBoundary, WorkChange,
    empty_tree_digest, is_valid_entry_name, sha256_of, sha256_reader,
};
use spawn_core::event::Fork;
use spawn_core::id::{BranchName, CommitId, WorkspaceId};
use spawn_core::port::{
    BaseMerge, Branch, Commit, ForkFrom, Hold, MERGE_WAITS, MOUNT_CANCELLED, SetAside,
    WORKSPACE_STALE, WorkspaceError, WorkspaceStore,
};

use crate::agent_files::{AgentFileError, read_regular, rename_within, replace_with};
#[cfg(test)]
use crate::cas_merkle::format_commit_body;
use crate::cas_merkle::{
    BUILD_OUTPUT as D6_BUILD_OUTPUT, CasMerkleStore, D6RefKind, D6StoreError, LedgerRef,
    LedgerSnapshot, PublishCommitV2Request, PublishRequest, PublishedSnapshot, RefLedger,
    RefsJournalLock, ScannedEntry, ScannedKind, SnapshotRecord, TrackedSetPolicy,
    VerifiedCasObjects,
};
use crate::d6_layer0::{
    ExistingDestPolicy, Layer0MaterializeReport, Layer0Options, materialize_layer0,
};
use crate::merkle_merge::{
    ConflictKind, GitAttributes, MergeBaseError, MergeCommitV2Spec, build_merge_commit_v2,
    find_single_merge_base, merge_snapshots,
};
use crate::reflink::clone_or_copy;
use crate::root::{canonical_root, legacy_workspace};
use crate::tree_path::{TreePath, nul_fields};
use crate::workspace_rules::{
    CONFLICT_MARKER_SIZE, ENGINE_RUNTIME_FILES, LARGE_FILE_TRAILER, MAIN_COPIES,
    OVERSIZED_RECORD_LIMIT, Oversized, SET_ASIDE_FILES, SET_ASIDE_WAITS, encode_oversized,
    has_conflict_block_sized, is_plain_name, lock_file, names_files_outside_git, oversized_digest,
    oversized_file, oversized_notice_message, parse_oversized, set_aside_kept_message,
    worker_head_ref,
};

const BASE_BRANCH: &str = "main";
const D6_META_DIR: &str = ".d6";
const LAYERS_SUBDIR: &str = "layers";
const LOCKS_SUBDIR: &str = "locks";
const MOUNT_SUBDIR: &str = "mount";
const NEAREST_POINTER_FILE: &str = ".nearest";
const PENDING_TAG: &str = "pending-merge";
/// The first field of a fast-forward marker ([`FastForward`]).
const FAST_FORWARD_TAG: &str = "fast-forward-v2";
/// How the name of a file `write_entry_from_cas` writes before renaming it
/// into place starts, its run and a count after it ([`write_temp_path`]):
/// short and fixed, never the target's own name, so a name at the
/// filesystem's limit still has room.
const WRITE_TEMP_PREFIX: &str = ".spawn-d6-tmp-";

/// A fast-forward of a mounted branch under way
/// ([`D6Workspace::fast_forward_branch`]), recorded before the workspace
/// changes: the head and its tree it was written over, the target and its
/// tree, the run its temporary files are named after ([`write_temp_path`]),
/// and what earlier fast-forwards over the same head that a crash cut short
/// may have left in the workspace: the trees they were bringing it to and
/// their runs.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FastForward {
    from_head: Digest,
    from_tree: Digest,
    target_head: Digest,
    target_tree: Digest,
    run_id: String,
    prior_trees: Vec<Digest>,
    prior_run_ids: Vec<String>,
}

impl FastForward {
    /// The marker of a fast-forward of `head` to `target` written by run
    /// `run_id`, taking over what `resumed` (an earlier one over the same
    /// head a crash cut short) may have left: its target and earlier trees,
    /// and its runs, so a second crash before this one ends leaves them
    /// still accounted for.
    fn over(
        head: &LedgerSnapshot,
        target: &LedgerSnapshot,
        run_id: String,
        resumed: Option<&Self>,
    ) -> Self {
        let mut prior_trees: Vec<Digest> = Vec::new();
        let mut prior_run_ids: Vec<String> = Vec::new();
        if let Some(resumed) = resumed {
            // Oldest first: the earlier ones, then the one cut short last.
            let trees = resumed.prior_trees.iter().chain([&resumed.target_tree]);
            for tree in trees {
                if *tree != head.tree && *tree != target.tree && !prior_trees.contains(tree) {
                    prior_trees.push(tree.clone());
                }
            }
            let runs = resumed.prior_run_ids.iter().chain([&resumed.run_id]);
            for run in runs {
                if *run != run_id && !prior_run_ids.contains(run) {
                    prior_run_ids.push(run.clone());
                }
            }
        }
        Self {
            from_head: head.id.clone(),
            from_tree: head.tree.clone(),
            target_head: target.id.clone(),
            target_tree: target.tree.clone(),
            run_id,
            prior_trees,
            prior_run_ids,
        }
    }

    /// The trees the fast-forwards it records were bringing the workspace
    /// to: its target's, then the earlier ones'.
    fn targets(&self) -> impl Iterator<Item = &Digest> {
        std::iter::once(&self.target_tree).chain(&self.prior_trees)
    }

    /// Every tree whose entries the workspace may hold: the head's, then
    /// [`Self::targets`].
    fn trees(&self) -> impl Iterator<Item = &Digest> {
        std::iter::once(&self.from_tree).chain(self.targets())
    }

    /// The runs whose temporary files it may have left.
    fn runs(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.run_id.as_str()).chain(self.prior_run_ids.iter().map(String::as_str))
    }
}
const COPIES_TAG: &str = "main-copies";
const CONFLICT_READ_LIMIT: u64 = 64 << 20;
const VERIFIED_CLEAN_CAP: usize = 64;

/// Minimum host RAM reserved before admitting D6 L1 `tmpfs` workspaces (`64 GiB`, capped at half of host RAM).
const DEFAULT_L1_MIN_HOST_RESERVE_BYTES: u64 = 64 * 1024 * 1024 * 1024;
/// Default percentage of total host RAM reserved before admitting D6 L1 `tmpfs` workspaces (`15%`).
const DEFAULT_L1_HOST_RESERVE_PCT: u8 = 15;
/// Default L1 usage pressure threshold (%) that triggers flush and disk reclamation (`80%`).
const DEFAULT_L1_FLUSH_THRESHOLD_PCT: u8 = 80;
/// Default interval (ms) after which dirty/idle L1 workspaces trigger CAS+PG flush (`60s`).
const DEFAULT_L1_FLUSH_INTERVAL_MS: i64 = 60_000;

static D6_STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Sample of host memory & `tmpfs` free capacity used by [`L1TmpfsPolicy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostMemorySample {
    /// Total physical host memory in bytes (`MemTotal`).
    pub total_bytes: u64,
    /// Available host memory in bytes (`MemAvailable`).
    pub available_bytes: u64,
    /// Free bytes available on `tmpfs_root`'s filesystem (`statvfs`), if known.
    pub tmpfs_available_bytes: Option<u64>,
}

/// Bounded L1 `tmpfs` upperdir admission, pressure flush, and automatic disk-fallback policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct L1TmpfsPolicy {
    /// Root directory mounted on `tmpfs` where admitted active workspaces live (`<tmpfs_root>/<branch>`).
    pub tmpfs_root: PathBuf,
    /// Hard global L1 RAM budget across all admitted branches (in MiB).
    pub tmpfs_budget_mb: u64,
    /// Optional per-workspace byte quota (defaults to [`Self::budget_bytes`]).
    pub per_workspace_quota_bytes: Option<u64>,
    /// Percentage (`1..=100`, default `80`) at which L1 workspace triggers CAS+PG flush and disk demotion.
    pub flush_threshold_pct: u8,
    /// Periodic interval (ms, default `60_000`) after which mounted L1 workspaces flush dirty state to CAS+PG.
    pub flush_interval_ms: i64,
    /// Absolute host RAM reserve floor in bytes (default `64 GiB`); capped at half of total host RAM.
    pub min_host_reserve_bytes: u64,
    /// Percentage of total host RAM reserved (`default 15%`); effective floor is `max(min(min, total / 2), total * pct / 100)`.
    pub host_reserve_pct: u8,
}

impl L1TmpfsPolicy {
    /// Create an L1 policy backed by `tmpfs_root` with a `tmpfs_budget_mb` global cap and default thresholds
    /// (`80%` flush threshold, `60s` flush interval, `max(min(64 GiB, total / 2), 15% total RAM)` host reserve).
    pub fn new(tmpfs_root: impl AsRef<Path>, tmpfs_budget_mb: u64) -> Self {
        Self {
            tmpfs_root: canonical_root(tmpfs_root.as_ref()),
            tmpfs_budget_mb,
            per_workspace_quota_bytes: None,
            flush_threshold_pct: DEFAULT_L1_FLUSH_THRESHOLD_PCT,
            flush_interval_ms: DEFAULT_L1_FLUSH_INTERVAL_MS,
            min_host_reserve_bytes: DEFAULT_L1_MIN_HOST_RESERVE_BYTES,
            host_reserve_pct: DEFAULT_L1_HOST_RESERVE_PCT,
        }
    }

    /// Cap each admitted workspace at `bytes` (clamped by global `budget_bytes()`).
    #[must_use]
    pub const fn with_per_workspace_quota_bytes(mut self, bytes: u64) -> Self {
        self.per_workspace_quota_bytes = Some(bytes);
        self
    }

    /// Override the usage-pressure flush percentage (`1..=100`).
    #[must_use]
    pub fn with_flush_threshold_pct(mut self, pct: u8) -> Self {
        self.flush_threshold_pct = pct.clamp(1, 100);
        self
    }

    /// Override the periodic flush interval in milliseconds.
    #[must_use]
    pub const fn with_flush_interval_ms(mut self, interval_ms: i64) -> Self {
        self.flush_interval_ms = interval_ms;
        self
    }

    /// Override host memory reservation floor parameters (`max(min(min_bytes, total / 2), total * pct / 100)`).
    #[must_use]
    pub fn with_host_reserve(mut self, min_bytes: u64, pct: u8) -> Self {
        self.min_host_reserve_bytes = min_bytes;
        self.host_reserve_pct = pct.min(100);
        self
    }

    /// Total L1 budget in bytes (`tmpfs_budget_mb * 1 MiB`).
    pub const fn budget_bytes(&self) -> u64 {
        self.tmpfs_budget_mb.saturating_mul(1024 * 1024)
    }

    /// Effective per-workspace quota in bytes.
    pub fn workspace_quota_bytes(&self) -> u64 {
        self.per_workspace_quota_bytes
            .map_or_else(|| self.budget_bytes(), |q| q.min(self.budget_bytes()))
    }

    /// Effective host RAM reserve floor
    /// `max(min(min_host_reserve_bytes, total_ram_bytes / 2), total_ram_bytes * host_reserve_pct / 100)`.
    ///
    /// The absolute minimum is capped at half of host RAM so that hosts with `<= 2 * min` RAM
    /// (e.g. an 18 GiB VM or a 16 GiB container) get a reserve below `MemTotal` instead of a floor
    /// that rejects every L1 admission; large hosts keep `64 GiB` or `15%`, whichever is larger.
    pub fn host_reserve_bytes(&self, total_ram_bytes: u64) -> u64 {
        let pct_bytes = u64::try_from(
            u128::from(total_ram_bytes).saturating_mul(u128::from(self.host_reserve_pct)) / 100,
        )
        .unwrap_or(u64::MAX);
        let capped_min = self.min_host_reserve_bytes.min(total_ram_bytes / 2);
        capped_min.max(pct_bytes)
    }
}

/// Reason an L1 `tmpfs` mount automatically fell back to the persistent disk directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum L1FallbackReason {
    /// Policy budget is 0 or host memory could not be probed safely.
    Disabled,
    /// Host available memory minus request would fall below `max(64 GiB, 15% total RAM)`.
    HostMemoryBelowReserve {
        /// Observed host `MemAvailable` in bytes.
        available_bytes: u64,
        /// Required host reserve floor in bytes.
        reserve_floor_bytes: u64,
        /// Estimated workspace requirement in bytes.
        requested_bytes: u64,
    },
    /// Global or per-workspace L1 `tmpfs` byte budget would be exceeded.
    BudgetExceeded {
        /// Bytes already reserved across active L1 workspaces.
        used_bytes: u64,
        /// Bytes requested for this workspace.
        requested_bytes: u64,
        /// Applicable budget/quota limit in bytes.
        budget_bytes: u64,
    },
    /// Underlying `tmpfs` filesystem reported insufficient free space.
    TmpfsFreeSpaceInsufficient {
        /// Free bytes reported by `statvfs`.
        available_bytes: u64,
        /// Bytes requested for this workspace.
        requested_bytes: u64,
    },
    /// Runtime IO failure while staging onto `tmpfs` (e.g. `ENOSPC`); demoted transparently to disk.
    TmpfsUnavailable {
        /// Underlying error diagnostic.
        detail: String,
    },
}

/// Result recorded for each workspace mount when [`L1TmpfsPolicy`] is active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum L1Admission {
    /// Mounted onto bounded `tmpfs` under `workspace_dir`.
    AdmittedTmpfs {
        /// Mounted `tmpfs` directory (`<tmpfs_root>/<branch>`).
        workspace_dir: PathBuf,
        /// Assigned workspace quota in bytes.
        quota_bytes: u64,
        /// Initial baseline tree estimate in bytes.
        estimated_bytes: u64,
    },
    /// Automatically fell back to on-disk workspace directory `workspace_dir`.
    FallbackDisk {
        /// Mounted on-disk directory (`<root>/<branch>`).
        workspace_dir: PathBuf,
        /// Deterministic fallback cause.
        reason: L1FallbackReason,
    },
}

/// Reason an L1 workspace requires flush into CAS Merkle + [`RefLedger`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum L1FlushReason {
    /// Workspace `used_bytes / quota_bytes` reached `flush_threshold_pct` (default `80%`).
    UsageThreshold {
        /// Measured L1 directory bytes.
        used_bytes: u64,
        /// Assigned L1 workspace quota in bytes.
        quota_bytes: u64,
        /// Integer percentage used.
        usage_pct: u8,
        /// Configured trigger percentage.
        threshold_pct: u8,
    },
    /// Elapsed wall-clock time since `last_flush_ms` reached `flush_interval_ms` (default `60s`).
    IntervalElapsed {
        /// Elapsed milliseconds since last flush.
        elapsed_ms: i64,
        /// Configured interval in milliseconds.
        interval_ms: i64,
    },
}

/// Per-branch L1 `tmpfs` byte & flush accounting state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct L1WorkspaceAccounting {
    /// Mounted branch name.
    pub branch: String,
    /// Path on `tmpfs` (`<tmpfs_root>/<branch>`).
    pub workspace_dir: PathBuf,
    /// Per-workspace quota in bytes.
    pub quota_bytes: u64,
    /// Bytes reserved/present right after mount or most recent clean flush.
    pub baseline_bytes: u64,
    /// Latest measured/tracked L1 byte usage.
    pub used_bytes: u64,
    /// Excess dirty bytes accumulated above `baseline_bytes`.
    pub dirty_bytes: u64,
    /// Timestamp (ms) of mount or last flush.
    pub last_flush_ms: i64,
    /// Cumulative L1 flushes completed on this mount.
    pub flush_count: u64,
}

impl L1WorkspaceAccounting {
    /// Integer usage percentage relative to `quota_bytes` (`0..=100`).
    pub fn usage_pct(&self) -> u8 {
        if self.quota_bytes == 0 {
            return 100;
        }
        let pct = (u128::from(self.used_bytes).saturating_mul(100)) / u128::from(self.quota_bytes);
        u8::try_from(pct.min(100)).unwrap_or(100)
    }

    /// Evaluate whether pressure threshold (`>= flush_threshold_pct`) or interval (`>= flush_interval_ms`)
    /// requires flushing dirty state to CAS + `RefLedger`.
    pub fn needs_flush(&self, now_ms: i64, policy: &L1TmpfsPolicy) -> Option<L1FlushReason> {
        let threshold_pct = policy.flush_threshold_pct.clamp(1, 100);
        if self.quota_bytes > 0
            && u128::from(self.used_bytes).saturating_mul(100)
                >= u128::from(self.quota_bytes).saturating_mul(u128::from(threshold_pct))
        {
            return Some(L1FlushReason::UsageThreshold {
                used_bytes: self.used_bytes,
                quota_bytes: self.quota_bytes,
                usage_pct: self.usage_pct(),
                threshold_pct,
            });
        }
        let elapsed_ms = now_ms.saturating_sub(self.last_flush_ms);
        if policy.flush_interval_ms > 0 && elapsed_ms >= policy.flush_interval_ms {
            return Some(L1FlushReason::IntervalElapsed {
                elapsed_ms,
                interval_ms: policy.flush_interval_ms,
            });
        }
        None
    }
}

/// Result returned by [`D6Workspace::flush_l1_workspace`] / [`D6Workspace::flush_l1_if_needed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct L1FlushOutcome {
    /// CAS Merkle + [`RefLedger`] commit created (or `Commit::Unchanged` if already clean).
    pub commit: Commit,
    /// Trigger reason that initiated the flush.
    pub reason: L1FlushReason,
    /// Bytes freed from L1 `tmpfs` (`> 0` when workspace was demoted to disk on pressure).
    pub reclaimed_bytes: u64,
    /// New on-disk [`WorkspaceId`] when `UsageThreshold` demoted the workspace off `tmpfs`.
    pub demoted_to_disk: Option<WorkspaceId>,
}

#[derive(Default)]
struct L1RuntimeState {
    admissions: HashMap<String, L1Admission>,
    active: HashMap<String, L1WorkspaceAccounting>,
}

impl L1RuntimeState {
    fn total_reserved_bytes(&self) -> u64 {
        self.active.values().fold(0_u64, |acc, a| {
            acc.saturating_add(a.used_bytes.max(a.baseline_bytes))
        })
    }
}

#[derive(Clone)]
struct CachedStatEntry {
    dev: u64,
    ino: u64,
    size: u64,
    kind: TreeEntryKind,
    mtime: (i64, i64),
    ctime: (i64, i64),
    blob_id: [u8; 32],
    fence: (i64, i64),
}

type L1MemoryProbe = Arc<dyn Fn(&Path) -> Option<HostMemorySample> + Send + Sync>;

/// Pure-Rust CAS + transactional [`RefLedger`] workspace backend (`#113` Phase 4 Step 5).
///
/// Implements [`WorkspaceStore`] with zero `git` subprocess calls, warm incremental
/// Layer 0 caching under `<root>/.d6/layers/<tree_hex>`, per-branch `flock` locking,
/// fail-closed `TrackedSetPolicy` scanning, pure-Rust three-way Merkle merges, and
/// `sync_store()` -> `RefLedger` -> `refs.journal` crash-safe publishing.
pub struct D6Workspace<L: RefLedger> {
    project: String,
    root: PathBuf,
    store: Arc<CasMerkleStore>,
    ledger: Arc<L>,
    max_file_bytes: u64,
    author_name: String,
    author_email: String,
    extra_exclude_files: Vec<PathBuf>,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    last_layer0: Mutex<Option<Layer0MaterializeReport>>,
    l1_policy: Option<L1TmpfsPolicy>,
    l1_memory_probe: L1MemoryProbe,
    l1_state: Mutex<L1RuntimeState>,
    stat_cache: Mutex<HashMap<StatCacheKey, HashMap<Vec<u8>, CachedStatEntry>>>,
    verified_clean: Mutex<VecDeque<(Digest, Option<Digest>)>>,
}

impl<T: RefLedger + ?Sized> RefLedger for Arc<T> {
    fn record_snapshot(
        &self,
        id: &Digest,
        git_oid: &GitOid,
        tree: &Digest,
        parents: &[Digest],
        project: &str,
        created_at_ms: i64,
    ) -> Result<Digest, D6StoreError> {
        (**self).record_snapshot(id, git_oid, tree, parents, project, created_at_ms)
    }

    // The inner ledger's batched write, never the trait's per-commit
    // default: the live workspace reaches PostgreSQL through this `Arc`.
    fn record_snapshots(&self, rows: &[SnapshotRecord]) -> Result<Vec<Digest>, D6StoreError> {
        (**self).record_snapshots(rows)
    }

    fn get_snapshot(&self, id: &Digest) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        (**self).get_snapshot(id)
    }

    fn get_snapshot_by_oid(
        &self,
        git_oid: &GitOid,
    ) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        (**self).get_snapshot_by_oid(git_oid)
    }

    // The inner ledger's batched lookup, never the trait's per-commit
    // default: the live workspace reaches PostgreSQL through this `Arc`.
    fn recorded_snapshots(
        &self,
        git_oids: &[GitOid],
    ) -> Result<HashMap<GitOid, LedgerSnapshot>, D6StoreError> {
        (**self).recorded_snapshots(git_oids)
    }

    // Forward the batch graph reads so a PostgreSQL override is not shadowed
    // by the trait's per-id default through this `Arc`.
    fn snapshots_by_ids(
        &self,
        ids: &[Digest],
    ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        (**self).snapshots_by_ids(ids)
    }

    fn snapshot_reaches(&self, roots: &[Digest], target: &Digest) -> Result<bool, D6StoreError> {
        (**self).snapshot_reaches(roots, target)
    }

    fn reachable_snapshots(&self, roots: &[Digest]) -> Result<HashSet<Digest>, D6StoreError> {
        (**self).reachable_snapshots(roots)
    }

    fn reachable_snapshot_rows(
        &self,
        roots: &[Digest],
    ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        (**self).reachable_snapshot_rows(roots)
    }

    fn cas_ref(
        &self,
        project: &str,
        name: &str,
        kind: D6RefKind,
        expected: Option<&Digest>,
        new_snapshot: &Digest,
        reason: &str,
    ) -> Result<u64, D6StoreError> {
        (**self).cas_ref(project, name, kind, expected, new_snapshot, reason)
    }

    fn land_main_ref(
        &self,
        project: &str,
        name: &str,
        expected_base: Option<&Digest>,
        new_snapshot: &Digest,
        task_id: Option<i64>,
        reason: &str,
    ) -> Result<u64, D6StoreError> {
        (**self).land_main_ref(project, name, expected_base, new_snapshot, task_id, reason)
    }

    fn list_refs(&self, project: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError> {
        (**self).list_refs(project)
    }

    fn list_projects(&self) -> Result<Vec<String>, D6StoreError> {
        (**self).list_projects()
    }

    fn list_extra_gc_roots(&self) -> Result<Vec<Digest>, D6StoreError> {
        (**self).list_extra_gc_roots()
    }

    fn list_extra_gc_roots_typed(&self) -> Result<ExtraGcRoots, D6StoreError> {
        (**self).list_extra_gc_roots_typed()
    }

    fn retire_project_refs(&self, project: &str, reason: &str) -> Result<usize, D6StoreError> {
        (**self).retire_project_refs(project, reason)
    }
}

impl<L: RefLedger> std::fmt::Debug for D6Workspace<L> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("D6Workspace")
            .field("project", &self.project)
            .field("root", &self.root)
            .field("author_name", &self.author_name)
            .field("author_email", &self.author_email)
            .field("l1_enabled", &self.l1_policy.is_some())
            .finish_non_exhaustive()
    }
}

struct BranchRefUpdate<'a> {
    ref_name: &'a str,
    expected: Option<&'a Digest>,
    journal_old: Option<&'a Digest>,
    new_snapshot: &'a Digest,
    git_oid: GitOid,
    at_ms: i64,
    reason: &'a str,
}

enum PublishEnvelope<'a> {
    DefaultV2 {
        actor: CommitActor,
        message: String,
    },
    ExplicitV2 {
        actor: &'a CommitActor,
        intent: &'a CommitIntent,
    },
    CompatBody(&'a [u8]),
}

struct BranchEnvelopeSpec<'a> {
    branch: &'a str,
    expected_ref: Option<&'a Digest>,
    tree: &'a Digest,
    parents: &'a [Digest],
    envelope: &'a PublishEnvelope<'a>,
    created_at_ms: i64,
    reason: &'a str,
    is_merge: bool,
}

fn resolve_ledger_worker_pin(
    branch_snap: Option<&LedgerSnapshot>,
    existing_worker_snap: Option<&LedgerSnapshot>,
) -> Option<(Digest, GitOid, bool)> {
    branch_snap
        .or(existing_worker_snap)
        .map(|snap| (snap.id.clone(), snap.git_oid, false))
}

impl<L: RefLedger> D6Workspace<L> {
    fn ensure_cas_synced(&self, synced: &mut bool) -> Result<(), WorkspaceError> {
        if !*synced {
            self.store.cas().sync_store().map_err(map_cas_err)?;
            *synced = true;
        }
        Ok(())
    }

    fn append_ref_journal_entry(
        &self,
        entry: &JournalEntry,
        _journal_lock: &RefsJournalLock,
    ) -> Result<(), WorkspaceError> {
        self.store
            .cas()
            .append_ref_journal(entry)
            .map_err(map_cas_err)
    }

    fn cas_branch_ref_and_journal_locked(
        &self,
        update: &BranchRefUpdate<'_>,
        synced: &mut bool,
        journal_lock: &RefsJournalLock,
    ) -> Result<u64, WorkspaceError> {
        self.ensure_cas_synced(synced)?;
        let seq = self
            .ledger
            .cas_ref(
                &self.project,
                update.ref_name,
                D6RefKind::Branch,
                update.expected,
                update.new_snapshot,
                update.reason,
            )
            .map_err(map_store_err)?;
        self.append_ref_journal_entry(
            &JournalEntry {
                seq,
                project: self.project.clone(),
                name: update.ref_name.to_string(),
                kind: D6RefKind::Branch.as_str().to_string(),
                old_snapshot: update.journal_old.cloned(),
                new_snapshot: update.new_snapshot.clone(),
                git_oid: update.git_oid,
                at_ms: update.at_ms,
            },
            journal_lock,
        )?;
        Ok(seq)
    }

    /// Construct a `D6Workspace` backed by `store` and `ledger` with workspaces rooted at `root`
    /// and checkpoint file cap `max_file_bytes`.
    pub fn new(
        project: impl Into<String>,
        root: impl AsRef<Path>,
        store: Arc<CasMerkleStore>,
        ledger: Arc<L>,
        max_file_bytes: u64,
    ) -> Self {
        Self {
            project: project.into(),
            root: canonical_root(root.as_ref()),
            store,
            ledger,
            max_file_bytes,
            author_name: "spawn".to_string(),
            author_email: "spawn@localhost".to_string(),
            extra_exclude_files: Vec::new(),
            clock: Arc::new(system_now_ms),
            last_layer0: Mutex::new(None),
            l1_policy: None,
            l1_memory_probe: Arc::new(probe_host_memory),
            l1_state: Mutex::new(L1RuntimeState::default()),
            stat_cache: Mutex::new(HashMap::new()),
            verified_clean: Mutex::new(VecDeque::new()),
        }
    }

    /// Open a CAS store at `cas_root` and construct a [`D6Workspace`] with checkpoint file cap
    /// `max_file_bytes`.
    pub fn open(
        project: impl Into<String>,
        root: impl AsRef<Path>,
        cas_root: impl AsRef<Path>,
        ledger: Arc<L>,
        max_file_bytes: u64,
    ) -> Result<Self, D6StoreError> {
        let store = Arc::new(CasMerkleStore::open(cas_root.as_ref().to_path_buf())?);
        Ok(Self::new(project, root, store, ledger, max_file_bytes))
    }

    /// Override the author/committer name and email used for synthetic commit envelopes.
    #[must_use]
    pub fn with_identity(mut self, name: impl Into<String>, email: impl Into<String>) -> Self {
        self.author_name = name.into();
        self.author_email = email.into();
        self
    }

    /// Configure extra ignore files evaluated alongside `.gitignore` during checkpoint scans.
    #[must_use]
    pub fn with_extra_exclude_files(mut self, files: Vec<PathBuf>) -> Self {
        self.extra_exclude_files = files;
        self
    }

    /// Override the millisecond wall-clock function used for commit timestamps and journal entries.
    #[must_use]
    pub fn with_clock_ms(mut self, clock: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        self.clock = clock;
        self
    }

    /// Enable bounded L1 `tmpfs` upperdir admission, pressure flushing, and automatic disk fallback.
    #[must_use]
    pub fn with_l1_policy(mut self, policy: L1TmpfsPolicy) -> Self {
        self.l1_policy = Some(policy);
        self
    }

    /// Override the host RAM / `tmpfs` capacity probe (primarily for deterministic unit/integration tests).
    #[must_use]
    pub fn with_l1_memory_probe(mut self, probe: L1MemoryProbe) -> Self {
        self.l1_memory_probe = probe;
        self
    }

    /// Configured L1 `tmpfs` policy, if enabled.
    pub const fn l1_policy(&self) -> Option<&L1TmpfsPolicy> {
        self.l1_policy.as_ref()
    }

    /// Most recent L1 admission decision recorded when mounting `branch`.
    pub fn l1_admission(&self, branch: &str) -> Option<L1Admission> {
        self.l1_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .admissions
            .get(branch)
            .cloned()
    }

    /// Current L1 accounting snapshot for an active `tmpfs`-mounted `branch`, if any.
    pub fn l1_accounting(&self, branch: &str) -> Option<L1WorkspaceAccounting> {
        self.l1_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .get(branch)
            .cloned()
    }

    /// Total L1 bytes currently reserved across active `tmpfs`-mounted branches.
    pub fn l1_total_reserved_bytes(&self) -> u64 {
        self.l1_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .total_reserved_bytes()
    }

    /// Canonicalized workspace root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Configured project identifier.
    pub fn project_name(&self) -> &str {
        &self.project
    }

    /// Shared content-addressed Merkle store.
    pub const fn store(&self) -> &Arc<CasMerkleStore> {
        &self.store
    }

    /// Shared transactional snapshot/ref ledger.
    pub const fn ledger(&self) -> &Arc<L> {
        &self.ledger
    }

    /// Directory holding immutable warm Layer 0 baseline trees (`<root>/.d6/layers`).
    pub fn layers_dir(&self) -> PathBuf {
        self.root.join(D6_META_DIR).join(LAYERS_SUBDIR)
    }

    /// Warm Layer 0 cache path (`<root>/.d6/layers/<tree_hex>`) for `tree`.
    pub fn layer_path(&self, tree: &Digest) -> PathBuf {
        self.layers_dir().join(tree.hex())
    }

    /// Effective checkpoint single-file byte cap.
    pub const fn max_file_bytes(&self) -> u64 {
        self.max_file_bytes
    }

    /// Extra exclude files evaluated by workspace scans.
    pub fn extra_exclude_files(&self) -> &[PathBuf] {
        &self.extra_exclude_files
    }

    /// Most recent Layer 0 materialization report recorded during `mount` / `ensure_warm_layer`.
    pub fn last_layer0_report(&self) -> Option<Layer0MaterializeReport> {
        self.last_layer0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Whether a merge of `main` into `branch` is waiting on conflict marker resolution.
    pub fn has_pending_merge(&self, branch: &str) -> bool {
        self.pending_merge(branch).is_some()
    }

    /// Non-marker conflict `main` copies recorded for `branch`, if any.
    pub fn main_copies(&self, branch: &str) -> Option<(String, Vec<String>)> {
        self.read_main_copies(branch)
            .map(|(main, files)| (main, shown_paths(&files)))
    }

    /// Resolve `rev` (40-hex commit OID, `refs/heads/<branch>`, or `<branch>`) to its [`LedgerSnapshot`],
    /// returning `Ok(None)` solely when the commit/ref is absent from `RefLedger` (or the commit is
    /// not this project's) and propagating real ledger errors.
    pub fn try_resolve_snapshot(
        &self,
        rev: &str,
    ) -> Result<Option<LedgerSnapshot>, WorkspaceError> {
        let Some(snap) = self.try_resolve_authorized_snapshot(rev)? else {
            return Ok(None);
        };
        self.require_snapshot_object(&snap, rev)?;
        Ok(Some(snap))
    }

    /// Resolve `rev` (40-hex commit OID, `refs/heads/<branch>`, or `<branch>`)
    /// through the ledger and enforce the same project authorization as
    /// [`Self::try_resolve_snapshot`], without reading any CAS object.
    pub fn try_resolve_authorized_snapshot(
        &self,
        rev: &str,
    ) -> Result<Option<LedgerSnapshot>, WorkspaceError> {
        if let Ok(oid) = GitOid::parse_hex(rev) {
            let Some(snap) = self
                .ledger
                .get_snapshot_by_oid(&oid)
                .map_err(map_store_err)?
            else {
                return Ok(None);
            };
            // A recorded row is shared content, not a grant: only the
            // project's own refs and its own source history (the mirror's
            // commits) may name it.
            if !self.project_authorizes(&snap)? {
                return Ok(None);
            }
            return Ok(Some(snap));
        }
        if let Ok(digest) = Digest::parse(rev) {
            let Some(snap) = self.ledger.get_snapshot(&digest).map_err(map_store_err)? else {
                return Ok(None);
            };
            if !self.project_authorizes(&snap)? {
                return Ok(None);
            }
            return Ok(Some(snap));
        }
        let branch = rev.strip_prefix("refs/heads/").unwrap_or(rev);
        if let Some(snap) = self.branch_snapshot(branch)? {
            return Ok(Some(snap));
        }
        if branch != rev
            && let Some(snap) = self.branch_snapshot(rev)?
        {
            return Ok(Some(snap));
        }
        Ok(None)
    }

    /// Whether this project may name `snap` by OID or digest: a row this
    /// project recorded itself (a checkpoint, or a landing candidate named
    /// before any ref does), or one reachable (ancestor or tip) from one of
    /// its own roots. Content recorded by another project is storage, not an
    /// authorization: it is nameable only through this project's refs and
    /// source history.
    fn project_authorizes(&self, snap: &LedgerSnapshot) -> Result<bool, WorkspaceError> {
        if snap.project == self.project.as_str() {
            return Ok(true);
        }
        self.project_reaches(&snap.id)
    }

    /// Whether `target` is one of this project's ref tips or an ancestor of
    /// one, walked over ledger rows. The roots are its D6 refs and the refs
    /// of its own source mirror (the history it imported, including a source
    /// `main` that moved after the mirror's D6 main was last landed).
    fn project_reaches(&self, target: &Digest) -> Result<bool, WorkspaceError> {
        let refs = self
            .ledger
            .list_refs(Some(self.project.as_str()))
            .map_err(map_store_err)?;
        let mut roots: Vec<Digest> = refs.into_iter().map(|row| row.snapshot).collect();
        let project_tracked = !roots.is_empty()
            || self
                .ledger
                .list_projects()
                .map_err(map_store_err)?
                .iter()
                .any(|project| project == self.project.as_str());
        // Keep authorization symmetric with `run_persistent_gc_for_ledger`:
        // an entirely untracked mirror directory is not a source of roots.
        if project_tracked {
            // One batched OID lookup for every mirror ref instead of one
            // `get_snapshot_by_oid` round trip per ref (the WAN N+1 site).
            let oids: Vec<GitOid> = self.mirror_ref_oids()?.into_iter().collect();
            let recorded = self
                .ledger
                .recorded_snapshots(&oids)
                .map_err(map_store_err)?;
            roots.extend(recorded.into_values().map(|row| row.id));
        }
        // One recursive CTE (or the trait's cycle-safe BFS default) replaces
        // the per-node ledger walk.
        self.ledger
            .snapshot_reaches(&roots, target)
            .map_err(map_store_err)
    }

    /// The commits named by the project mirror's refs, enumerated by the
    /// shared mirror helper with native loose-over-packed shadowing and
    /// annotated-tag peeling. Child processes stay behind that helper; this
    /// module only resolves the returned OIDs to ledger rows.
    fn mirror_ref_oids(&self) -> Result<HashSet<GitOid>, WorkspaceError> {
        crate::cas_merkle::mirror_ref_oids(Path::new(self.project.as_str())).map_err(map_store_err)
    }

    /// Refuse to use a snapshot whose CAS envelope is absent, naming the
    /// project, the revision, the Git OID and the missing digest: a fresh
    /// root sharing a ledger can record a native checkpoint's row whose
    /// `spawn-commit-v2` object only the old root had.
    fn require_snapshot_object(
        &self,
        snap: &LedgerSnapshot,
        reference: &str,
    ) -> Result<(), WorkspaceError> {
        match self.store.cas().open_object(&snap.id) {
            Ok(_) => Ok(()),
            Err(error) if error.is_not_found() => {
                Err(self.missing_refusal(snap, reference, &snap.id))
            }
            Err(error) => Err(map_cas_err(error)),
        }
    }

    /// Refuse a snapshot this root's CAS does not hold whole: its envelope,
    /// its tree, or any subtree or blob under it (P1-2). A fork is published
    /// from, and a branch answered as existing, only when this holds: its
    /// mount reads every one of those objects, and a missing one is named
    /// now (project, reference, Git OID, missing digest), not met as ENOENT
    /// in the middle of a cold mount.
    fn require_snapshot_content(
        &self,
        snap: &LedgerSnapshot,
        reference: &str,
    ) -> Result<(), WorkspaceError> {
        match self
            .store
            .missing_object(&snap.id, &snap.tree, &mut VerifiedCasObjects::default())
            .map_err(map_store_err)?
        {
            None => Ok(()),
            Some(missing) => Err(self.missing_refusal(snap, reference, &missing)),
        }
    }

    /// The refusal of `snap` (named by `reference`) whose CAS object
    /// `missing` this root lacks.
    fn missing_refusal(
        &self,
        snap: &LedgerSnapshot,
        reference: &str,
        missing: &Digest,
    ) -> WorkspaceError {
        WorkspaceError::Unavailable(
            D6StoreError::MissingSnapshotObject {
                project: self.project.clone(),
                reference: reference.to_string(),
                git_oid: snap.git_oid.to_hex(),
                snapshot: snap.id.to_string(),
                missing: missing.to_string(),
            }
            .to_string(),
        )
    }

    /// Why the mount of `head` (named by `reference`) failed: the object of
    /// its content this CAS lacks when one is (a cold mount reads them all),
    /// and otherwise `error` itself, with the project, the reference and the
    /// Git OID it was for. A refusal keeps its code.
    fn unmountable(
        &self,
        head: &LedgerSnapshot,
        reference: &str,
        error: WorkspaceError,
    ) -> WorkspaceError {
        if let Err(missing) = self.require_snapshot_content(head, reference) {
            return missing;
        }
        match error {
            WorkspaceError::Unavailable(text) => WorkspaceError::Unavailable(format!(
                "mount {reference} of project {} (snapshot {}, Git commit {}): {text}",
                self.project, head.id, head.git_oid
            )),
            refused @ WorkspaceError::Refused { .. } => refused,
        }
    }

    /// Fast-forward `branch` to `target_rev` (a commit this root's ledger
    /// already holds, imported from the source, [`Self::resolve_snapshot`]):
    /// work collected elsewhere (AR-5C, a node's return landed on the
    /// source's `spawn/<agent>`) that the branch here lacks. Under the
    /// branch's lock: `false` when the branch does not exist or holds the
    /// target already (at it or past it); an error when it has diverged
    /// from the target (work of its own the target lacks), or when the
    /// mounted `workspace` holds changes no checkpoint took (they would be
    /// lost under the target's tree), or a conflicted merge of main waits
    /// in it. `ready` is asked before anything changes (a refusal is
    /// [`MERGE_WAITS`]); then the mounted workspace, if any, is brought to
    /// the target's tree and the branch's ref moved to it, compare-and-swap
    /// from the head read under the lock. `true` once moved.
    ///
    /// Crash-safe: before the workspace changes, a marker
    /// (`.fast-forward/<branch>`, [`FastForward`]) records the head, the
    /// target and the run its temporary files are named after, synced; it
    /// goes once the ref moved (or the head already reaches its target). A
    /// fast-forward a crash cut short (the workspace wholly or partly at
    /// the target, the ref still at the head) is taken up again when every
    /// path of the workspace is the head's or a marked target's (one an
    /// earlier attempt toward a target that has moved on since was
    /// bringing it to included); anything else in it fails closed as
    /// before.
    pub fn fast_forward_branch(
        &self,
        branch: &str,
        target_rev: &str,
        workspace: Option<&WorkspaceId>,
        ready: &dyn Fn() -> Result<(), String>,
    ) -> Result<bool, WorkspaceError> {
        let directory = match workspace {
            Some(workspace) if workspace.sandbox() != branch => {
                return Err(WorkspaceError::Unavailable(format!(
                    "workspace {workspace} is not branch {branch}'s"
                )));
            }
            Some(workspace) => Some(self.checked_path(workspace)?),
            None => None,
        };
        let _lock = self.lock_branch(branch)?;
        self.refuse_stale(branch)?;
        let marker = self.fast_forward_marker(branch)?;
        let Some(head) = self.branch_snapshot(branch)? else {
            return Ok(false);
        };
        let target = self.resolve_snapshot(target_rev)?;
        if self.is_ancestor(&target.id, &head.id)? {
            if let Some(marker) = &marker
                && self.is_ancestor(&marker.target_head, &head.id)?
            {
                self.clear_fast_forward(branch);
            }
            return Ok(false);
        }
        if !self.is_ancestor(&head.id, &target.id)? {
            return Err(WorkspaceError::Unavailable(format!(
                "{branch} has diverged from {target_rev}"
            )));
        }
        self.require_snapshot_content(&target, target_rev)?;
        ready().map_err(|why| WorkspaceError::Refused {
            code: MERGE_WAITS.to_string(),
            message: why,
        })?;
        if let Some(directory) = &directory {
            self.fast_forward_workspace(branch, directory, &head, &target, marker.as_ref())?;
        }
        let now_ms = self.commit_now_ms();
        if let Err(err) = self.commit_snapshot_cas(
            branch,
            &head.id,
            &target.id,
            &target.tree,
            &target.parents,
            &target.git_oid,
            now_ms,
            "d6:fast_forward",
        ) {
            let Some(directory) = &directory else {
                return Err(err);
            };
            let followed = self.follow_moved_branch(branch, directory, &target.tree, &err);
            // The workspace followed a head that moved past the one the
            // marker was written over: the marker has nothing left to say.
            let moved_past = self
                .branch_snapshot(branch)
                .ok()
                .flatten()
                .is_some_and(|now| {
                    now.id != head.id && matches!(self.is_ancestor(&head.id, &now.id), Ok(true))
                });
            if moved_past && !self.is_stale(branch) {
                self.clear_fast_forward(branch);
            }
            return Err(followed);
        }
        self.clear_fast_forward(branch);
        Ok(true)
    }

    /// The mounted `directory` of `branch` brought from `head` to
    /// `target`'s tree ([`Self::fast_forward_branch`]): refused while a
    /// conflicted merge of main waits in it, or while it holds changes no
    /// checkpoint took, unless they are what a fast-forward from `head` a
    /// crash cut short left (`marker`, [`Self::interrupted_fast_forward`]).
    /// The marker for this one is written, synced, once the update's
    /// checks passed and before anything on disk changes (an update they
    /// refuse leaves no marker naming its target), and the update starts
    /// from what the workspace holds, so a whole or a partial earlier
    /// update converges on the target.
    fn fast_forward_workspace(
        &self,
        branch: &str,
        directory: &Path,
        head: &LedgerSnapshot,
        target: &LedgerSnapshot,
        marker: Option<&FastForward>,
    ) -> Result<(), WorkspaceError> {
        if self.pending_merge(branch).is_some() {
            return Err(WorkspaceError::Unavailable(format!(
                "{branch}'s workspace holds a merge of main to resolve: not fast-forwarded to {}",
                target.git_oid
            )));
        }
        if !is_real_directory(directory) {
            return Err(WorkspaceError::Unavailable(format!(
                "{branch}'s workspace {} is not a directory of its own (a link, or gone): not \
                 fast-forwarded to {}",
                directory.display(),
                target.git_oid
            )));
        }
        let resumed =
            marker.filter(|marker| marker.from_head == head.id && marker.from_tree == head.tree);
        if let Some(marker) = resumed {
            self.sweep_fast_forward_temps(directory, marker)?;
            self.invalidate_stat_cache(branch, Some(directory));
            self.verify_converted_gitlinks(directory, &head.tree, marker)?;
        }
        // What the head tracks, and what an earlier attempt wrote, is read
        // as what it is, though an ignore rule matches it, it is an
        // engine's runtime file main lacks, or it is past the size bound
        // (the head or a target tracks it).
        let tracked: Vec<&Digest> = std::iter::once(&head.tree)
            .chain(resumed.into_iter().flat_map(FastForward::targets))
            .collect();
        let (work_tree, _) = self.mounted_work_tree_tracking(directory, &head.tree, &tracked)?;
        if work_tree != head.tree && !self.interrupted_fast_forward(resumed, &work_tree)? {
            return Err(WorkspaceError::Unavailable(format!(
                "{branch}'s workspace holds changes no checkpoint took: not fast-forwarded to {}",
                target.git_oid
            )));
        }
        let next = FastForward::over(head, target, write_run_id(), resumed);
        apply_two_tree_update_as(
            &self.store,
            directory,
            &work_tree,
            &target.tree,
            &next.run_id,
            || {
                self.write_fast_forward(branch, &next)?;
                self.invalidate_stat_cache(branch, Some(directory));
                Ok(())
            },
        )?;
        Ok(())
    }

    /// Refuse a fast-forward taken up again (`marker`) while a directory
    /// `head_tree` has a gitlink at, and a marked target tracks files
    /// under, holds anything no marked target tracks there
    /// ([`verify_raw_entries_tracked`]: read raw, past every ignore rule,
    /// runtime-file rule and size bound, never through a link). Only a
    /// directory that holds nothing else is read as what an earlier
    /// attempt wrote into it. The empty directories an earlier write made
    /// for files below them that it never wrote are removed first
    /// ([`prune_written_parents`]). A directory reached through a link (a
    /// later target made an ancestor one, [`real_directory_within`]) is not
    /// the workspace's, and is never read or changed.
    fn verify_converted_gitlinks(
        &self,
        directory: &Path,
        head_tree: &Digest,
        marker: &FastForward,
    ) -> Result<(), WorkspaceError> {
        let head = self.store.flatten_tree(head_tree).map_err(map_store_err)?;
        let targets = marker
            .targets()
            .map(|tree| self.store.flatten_tree(tree).map_err(map_store_err))
            .collect::<Result<Vec<_>, _>>()?;
        for (path, entry) in &head {
            if entry.kind != TreeEntryKind::Gitlink
                || !targets.iter().any(|target| has_descendant(target, path))
            {
                continue;
            }
            if let Some(full) = real_directory_within(directory, Path::new(OsStr::from_bytes(path)))
            {
                prune_written_parents(&full, path, &targets)?;
                verify_raw_entries_tracked(&full, path, &targets)?;
            }
        }
        Ok(())
    }

    /// Whether `work_tree`, a mounted workspace's tree that is not its
    /// head's, is what fast-forwards `marker` records over that head left
    /// when a crash cut them short: every path is the head's entry or a
    /// marked target's ([`FastForward::trees`]: an entry written or
    /// removed, or not yet), or is missing where one of those trees has a
    /// directory (a gitlink) and another a file or a link (the write
    /// removes the old before it makes the new). Any other change (an
    /// edit, an untracked file, a file missing between two files) is work
    /// no checkpoint took. No marker for this head: `false`.
    fn interrupted_fast_forward(
        &self,
        marker: Option<&FastForward>,
        work_tree: &Digest,
    ) -> Result<bool, WorkspaceError> {
        let Some(marker) = marker else {
            return Ok(false);
        };
        let trees = marker
            .trees()
            .map(|tree| self.store.flatten_tree(tree).map_err(map_store_err))
            .collect::<Result<Vec<_>, _>>()?;
        let work = self.store.flatten_tree(work_tree).map_err(map_store_err)?;
        let keys: BTreeSet<&Vec<u8>> = trees
            .iter()
            .flat_map(BTreeMap::keys)
            .chain(work.keys())
            .collect();
        Ok(keys.into_iter().all(|key| {
            let now = work.get(key);
            let allowed: Vec<Option<&TreeEntry>> = trees.iter().map(|tree| tree.get(key)).collect();
            allowed.contains(&now) || (now.is_none() && replaces_a_directory(&allowed))
        }))
    }

    /// Resolve `rev` (40-hex commit OID, `refs/heads/<branch>`, or `<branch>`) to its [`LedgerSnapshot`].
    pub fn resolve_snapshot(&self, rev: &str) -> Result<LedgerSnapshot, WorkspaceError> {
        self.try_resolve_snapshot(rev)?.ok_or_else(|| {
            let what = if GitOid::parse_hex(rev).is_ok() {
                "commit"
            } else {
                "ref"
            };
            WorkspaceError::Unavailable(format!("{what} {rev} missing from D6 RefLedger"))
        })
    }

    /// The files `commit` changes against `base` that hold a whole conflict
    /// marker block ([`has_conflict_block_sized`]): work that must not be
    /// judged, let alone land. The paths are shown lossily.
    pub fn conflict_markers(
        &self,
        base: &str,
        commit: &str,
    ) -> Result<Vec<String>, WorkspaceError> {
        let base_snap = self.resolve_snapshot(base)?;
        let commit_snap = self.resolve_snapshot(commit)?;
        let base_flat = self
            .store
            .flatten_tree(&base_snap.tree)
            .map_err(map_store_err)?;
        let commit_flat = self
            .store
            .flatten_tree(&commit_snap.tree)
            .map_err(map_store_err)?;
        let mut files: Vec<TreePath> = Vec::new();
        for (path, entry) in &commit_flat {
            if !matches!(entry.kind, TreeEntryKind::File | TreeEntryKind::Executable) {
                continue;
            }
            if base_flat.get(path) != Some(entry) {
                files.push(TreePath::from_bytes(path.clone()));
            }
        }
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let mut shortest = vec![CONFLICT_MARKER_SIZE; files.len()];
        for flat in [&base_flat, &commit_flat] {
            if let Some(entry) = flat.get(b".gitattributes".as_slice())
                && let Some(digest) = entry.digest()
            {
                let raw = self
                    .store
                    .cas()
                    .read_blob(&digest)
                    .map_err(|error| map_store_err(D6StoreError::from(error)))?;
                if let Ok(attrs) = GitAttributes::from_root_str(&String::from_utf8_lossy(&raw), &[])
                {
                    for (idx, path) in files.iter().enumerate() {
                        shortest[idx] = shortest[idx]
                            .min(attrs.resolve_path(path.as_bytes()).conflict_marker_size);
                    }
                }
            }
            for (idx, path) in files.iter().enumerate() {
                let bytes = path.as_bytes();
                let mut offset = 0usize;
                while let Some(pos) = bytes[offset..].iter().position(|&b| b == b'/') {
                    let dir = &bytes[..offset + pos];
                    let mut attr_path = Vec::with_capacity(dir.len() + 15);
                    attr_path.extend_from_slice(dir);
                    attr_path.extend_from_slice(b"/.gitattributes");
                    if let Some(entry) = flat.get(&attr_path)
                        && let Some(digest) = entry.digest()
                    {
                        let raw = self
                            .store
                            .cas()
                            .read_blob(&digest)
                            .map_err(|error| map_store_err(D6StoreError::from(error)))?;
                        if let Ok(attrs) =
                            GitAttributes::from_root_str(&String::from_utf8_lossy(&raw), &[])
                        {
                            let rel = &bytes[offset + pos + 1..];
                            shortest[idx] =
                                shortest[idx].min(attrs.resolve_path(rel).conflict_marker_size);
                        }
                    }
                    offset += pos + 1;
                }
            }
        }
        let mut marked = Vec::new();
        for (path, min_marker) in files.into_iter().zip(shortest) {
            let entry = &commit_flat[path.as_bytes()];
            let Some(digest) = entry.digest() else {
                continue;
            };
            let bytes = self
                .store
                .cas()
                .read_blob(&digest)
                .map_err(|error| map_store_err(D6StoreError::from(error)))?;
            if has_conflict_block_sized(&bytes, min_marker) {
                marked.push(path.shown());
            }
        }
        Ok(marked)
    }

    /// Whether `branch`'s head is the commit `rev` (one this root's ledger
    /// holds, [`Self::try_resolve_snapshot`]) or descends from it: `false`
    /// when the branch does not exist or `rev` is not this project's.
    pub fn branch_reaches(&self, branch: &str, rev: &str) -> Result<bool, WorkspaceError> {
        let Some(head) = self.branch_snapshot(branch)? else {
            return Ok(false);
        };
        let Some(commit) = self.try_resolve_snapshot(rev)? else {
            return Ok(false);
        };
        self.is_ancestor(&commit.id, &head.id)
    }

    /// Look up the current [`LedgerSnapshot`] of `branch` (any ref matching `name = branch`).
    pub fn branch_snapshot(&self, branch: &str) -> Result<Option<LedgerSnapshot>, WorkspaceError> {
        let Some(r) = self.find_ref(branch)? else {
            return Ok(None);
        };
        let snap = self
            .ledger
            .get_snapshot(&r.snapshot)
            .map_err(map_store_err)?
            .ok_or_else(|| {
                WorkspaceError::Unavailable(format!(
                    "ref {branch} points to missing snapshot {}",
                    r.snapshot
                ))
            })?;
        Ok(Some(snap))
    }

    /// Look up the current [`LedgerSnapshot`] of project `main`.
    pub fn main_snapshot(&self) -> Result<Option<LedgerSnapshot>, WorkspaceError> {
        self.branch_snapshot(BASE_BRANCH)
    }

    /// Inspect `branch`'s head snapshot as a clean merge of `main` (`"spawn: merge main ..."`
    /// with two parents), returning `(commit_git_oid_hex, changed_files)`.
    pub fn head_clean_merge(&self, branch: &str) -> Option<(String, Vec<String>)> {
        let snap = self.branch_snapshot(branch).ok().flatten()?;
        let obj = self.store.cas().get_commit_object(&snap.id).ok()?;
        let parents = obj.parents();
        if parents.len() != 2 {
            return None;
        }
        let subject = obj.message_subject()?;
        if !subject.starts_with("spawn: merge main ") {
            return None;
        }
        let parent_tree = self.snapshot_tree(&parents[0]).ok()?;
        let files = self.diff_tree_paths(&parent_tree, &snap.tree).ok()?;
        Some((snap.git_oid.to_hex(), files))
    }

    /// Whether `prior_commit` (40-hex Git OID in the D6 `RefLedger`) introduces any tree
    /// changes relative to its merge base with `main`.
    pub fn prior_has_work(&self, prior_commit: &str) -> Result<bool, WorkspaceError> {
        let Some(main_snap) = self.main_snapshot()? else {
            return Err(WorkspaceError::Unavailable(
                "project has no main snapshot in D6 ledger".to_string(),
            ));
        };
        let prior_oid = GitOid::parse_hex(prior_commit)
            .map_err(|e| WorkspaceError::Unavailable(e.to_string()))?;
        let prior_snap = self
            .ledger
            .get_snapshot_by_oid(&prior_oid)
            .map_err(map_store_err)?
            .ok_or_else(|| {
                WorkspaceError::Unavailable(format!(
                    "prior commit {prior_commit} missing from D6 ledger"
                ))
            })?;
        let base_id = find_single_merge_base(&self.store, &main_snap.id, &prior_snap.id)
            .map_err(|e| WorkspaceError::Unavailable(e.to_string()))?;
        let base_tree = self.snapshot_tree(&base_id)?;
        Ok(base_tree != prior_snap.tree)
    }

    /// Materialize or reuse an immutable warm Layer 0 cache directory `<root>/.d6/layers/<tree_hex>`.
    ///
    /// Incremental hard-link reuse via `Layer0Options::nearest` is strictly limited to an already
    /// cached non-CAS warm layer directory under `<root>/.d6/layers/`, never `<cas>/objects`.
    fn ensure_warm_layer(
        &self,
        tree: &Digest,
        preferred_nearest: Option<&Digest>,
    ) -> Result<(PathBuf, Layer0MaterializeReport), WorkspaceError> {
        let layers_root = self.layers_dir();
        fs::create_dir_all(&layers_root).map_err(|err| {
            WorkspaceError::Unavailable(format!("create {}: {err}", layers_root.display()))
        })?;
        let layer_lock_path = self.locks_dir().join(format!("layer-{}.lock", tree.hex()));
        let _layer_lock = lock_file(&layer_lock_path)?;

        let dest_dir = self.layer_path(tree);
        let nearest_choice = self.pick_nearest_layer(tree, preferred_nearest);
        let options = Layer0Options {
            nearest: nearest_choice
                .as_ref()
                .map(|(digest, path)| (digest, path.as_path())),
            if_exists: ExistingDestPolicy::ReuseIfPresent,
        };
        let report =
            materialize_layer0(&self.store, tree, &dest_dir, &options).map_err(map_store_err)?;
        if !report.reused_existing_dest {
            let _ = self.write_nearest_pointer(tree);
        }
        *self
            .last_layer0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(report.clone());
        Ok((dest_dir, report))
    }

    /// Publish a new snapshot onto project `main` (`kind = Main`) through the D6 4-step
    /// durability sequence (`sync_store` -> `spawn_ref_land_main` -> `refs.journal`).
    pub fn land_main_snapshot(
        &self,
        expected_base: Option<&Digest>,
        new_snapshot: &Digest,
        task_id: Option<i64>,
        reason: &str,
    ) -> Result<u64, WorkspaceError> {
        let commit = self
            .store
            .cas()
            .get_commit_object(new_snapshot)
            .map_err(map_cas_err)?;
        // Fast-fail stale CAS contention before `sync_store()` (`syncfs` / `sync_all`)
        // and snapshot projection work when `expected_base` is already behind `main`.
        if let Some(base) = expected_base
            && task_id.is_some()
            && let Some(existing) = self
                .ledger
                .list_refs(Some(&self.project))
                .map_err(map_store_err)?
                .into_iter()
                .find(|row| row.name == BASE_BRANCH)
            && existing.kind == D6RefKind::Main
            && &existing.snapshot != base
            && self
                .ledger
                .get_snapshot(base)
                .map_err(map_store_err)?
                .is_some()
        {
            return Err(map_store_err(D6StoreError::Ledger(format!(
                "main ref CAS mismatch on ({}, {})",
                self.project, BASE_BRANCH
            ))));
        }
        let parent_oids = self
            .store
            .resolve_parent_oids(self.ledger.as_ref(), commit.parents())
            .map_err(map_store_err)?;
        let git_oid = self
            .store
            .project_commit_object_oid(&commit, &parent_oids)
            .map_err(map_store_err)?;
        self.store.cas().sync_store().map_err(map_cas_err)?;
        let mut canonical = new_snapshot.clone();
        let at_ms = if let Some(existing) = self
            .ledger
            .get_snapshot(new_snapshot)
            .map_err(map_store_err)?
        {
            existing.created_at_ms
        } else {
            let ts = commit
                .created_at_ms()
                .filter(|&ms| ms > 0)
                .unwrap_or_else(|| self.now_ms());
            canonical = self
                .ledger
                .record_snapshot(
                    new_snapshot,
                    &git_oid,
                    commit.tree(),
                    commit.parents(),
                    &self.project,
                    ts,
                )
                .map_err(map_store_err)?;
            ts
        };
        let new_snapshot = &canonical;
        let journal_lock = self.store.lock_refs_journal().map_err(map_store_err)?;
        let seq = self
            .ledger
            .land_main_ref(
                &self.project,
                BASE_BRANCH,
                expected_base,
                new_snapshot,
                task_id,
                reason,
            )
            .map_err(map_store_err)?;
        self.append_ref_journal_entry(
            &JournalEntry {
                seq,
                project: self.project.clone(),
                name: BASE_BRANCH.to_string(),
                kind: D6RefKind::Main.as_str().to_string(),
                old_snapshot: expected_base.cloned(),
                new_snapshot: new_snapshot.clone(),
                git_oid,
                at_ms,
            },
            &journal_lock,
        )?;
        Ok(seq)
    }

    /// Checkpoint the mounted `workspace` directory cleanly under `WorkspaceStore::commit`.
    pub fn checkpoint(
        &self,
        workspace: &WorkspaceId,
        message: &str,
    ) -> Result<Commit, WorkspaceError> {
        self.commit_or_take_back(workspace, message, &|| Ok(()))
    }

    /// Commit `workspace` with an explicit caller-supplied raw commit body and timestamp.
    pub fn commit_with_body(
        &self,
        workspace: &WorkspaceId,
        commit_body: &[u8],
        created_at_ms: i64,
        reason: &str,
    ) -> Result<Commit, WorkspaceError> {
        let branch = workspace.sandbox().to_string();
        let directory = self.checked_path(workspace)?;
        let _lock = self.lock_branch(&branch)?;
        self.commit_locked_inner(
            &branch,
            &directory,
            &|| Ok(()),
            &PublishEnvelope::CompatBody(commit_body),
            created_at_ms,
            reason,
        )
    }

    /// Commit `workspace` natively as a [`CommitV2`] object with typed `actor` and `intent`.
    pub fn commit_v2(
        &self,
        workspace: &WorkspaceId,
        actor: &CommitActor,
        intent: &CommitIntent,
        reason: &str,
    ) -> Result<Commit, WorkspaceError> {
        let branch = workspace.sandbox().to_string();
        let directory = self.checked_path(workspace)?;
        let _lock = self.lock_branch(&branch)?;
        let created_at_ms = self.commit_now_ms();
        self.commit_locked_inner(
            &branch,
            &directory,
            &|| Ok(()),
            &PublishEnvelope::ExplicitV2 { actor, intent },
            created_at_ms,
            reason,
        )
    }

    /// Commit `workspace`, asking `take_back` first under the branch's lock when the branch
    /// ref is missing before falling back to recreating it from `main` or an empty root.
    pub fn commit_or_take_back(
        &self,
        workspace: &WorkspaceId,
        message: &str,
        take_back: &dyn Fn() -> Result<(), WorkspaceError>,
    ) -> Result<Commit, WorkspaceError> {
        let branch = workspace.sandbox().to_string();
        let directory = self.checked_path(workspace)?;
        let _lock = self.lock_branch(&branch)?;
        let created_at_ms = self.commit_now_ms();
        let envelope = PublishEnvelope::DefaultV2 {
            actor: self.workspace_agent_actor(),
            message: sanitize_commit_v2_message(message, "spawn: checkpoint"),
        };
        self.commit_locked_inner(
            &branch,
            &directory,
            take_back,
            &envelope,
            created_at_ms,
            "d6:checkpoint",
        )
    }

    /// [`WorkspaceStore::set_aside`] guarded by `ready()` asked under the branch's lock
    /// right before any read or mutation (prevents racing with a live agent turn).
    pub fn set_aside_when(
        &self,
        branch: &BranchName,
        start: Option<&str>,
        message: &str,
        ready: &dyn Fn() -> Result<(), String>,
    ) -> Result<SetAside, WorkspaceError> {
        self.set_aside_since(branch.as_str(), start, message, ready)
    }

    /// Persists worker workspace changes/HEAD into `refs/spawn/workers/<branch>/head` (and every
    /// `refs/spawn/...` target ref in `target_refs`) without modifying `refs/heads/*`.
    ///
    /// Unlike external Git subprocess adapters, this pure-Rust D6 implementation never reads
    /// through `.git` pointer files; it scans working-tree files directly into CAS (`NS_BLOB` +
    /// `NS_TREE` + `spawn-snapshot-v1`), recording snapshots and advancing refs in `RefLedger` and
    /// `refs.journal` (with retry self-healing if a journal append failed after a PG write). Changes
    /// checked out inside the working tree are captured while `.git/` metadata stays excluded and
    /// `.git/info/exclude` (for a regular `.git` directory) is honored; symlinked `.git` entries are
    /// refused fail-closed by the workspace scanner.
    ///
    /// Always derives from the live `branch` snapshot when present (ignoring stale worker refs left
    /// behind by prior discarded tasks) and falls back to `refs/spawn/workers/<branch>/head` only
    /// when `directory` is `None`/absent and no `branch` snapshot exists.
    pub fn pin_worker_head(
        &self,
        branch: &str,
        directory: Option<&Path>,
        target_refs: &[&str],
    ) -> Result<Option<CommitId>, WorkspaceError> {
        let valid_targets = validate_pin_worker_head_args(branch, target_refs)?;
        let _lock = self.lock_branch(branch)?;
        let worker_ref = worker_head_ref(branch);
        let (branch_snap, main_snap) = self.branch_and_main_snapshots(branch)?;
        let existing_worker_snap = self.branch_snapshot(&worker_ref)?;

        let mut dir_target = None;
        if let Some(dir) = directory {
            match fs::symlink_metadata(dir) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(WorkspaceError::Unavailable(format!(
                            "refusing symlink workspace directory: {}",
                            dir.display()
                        )));
                    }
                    if !meta.is_dir() {
                        return Err(WorkspaceError::Unavailable(format!(
                            "workspace path is not a directory: {}",
                            dir.display()
                        )));
                    }
                    dir_target = Some(dir);
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(WorkspaceError::Unavailable(format!(
                        "stat workspace directory {}: {err}",
                        dir.display()
                    )));
                }
            }
        }

        let Some((snapshot_digest, commit_oid, worker_ref_already_updated)) =
            (if let Some(dir) = dir_target {
                self.resolve_dir_worker_pin(
                    branch,
                    &worker_ref,
                    dir,
                    branch_snap.as_ref(),
                    existing_worker_snap.as_ref(),
                    main_snap.as_ref(),
                )?
            } else {
                resolve_ledger_worker_pin(branch_snap.as_ref(), existing_worker_snap.as_ref())
            })
        else {
            return Ok(None);
        };

        let mut synced = false;
        let mut seen_refs = BTreeSet::new();
        if !worker_ref_already_updated && seen_refs.insert(worker_ref.as_str()) {
            self.pin_ref_to_snapshot(&worker_ref, &snapshot_digest, commit_oid, &mut synced)?;
        } else {
            seen_refs.insert(worker_ref.as_str());
        }
        for target in valid_targets {
            if seen_refs.insert(target.as_str()) {
                self.pin_ref_to_snapshot(
                    target.as_str(),
                    &snapshot_digest,
                    commit_oid,
                    &mut synced,
                )?;
            }
        }

        CommitId::new(commit_oid.to_hex())
            .map(Some)
            .map_err(|err| WorkspaceError::Unavailable(err.to_string()))
    }

    fn resolve_dir_worker_pin(
        &self,
        branch: &str,
        worker_ref: &str,
        dir: &Path,
        branch_snap: Option<&LedgerSnapshot>,
        existing_worker_snap: Option<&LedgerSnapshot>,
        main_snap: Option<&LedgerSnapshot>,
    ) -> Result<Option<(Digest, GitOid, bool)>, WorkspaceError> {
        let base_head = branch_snap.or(existing_worker_snap);

        let (next_tree, oversized, resolved_merge_main, _measured_bytes) =
            self.scan_directory_tree_with_heads(branch, dir, base_head, main_snap, &[], false)?;
        if !oversized.is_empty() {
            self.record_oversized(branch, dir, &oversized);
        }

        let parent_snap = base_head.or(main_snap);
        let merged_second = resolved_merge_main.filter(|m| parent_snap.map(|p| &p.id) != Some(m));

        if let Some(b) = branch_snap
            && next_tree == b.tree
            && merged_second.is_none()
        {
            return Ok(Some((b.id.clone(), b.git_oid, false)));
        }
        let mut parents: Vec<Digest> = parent_snap.map(|p| vec![p.id.clone()]).unwrap_or_default();
        if let Some(m) = merged_second {
            parents.push(m);
        }
        if let Some(w) = existing_worker_snap
            && next_tree == w.tree
            && w.parents == parents
        {
            return Ok(Some((w.id.clone(), w.git_oid, false)));
        }
        if branch_snap.is_none()
            && existing_worker_snap.is_none()
            && next_tree == empty_tree_digest()
        {
            return Ok(None);
        }

        if let Some(w) = existing_worker_snap {
            let mut synced = false;
            self.ensure_ref_journal_healed(worker_ref, &w.id, w.git_oid, &mut synced)?;
        }

        let at_ms = self.commit_now_ms();
        let actor = self.workspace_agent_actor();
        let intent = CommitIntent {
            origin: CommitOrigin::Work {
                change: WorkChange::Edit,
                boundary: WorkBoundary::Submit,
            },
            task_id: None,
            transcript_ref: None,
            message: sanitize_commit_v2_message(
                &format!("spawn: pin worker head for {branch}"),
                "spawn: pin worker head",
            ),
        };
        let published = self
            .store
            .publish_commit_v2(
                self.ledger.as_ref(),
                &PublishCommitV2Request {
                    project: &self.project,
                    ref_name: worker_ref,
                    kind: D6RefKind::Branch,
                    expected_ref: existing_worker_snap.map(|s| &s.id),
                    tree: &next_tree,
                    parents: &parents,
                    created_at_ms: at_ms,
                    actor: &actor,
                    intent: &intent,
                    git_compat_body: None,
                    reason: "d6:pin_worker_head",
                    landing_task_id: None,
                },
            )
            .map_err(map_store_err)?;

        Ok(Some((published.snapshot, published.git_oid, true)))
    }

    fn latest_journal_snapshot_for_ref(
        &self,
        ref_name: &str,
    ) -> Result<Option<Digest>, WorkspaceError> {
        let entries = self.store.cas().read_ref_journal().map_err(map_cas_err)?;
        Ok(entries
            .into_iter()
            .rev()
            .find(|entry| entry.project == self.project && entry.name == ref_name)
            .map(|entry| entry.new_snapshot))
    }

    fn ensure_ref_journal_healed(
        &self,
        ref_name: &str,
        snapshot: &Digest,
        git_oid: GitOid,
        synced: &mut bool,
    ) -> Result<(), WorkspaceError> {
        self.ensure_cas_synced(synced)?;
        let journal_lock = self.store.lock_refs_journal().map_err(map_store_err)?;
        self.ensure_ref_journal_healed_locked(ref_name, snapshot, git_oid, synced, &journal_lock)
    }

    fn ensure_ref_journal_healed_locked(
        &self,
        ref_name: &str,
        snapshot: &Digest,
        git_oid: GitOid,
        synced: &mut bool,
        journal_lock: &RefsJournalLock,
    ) -> Result<(), WorkspaceError> {
        let journal_snap = self.latest_journal_snapshot_for_ref(ref_name)?;
        if journal_snap.as_ref() == Some(snapshot) {
            return Ok(());
        }
        self.cas_branch_ref_and_journal_locked(
            &BranchRefUpdate {
                ref_name,
                expected: Some(snapshot),
                journal_old: journal_snap.as_ref(),
                new_snapshot: snapshot,
                git_oid,
                at_ms: self.now_ms(),
                reason: "d6:pin_worker_head:heal_journal",
            },
            synced,
            journal_lock,
        )?;
        Ok(())
    }

    fn pin_ref_to_snapshot(
        &self,
        ref_name: &str,
        snapshot: &Digest,
        git_oid: GitOid,
        synced: &mut bool,
    ) -> Result<(), WorkspaceError> {
        self.ensure_cas_synced(synced)?;
        let journal_lock = self.store.lock_refs_journal().map_err(map_store_err)?;
        let existing = self.branch_snapshot(ref_name)?;
        if let Some(existing_snap) = &existing {
            if existing_snap.id == *snapshot {
                return self.ensure_ref_journal_healed_locked(
                    ref_name,
                    snapshot,
                    git_oid,
                    synced,
                    &journal_lock,
                );
            }
            // If PG advanced on a prior half-write without appending refs.journal, heal the
            // missing transition up to `existing_snap.id` before appending `existing -> snapshot`.
            self.ensure_ref_journal_healed_locked(
                ref_name,
                &existing_snap.id,
                existing_snap.git_oid,
                synced,
                &journal_lock,
            )?;
        }
        let old_snapshot = existing.map(|s| s.id);
        self.cas_branch_ref_and_journal_locked(
            &BranchRefUpdate {
                ref_name,
                expected: old_snapshot.as_ref(),
                journal_old: old_snapshot.as_ref(),
                new_snapshot: snapshot,
                git_oid,
                at_ms: self.now_ms(),
                reason: "d6:pin_worker_head",
            },
            synced,
            &journal_lock,
        )?;
        Ok(())
    }

    /// Refresh L1 `used_bytes` / `dirty_bytes` for `workspace` on `tmpfs` and report whether
    /// usage (`>= flush_threshold_pct`) or interval (`>= flush_interval_ms`) requires flushing.
    pub fn l1_needs_flush(
        &self,
        workspace: &WorkspaceId,
    ) -> Result<Option<L1FlushReason>, WorkspaceError> {
        let Some(policy) = &self.l1_policy else {
            return Ok(None);
        };
        let branch = workspace.sandbox();
        let directory = self.checked_path(workspace)?;
        if !self.is_l1_dir(&directory) {
            return Ok(None);
        }
        let measured = measure_dir_bytes(&directory)?;
        let now_ms = self.now_ms();
        let mut guard = self
            .l1_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = guard.active.get_mut(branch) else {
            return Ok(None);
        };
        entry.used_bytes = measured;
        entry.dirty_bytes = measured.saturating_sub(entry.baseline_bytes);
        Ok(entry.needs_flush(now_ms, policy))
    }

    /// Flush dirty state of an L1-mounted `workspace` into CAS Merkle + [`RefLedger`] and reclaim L1
    /// space (demoting the mounted directory to disk on `UsageThreshold` pressure).
    pub fn flush_l1_workspace(
        &self,
        workspace: &WorkspaceId,
        message: &str,
        reason: L1FlushReason,
    ) -> Result<L1FlushOutcome, WorkspaceError>
    where
        L: Send + Sync,
    {
        let Some(policy) = &self.l1_policy else {
            return Err(WorkspaceError::Unavailable(
                "L1 tmpfs policy is not configured".to_string(),
            ));
        };
        let branch = workspace.sandbox().to_string();
        let directory = self.checked_path(workspace)?;
        if !self.is_l1_dir(&directory) {
            return Err(WorkspaceError::Unavailable(format!(
                "workspace {} is not mounted on L1 tmpfs",
                directory.display()
            )));
        }

        let commit = self.checkpoint(workspace, message)?;
        let used_after = measure_dir_bytes(&directory)?;
        let quota_bytes = policy.workspace_quota_bytes();
        let threshold_pct = policy.flush_threshold_pct.clamp(1, 100);
        let demote = matches!(reason, L1FlushReason::UsageThreshold { .. })
            || (quota_bytes > 0
                && u128::from(used_after).saturating_mul(100)
                    >= u128::from(quota_bytes).saturating_mul(u128::from(threshold_pct)));

        if demote {
            let disk_ws = self.demote_l1_dir_to_disk(&branch, &directory)?;
            return Ok(L1FlushOutcome {
                commit,
                reason,
                reclaimed_bytes: used_after,
                demoted_to_disk: Some(disk_ws),
            });
        }

        let now_ms = self.now_ms();
        let mut guard = self
            .l1_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = guard.active.get_mut(&branch) {
            entry.baseline_bytes = used_after;
            entry.used_bytes = used_after;
            entry.dirty_bytes = 0;
            entry.last_flush_ms = now_ms;
            entry.flush_count = entry.flush_count.saturating_add(1);
        }
        Ok(L1FlushOutcome {
            commit,
            reason,
            reclaimed_bytes: 0,
            demoted_to_disk: None,
        })
    }

    /// Check [`Self::l1_needs_flush`] and flush + reclaim L1 space automatically if triggered.
    pub fn flush_l1_if_needed(
        &self,
        workspace: &WorkspaceId,
        message: &str,
    ) -> Result<Option<L1FlushOutcome>, WorkspaceError>
    where
        L: Send + Sync,
    {
        let Some(reason) = self.l1_needs_flush(workspace)? else {
            return Ok(None);
        };
        self.flush_l1_workspace(workspace, message, reason)
            .map(Some)
    }

    /// Discard a branch's local mounted workspace directory and sidecar state under its lock,
    /// leaving committed ledger snapshots/history intact.
    pub fn discard(&self, workspace: &WorkspaceId) -> Result<(), WorkspaceError> {
        let branch = workspace.sandbox();
        let directory = self.checked_path(workspace)?;
        let _lock = self.lock_branch(branch)?;
        Self::remove_workspace_tree(&directory, "discard remove")?;
        self.remove_counterpart_dir_if_exists(branch, &directory)?;
        self.invalidate_stat_cache(branch, Some(&directory));
        self.release_l1_branch(branch);
        self.clear_pending(branch);
        self.clear_main_copies(branch);
        self.clear_stale(branch);
        let _ = fs::remove_file(self.oversized_path(branch));
        let worker_ref = worker_head_ref(branch);
        if let (Some(worker_snap), Some(branch_snap)) = (
            self.branch_snapshot(&worker_ref)?,
            self.branch_snapshot(branch)?,
        ) && worker_snap.id != branch_snap.id
        {
            let mut synced = false;
            self.ensure_cas_synced(&mut synced)?;
            let journal_lock = self.store.lock_refs_journal().map_err(map_store_err)?;
            self.ensure_ref_journal_healed_locked(
                &worker_ref,
                &worker_snap.id,
                worker_snap.git_oid,
                &mut synced,
                &journal_lock,
            )?;
            self.cas_branch_ref_and_journal_locked(
                &BranchRefUpdate {
                    ref_name: &worker_ref,
                    expected: Some(&worker_snap.id),
                    journal_old: Some(&worker_snap.id),
                    new_snapshot: &branch_snap.id,
                    git_oid: branch_snap.git_oid,
                    at_ms: self.now_ms(),
                    reason: "d6:discard_reset_worker_head",
                },
                &mut synced,
                &journal_lock,
            )?;
        }
        Ok(())
    }

    fn scan_directory_tree_with_heads(
        &self,
        branch: &str,
        directory: &Path,
        head: Option<&LedgerSnapshot>,
        main_snap: Option<&LedgerSnapshot>,
        extra_excludes: &[PathBuf],
        simulate_unfiltered: bool,
    ) -> Result<ScannedTreeWithBytes, WorkspaceError> {
        let pending = self.pending_merge(branch);
        let pending_main_id = pending.as_ref().map(|p| p.main.clone());
        let resolved_merge_main = pending.as_ref().and_then(|p| {
            let main_id = p.main.clone();
            if let Some(head_snap) = head
                && matches!(self.is_ancestor(&main_id, &head_snap.id), Ok(true))
            {
                return None;
            }
            let shortest = self
                .shortest_markers(std::slice::from_ref(&main_id), &p.files)
                .ok()?;
            (!unresolved_conflicts(directory, &shortest)).then_some(main_id)
        });

        let main_tree = main_snap.map(|s| s.tree.clone());
        let pending_main_tree = match pending_main_id.as_ref() {
            Some(id) => Some(self.snapshot_tree(id)?),
            None => None,
        };
        let base_tree = head.map(|s| s.tree.clone());

        let mut merged_excludes = self.extra_exclude_files.clone();
        for path in extra_excludes {
            if !merged_excludes.contains(path) {
                merged_excludes.push(path.clone());
            }
        }
        let policy = TrackedSetPolicy {
            base_tree: base_tree.as_ref(),
            main_tree: main_tree.as_ref(),
            extra_exclude_files: merged_excludes,
        };

        let scan_fence = self.probe_fs_fence_for(directory);
        let scanned = if simulate_unfiltered {
            scan_without_gitignore(
                directory,
                base_tree.as_ref(),
                main_tree.as_ref(),
                &self.store,
            )?
            .into_iter()
            .map(|entry| (entry, None))
            .collect()
        } else {
            self.store
                .scan_workspace_tree_with_pending_meta(
                    directory,
                    &policy,
                    pending_main_tree.as_ref(),
                )
                .map_err(map_store_err)?
        };

        let (filtered, oversized, measured_bytes) = self.filter_oversized_collecting_meta(
            directory,
            scanned,
            main_tree.as_ref(),
            pending_main_tree.as_ref().as_slice(),
        )?;

        let base_digest = base_tree.clone().unwrap_or_else(empty_tree_digest);
        let mutations = self.build_mutations_with_stat_cache(
            branch,
            directory,
            &base_digest,
            &filtered,
            scan_fence,
        )?;
        let next_tree = if mutations.is_empty() {
            base_digest
        } else {
            self.store
                .apply_mutations_deferred(&base_digest, &mutations)
                .map_err(map_store_err)?
        };

        if !simulate_unfiltered {
            let skip_leak_check = mutations.is_empty()
                && resolved_merge_main.is_none()
                && pending_main_tree.is_none()
                && self.is_verified_clean(&next_tree, main_tree.as_ref());
            if !skip_leak_check {
                self.store
                    .verify_no_ignored_untracked_leaks_with_pending(
                        directory,
                        &next_tree,
                        &policy,
                        pending_main_tree.as_ref(),
                    )
                    .map_err(map_store_err)?;
                if pending_main_tree.is_none() {
                    self.mark_verified_clean(&next_tree, main_tree.as_ref());
                }
            }
        }

        Ok((next_tree, oversized, resolved_merge_main, measured_bytes))
    }
}

impl<L: RefLedger + Send + Sync> WorkspaceStore for D6Workspace<L> {
    fn project(&self) -> &str {
        &self.project
    }

    fn ensure_branch(
        &self,
        branch: &BranchName,
        from: Option<&str>,
    ) -> Result<Branch, WorkspaceError> {
        if branch.as_str().starts_with('-') || !is_plain_name(branch.as_str()) {
            return Err(WorkspaceError::Unavailable(format!(
                "invalid branch name {branch}"
            )));
        }
        if branch.as_str() == BASE_BRANCH {
            return Err(WorkspaceError::Refused {
                code: "ReservedBranch".to_string(),
                message: "main cannot be created as an agent branch".to_string(),
            });
        }
        let _lock = self.lock_branch(branch.as_str())?;
        let main_snap = self.ensure_base_seeded()?;
        if let Some(head) = self.branch_snapshot(branch.as_str())? {
            // A branch whose content this root's CAS lacks (a ledger kept
            // while the store was moved aside, an object removed under a
            // kept envelope) is never answered as existing: its mount cannot
            // succeed, and the refusal names the project, the ref, the Git
            // OID and the missing digest now, not ENOENT later (D3, P1-2).
            self.require_snapshot_content(&head, &format!("refs/heads/{}", branch.as_str()))?;
            return Ok(Branch::Existing);
        }

        let (label, target, reference) = match from {
            None => (
                BASE_BRANCH.to_string(),
                main_snap,
                format!("refs/heads/{BASE_BRANCH}"),
            ),
            Some(spec) => {
                let (target, reference) = self.resolve_from(spec)?;
                (spec.to_string(), target, reference)
            }
        };
        // Whatever the fork starts from (the ledger's main, another agent's
        // branch, a commit), it is published only when this root can mount
        // it: the new branch would otherwise be answered `Created` and fail
        // at its first mount (P1-2).
        self.require_snapshot_content(&target, &reference)?;

        let at_ms = self.now_ms();
        let mut synced = false;
        self.ensure_cas_synced(&mut synced)?;
        let journal_lock = self.store.lock_refs_journal().map_err(map_store_err)?;
        self.cas_branch_ref_and_journal_locked(
            &BranchRefUpdate {
                ref_name: branch.as_str(),
                expected: None,
                journal_old: None,
                new_snapshot: &target.id,
                git_oid: target.git_oid,
                at_ms,
                reason: "d6:ensure_branch",
            },
            &mut synced,
            &journal_lock,
        )?;

        Ok(Branch::Created(Fork {
            from: label,
            commit: CommitId::new(target.git_oid.to_hex())
                .map_err(|err| WorkspaceError::Unavailable(err.to_string()))?,
        }))
    }

    fn mount(&self, branch: &BranchName) -> Result<WorkspaceId, WorkspaceError> {
        self.mount_when(branch, &|| Ok(()))
    }

    fn mount_when(
        &self,
        branch: &BranchName,
        ready: &dyn Fn() -> Result<(), String>,
    ) -> Result<WorkspaceId, WorkspaceError> {
        if !is_plain_name(branch.as_str()) {
            return Err(WorkspaceError::Unavailable(format!(
                "invalid branch name {branch}"
            )));
        }
        let head = self.branch_snapshot(branch.as_str())?.ok_or_else(|| {
            WorkspaceError::Unavailable(format!("branch {branch} has no snapshot"))
        })?;
        let reference = format!("refs/heads/{}", branch.as_str());
        self.require_snapshot_object(&head, &reference)?;
        self.refuse_files_outside_d6(&head.id)?;

        let parent_tree = head
            .parents
            .first()
            .and_then(|pid| self.snapshot_tree(pid).ok());
        // A warm layer already made needs no object; a cold one reads every
        // object of the tree, and its failure names the one that is gone.
        let (layer_dir, _) = self
            .ensure_warm_layer(&head.tree, parent_tree.as_ref())
            .map_err(|error| self.unmountable(&head, &reference, error))?;
        self.mount_layer_with_l1_fallback(branch.as_str(), &head, &layer_dir, ready)
    }

    fn canonical(&self, workspace: &WorkspaceId) -> WorkspaceId {
        let directory = Path::new(workspace.path());
        if directory.starts_with(&self.root)
            || self
                .l1_branch_dir_if_matches(workspace.sandbox(), directory)
                .is_some()
        {
            return workspace.clone();
        }
        legacy_workspace(&self.root, workspace.sandbox(), directory)
            .and_then(|dir| {
                WorkspaceId::new(format!("{}:{}", workspace.sandbox(), dir.display())).ok()
            })
            .unwrap_or_else(|| workspace.clone())
    }

    fn commit(&self, workspace: &WorkspaceId, message: &str) -> Result<Commit, WorkspaceError> {
        self.commit_or_take_back(workspace, message, &|| Ok(()))
    }

    fn unmount(&self, workspace: &WorkspaceId) -> Result<(), WorkspaceError> {
        self.unmount_when(workspace, &|| Ok(()))
    }

    fn unmount_when(
        &self,
        workspace: &WorkspaceId,
        ready: &dyn Fn() -> Result<(), WorkspaceError>,
    ) -> Result<(), WorkspaceError> {
        let branch = workspace.sandbox();
        let directory = self.checked_path(workspace)?;
        let _lock = self.lock_branch(branch)?;
        ready()?;
        self.keep_stale_locked(branch, &directory)?;
        self.settle_pending(branch);
        if let Ok(Some(head)) = self.branch_snapshot(branch)
            && !self.is_stale(branch)
        {
            let locks_dir = self.locks_dir();
            let _ = crate::reflink::target_cache::harvest_warm_target(
                &self.root,
                &locks_dir,
                &directory,
                &head.tree,
                || {
                    self.mounted_work_tree(&directory, &head.tree)
                        .is_ok_and(|(work_tree, _)| work_tree == head.tree)
                },
            );
        }
        Self::remove_workspace_tree(&directory, "remove")?;
        self.remove_counterpart_dir_if_exists(branch, &directory)?;
        self.invalidate_stat_cache(branch, Some(&directory));
        self.release_l1_branch(branch);
        self.clear_stale(branch);
        Ok(())
    }

    fn is_mounted(&self, workspace: &WorkspaceId) -> bool {
        self.checked_path(workspace)
            .is_ok_and(|directory| directory.is_dir())
    }

    fn merge_main_clean(&self, branch: &BranchName) -> Result<BaseMerge, WorkspaceError> {
        let _lock = self.lock_branch(branch.as_str())?;
        let head = self.branch_snapshot(branch.as_str())?.ok_or_else(|| {
            WorkspaceError::Unavailable(format!("branch {branch} has no snapshot"))
        })?;
        self.refuse_files_outside_d6(&head.id)?;
        let Some(main_snap) = self.main_snapshot()? else {
            return Ok(BaseMerge::Current);
        };
        if self.is_ancestor(&main_snap.id, &head.id)? {
            return Ok(BaseMerge::Current);
        }

        let report = match merge_snapshots(&self.store, &main_snap.id, &head.id, None) {
            Ok((_base, report)) => report,
            Err(MergeBaseError::NoCommonAncestor { .. }) => return Ok(BaseMerge::Current),
            Err(err) => return Err(WorkspaceError::Unavailable(err.to_string())),
        };

        if !report.is_clean() {
            let files: Vec<String> = report.conflicts.iter().map(|c| c.path.shown()).collect();
            let marked = is_pure_content_conflicts(&report.conflicts);
            self.follow_main_copies(branch.as_str(), &main_snap.id, &report.conflicts, marked)?;
            return Ok(BaseMerge::Conflicted {
                files,
                marked: false,
            });
        }

        let files = self.diff_tree_paths(&head.tree, &report.tree)?;
        let now_ms = self.commit_now_ms();
        let built =
            self.build_clean_merge_v2(branch.as_str(), &head, &main_snap, &report.tree, now_ms)?;

        self.commit_snapshot_cas(
            branch.as_str(),
            &head.id,
            &built.snapshot_id,
            &built.commit.tree,
            &built.commit.parents,
            &built.git_oid,
            now_ms,
            "d6:merge_main_clean",
        )?;

        Ok(BaseMerge::Merged {
            commit: CommitId::new(built.git_oid.to_hex())
                .map_err(|err| WorkspaceError::Unavailable(err.to_string()))?,
            files,
        })
    }

    fn merge_base(&self, workspace: &WorkspaceId) -> Result<BaseMerge, WorkspaceError> {
        self.merge_main(workspace, &|| Ok(()))
    }

    fn merge_base_when(
        &self,
        workspace: &WorkspaceId,
        ready: &dyn Fn() -> Result<(), String>,
    ) -> Result<BaseMerge, WorkspaceError> {
        self.merge_main(workspace, ready)
    }

    fn hold(&self, workspace: &WorkspaceId) -> Option<Hold> {
        self.lock_branch(workspace.sandbox())
            .ok()
            .map(|lock| Box::new(lock) as Hold)
    }

    fn set_aside(
        &self,
        branch: &BranchName,
        start: Option<&str>,
        message: &str,
    ) -> Result<SetAside, WorkspaceError> {
        self.set_aside_since(branch.as_str(), start, message, &|| Ok(()))
    }

    fn notices(&self, workspace: &WorkspaceId) -> Vec<String> {
        self.untold_oversized(workspace.sandbox())
    }

    fn notices_told(&self, workspace: &WorkspaceId, notices: &[String]) {
        self.oversized_told(workspace.sandbox(), notices);
    }

    fn branch_head(&self, branch: &BranchName) -> Result<Option<CommitId>, WorkspaceError> {
        let Some(snap) = self.branch_snapshot(branch.as_str())? else {
            return Ok(None);
        };
        CommitId::new(snap.git_oid.to_hex())
            .map(Some)
            .map_err(|err| WorkspaceError::Unavailable(err.to_string()))
    }
}

impl<L: RefLedger> D6Workspace<L> {
    fn now_ms(&self) -> i64 {
        (self.clock)()
    }

    fn commit_now_ms(&self) -> i64 {
        // Commit headers store Unix seconds; floor created_at_ms to the same second so
        // identical snapshots written concurrently within one second share identical PG metadata.
        self.now_ms().div_euclid(1000).saturating_mul(1000)
    }

    fn workspace_agent_actor(&self) -> CommitActor {
        CommitActor::Agent {
            id: sanitize_actor_token(&self.author_name, "spawn"),
            execution_id: None,
            model_label: None,
            preset_id: None,
        }
    }

    fn publish_branch_envelope(
        &self,
        spec: &BranchEnvelopeSpec<'_>,
    ) -> Result<PublishedSnapshot, WorkspaceError> {
        match spec.envelope {
            PublishEnvelope::DefaultV2 { actor, message } => {
                let intent = CommitIntent {
                    origin: CommitOrigin::Work {
                        change: if spec.is_merge {
                            WorkChange::Derive
                        } else {
                            WorkChange::Edit
                        },
                        boundary: WorkBoundary::Checkpoint,
                    },
                    task_id: None,
                    transcript_ref: None,
                    message: message.clone(),
                };
                self.store
                    .publish_commit_v2(
                        self.ledger.as_ref(),
                        &PublishCommitV2Request {
                            project: &self.project,
                            ref_name: spec.branch,
                            kind: D6RefKind::Branch,
                            expected_ref: spec.expected_ref,
                            tree: spec.tree,
                            parents: spec.parents,
                            created_at_ms: spec.created_at_ms,
                            actor,
                            intent: &intent,
                            git_compat_body: None,
                            reason: spec.reason,
                            landing_task_id: None,
                        },
                    )
                    .map_err(map_store_err)
            }
            PublishEnvelope::ExplicitV2 { actor, intent } => self
                .store
                .publish_commit_v2(
                    self.ledger.as_ref(),
                    &PublishCommitV2Request {
                        project: &self.project,
                        ref_name: spec.branch,
                        kind: D6RefKind::Branch,
                        expected_ref: spec.expected_ref,
                        tree: spec.tree,
                        parents: spec.parents,
                        created_at_ms: spec.created_at_ms,
                        actor,
                        intent,
                        git_compat_body: None,
                        reason: spec.reason,
                        landing_task_id: None,
                    },
                )
                .map_err(map_store_err),
            PublishEnvelope::CompatBody(commit_body) => self
                .store
                .publish_snapshot(
                    self.ledger.as_ref(),
                    &PublishRequest {
                        project: &self.project,
                        ref_name: spec.branch,
                        kind: D6RefKind::Branch,
                        expected_ref: spec.expected_ref,
                        tree: spec.tree,
                        parents: spec.parents,
                        commit_body,
                        created_at_ms: spec.created_at_ms,
                        reason: spec.reason,
                        landing_task_id: None,
                    },
                )
                .map_err(map_store_err),
        }
    }

    fn build_clean_merge_v2(
        &self,
        branch: &str,
        head: &LedgerSnapshot,
        main_snap: &LedgerSnapshot,
        merged_tree: &Digest,
        now_ms: i64,
    ) -> Result<crate::merkle_merge::BuiltMergeCommitV2, WorkspaceError> {
        let actor = system_actor();
        let message = format!("spawn: merge main {} into {branch}", main_snap.git_oid);
        build_merge_commit_v2(
            &self.store,
            &MergeCommitV2Spec {
                main_snapshot: &head.id,
                branch_snapshot: &main_snap.id,
                merged_tree,
                main_git_oid: Some(head.git_oid),
                branch_git_oid: Some(main_snap.git_oid),
                created_at_ms: now_ms,
                actor: &actor,
                origin: CommitOrigin::Work {
                    change: WorkChange::Derive,
                    boundary: WorkBoundary::Checkpoint,
                },
                task_id: None,
                transcript_ref: None,
                message: &message,
            },
        )
        .map_err(map_store_err)
    }

    fn d6_meta_dir(&self) -> PathBuf {
        self.root.join(D6_META_DIR)
    }

    fn locks_dir(&self) -> PathBuf {
        self.d6_meta_dir().join(LOCKS_SUBDIR)
    }

    fn lock_branch(&self, branch: &str) -> Result<fs::File, WorkspaceError> {
        if !is_plain_name(branch) {
            return Err(WorkspaceError::Unavailable(format!(
                "invalid branch lock name {branch:?}"
            )));
        }
        lock_file(&self.locks_dir().join(format!("{branch}.lock")))
    }

    fn checked_path(&self, workspace: &WorkspaceId) -> Result<PathBuf, WorkspaceError> {
        let directory = PathBuf::from(workspace.path());
        if directory.starts_with(&self.root) {
            return Ok(directory);
        }
        if let Some(dir) = self.l1_branch_dir_if_matches(workspace.sandbox(), &directory) {
            return Ok(dir);
        }
        if let Some(dir) = legacy_workspace(&self.root, workspace.sandbox(), &directory) {
            return Ok(dir);
        }
        Err(WorkspaceError::Unavailable(format!(
            "workspace {} is outside {}",
            directory.display(),
            self.root.display()
        )))
    }

    fn branch_and_main_snapshots(&self, branch: &str) -> Result<BranchAndMain, WorkspaceError> {
        let refs = self
            .ledger
            .list_refs(Some(&self.project))
            .map_err(map_store_err)?;
        let branch_ref = refs.iter().find(|r| r.name == branch);
        let main_ref = refs.iter().find(|r| r.name == BASE_BRANCH);
        let head = match branch_ref {
            Some(r) => Some(self.fetch_snapshot_required(branch, &r.snapshot)?),
            None => None,
        };
        let main = match main_ref {
            Some(mr) => {
                if let Some(h) = &head
                    && h.id == mr.snapshot
                {
                    Some(h.clone())
                } else {
                    Some(self.fetch_snapshot_required(BASE_BRANCH, &mr.snapshot)?)
                }
            }
            None => None,
        };
        Ok((head, main))
    }

    fn fetch_snapshot_required(
        &self,
        ref_name: &str,
        id: &Digest,
    ) -> Result<LedgerSnapshot, WorkspaceError> {
        self.ledger
            .get_snapshot(id)
            .map_err(map_store_err)?
            .ok_or_else(|| {
                WorkspaceError::Unavailable(format!(
                    "ref {ref_name} points to missing snapshot {id}"
                ))
            })
    }

    fn find_ref(
        &self,
        branch: &str,
    ) -> Result<Option<crate::cas_merkle::LedgerRef>, WorkspaceError> {
        let refs = self
            .ledger
            .list_refs(Some(&self.project))
            .map_err(map_store_err)?;
        Ok(refs.into_iter().find(|r| r.name == branch))
    }

    fn ensure_base_seeded(&self) -> Result<LedgerSnapshot, WorkspaceError> {
        if let Some(existing) = self.main_snapshot()? {
            return Ok(existing);
        }
        let _base_lock = lock_file(&self.locks_dir().join("main.lock"))?;
        if let Some(existing) = self.main_snapshot()? {
            return Ok(existing);
        }
        let empty_tree = self.store.cas().put_empty_tree().map_err(map_cas_err)?;
        let at_ms = self.commit_now_ms();
        let actor = system_actor();
        let intent = CommitIntent {
            origin: CommitOrigin::Import {},
            task_id: None,
            transcript_ref: None,
            message: "spawn: base".to_string(),
        };
        let published = self
            .store
            .publish_commit_v2(
                self.ledger.as_ref(),
                &PublishCommitV2Request {
                    project: &self.project,
                    ref_name: BASE_BRANCH,
                    kind: D6RefKind::Main,
                    expected_ref: None,
                    tree: &empty_tree,
                    parents: &[],
                    created_at_ms: at_ms,
                    actor: &actor,
                    intent: &intent,
                    git_compat_body: None,
                    reason: "d6:seed_base",
                    landing_task_id: None,
                },
            )
            .map_err(map_store_err)?;
        self.ledger
            .get_snapshot(&published.snapshot)
            .map_err(map_store_err)?
            .ok_or_else(|| {
                WorkspaceError::Unavailable("newly seeded main snapshot vanished".to_string())
            })
    }

    /// The snapshot a fork's `from` names, and the reference a refusal of
    /// it names (`refs/heads/<agent>` for an agent's branch, the commit as
    /// given). Whether this root can mount it is [`Self::ensure_branch`]'s
    /// check, the same for every `from`.
    fn resolve_from(&self, from: &str) -> Result<(LedgerSnapshot, String), WorkspaceError> {
        let refused = |message: String| WorkspaceError::Refused {
            code: "NoSuchFrom".to_string(),
            message,
        };
        match ForkFrom::parse(from)? {
            ForkFrom::Agent(agent) => self
                .branch_snapshot(agent.as_str())?
                .map(|snap| (snap, format!("refs/heads/{agent}")))
                .ok_or_else(|| refused(format!("{agent} has no branch in {}", self.project))),
            ForkFrom::Commit(commit) => {
                if let Ok(oid) = GitOid::parse_hex(commit.as_str()) {
                    let found = self
                        .ledger
                        .get_snapshot_by_oid(&oid)
                        .map_err(map_store_err)?;
                    if let Some(snap) = found {
                        if !self.project_authorizes(&snap)? {
                            return Err(refused(format!(
                                "commit {commit} is not reachable from {}",
                                self.project
                            )));
                        }
                        return Ok((snap, commit.as_str().to_string()));
                    }
                    return Err(refused(format!("no commit {commit} in {}", self.project)));
                }
                if let Ok(digest) = Digest::from_parts(Algo::Sha256, commit.as_str()) {
                    let found = self.ledger.get_snapshot(&digest).map_err(map_store_err)?;
                    if let Some(snap) = found {
                        if !self.project_authorizes(&snap)? {
                            return Err(refused(format!(
                                "snapshot {commit} is not reachable from {}",
                                self.project
                            )));
                        }
                        return Ok((snap, commit.as_str().to_string()));
                    }
                }
                Err(refused(format!("no commit {commit} in {}", self.project)))
            }
        }
    }

    fn snapshot_tree(&self, snap_id: &Digest) -> Result<Digest, WorkspaceError> {
        if let Some(row) = self.ledger.get_snapshot(snap_id).map_err(map_store_err)? {
            return Ok(row.tree);
        }
        let commit = self
            .store
            .cas()
            .get_commit_object(snap_id)
            .map_err(map_cas_err)?;
        Ok(commit.tree().clone())
    }

    fn refuse_files_outside_d6(&self, snap_id: &Digest) -> Result<(), WorkspaceError> {
        let commit = self
            .store
            .cas()
            .get_commit_object(snap_id)
            .map_err(map_cas_err)?;
        let msg = commit_object_message_lossy(&commit);
        if names_files_outside_git(&msg) {
            return Err(WorkspaceError::Refused {
                code: "FilesOutsideGit".to_string(),
                message: format!(
                    "snapshot {snap_id} names large files outside git ({LARGE_FILE_TRAILER})"
                ),
            });
        }
        Ok(())
    }

    fn pick_nearest_layer(
        &self,
        target_tree: &Digest,
        preferred: Option<&Digest>,
    ) -> Option<(Digest, PathBuf)> {
        if let Some(pref) = preferred
            && pref != target_tree
        {
            let dir = self.layer_path(pref);
            if fs::symlink_metadata(&dir).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir()) {
                return Some((pref.clone(), dir));
            }
        }
        let pointer = self.layers_dir().join(NEAREST_POINTER_FILE);
        let raw = fs::read_to_string(pointer).ok()?;
        let digest = Digest::parse(raw.trim()).ok()?;
        if &digest == target_tree {
            return None;
        }
        let dir = self.layer_path(&digest);
        if fs::symlink_metadata(&dir).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir()) {
            Some((digest, dir))
        } else {
            None
        }
    }

    fn write_nearest_pointer(&self, tree: &Digest) -> Result<(), WorkspaceError> {
        let layers = self.layers_dir();
        let tmp = layers.join(format!(
            ".nearest.{}.{}",
            std::process::id(),
            D6_STAGE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&tmp, format!("{tree}\n")).map_err(|err| {
            WorkspaceError::Unavailable(format!("write {}: {err}", tmp.display()))
        })?;
        fs::rename(&tmp, layers.join(NEAREST_POINTER_FILE))
            .map_err(|err| WorkspaceError::Unavailable(format!("rename nearest pointer: {err}")))
    }

    fn staging_path_in(
        base_root: &Path,
        branch: &str,
        what: &str,
    ) -> Result<PathBuf, WorkspaceError> {
        let staging = base_root.join(D6_META_DIR).join(MOUNT_SUBDIR);
        fs::create_dir_all(&staging).map_err(|err| {
            WorkspaceError::Unavailable(format!("create {}: {err}", staging.display()))
        })?;
        let prefix = format!("{branch}.");
        let ours = format!("{branch}.{}.", std::process::id());
        if let Ok(entries) = fs::read_dir(&staging) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with(&prefix) && !name.starts_with(&ours) {
                    if entry.file_type().is_ok_and(|k| k.is_dir()) {
                        let _ = fs::remove_dir_all(entry.path());
                    } else {
                        let _ = fs::remove_file(entry.path());
                    }
                }
            }
        }
        Ok(staging.join(format!(
            "{ours}{what}.{}",
            D6_STAGE_SEQ.fetch_add(1, Ordering::Relaxed)
        )))
    }

    fn install_staged_mount_in(
        &self,
        base_root: &Path,
        branch: &str,
        expected_head: &Digest,
        staged: &Path,
        ready: &dyn Fn() -> Result<(), String>,
    ) -> Result<WorkspaceId, WorkspaceError> {
        let _lock = self.lock_branch(branch)?;
        ready().map_err(|why| WorkspaceError::Refused {
            code: MOUNT_CANCELLED.to_string(),
            message: why,
        })?;
        let current = self.branch_snapshot(branch)?.ok_or_else(|| {
            WorkspaceError::Unavailable(format!("branch {branch} has no snapshot"))
        })?;
        if &current.id != expected_head {
            return Err(WorkspaceError::Refused {
                code: MOUNT_CANCELLED.to_string(),
                message: format!("branch {branch} moved during mount"),
            });
        }

        let directory = base_root.join(branch);
        self.keep_stale_locked(branch, &directory)?;
        self.remove_counterpart_dir_if_exists(branch, &directory)?;
        self.settle_pending(branch);
        self.restore_main_copies(branch, staged)?;
        Self::replace_workspace_in(base_root, branch, staged, &directory)?;
        self.clear_stale(branch);
        self.invalidate_stat_cache(branch, Some(&directory));

        WorkspaceId::new(format!("{branch}:{}", directory.display()))
            .map_err(|err| WorkspaceError::Unavailable(err.to_string()))
    }

    fn replace_workspace_in(
        base_root: &Path,
        branch: &str,
        staged: &Path,
        directory: &Path,
    ) -> Result<(), WorkspaceError> {
        let replaced = match fs::symlink_metadata(directory) {
            Ok(_) => {
                let aside = Self::staging_path_in(base_root, branch, "replaced")?;
                fs::rename(directory, &aside).map_err(|err| {
                    WorkspaceError::Unavailable(format!(
                        "move {} aside: {err}",
                        directory.display()
                    ))
                })?;
                Some(aside)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => {
                return Err(WorkspaceError::Unavailable(format!(
                    "stat {}: {err}",
                    directory.display()
                )));
            }
        };
        if let Err(err) = fs::rename(staged, directory) {
            if let Some(aside) = &replaced {
                let _ = fs::rename(aside, directory);
            }
            return Err(WorkspaceError::Unavailable(format!(
                "move staged mount to {}: {err}",
                directory.display()
            )));
        }
        if let Some(aside) = replaced {
            let _ = fs::remove_dir_all(aside);
        }
        Ok(())
    }

    fn commit_locked_inner(
        &self,
        branch: &str,
        directory: &Path,
        take_back: &dyn Fn() -> Result<(), WorkspaceError>,
        envelope: &PublishEnvelope<'_>,
        created_at_ms: i64,
        reason: &str,
    ) -> Result<Commit, WorkspaceError> {
        if self.is_stale(branch) {
            let kept = self.keep_stale(branch, directory)?;
            return Err(stale_refusal(branch, Some(&kept)));
        }
        let (mut head_opt, mut main_opt) = self.branch_and_main_snapshots(branch)?;
        if head_opt.is_none() {
            take_back()?;
            (head_opt, main_opt) = self.branch_and_main_snapshots(branch)?;
        }
        let Some(head) = head_opt else {
            return self.recreate(branch, directory, envelope, created_at_ms, reason);
        };

        let (next_tree, oversized, resolved_merge_main, measured_bytes) = self
            .scan_directory_tree_with_heads(
                branch,
                directory,
                Some(&head),
                main_opt.as_ref(),
                &[],
                false,
            )?;
        self.update_l1_usage_from_scan(branch, directory, measured_bytes);
        self.record_oversized(branch, directory, &oversized);

        let merged_second = resolved_merge_main.clone().filter(|m| m != &head.id);
        if next_tree == head.tree && merged_second.is_none() {
            if resolved_merge_main.is_some() {
                self.clear_pending(branch);
            }
            return Ok(Commit::Unchanged);
        }

        let mut parents = vec![head.id.clone()];
        let is_merge = merged_second.is_some();
        if let Some(m) = merged_second {
            parents.push(m);
        }
        let published = self.publish_branch_envelope(&BranchEnvelopeSpec {
            branch,
            expected_ref: Some(&head.id),
            tree: &next_tree,
            parents: &parents,
            envelope,
            created_at_ms,
            reason,
            is_merge,
        })?;

        if resolved_merge_main.is_some() {
            self.clear_pending(branch);
        }
        CommitId::new(published.git_oid.to_hex())
            .map(Commit::Created)
            .map_err(|err| WorkspaceError::Unavailable(err.to_string()))
    }

    fn recreate(
        &self,
        branch: &str,
        directory: &Path,
        envelope: &PublishEnvelope<'_>,
        created_at_ms: i64,
        reason: &str,
    ) -> Result<Commit, WorkspaceError> {
        let main_snap = self.main_snapshot()?;
        let base_tree = main_snap
            .as_ref()
            .map_or_else(empty_tree_digest, |m| m.tree.clone());
        let policy = TrackedSetPolicy {
            base_tree: main_snap.as_ref().map(|m| &m.tree),
            main_tree: main_snap.as_ref().map(|m| &m.tree),
            extra_exclude_files: self.extra_exclude_files.clone(),
        };
        let scanned = self
            .store
            .scan_workspace_tree(directory, &policy)
            .map_err(map_store_err)?;
        let (filtered, oversized) =
            self.filter_oversized(directory, scanned, main_snap.as_ref().map(|m| &m.tree), &[])?;
        self.record_oversized(branch, directory, &oversized);

        let mutations = self.build_mutations_from_scanned(directory, &base_tree, &filtered)?;
        let next_tree = self
            .store
            .apply_mutations_deferred(&base_tree, &mutations)
            .map_err(map_store_err)?;
        self.store
            .verify_no_ignored_untracked_leaks(directory, &next_tree, &policy)
            .map_err(map_store_err)?;

        let mut parents = Vec::new();
        if let Some(m) = &main_snap {
            parents.push(m.id.clone());
        }
        let published = self.publish_branch_envelope(&BranchEnvelopeSpec {
            branch,
            expected_ref: None,
            tree: &next_tree,
            parents: &parents,
            envelope,
            created_at_ms,
            reason,
            is_merge: false,
        })?;
        self.clear_pending(branch);
        let commit = CommitId::new(published.git_oid.to_hex())
            .map_err(|err| WorkspaceError::Unavailable(err.to_string()))?;
        let parent = main_snap
            .map(|m| CommitId::new(m.git_oid.to_hex()))
            .transpose()
            .map_err(|err| WorkspaceError::Unavailable(err.to_string()))?;
        Ok(Commit::Recreated { commit, parent })
    }

    /// `scanned` without the files past the size bound (each with its
    /// size), but those main or one of the `exempt_trees` tracks as files,
    /// and the bytes measured.
    fn filter_oversized_collecting_meta(
        &self,
        directory: &Path,
        scanned: Vec<ScannedWithMeta>,
        main_tree: Option<&Digest>,
        exempt_trees: &[&Digest],
    ) -> Result<FilteredScanWithBytes, WorkspaceError> {
        let mut source_maps: Option<Vec<FlatTreeMap>> = None;
        let mut oversized = Vec::new();
        let mut filtered = Vec::with_capacity(scanned.len());
        let mut measured_bytes = 0_u64;

        for (entry, meta_opt) in scanned {
            if matches!(entry.kind, ScannedKind::File | ScannedKind::Executable) {
                let meta = if let Some(meta) = meta_opt {
                    meta
                } else {
                    let full_path = directory.join(entry.path.as_path());
                    fs::symlink_metadata(&full_path).map_err(|err| {
                        WorkspaceError::Unavailable(format!("stat {}: {err}", full_path.display()))
                    })?
                };
                if meta.file_type().is_file() {
                    measured_bytes = measured_bytes.saturating_add(meta.len());
                    if meta.len() > self.max_file_bytes {
                        let maps = if let Some(cached) = &source_maps {
                            cached
                        } else {
                            let loaded = self.load_source_maps(main_tree, exempt_trees)?;
                            source_maps.insert(loaded)
                        };
                        let key = entry.path.as_bytes();
                        let in_source = maps.iter().any(|m| {
                            m.get(key).is_some_and(|te| {
                                matches!(te.kind, TreeEntryKind::File | TreeEntryKind::Executable)
                            })
                        });
                        if !in_source {
                            oversized.push((entry.path, meta.len()));
                            continue;
                        }
                    }
                }
                filtered.push((entry, Some(meta)));
            } else {
                filtered.push((entry, None));
            }
        }
        oversized.sort();
        oversized.dedup_by(|a, b| a.0 == b.0);
        Ok((filtered, oversized, measured_bytes))
    }

    fn load_source_maps(
        &self,
        main_tree: Option<&Digest>,
        exempt_trees: &[&Digest],
    ) -> Result<Vec<FlatTreeMap>, WorkspaceError> {
        let mut maps = Vec::new();
        if let Some(mt) = main_tree {
            maps.push(self.flatten_tree_cached(mt)?);
        }
        for &tree in exempt_trees {
            if main_tree != Some(tree) {
                maps.push(self.flatten_tree_cached(tree)?);
            }
        }
        Ok(maps)
    }

    fn filter_oversized(
        &self,
        directory: &Path,
        scanned: Vec<ScannedEntry>,
        main_tree: Option<&Digest>,
        exempt_trees: &[&Digest],
    ) -> Result<FilteredScanWithMeta, WorkspaceError> {
        let with_meta = scanned.into_iter().map(|entry| (entry, None)).collect();
        let (filtered, oversized, _) =
            self.filter_oversized_collecting_meta(directory, with_meta, main_tree, exempt_trees)?;
        Ok((filtered, oversized))
    }

    fn build_mutations_from_scanned(
        &self,
        directory: &Path,
        base_tree: &Digest,
        scanned: &[ScannedWithMeta],
    ) -> Result<Vec<TreeMutation>, WorkspaceError> {
        let scan_fence = self.probe_fs_fence_for(directory);
        let base_map = self.flatten_tree_cached(base_tree)?;
        let mut mutations = Vec::new();

        for (item, meta_opt) in scanned {
            let rel = item.path.as_bytes();
            let mut next_cached = None;
            if let Some(mutation) = self.mutation_for_scanned_item(
                directory,
                rel,
                item,
                meta_opt.as_ref(),
                base_map.get(rel),
                None,
                scan_fence,
                &mut next_cached,
            )? {
                mutations.push(mutation);
            }
        }

        append_removed_mutations(&base_map, scanned, &mut mutations);
        Ok(mutations)
    }

    fn build_mutations_with_stat_cache(
        &self,
        branch: &str,
        directory: &Path,
        base_tree: &Digest,
        scanned: &[ScannedWithMeta],
        scan_fence: (i64, i64),
    ) -> Result<Vec<TreeMutation>, WorkspaceError> {
        let base_map = self.flatten_tree_cached(base_tree)?;
        let prev_cache = self
            .stat_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&(branch.to_string(), directory.to_path_buf()))
            .unwrap_or_default();

        let mut next_cache = HashMap::with_capacity(scanned.len());
        let mut mutations = Vec::new();

        for (item, meta_opt) in scanned {
            let rel = item.path.as_bytes();
            let mut updated_entry = None;
            if let Some(mutation) = self.mutation_for_scanned_item(
                directory,
                rel,
                item,
                meta_opt.as_ref(),
                base_map.get(rel),
                prev_cache.get(rel),
                scan_fence,
                &mut updated_entry,
            )? {
                mutations.push(mutation);
            }
            if let Some(entry) = updated_entry {
                next_cache.insert(rel.to_vec(), entry);
            }
        }

        append_removed_mutations(&base_map, scanned, &mut mutations);

        self.stat_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert((branch.to_string(), directory.to_path_buf()), next_cache);
        Ok(mutations)
    }

    #[expect(clippy::too_many_arguments)]
    fn mutation_for_scanned_item(
        &self,
        directory: &Path,
        rel: &[u8],
        item: &ScannedEntry,
        meta_opt: Option<&fs::Metadata>,
        prev: Option<&TreeEntry>,
        cached: Option<&CachedStatEntry>,
        scan_fence: (i64, i64),
        out_cache: &mut Option<CachedStatEntry>,
    ) -> Result<Option<TreeMutation>, WorkspaceError> {
        let disk_path = directory.join(item.path.as_path());
        match &item.kind {
            ScannedKind::File | ScannedKind::Executable => self.mutation_for_regular_file(
                rel,
                &disk_path,
                item.kind == ScannedKind::Executable,
                meta_opt,
                prev,
                cached,
                scan_fence,
                out_cache,
            ),
            ScannedKind::Symlink => {
                let target = fs::read_link(&disk_path).map_err(|err| {
                    WorkspaceError::Unavailable(format!("readlink {}: {err}", disk_path.display()))
                })?;
                let target_bytes = target.as_os_str().as_bytes();
                let size = u64::try_from(target_bytes.len()).map_err(|_| {
                    WorkspaceError::Unavailable("symlink target length overflow".to_string())
                })?;
                let digest = sha256_of(target_bytes);
                let same = prev.is_some_and(|e| {
                    e.kind == TreeEntryKind::Symlink
                        && e.id == digest.as_bytes()
                        && e.size == size
                        && self.store.cas().has_blob(&digest)
                });
                if same {
                    return Ok(None);
                }
                let (stored_digest, stored_size) = self
                    .store
                    .put_bytes_blob(target_bytes)
                    .map_err(map_store_err)?;
                Ok(Some(TreeMutation::Upsert {
                    path: split_rel_segments(rel),
                    kind: TreeEntryKind::Symlink,
                    id: stored_digest.as_bytes(),
                    size: stored_size,
                }))
            }
            ScannedKind::Gitlink { oid } => {
                let entry = TreeEntry::gitlink(b"x".to_vec(), oid).map_err(map_cas_err)?;
                let same = prev.is_some_and(|e| {
                    e.kind == TreeEntryKind::Gitlink && e.id == entry.id && e.size == entry.size
                });
                if same {
                    return Ok(None);
                }
                Ok(Some(TreeMutation::Upsert {
                    path: split_rel_segments(rel),
                    kind: TreeEntryKind::Gitlink,
                    id: entry.id,
                    size: entry.size,
                }))
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn mutation_for_regular_file(
        &self,
        rel: &[u8],
        disk_path: &Path,
        is_exec: bool,
        meta_opt: Option<&fs::Metadata>,
        prev: Option<&TreeEntry>,
        cached: Option<&CachedStatEntry>,
        scan_fence: (i64, i64),
        out_cache: &mut Option<CachedStatEntry>,
    ) -> Result<Option<TreeMutation>, WorkspaceError> {
        let want_kind = if is_exec {
            TreeEntryKind::Executable
        } else {
            TreeEntryKind::File
        };
        if let (Some(meta), Some(hit), Some(prev_ent)) = (meta_opt, cached, prev) {
            let mtime = (meta.mtime(), meta.mtime_nsec());
            let ctime = (meta.ctime(), meta.ctime_nsec());
            let stamp_clean = mtime.max(ctime) < hit.fence;
            if stamp_clean
                && hit.dev == meta.dev()
                && hit.ino == meta.ino()
                && hit.size == meta.len()
                && hit.kind == want_kind
                && hit.mtime == mtime
                && hit.ctime == ctime
                && prev_ent.kind == want_kind
                && prev_ent.size == hit.size
                && prev_ent.id == hit.blob_id
            {
                *out_cache = Some(hit.clone());
                return Ok(None);
            }
        }

        let mut file = open_regular_file_nofollow(disk_path)?;
        let fmeta = file.metadata().map_err(|err| {
            WorkspaceError::Unavailable(format!("stat {}: {err}", disk_path.display()))
        })?;
        let size = fmeta.len();
        if size <= u64::try_from(spawn_cas::CHUNK_MAX).unwrap_or(u64::MAX) {
            match self.mutation_for_small_regular_file(
                rel, disk_path, &mut file, &fmeta, want_kind, prev, scan_fence, out_cache,
            )? {
                SmallFileOutcome::Resolved(res) => return Ok(res),
                SmallFileOutcome::SizeChanged => {}
            }
        } else if prev.is_some_and(|e| {
            e.kind == want_kind
                && e.size == size
                && e.digest().is_some_and(|d| self.store.cas().has_blob(&d))
        }) {
            let digest = sha256_reader(&mut file).map_err(|err| {
                WorkspaceError::Unavailable(format!("hash {}: {err}", disk_path.display()))
            })?;
            if prev.is_some_and(|e| e.id == digest.as_bytes()) {
                *out_cache = Some(cached_stat_for(
                    &fmeta, want_kind, size, &digest, scan_fence,
                ));
                return Ok(None);
            }
        }
        drop(file);
        let (digest, stored_size) = self.store.put_file_blob(disk_path).map_err(map_store_err)?;
        *out_cache = Some(cached_stat_for(
            &fmeta,
            want_kind,
            stored_size,
            &digest,
            scan_fence,
        ));
        Ok(Some(TreeMutation::Upsert {
            path: split_rel_segments(rel),
            kind: want_kind,
            id: digest.as_bytes(),
            size: stored_size,
        }))
    }

    #[expect(clippy::too_many_arguments)]
    fn mutation_for_small_regular_file(
        &self,
        rel: &[u8],
        disk_path: &Path,
        file: &mut fs::File,
        fmeta: &fs::Metadata,
        want_kind: TreeEntryKind,
        prev: Option<&TreeEntry>,
        scan_fence: (i64, i64),
        out_cache: &mut Option<CachedStatEntry>,
    ) -> Result<SmallFileOutcome, WorkspaceError> {
        use std::io::Read as _;
        let size = fmeta.len();
        let cap = usize::try_from(size).unwrap_or(0);
        let mut bytes = Vec::with_capacity(cap);
        file.by_ref()
            .take(size + 1)
            .read_to_end(&mut bytes)
            .map_err(|err| {
                WorkspaceError::Unavailable(format!("read {}: {err}", disk_path.display()))
            })?;
        if u64::try_from(bytes.len()).ok() != Some(size) {
            return Ok(SmallFileOutcome::SizeChanged);
        }
        let hashed = spawn_cas::HashedBytes::sha256(&bytes);
        let digest = hashed.digest();
        if prev.is_some_and(|e| {
            e.kind == want_kind
                && e.size == size
                && e.id == digest.as_bytes()
                && self.store.cas().has_blob(digest)
        }) {
            *out_cache = Some(cached_stat_for(fmeta, want_kind, size, digest, scan_fence));
            return Ok(SmallFileOutcome::Resolved(None));
        }
        let (stored_digest, stored_size) = self
            .store
            .put_small_hashed_bytes_deferred(&hashed)
            .map_err(map_store_err)?;
        self.store
            .cache_blob_git_oid(&stored_digest, spawn_cas::git_blob_oid_of_bytes(&bytes));
        *out_cache = Some(cached_stat_for(
            fmeta,
            want_kind,
            stored_size,
            &stored_digest,
            scan_fence,
        ));
        Ok(SmallFileOutcome::Resolved(Some(TreeMutation::Upsert {
            path: split_rel_segments(rel),
            kind: want_kind,
            id: stored_digest.as_bytes(),
            size: stored_size,
        })))
    }

    fn merge_main(
        &self,
        workspace: &WorkspaceId,
        ready: &dyn Fn() -> Result<(), String>,
    ) -> Result<BaseMerge, WorkspaceError> {
        let branch = workspace.sandbox().to_string();
        let directory = self.checked_path(workspace)?;
        let _lock = self.lock_branch(&branch)?;
        self.refuse_stale(&branch)?;

        if let Some(pending) = self.pending_merge(&branch) {
            let shortest = self.shortest_markers(&[pending.main], &pending.files)?;
            if unresolved_conflicts(&directory, &shortest) {
                return Ok(BaseMerge::Conflicted {
                    files: shown_paths(&pending.files),
                    marked: true,
                });
            }
            return Ok(BaseMerge::Current);
        }

        let head = self.branch_snapshot(&branch)?.ok_or_else(|| {
            WorkspaceError::Unavailable(format!("branch {branch} has no snapshot"))
        })?;
        let Some(main_snap) = self.main_snapshot()? else {
            return Ok(BaseMerge::Current);
        };
        if self.is_ancestor(&main_snap.id, &head.id)? {
            self.clear_main_copies(&branch);
            return Ok(BaseMerge::Current);
        }

        let report = match merge_snapshots(&self.store, &main_snap.id, &head.id, None) {
            Ok((_base, report)) => report,
            Err(MergeBaseError::NoCommonAncestor { .. }) => return Ok(BaseMerge::Current),
            Err(err) => return Err(WorkspaceError::Unavailable(err.to_string())),
        };

        ready().map_err(|why| WorkspaceError::Refused {
            code: MERGE_WAITS.to_string(),
            message: why,
        })?;

        if !report.is_clean() {
            let mut conflict_paths: Vec<TreePath> =
                report.conflicts.iter().map(|c| c.path.clone()).collect();
            conflict_paths.dedup();
            let marked = is_pure_content_conflicts(&report.conflicts);
            if marked {
                self.invalidate_stat_cache(&branch, Some(&directory));
                apply_two_tree_update(&self.store, &directory, &head.tree, &report.tree)?;
                if let Err(err) =
                    self.write_pending(&branch, &main_snap.id, &head.id, &conflict_paths)
                {
                    let _ =
                        apply_two_tree_update(&self.store, &directory, &report.tree, &head.tree);
                    return Err(err);
                }
                self.clear_main_copies(&branch);
            } else {
                self.copy_mains_versions(
                    &branch,
                    &directory,
                    &main_snap.id,
                    &main_snap.tree,
                    &conflict_paths,
                )?;
            }
            return Ok(BaseMerge::Conflicted {
                files: shown_paths(&conflict_paths),
                marked,
            });
        }

        self.apply_and_publish_clean_merge(&branch, &directory, &head, &main_snap, &report.tree)
    }

    fn apply_and_publish_clean_merge(
        &self,
        branch: &str,
        directory: &Path,
        head: &LedgerSnapshot,
        main_snap: &LedgerSnapshot,
        merged_tree: &Digest,
    ) -> Result<BaseMerge, WorkspaceError> {
        self.invalidate_stat_cache(branch, Some(directory));
        let changed_files = apply_two_tree_update(&self.store, directory, &head.tree, merged_tree)?;

        let now_ms = self.commit_now_ms();
        let built = self.build_clean_merge_v2(branch, head, main_snap, merged_tree, now_ms)?;

        if let Err(err) = self.commit_snapshot_cas(
            branch,
            &head.id,
            &built.snapshot_id,
            &built.commit.tree,
            &built.commit.parents,
            &built.git_oid,
            now_ms,
            "d6:merge_base",
        ) {
            return Err(self.follow_moved_branch(branch, directory, merged_tree, &err));
        }

        self.clear_main_copies(branch);
        Ok(BaseMerge::Merged {
            commit: CommitId::new(built.git_oid.to_hex())
                .map_err(|err| WorkspaceError::Unavailable(err.to_string()))?,
            files: changed_files,
        })
    }

    fn set_aside_since(
        &self,
        branch: &str,
        start: Option<&str>,
        message: &str,
        ready: &dyn Fn() -> Result<(), String>,
    ) -> Result<SetAside, WorkspaceError> {
        let _lock = self.lock_branch(branch)?;
        ready().map_err(|why| WorkspaceError::Refused {
            code: SET_ASIDE_WAITS.to_string(),
            message: why,
        })?;
        self.refuse_stale(branch)?;

        let mut head = self.branch_snapshot(branch)?.ok_or_else(|| {
            WorkspaceError::Unavailable(format!("branch {branch} has no snapshot"))
        })?;
        let start_snap = self.set_aside_start(branch, &head, start)?;
        let directory = self.active_workspace_dir(branch);
        let mounted = directory.is_dir();

        if mounted {
            head = self.scan_and_keep_mounted_for_set_aside(
                branch,
                &directory,
                head,
                &start_snap.tree,
            )?;
        }

        if head.tree == start_snap.tree {
            if head.id != start_snap.id
                && let Some(done) = self.set_aside_made(&head, &start_snap.tree, message)?
            {
                return Ok(done);
            }
            return Ok(SetAside::Unchanged);
        }

        let files = if mounted {
            self.invalidate_stat_cache(branch, Some(&directory));
            apply_two_tree_update(&self.store, &directory, &head.tree, &start_snap.tree)?
        } else {
            self.diff_tree_paths(&head.tree, &start_snap.tree)?
        };

        let now_ms = self.commit_now_ms();
        let commit = CommitV2 {
            tree: start_snap.tree.clone(),
            parents: vec![head.id.clone()],
            at_ms: now_ms,
            actor: system_actor(),
            intent: CommitIntent {
                origin: CommitOrigin::Work {
                    change: WorkChange::Revert,
                    boundary: WorkBoundary::Checkpoint,
                },
                task_id: None,
                transcript_ref: None,
                message: sanitize_commit_v2_message(message, "spawn: set aside"),
            },
            git_compat_body: None,
        };
        let snap_id = self
            .store
            .cas()
            .put_commit_v2_with_barrier(&commit, spawn_cas::WriteBarrier::DeferredToSyncStore)
            .map_err(map_cas_err)?;
        let commit_oid = self
            .store
            .project_commit_object_oid(&CommitObject::V2(commit.clone()), &[head.git_oid])
            .map_err(map_store_err)?;

        if let Err(err) = self.commit_snapshot_cas(
            branch,
            &head.id,
            &snap_id,
            &commit.tree,
            &commit.parents,
            &commit_oid,
            now_ms,
            "d6:set_aside",
        ) {
            if mounted {
                return Err(self.follow_moved_branch(branch, &directory, &start_snap.tree, &err));
            }
            return Err(err);
        }

        self.clear_pending(branch);
        Ok(SetAside::Created {
            commit: CommitId::new(commit_oid.to_hex())
                .map_err(|err| WorkspaceError::Unavailable(err.to_string()))?,
            kept: CommitId::new(head.git_oid.to_hex())
                .map_err(|err| WorkspaceError::Unavailable(err.to_string()))?,
            files,
        })
    }

    /// The tree the mounted workspace `directory` holds now over
    /// `head_tree` (what a checkpoint of it would publish: the tracked set,
    /// oversized files left out), and the files left out as oversized.
    fn mounted_work_tree(
        &self,
        directory: &Path,
        head_tree: &Digest,
    ) -> Result<(Digest, Vec<(TreePath, u64)>), WorkspaceError> {
        self.mounted_work_tree_tracking(directory, head_tree, &[])
    }

    /// [`Self::mounted_work_tree`], every path of the `tracked` trees taken
    /// as tracked too ([`CasMerkleStore::scan_workspace_tree_tracking`] in
    /// recovery): read though an ignore rule matches it, though it is an
    /// engine's runtime file or build output main does not track, or though
    /// it is past the size bound, and never taken for a leak; a gitlink's
    /// directory one of them fills is read for what is in it. Only a
    /// fast-forward passes any: its head's tree, and the targets of one
    /// taken up again.
    fn mounted_work_tree_tracking(
        &self,
        directory: &Path,
        head_tree: &Digest,
        tracked: &[&Digest],
    ) -> Result<(Digest, Vec<(TreePath, u64)>), WorkspaceError> {
        let main_tree = self.main_snapshot()?.map(|m| m.tree);
        let policy = TrackedSetPolicy {
            base_tree: Some(head_tree),
            main_tree: main_tree.as_ref(),
            extra_exclude_files: self.extra_exclude_files.clone(),
        };
        let scanned = self
            .store
            .scan_workspace_tree_tracking(directory, &policy, tracked, true)
            .map_err(map_store_err)?;
        let (filtered, oversized) =
            self.filter_oversized(directory, scanned, main_tree.as_ref(), tracked)?;
        let mutations = self.build_mutations_from_scanned(directory, head_tree, &filtered)?;
        let work_tree = self
            .store
            .apply_mutations_deferred(head_tree, &mutations)
            .map_err(map_store_err)?;
        self.store
            .verify_no_ignored_untracked_leaks_tracking(
                directory, &work_tree, &policy, tracked, true,
            )
            .map_err(map_store_err)?;
        Ok((work_tree, oversized))
    }

    fn scan_and_keep_mounted_for_set_aside(
        &self,
        branch: &str,
        directory: &Path,
        mut head: LedgerSnapshot,
        start_tree: &Digest,
    ) -> Result<LedgerSnapshot, WorkspaceError> {
        let (work_tree, oversized) = self.mounted_work_tree(directory, &head.tree)?;

        if work_tree != head.tree {
            let now_ms = self.commit_now_ms();
            let envelope = PublishEnvelope::DefaultV2 {
                actor: self.workspace_agent_actor(),
                message: sanitize_commit_v2_message(
                    &set_aside_kept_message(branch),
                    "spawn: set aside kept",
                ),
            };
            let published = self.publish_branch_envelope(&BranchEnvelopeSpec {
                branch,
                expected_ref: Some(&head.id),
                tree: &work_tree,
                parents: std::slice::from_ref(&head.id),
                envelope: &envelope,
                created_at_ms: now_ms,
                reason: "d6:set_aside_kept",
                is_merge: false,
            })?;
            head = self
                .ledger
                .get_snapshot(&published.snapshot)
                .map_err(map_store_err)?
                .ok_or_else(|| WorkspaceError::Unavailable("kept snapshot vanished".to_string()))?;
        }
        self.make_way_for_start(branch, directory, start_tree, &head, &oversized)?;
        Ok(head)
    }

    fn set_aside_start(
        &self,
        branch: &str,
        head: &LedgerSnapshot,
        start: Option<&str>,
    ) -> Result<LedgerSnapshot, WorkspaceError> {
        let resolved = if let Some(spec) = start {
            let resolved = if let Ok(digest) = Digest::parse(spec) {
                self.ledger
                    .get_snapshot(&digest)
                    .map_err(map_store_err)?
                    .ok_or_else(|| WorkspaceError::Refused {
                        code: "NoSuchFrom".to_string(),
                        message: format!("unknown snapshot {spec}"),
                    })?
            } else if let Ok(oid) = GitOid::parse_hex(spec) {
                self.ledger
                    .get_snapshot_by_oid(&oid)
                    .map_err(map_store_err)?
                    .ok_or_else(|| WorkspaceError::Refused {
                        code: "NoSuchFrom".to_string(),
                        message: format!("unknown commit {spec}"),
                    })?
            } else {
                return Err(WorkspaceError::Refused {
                    code: "NoSuchFrom".to_string(),
                    message: format!("invalid set_aside start {spec:?}"),
                });
            };
            // A set-aside start the caller names by digest or OID must be
            // this project's, exactly like a fork.
            if !self.project_authorizes(&resolved)? {
                return Err(WorkspaceError::Refused {
                    code: "NoSuchFrom".to_string(),
                    message: format!(
                        "set_aside start {spec} is not reachable from {}",
                        self.project
                    ),
                });
            }
            self.require_snapshot_object(&resolved, spec)?;
            resolved
        } else {
            let main_snap = self.main_snapshot()?.ok_or_else(|| {
                WorkspaceError::Unavailable("project main snapshot missing".to_string())
            })?;
            let base_id = find_single_merge_base(&self.store, &main_snap.id, &head.id)
                .map_err(|err| WorkspaceError::Unavailable(err.to_string()))?;
            self.ledger
                .get_snapshot(&base_id)
                .map_err(map_store_err)?
                .ok_or_else(|| {
                    WorkspaceError::Unavailable(format!("missing merge-base snapshot {base_id}"))
                })?
        };

        if !self.is_ancestor(&resolved.id, &head.id)? {
            return Err(WorkspaceError::Refused {
                code: "NotAncestor".to_string(),
                message: format!(
                    "{} is not a commit of branch {branch} (head {})",
                    resolved.git_oid, head.git_oid
                ),
            });
        }
        Ok(resolved)
    }

    fn set_aside_made(
        &self,
        head: &LedgerSnapshot,
        start_tree: &Digest,
        message: &str,
    ) -> Result<Option<SetAside>, WorkspaceError> {
        if head.parents.len() != 1 {
            return Ok(None);
        }
        let kept_id = &head.parents[0];
        let kept_snap = self
            .ledger
            .get_snapshot(kept_id)
            .map_err(map_store_err)?
            .ok_or_else(|| {
                WorkspaceError::Unavailable(format!("missing kept snapshot {kept_id}"))
            })?;
        if kept_snap.tree == *start_tree {
            return Ok(None);
        }
        let raw_commit = self
            .store
            .cas()
            .get_commit_object(&head.id)
            .map_err(map_cas_err)?;
        let actual_msg = commit_object_message_lossy(&raw_commit);
        let expected_msg = sanitize_commit_v2_message(message, "spawn: set aside");
        if actual_msg.trim() != expected_msg.trim() {
            return Ok(None);
        }
        let files = self.diff_tree_paths(&kept_snap.tree, start_tree)?;
        Ok(Some(SetAside::Created {
            commit: CommitId::new(head.git_oid.to_hex())
                .map_err(|err| WorkspaceError::Unavailable(err.to_string()))?,
            kept: CommitId::new(kept_snap.git_oid.to_hex())
                .map_err(|err| WorkspaceError::Unavailable(err.to_string()))?,
            files,
        }))
    }

    fn make_way_for_start(
        &self,
        branch: &str,
        directory: &Path,
        start_tree: &Digest,
        kept: &LedgerSnapshot,
        oversized: &[(TreePath, u64)],
    ) -> Result<(), WorkspaceError> {
        if oversized.is_empty() {
            self.record_oversized(branch, directory, oversized);
            return Ok(());
        }
        let unavailable = |err: AgentFileError| {
            WorkspaceError::Unavailable(format!(
                "make way for files of {} in {branch}: {err}",
                kept.git_oid
            ))
        };
        let start_flat = self.store.flatten_tree(start_tree).map_err(map_store_err)?;
        let mut stay = Vec::new();
        for (path, size) in oversized {
            let in_way = start_flat.get(path.as_bytes()).is_some_and(|e| {
                matches!(
                    e.kind,
                    TreeEntryKind::File | TreeEntryKind::Executable | TreeEntryKind::Symlink
                )
            });
            if !in_way {
                stay.push((path.clone(), *size));
                continue;
            }
            let mut aside = format!("{SET_ASIDE_FILES}/{}/", kept.git_oid).into_bytes();
            aside.extend_from_slice(path.as_bytes());
            rename_within(directory, path, &TreePath::from_bytes(aside)).map_err(unavailable)?;
        }
        self.record_oversized(branch, directory, &stay);
        Ok(())
    }

    #[expect(clippy::too_many_arguments)]
    fn commit_snapshot_cas(
        &self,
        branch: &str,
        expected_old: &Digest,
        snap_id: &Digest,
        tree: &Digest,
        parents: &[Digest],
        git_oid: &GitOid,
        at_ms: i64,
        reason: &str,
    ) -> Result<u64, WorkspaceError> {
        self.store.cas().sync_store().map_err(map_cas_err)?;
        // Reference the canonical id: a concurrent writer may have recorded
        // the same Git commit under another digest first.
        let canonical = self
            .ledger
            .record_snapshot(snap_id, git_oid, tree, parents, &self.project, at_ms)
            .map_err(map_store_err)?;
        let mut synced = true;
        let journal_lock = self.store.lock_refs_journal().map_err(map_store_err)?;
        self.cas_branch_ref_and_journal_locked(
            &BranchRefUpdate {
                ref_name: branch,
                expected: Some(expected_old),
                journal_old: Some(expected_old),
                new_snapshot: &canonical,
                git_oid: *git_oid,
                at_ms,
                reason,
            },
            &mut synced,
            &journal_lock,
        )
    }

    fn follow_moved_branch(
        &self,
        branch: &str,
        directory: &Path,
        merged_tree: &Digest,
        lost: &WorkspaceError,
    ) -> WorkspaceError {
        self.invalidate_stat_cache(branch, Some(directory));
        let followed = self.branch_snapshot(branch).and_then(|opt| {
            let now = opt.ok_or_else(|| {
                WorkspaceError::Unavailable(format!("branch {branch} disappeared"))
            })?;
            apply_two_tree_update(&self.store, directory, merged_tree, &now.tree)?;
            Ok(now.git_oid)
        });
        match followed {
            Ok(now_oid) => WorkspaceError::Unavailable(format!(
                "{lost} (branch moved under the merge; workspace follows head {now_oid})"
            )),
            Err(err) => {
                let marked = self.mark_stale(branch);
                WorkspaceError::Unavailable(format!(
                    "{lost} (branch moved and workspace cannot follow head: {err}; marked stale{})",
                    marked.err().map_or(String::new(), |e| format!(", {e}"))
                ))
            }
        }
    }

    fn is_ancestor(&self, ancestor: &Digest, desc: &Digest) -> Result<bool, WorkspaceError> {
        if ancestor == desc {
            return Ok(true);
        }
        // Fast WAN path: one recursive ledger CTE answers the whole recorded
        // chain (the trait default is the same cycle-safe BFS). This replaces
        // the per-node `get_snapshot` walk over a thousands-commit history.
        if self
            .ledger
            .snapshot_reaches(std::slice::from_ref(desc), ancestor)
            .map_err(map_store_err)?
        {
            return Ok(true);
        }
        // Fallback for chains the ledger closure does not fully record
        // (native CAS commits or missing rows): walk the LOCAL CAS first
        // (filesystem reads, no WAN). Every id of a level is probed before
        // any per-node error is applied, and the collected results are then
        // replayed in strict FIFO `level` order — the same one-id-at-a-time
        // order the original sequential BFS used. A later sibling that is
        // missing from both stores or corrupt in CAS therefore cannot abort
        // the walk before an earlier sibling's parents prove the ancestor.
        let mut seen: HashSet<Digest> = HashSet::new();
        let mut frontier: Vec<Digest> = vec![desc.clone()];
        seen.insert(desc.clone());
        let mut ledger_rows: HashMap<Digest, LedgerSnapshot> = HashMap::new();
        let mut ledger_prefetched = false;
        let mut depth = 0u32;
        while !frontier.is_empty() {
            let level = std::mem::take(&mut frontier);
            // Phase 1: batched CAS probes in level order. Per-node errors are
            // collected alongside the id, never returned early.
            let mut resolved: Vec<(Digest, Result<Vec<Digest>, spawn_cas::CasError>)> =
                Vec::with_capacity(level.len());
            let mut cas_missing: Vec<Digest> = Vec::new();
            for id in &level {
                match self.store.cas().get_commit_object(id) {
                    Ok(commit) => {
                        resolved.push((id.clone(), Ok(commit.parents().to_vec())));
                    }
                    Err(error) if error.is_not_found() => {
                        cas_missing.push(id.clone());
                        resolved.push((id.clone(), Err(error)));
                    }
                    Err(error) => resolved.push((id.clone(), Err(error))),
                }
            }
            // CAS-missing ids are resolved through batched ledger reads. A
            // `None` row is not an error yet: Phase 2 applies the failure in
            // FIFO order, exactly as the per-node walk did. A ledger error on
            // this batch is held the same way (`batch_err` is per level): an
            // earlier CAS-present sibling in this level that already names
            // `ancestor` must return `Ok(true)` before the error is applied
            // to a later sibling.
            let missing_ids: Vec<Digest> = cas_missing
                .iter()
                .filter(|id| !ledger_rows.contains_key(id))
                .cloned()
                .collect();
            let batch_err = if missing_ids.is_empty() {
                None
            } else {
                match self.ledger.snapshots_by_ids(&missing_ids) {
                    Ok(fetched) => {
                        for (id, row) in fetched {
                            ledger_rows.insert(id, row);
                        }
                        None
                    }
                    // Mapped once, up front: Phase 2 returns this for every id
                    // of the failed batch, and a clone does not consume it
                    // before a later sibling of the same batch is reached.
                    Err(err) => Some(map_store_err(err)),
                }
            };
            // A deep stretch of CAS-missing, ledger-recorded commits is one
            // chain: after the second level prefetch the whole closure once
            // so the fallback stays O(1) ledger round trips. The prefetch is
            // optional: a transient ledger error must not abort an ancestry
            // the CAS walk or already-cached rows can still prove.
            if depth >= 2 && !ledger_prefetched && !cas_missing.is_empty() {
                ledger_prefetched = true;
                if let Ok(closure) = self.ledger.reachable_snapshot_rows(&cas_missing) {
                    for (id, row) in closure {
                        ledger_rows.entry(id).or_insert(row);
                    }
                }
            }
            // Phase 2: replay in strict FIFO order — identity check, error
            // application and parent expansion happen one id at a time.
            for (id, cas_result) in resolved {
                if id == *ancestor {
                    return Ok(true);
                }
                let parents = match cas_result {
                    Ok(parents) => parents,
                    Err(cas_error) if cas_error.is_not_found() => {
                        match ledger_rows.get(&id) {
                            Some(row) => row.parents.clone(),
                            None if missing_ids.contains(&id) => match &batch_err {
                                // The id was in this level's failed batch and
                                // has no cached row: the deferred ledger error
                                // applies now, after every earlier sibling has
                                // been inspected.
                                Some(err) => return Err(err.clone()),
                                None => return Err(map_cas_err(cas_error)),
                            },
                            // Absent from both ledger and CAS: preserve the
                            // exact CAS error the previous per-node walk
                            // propagated.
                            None => return Err(map_cas_err(cas_error)),
                        }
                    }
                    Err(cas_error) => return Err(map_cas_err(cas_error)),
                };
                for p in parents {
                    if p == *ancestor {
                        return Ok(true);
                    }
                    if seen.insert(p.clone()) {
                        frontier.push(p.clone());
                    }
                }
            }
            depth += 1;
        }
        Ok(false)
    }

    fn diff_tree_paths(&self, a: &Digest, b: &Digest) -> Result<Vec<String>, WorkspaceError> {
        let changed = self.store.changed_paths(a, b).map_err(map_store_err)?;
        Ok(changed.iter().map(TreePath::shown).collect())
    }

    // ---- Stale tracking ----

    fn stale_path(&self, branch: &str) -> PathBuf {
        self.root.join(".stale").join(branch)
    }

    fn mark_stale(&self, branch: &str) -> Result<(), WorkspaceError> {
        let path = self.stale_path(branch);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                WorkspaceError::Unavailable(format!("create {}: {err}", parent.display()))
            })?;
        }
        fs::write(&path, b"")
            .map_err(|err| WorkspaceError::Unavailable(format!("write {}: {err}", path.display())))
    }

    fn clear_stale(&self, branch: &str) {
        let _ = fs::remove_file(self.stale_path(branch));
    }

    fn is_stale(&self, branch: &str) -> bool {
        self.stale_path(branch).exists()
    }

    fn refuse_stale(&self, branch: &str) -> Result<(), WorkspaceError> {
        if !self.is_stale(branch) {
            return Ok(());
        }
        Err(stale_refusal(branch, None))
    }

    fn keep_stale_locked(&self, branch: &str, directory: &Path) -> Result<(), WorkspaceError> {
        if !self.is_stale(branch) || fs::symlink_metadata(directory).is_err() {
            return Ok(());
        }
        self.keep_stale(branch, directory).map(|_| ())
    }

    fn keep_stale(&self, branch: &str, directory: &Path) -> Result<String, WorkspaceError> {
        let head = self.branch_snapshot(branch)?.ok_or_else(|| {
            WorkspaceError::Unavailable(format!("branch {branch} has no snapshot"))
        })?;
        let main_tree = self.main_snapshot()?.map(|m| m.tree);
        let policy = TrackedSetPolicy {
            base_tree: Some(&head.tree),
            main_tree: main_tree.as_ref(),
            extra_exclude_files: self.extra_exclude_files.clone(),
        };
        let scanned = self
            .store
            .scan_workspace_tree(directory, &policy)
            .map_err(map_store_err)?;
        let (filtered, oversized) =
            self.filter_oversized(directory, scanned, main_tree.as_ref(), &[])?;
        self.record_oversized(branch, directory, &oversized);
        let mutations = self.build_mutations_from_scanned(directory, &head.tree, &filtered)?;
        let stale_tree = self
            .store
            .apply_mutations_deferred(&head.tree, &mutations)
            .map_err(map_store_err)?;

        let stale_ref_name = format!("wip/stale/{branch}");
        let prev = self.branch_snapshot(&stale_ref_name)?;
        if let Some(prev_snap) = &prev
            && prev_snap.tree == stale_tree
        {
            return Ok(prev_snap.git_oid.to_hex());
        }
        let mut parents = vec![head.id.clone()];
        if let Some(prev_snap) = &prev
            && prev_snap.id != head.id
        {
            parents.push(prev_snap.id.clone());
        }
        let now_ms = self.commit_now_ms();
        let actor = self.workspace_agent_actor();
        let intent = CommitIntent {
            origin: CommitOrigin::Work {
                change: WorkChange::Edit,
                boundary: WorkBoundary::Checkpoint,
            },
            task_id: None,
            transcript_ref: None,
            message: sanitize_commit_v2_message(
                &format!("spawn: stale workspace of {branch}, kept off the branch"),
                "spawn: keep stale workspace",
            ),
        };
        let published = self
            .store
            .publish_commit_v2(
                self.ledger.as_ref(),
                &PublishCommitV2Request {
                    project: &self.project,
                    ref_name: &stale_ref_name,
                    kind: D6RefKind::Wip,
                    expected_ref: prev.as_ref().map(|p| &p.id),
                    tree: &stale_tree,
                    parents: &parents,
                    created_at_ms: now_ms,
                    actor: &actor,
                    intent: &intent,
                    git_compat_body: None,
                    reason: "d6:keep_stale",
                    landing_task_id: None,
                },
            )
            .map_err(map_store_err)?;
        Ok(published.git_oid.to_hex())
    }

    // ---- Pending merge & main copies ----

    fn pending_path(&self, branch: &str) -> PathBuf {
        self.root.join(".merge").join(branch)
    }

    fn pending_merge(&self, branch: &str) -> Option<D6PendingMerge> {
        let bytes = fs::read(self.pending_path(branch)).ok()?;
        let mut fields = nul_fields(&bytes);
        if fields.next()? != PENDING_TAG.as_bytes() {
            return None;
        }
        let main = Digest::parse(std::str::from_utf8(fields.next()?).ok()?).ok()?;
        let written_over = Digest::parse(std::str::from_utf8(fields.next()?).ok()?).ok()?;
        Some(D6PendingMerge {
            main,
            written_over,
            files: fields.map(TreePath::from_bytes).collect(),
        })
    }

    fn write_pending(
        &self,
        branch: &str,
        main: &Digest,
        head: &Digest,
        files: &[TreePath],
    ) -> Result<(), WorkspaceError> {
        let path = self.pending_path(branch);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                WorkspaceError::Unavailable(format!("create {}: {err}", parent.display()))
            })?;
        }
        let mut payload = format!("{PENDING_TAG}\0{main}\0{head}\0").into_bytes();
        for f in files {
            payload.extend_from_slice(f.as_bytes());
            payload.push(0);
        }
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        fs::write(&tmp, payload).map_err(|err| {
            WorkspaceError::Unavailable(format!("write {}: {err}", tmp.display()))
        })?;
        fs::rename(&tmp, &path)
            .map_err(|err| WorkspaceError::Unavailable(format!("rename {}: {err}", path.display())))
    }

    fn clear_pending(&self, branch: &str) {
        let _ = fs::remove_file(self.pending_path(branch));
    }

    fn settle_pending(&self, branch: &str) {
        let carried = self.pending_merge(branch).is_some_and(|pending| {
            let Ok(Some(head)) = self.branch_snapshot(branch) else {
                return false;
            };
            head.id != pending.written_over
                && matches!(self.is_ancestor(&pending.written_over, &head.id), Ok(true))
                && matches!(self.is_ancestor(&pending.main, &head.id), Ok(false))
        });
        if !carried {
            self.clear_pending(branch);
        }
    }

    // ---- Fast-forward marker ----

    /// Where `branch`'s fast-forward marker lives: `None` for a name that
    /// is no plain branch name (it never names a path outside the root).
    fn fast_forward_path(&self, branch: &str) -> Option<PathBuf> {
        (is_plain_name(branch) && !branch.starts_with('-'))
            .then(|| self.root.join(".fast-forward").join(branch))
    }

    /// `branch`'s fast-forward marker ([`Self::fast_forward_branch`]), if
    /// one was left: one that cannot be read or parsed is an error (failing
    /// closed), never taken for none.
    fn fast_forward_marker(&self, branch: &str) -> Result<Option<FastForward>, WorkspaceError> {
        let Some(path) = self.fast_forward_path(branch) else {
            return Err(WorkspaceError::Unavailable(format!(
                "invalid branch name {branch}"
            )));
        };
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(WorkspaceError::Unavailable(format!(
                    "read {}: {err}",
                    path.display()
                )));
            }
        };
        let corrupt = || WorkspaceError::Unavailable(format!("{} is corrupt", path.display()));
        let mut fields = nul_fields(&bytes);
        if fields.next() != Some(FAST_FORWARD_TAG.as_bytes()) {
            return Err(corrupt());
        }
        let digest = |field: Option<&[u8]>| {
            field
                .and_then(|field| std::str::from_utf8(field).ok())
                .and_then(|text| Digest::parse(text).ok())
                .ok_or_else(corrupt)
        };
        let run = |field: Option<&[u8]>| {
            field
                .and_then(|field| std::str::from_utf8(field).ok())
                .filter(|run| is_run_id(run))
                .map(str::to_string)
                .ok_or_else(corrupt)
        };
        let mut marker = FastForward {
            from_head: digest(fields.next())?,
            from_tree: digest(fields.next())?,
            target_head: digest(fields.next())?,
            target_tree: digest(fields.next())?,
            run_id: run(fields.next().and_then(|field| field.strip_prefix(b"run:")))?,
            prior_trees: Vec::new(),
            prior_run_ids: Vec::new(),
        };
        for field in fields {
            if let Some(tree) = field.strip_prefix(b"tree:") {
                marker.prior_trees.push(digest(Some(tree))?);
            } else if let Some(prior) = field.strip_prefix(b"prior-run:") {
                marker.prior_run_ids.push(run(Some(prior))?);
            } else {
                return Err(corrupt());
            }
        }
        Ok(Some(marker))
    }

    /// Write `branch`'s fast-forward marker, synced to disk before it is
    /// renamed into place, before the workspace changes; its temporary file
    /// is removed when writing it fails.
    fn write_fast_forward(&self, branch: &str, marker: &FastForward) -> Result<(), WorkspaceError> {
        let Some(path) = self.fast_forward_path(branch) else {
            return Err(WorkspaceError::Unavailable(format!(
                "invalid branch name {branch}"
            )));
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                WorkspaceError::Unavailable(format!("create {}: {err}", parent.display()))
            })?;
        }
        let fields: Vec<String> = [
            FAST_FORWARD_TAG.to_string(),
            marker.from_head.to_string(),
            marker.from_tree.to_string(),
            marker.target_head.to_string(),
            marker.target_tree.to_string(),
            format!("run:{}", marker.run_id),
        ]
        .into_iter()
        .chain(marker.prior_trees.iter().map(|tree| format!("tree:{tree}")))
        .chain(
            marker
                .prior_run_ids
                .iter()
                .map(|run| format!("prior-run:{run}")),
        )
        .collect();
        let mut payload = fields.join("\0");
        payload.push('\0');
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        let written = fs::File::create(&tmp).and_then(|mut file| {
            io::Write::write_all(&mut file, payload.as_bytes())?;
            file.sync_all()
        });
        if let Err(err) = written.and_then(|()| fs::rename(&tmp, &path)) {
            let _ = fs::remove_file(&tmp);
            return Err(WorkspaceError::Unavailable(format!(
                "write {}: {err}",
                path.display()
            )));
        }
        Ok(())
    }

    fn clear_fast_forward(&self, branch: &str) {
        if let Some(path) = self.fast_forward_path(branch) {
            let _ = fs::remove_file(path);
        }
    }

    /// Remove what a write a crash cut short left beside the entries the
    /// fast-forwards `marker` records change: only files and links named
    /// after one of its runs ([`write_temp_path`], [`FastForward::runs`]),
    /// never a directory, never anything else, and only in directories of
    /// the workspace reached through no link ([`real_directory_within`]),
    /// so the workspace is read for what it holds.
    fn sweep_fast_forward_temps(
        &self,
        directory: &Path,
        marker: &FastForward,
    ) -> Result<(), WorkspaceError> {
        let trees = marker
            .trees()
            .map(|tree| self.store.flatten_tree(tree).map_err(map_store_err))
            .collect::<Result<Vec<_>, _>>()?;
        let Some((from, others)) = trees.split_first() else {
            return Ok(());
        };
        let mut parents = BTreeSet::new();
        for key in trees.iter().flat_map(BTreeMap::keys) {
            if others.iter().all(|tree| tree.get(key) == from.get(key)) {
                continue;
            }
            let path = TreePath::from_bytes(key.clone());
            if path.is_safe()
                && let Some(parent) = path.as_path().parent()
            {
                parents.insert(parent.to_path_buf());
            }
        }
        let prefixes: Vec<String> = marker.runs().map(write_temp_prefix).collect();
        for parent in parents {
            let Some(parent) = real_directory_within(directory, &parent) else {
                continue;
            };
            let Ok(entries) = fs::read_dir(&parent) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                let ours = prefixes
                    .iter()
                    .any(|prefix| name.as_bytes().starts_with(prefix.as_bytes()));
                let leaf = entry
                    .file_type()
                    .is_ok_and(|kind| kind.is_file() || kind.is_symlink());
                if ours && leaf {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        Ok(())
    }

    fn shortest_markers(
        &self,
        sources: &[Digest],
        paths: &[TreePath],
    ) -> Result<Vec<(TreePath, usize)>, WorkspaceError> {
        let mut out: Vec<(TreePath, usize)> = paths
            .iter()
            .map(|p| (p.clone(), CONFLICT_MARKER_SIZE))
            .collect();
        if paths.is_empty() {
            return Ok(out);
        }
        for source_snap in sources {
            let tree = self.snapshot_tree(source_snap)?;
            let flat = self.store.flatten_tree(&tree).map_err(map_store_err)?;
            let root_attrs = if let Some(entry) = flat.get(b".gitattributes".as_slice())
                && let Some(digest) = entry.digest()
            {
                let raw = self.store.cas().read_blob(&digest).map_err(map_cas_err)?;
                Some(
                    GitAttributes::from_root_str(&String::from_utf8_lossy(&raw), &[])
                        .map_err(map_store_err)?,
                )
            } else {
                None
            };
            if let Some(attrs) = &root_attrs {
                for (path, shortest) in &mut out {
                    let pa = attrs.resolve_path(path.as_bytes());
                    *shortest = (*shortest).min(pa.conflict_marker_size);
                }
            }
            for (path, shortest) in &mut out {
                // Evaluate nested ancestor `.gitattributes` in `main` tree if any exist.
                let bytes = path.as_bytes();
                let mut offset = 0;
                while let Some(pos) = bytes[offset..].iter().position(|&b| b == b'/') {
                    let dir = &bytes[..offset + pos];
                    let mut attr_path = Vec::with_capacity(dir.len() + 15);
                    attr_path.extend_from_slice(dir);
                    attr_path.extend_from_slice(b"/.gitattributes");
                    if let Some(entry) = flat.get(&attr_path)
                        && let Some(digest) = entry.digest()
                    {
                        let raw = self.store.cas().read_blob(&digest).map_err(map_cas_err)?;
                        let nested =
                            GitAttributes::from_root_str(&String::from_utf8_lossy(&raw), &[])
                                .map_err(map_store_err)?;
                        let scoped = &bytes[offset + pos + 1..];
                        let pa = nested.resolve_path(scoped);
                        *shortest = (*shortest).min(pa.conflict_marker_size);
                    }
                    offset += pos + 1;
                }
            }
        }
        Ok(out)
    }

    fn copies_path(&self, branch: &str) -> PathBuf {
        self.root.join(".main-copies").join(branch)
    }

    fn read_main_copies(&self, branch: &str) -> Option<(String, Vec<TreePath>)> {
        let bytes = fs::read(self.copies_path(branch)).ok()?;
        let mut fields = nul_fields(&bytes);
        if fields.next()? != COPIES_TAG.as_bytes() {
            return None;
        }
        let main = std::str::from_utf8(fields.next()?).ok()?.to_string();
        if Digest::parse(&main).is_err() {
            return None;
        }
        Some((main, fields.map(TreePath::from_bytes).collect()))
    }

    fn clear_main_copies(&self, branch: &str) {
        let _ = fs::remove_file(self.copies_path(branch));
    }

    fn copy_mains_versions(
        &self,
        branch: &str,
        directory: &Path,
        main_id: &Digest,
        main_tree: &Digest,
        files: &[TreePath],
    ) -> Result<(), WorkspaceError> {
        let flat = self.store.flatten_tree(main_tree).map_err(map_store_err)?;
        let mut copied = Vec::new();
        for file in files {
            if let Some(entry) = flat.get(file.as_bytes())
                && matches!(entry.kind, TreeEntryKind::File | TreeEntryKind::Executable)
                && let Some(digest) = entry.digest()
            {
                let bytes = self.store.cas().read_blob(&digest).map_err(map_cas_err)?;
                let mut copy = format!("{MAIN_COPIES}/").into_bytes();
                copy.extend_from_slice(file.as_bytes());
                replace_with(directory, &TreePath::from_bytes(copy), &bytes).map_err(|err| {
                    WorkspaceError::Unavailable(format!("copy main {file}: {err}"))
                })?;
                copied.push(file);
            }
        }
        self.record_main_copies(branch, main_id, &copied)
    }

    fn record_main_copies(
        &self,
        branch: &str,
        main_id: &Digest,
        copied: &[&TreePath],
    ) -> Result<(), WorkspaceError> {
        let path = self.copies_path(branch);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                WorkspaceError::Unavailable(format!("create {}: {err}", parent.display()))
            })?;
        }
        let mut text = format!("{COPIES_TAG}\0{main_id}\0").into_bytes();
        for f in copied {
            text.extend_from_slice(f.as_bytes());
            text.push(0);
        }
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        fs::write(&tmp, text).map_err(|err| {
            WorkspaceError::Unavailable(format!("write {}: {err}", tmp.display()))
        })?;
        fs::rename(&tmp, &path)
            .map_err(|err| WorkspaceError::Unavailable(format!("rename {}: {err}", path.display())))
    }

    fn follow_main_copies(
        &self,
        branch: &str,
        main_id: &Digest,
        conflicts: &[crate::merkle_merge::MergeConflict],
        marked: bool,
    ) -> Result<(), WorkspaceError> {
        let Some((recorded, _)) = self.read_main_copies(branch) else {
            return Ok(());
        };
        if recorded != main_id.to_string() || marked {
            self.clear_main_copies(branch);
        }
        if marked {
            return Ok(());
        }
        let main_tree = self.snapshot_tree(main_id)?;
        let flat = self.store.flatten_tree(&main_tree).map_err(map_store_err)?;
        let mut copied = Vec::new();
        for c in conflicts {
            if let Some(entry) = flat.get(c.path.as_bytes())
                && matches!(entry.kind, TreeEntryKind::File | TreeEntryKind::Executable)
            {
                copied.push(&c.path);
            }
        }
        self.record_main_copies(branch, main_id, &copied)
    }

    fn restore_main_copies(&self, branch: &str, directory: &Path) -> Result<(), WorkspaceError> {
        let Some((main_str, files)) = self.read_main_copies(branch) else {
            return Ok(());
        };
        let Ok(main_id) = Digest::parse(&main_str) else {
            self.clear_main_copies(branch);
            return Ok(());
        };
        if let Ok(Some(head)) = self.branch_snapshot(branch)
            && matches!(self.is_ancestor(&main_id, &head.id), Ok(true))
        {
            self.clear_main_copies(branch);
            return Ok(());
        }
        let main_tree = self.snapshot_tree(&main_id)?;
        let flat = self.store.flatten_tree(&main_tree).map_err(map_store_err)?;
        for file in &files {
            if let Some(entry) = flat.get(file.as_bytes())
                && matches!(entry.kind, TreeEntryKind::File | TreeEntryKind::Executable)
                && let Some(digest) = entry.digest()
            {
                let bytes = self.store.cas().read_blob(&digest).map_err(map_cas_err)?;
                let mut copy = format!("{MAIN_COPIES}/").into_bytes();
                copy.extend_from_slice(file.as_bytes());
                replace_with(directory, &TreePath::from_bytes(copy), &bytes)
                    .map_err(|err| WorkspaceError::Unavailable(format!("restore {file}: {err}")))?;
            }
        }
        Ok(())
    }

    // ---- Oversized tracking & notices ----

    fn oversized_path(&self, branch: &str) -> PathBuf {
        oversized_file(&self.root, branch)
    }

    fn read_oversized(&self, branch: &str) -> BTreeMap<TreePath, Oversized> {
        if !is_plain_name(branch) {
            return BTreeMap::new();
        }
        let Ok(bytes) = fs::read(self.oversized_path(branch)) else {
            return BTreeMap::new();
        };
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > OVERSIZED_RECORD_LIMIT {
            return BTreeMap::new();
        }
        parse_oversized(&bytes)
    }

    fn write_oversized(&self, branch: &str, record: &BTreeMap<TreePath, Oversized>) {
        let path = self.oversized_path(branch);
        if record.is_empty() {
            let _ = fs::remove_file(&path);
            return;
        }
        let bytes = encode_oversized(record);
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        if fs::write(&tmp, bytes).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }

    fn record_oversized(&self, branch: &str, directory: &Path, oversized: &[(TreePath, u64)]) {
        if oversized.is_empty() && fs::symlink_metadata(self.oversized_path(branch)).is_err() {
            return;
        }
        let before = self.read_oversized(branch);
        let written = fs::metadata(self.oversized_path(branch))
            .and_then(|meta| meta.modified())
            .ok();
        let record: BTreeMap<TreePath, Oversized> = oversized
            .iter()
            .map(|(path, size)| {
                let earlier = before.get(path);
                let told = earlier.is_some_and(|e| e.told);
                let digest = oversized_digest(directory, path, *size, earlier, written);
                (
                    path.clone(),
                    Oversized {
                        size: *size,
                        told,
                        digest,
                    },
                )
            })
            .collect();
        if record != before {
            self.write_oversized(branch, &record);
        }
    }

    fn oversized_notice(&self, path: &TreePath, size: u64) -> String {
        oversized_notice_message(path, size, self.max_file_bytes)
    }

    fn untold_oversized(&self, branch: &str) -> Vec<String> {
        self.read_oversized(branch)
            .iter()
            .filter(|(_, e)| !e.told)
            .map(|(path, e)| self.oversized_notice(path, e.size))
            .collect()
    }

    fn oversized_told(&self, branch: &str, notices: &[String]) {
        let Ok(_lock) = self.lock_branch(branch) else {
            return;
        };
        let mut record = self.read_oversized(branch);
        let mut changed = false;
        for (path, entry) in &mut record {
            if !entry.told && notices.contains(&self.oversized_notice(path, entry.size)) {
                entry.told = true;
                changed = true;
            }
        }
        if changed {
            self.write_oversized(branch, &record);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct D6PendingMerge {
    main: Digest,
    written_over: Digest,
    files: Vec<TreePath>,
}

impl<L: RefLedger> D6Workspace<L> {
    fn is_l1_dir(&self, directory: &Path) -> bool {
        self.l1_policy
            .as_ref()
            .is_some_and(|p| directory.starts_with(&p.tmpfs_root))
    }

    fn l1_branch_dir_if_matches(&self, branch: &str, directory: &Path) -> Option<PathBuf> {
        let policy = self.l1_policy.as_ref()?;
        if !is_plain_name(branch) {
            return None;
        }
        let expected = canonical_root(&policy.tmpfs_root).join(branch);
        (directory == expected).then_some(expected)
    }

    fn active_workspace_dir(&self, branch: &str) -> PathBuf {
        if let Some(acc) = self.l1_accounting(branch)
            && acc.workspace_dir.is_dir()
        {
            return acc.workspace_dir;
        }
        let disk_dir = self.root.join(branch);
        if disk_dir.is_dir() {
            return disk_dir;
        }
        if let Some(policy) = &self.l1_policy {
            let l1_dir = canonical_root(&policy.tmpfs_root).join(branch);
            if l1_dir.is_dir() {
                return l1_dir;
            }
        }
        disk_dir
    }

    fn remove_workspace_tree(directory: &Path, label: &str) -> Result<(), WorkspaceError> {
        match fs::remove_dir_all(directory) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                crate::reflink::target_cache::remove_tree_forced(directory);
                match fs::remove_dir_all(directory) {
                    Ok(()) => Ok(()),
                    Err(retry) if retry.kind() == io::ErrorKind::NotFound => Ok(()),
                    Err(retry) => Err(WorkspaceError::Unavailable(format!(
                        "{label} {}: {retry}",
                        directory.display()
                    ))),
                }
            }
            Err(err) => Err(WorkspaceError::Unavailable(format!(
                "{label} {}: {err}",
                directory.display()
            ))),
        }
    }

    fn remove_counterpart_dir_if_exists(
        &self,
        branch: &str,
        installed_dir: &Path,
    ) -> Result<(), WorkspaceError> {
        let Some(policy) = &self.l1_policy else {
            return Ok(());
        };
        let disk_dir = self.root.join(branch);
        let l1_dir = canonical_root(&policy.tmpfs_root).join(branch);
        let other = if installed_dir == l1_dir {
            disk_dir
        } else {
            l1_dir
        };
        Self::remove_workspace_tree(&other, "clean counterpart")
    }

    fn mount_layer_with_l1_fallback(
        &self,
        branch: &str,
        head: &LedgerSnapshot,
        layer_dir: &Path,
        ready: &dyn Fn() -> Result<(), String>,
    ) -> Result<WorkspaceId, WorkspaceError> {
        if let Some((tmpfs_base, est_bytes, quota_bytes)) =
            self.try_reserve_l1_for_mount(branch, &head.tree)?
        {
            match self.stage_and_install_in_base(&tmpfs_base, branch, head, layer_dir, ready) {
                Ok(ws_id) => {
                    let actual_used =
                        measure_dir_bytes(Path::new(ws_id.path())).unwrap_or(est_bytes);
                    self.confirm_l1_mounted(
                        branch,
                        PathBuf::from(ws_id.path()),
                        quota_bytes,
                        actual_used.max(est_bytes),
                        actual_used,
                    );
                    return Ok(ws_id);
                }
                Err(WorkspaceError::Refused { code, message }) => {
                    self.release_l1_branch(branch);
                    return Err(WorkspaceError::Refused { code, message });
                }
                Err(err) => {
                    self.record_l1_tmpfs_failure_fallback(branch, err.to_string());
                }
            }
        }
        self.stage_and_install_in_base(&self.root.clone(), branch, head, layer_dir, ready)
    }

    fn stage_and_install_in_base(
        &self,
        base_root: &Path,
        branch: &str,
        head: &LedgerSnapshot,
        layer_dir: &Path,
        ready: &dyn Fn() -> Result<(), String>,
    ) -> Result<WorkspaceId, WorkspaceError> {
        let staged = Self::staging_path_in(base_root, branch, "staged")?;
        if let Err(err) = clone_layer_to_writable(layer_dir, &staged) {
            let _ = fs::remove_dir_all(&staged);
            return Err(err);
        }
        let locks_dir = self.locks_dir();
        let _ = crate::reflink::target_cache::seed_warm_target(
            &self.root,
            &locks_dir,
            &self.store,
            &staged,
            &head.tree,
        );
        let res = self.install_staged_mount_in(base_root, branch, &head.id, &staged, ready);
        if res.is_err() {
            let _ = Self::remove_workspace_tree(&staged, "cleanup staged");
        }
        res
    }

    fn try_reserve_l1_for_mount(
        &self,
        branch: &str,
        tree: &Digest,
    ) -> Result<Option<(PathBuf, u64, u64)>, WorkspaceError> {
        let Some(policy) = &self.l1_policy else {
            return Ok(None);
        };
        let tmpfs_root = canonical_root(&policy.tmpfs_root);
        let disk_dir = self.root.join(branch);
        let budget_bytes = policy.budget_bytes();
        let quota_bytes = policy.workspace_quota_bytes();
        if budget_bytes == 0 || quota_bytes == 0 {
            self.record_l1_fallback(branch, disk_dir, L1FallbackReason::Disabled);
            return Ok(None);
        }

        let estimated = self.estimate_tree_bytes(tree)?;
        let requested = estimated.max(1);
        if !self.check_l1_host_and_quota(
            policy,
            branch,
            &tmpfs_root,
            &disk_dir,
            estimated,
            requested,
            quota_bytes,
        ) {
            return Ok(None);
        }

        let mut guard = self
            .l1_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let prev_for_branch = guard
            .active
            .get(branch)
            .map_or(0, |a| a.used_bytes.max(a.baseline_bytes));
        let other_used = guard.total_reserved_bytes().saturating_sub(prev_for_branch);
        if other_used.saturating_add(estimated) > budget_bytes {
            guard.active.remove(branch);
            guard.admissions.insert(
                branch.to_string(),
                L1Admission::FallbackDisk {
                    workspace_dir: disk_dir,
                    reason: L1FallbackReason::BudgetExceeded {
                        used_bytes: other_used,
                        requested_bytes: estimated,
                        budget_bytes,
                    },
                },
            );
            return Ok(None);
        }

        let now_ms = self.now_ms();
        let workspace_dir = tmpfs_root.join(branch);
        guard.active.insert(
            branch.to_string(),
            L1WorkspaceAccounting {
                branch: branch.to_string(),
                workspace_dir: workspace_dir.clone(),
                quota_bytes,
                baseline_bytes: estimated,
                used_bytes: estimated,
                dirty_bytes: 0,
                last_flush_ms: now_ms,
                flush_count: 0,
            },
        );
        guard.admissions.insert(
            branch.to_string(),
            L1Admission::AdmittedTmpfs {
                workspace_dir,
                quota_bytes,
                estimated_bytes: estimated,
            },
        );
        Ok(Some((tmpfs_root, estimated, quota_bytes)))
    }

    #[expect(clippy::too_many_arguments)]
    fn check_l1_host_and_quota(
        &self,
        policy: &L1TmpfsPolicy,
        branch: &str,
        tmpfs_root: &Path,
        disk_dir: &Path,
        estimated: u64,
        requested: u64,
        quota_bytes: u64,
    ) -> bool {
        let Some(sample) = (self.l1_memory_probe)(tmpfs_root) else {
            self.record_l1_fallback(branch, disk_dir.to_path_buf(), L1FallbackReason::Disabled);
            return false;
        };
        let reserve_floor = policy.host_reserve_bytes(sample.total_bytes);
        if sample.available_bytes < reserve_floor
            || sample.available_bytes.saturating_sub(requested) < reserve_floor
        {
            self.record_l1_fallback(
                branch,
                disk_dir.to_path_buf(),
                L1FallbackReason::HostMemoryBelowReserve {
                    available_bytes: sample.available_bytes,
                    reserve_floor_bytes: reserve_floor,
                    requested_bytes: requested,
                },
            );
            return false;
        }
        if let Some(fs_avail) = sample.tmpfs_available_bytes
            && fs_avail < requested
        {
            self.record_l1_fallback(
                branch,
                disk_dir.to_path_buf(),
                L1FallbackReason::TmpfsFreeSpaceInsufficient {
                    available_bytes: fs_avail,
                    requested_bytes: requested,
                },
            );
            return false;
        }
        if estimated > quota_bytes {
            self.record_l1_fallback(
                branch,
                disk_dir.to_path_buf(),
                L1FallbackReason::BudgetExceeded {
                    used_bytes: 0,
                    requested_bytes: estimated,
                    budget_bytes: quota_bytes,
                },
            );
            return false;
        }
        true
    }

    fn record_l1_fallback(&self, branch: &str, disk_dir: PathBuf, reason: L1FallbackReason) {
        let mut guard = self
            .l1_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.active.remove(branch);
        guard.admissions.insert(
            branch.to_string(),
            L1Admission::FallbackDisk {
                workspace_dir: disk_dir,
                reason,
            },
        );
    }

    fn confirm_l1_mounted(
        &self,
        branch: &str,
        workspace_dir: PathBuf,
        quota_bytes: u64,
        reserved_baseline: u64,
        actual_used: u64,
    ) {
        let now_ms = self.now_ms();
        let mut guard = self
            .l1_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = guard.active.get_mut(branch) {
            entry.workspace_dir = workspace_dir;
            entry.quota_bytes = quota_bytes;
            entry.baseline_bytes = reserved_baseline;
            entry.used_bytes = actual_used;
            entry.dirty_bytes = actual_used.saturating_sub(reserved_baseline);
            entry.last_flush_ms = now_ms;
        }
    }

    fn record_l1_tmpfs_failure_fallback(&self, branch: &str, detail: String) {
        let disk_dir = self.root.join(branch);
        self.record_l1_fallback(
            branch,
            disk_dir,
            L1FallbackReason::TmpfsUnavailable { detail },
        );
    }

    fn release_l1_branch(&self, branch: &str) {
        self.l1_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .remove(branch);
    }

    fn update_l1_usage_from_scan(&self, branch: &str, directory: &Path, measured_bytes: u64) {
        if !self.is_l1_dir(directory) {
            return;
        }
        let mut guard = self
            .l1_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = guard.active.get_mut(branch) {
            entry.used_bytes = measured_bytes;
            entry.dirty_bytes = measured_bytes.saturating_sub(entry.baseline_bytes);
        }
    }

    fn demote_l1_dir_to_disk(
        &self,
        branch: &str,
        l1_dir: &Path,
    ) -> Result<WorkspaceId, WorkspaceError> {
        let _lock = self.lock_branch(branch)?;
        let disk_dir = self.root.join(branch);
        let disk_staged = Self::staging_path_in(&self.root, branch, "demote")?;
        if let Err(err) = clone_layer_to_writable(l1_dir, &disk_staged) {
            let _ = fs::remove_dir_all(&disk_staged);
            return Err(err);
        }
        if let Err(err) = Self::replace_workspace_in(&self.root, branch, &disk_staged, &disk_dir) {
            let _ = fs::remove_dir_all(&disk_staged);
            return Err(err);
        }
        Self::remove_workspace_tree(l1_dir, "reclaim l1")?;
        self.invalidate_stat_cache(branch, Some(l1_dir));
        self.record_l1_fallback(
            branch,
            disk_dir.clone(),
            L1FallbackReason::TmpfsUnavailable {
                detail: "demoted from L1 tmpfs to disk after pressure flush".to_string(),
            },
        );
        WorkspaceId::new(format!("{branch}:{}", disk_dir.display()))
            .map_err(|err| WorkspaceError::Unavailable(err.to_string()))
    }

    fn estimate_tree_bytes(&self, tree: &Digest) -> Result<u64, WorkspaceError> {
        let map = self.flatten_tree_cached(tree)?;
        Ok(map.values().fold(0_u64, |acc, entry| {
            acc.saturating_add(match entry.kind {
                TreeEntryKind::File | TreeEntryKind::Executable | TreeEntryKind::Symlink => {
                    entry.size
                }
                TreeEntryKind::Dir | TreeEntryKind::Gitlink => 0,
            })
        }))
    }

    fn flatten_tree_cached(&self, tree: &Digest) -> Result<FlatTreeMap, WorkspaceError> {
        self.store.flatten_tree_arc(tree).map_err(map_store_err)
    }

    fn is_verified_clean(&self, tree: &Digest, main_tree: Option<&Digest>) -> bool {
        let key = (tree.clone(), main_tree.cloned());
        self.verified_clean
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|item| item == &key)
    }

    fn mark_verified_clean(&self, tree: &Digest, main_tree: Option<&Digest>) {
        let key = (tree.clone(), main_tree.cloned());
        let mut cache = self
            .verified_clean
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !cache.contains(&key) {
            if cache.len() >= VERIFIED_CLEAN_CAP {
                cache.pop_front();
            }
            cache.push_back(key);
        }
    }

    fn invalidate_stat_cache(&self, branch: &str, directory: Option<&Path>) {
        let mut cache = self
            .stat_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match directory {
            Some(dir) => {
                cache.remove(&(branch.to_string(), dir.to_path_buf()));
            }
            None => cache.retain(|(b, _), _| b != branch),
        }
    }

    fn probe_fs_fence_for(&self, directory: &Path) -> (i64, i64) {
        let probe_dir = if let Some(policy) = &self.l1_policy
            && directory.starts_with(&policy.tmpfs_root)
        {
            policy.tmpfs_root.join(D6_META_DIR).join(LOCKS_SUBDIR)
        } else {
            self.locks_dir()
        };
        let _ = fs::create_dir_all(&probe_dir);
        let probe = probe_dir.join(format!(
            ".fence-{}-{}",
            std::process::id(),
            D6_STAGE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        if fs::write(&probe, b"").is_ok() {
            let meta_ts = fs::symlink_metadata(&probe)
                .map(|m| (m.ctime(), m.ctime_nsec()).max((m.mtime(), m.mtime_nsec())));
            let _ = fs::remove_file(&probe);
            if let Ok(ts) = meta_ts {
                return ts;
            }
        }
        let dur = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        (
            i64::try_from(dur.as_secs()).unwrap_or(i64::MAX),
            i64::from(dur.subsec_nanos()),
        )
    }
}

/// Probe current host RAM (`MemTotal` / `MemAvailable` from `/proc/meminfo`) and `tmpfs_root`
/// available capacity (`statvfs`).
fn probe_host_memory(tmpfs_root: &Path) -> Option<HostMemorySample> {
    let meminfo = fs::read_to_string("/proc/meminfo").ok()?;
    let (total_bytes, available_bytes) = parse_proc_meminfo_bytes(&meminfo)?;
    let tmpfs_available_bytes = probe_fs_available_bytes(tmpfs_root);
    Some(HostMemorySample {
        total_bytes,
        available_bytes,
        tmpfs_available_bytes,
    })
}

/// Parse `(MemTotal, MemAvailable)` in bytes from `/proc/meminfo` contents.
fn parse_proc_meminfo_bytes(contents: &str) -> Option<(u64, u64)> {
    let mut total_kb = None;
    let mut avail_kb = None;
    for line in contents.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kb = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok());
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail_kb = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok());
        }
    }
    Some((
        total_kb?.saturating_mul(1024),
        avail_kb?.saturating_mul(1024),
    ))
}

#[expect(clippy::useless_conversion)]
fn probe_fs_available_bytes(path: &Path) -> Option<u64> {
    let existing = path.ancestors().find(|a| a.exists())?;
    let stat = rustix::fs::statvfs(existing).ok()?;
    let bavail = u64::try_from(stat.f_bavail).ok()?;
    let frsize = u64::try_from(stat.f_frsize).ok()?;
    Some(bavail.saturating_mul(frsize))
}

fn measure_dir_bytes(root: &Path) -> Result<u64, WorkspaceError> {
    let mut total = 0_u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(it) => it,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(WorkspaceError::Unavailable(format!(
                    "read {}: {err}",
                    dir.display()
                )));
            }
        };
        for entry_res in entries {
            let entry = entry_res.map_err(|err| {
                WorkspaceError::Unavailable(format!("read entry {}: {err}", dir.display()))
            })?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).map_err(|err| {
                WorkspaceError::Unavailable(format!("stat {}: {err}", path.display()))
            })?;
            if meta.file_type().is_dir() {
                stack.push(path);
            } else if meta.file_type().is_file() || meta.file_type().is_symlink() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    Ok(total)
}

fn system_now_ms() -> i64 {
    let dur = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(dur.as_millis()).unwrap_or(i64::MAX)
}

fn map_store_err(err: D6StoreError) -> WorkspaceError {
    match err {
        D6StoreError::IgnoredLeak { path, rule } => WorkspaceError::Refused {
            code: "TrackedSetLeak".to_string(),
            message: format!("untracked ignored file {path:?} matched {rule:?}"),
        },
        other => WorkspaceError::Unavailable(other.to_string()),
    }
}

#[expect(clippy::needless_pass_by_value)]
fn map_cas_err(err: spawn_cas::CasError) -> WorkspaceError {
    WorkspaceError::Unavailable(err.to_string())
}

fn sanitize_actor_token(raw: &str, fallback: &str) -> String {
    let mut cleaned: String = raw
        .trim()
        .chars()
        .map(|ch| if ch.is_control() { '-' } else { ch })
        .collect();
    cleaned = cleaned.trim().to_string();
    if cleaned.len() > 256 {
        let mut end = 256;
        while !cleaned.is_char_boundary(end) {
            end -= 1;
        }
        cleaned.truncate(end);
        cleaned = cleaned.trim().to_string();
    }
    if cleaned.is_empty() {
        fallback.to_string()
    } else {
        cleaned
    }
}

fn sanitize_commit_v2_message(raw: &str, fallback: &str) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let cleaned: String = normalized
        .chars()
        .map(|ch| {
            if ch.is_control() && ch != '\n' && ch != '\t' {
                ' '
            } else {
                ch
            }
        })
        .collect();
    if cleaned.trim().is_empty() {
        fallback.to_string()
    } else {
        cleaned
    }
}

fn system_actor() -> CommitActor {
    CommitActor::System {
        id: "d6-workspace".to_string(),
    }
}

fn commit_object_message_lossy(obj: &CommitObject) -> String {
    obj.message_text()
        .map(str::to_string)
        .or_else(|| obj.git_compat_body().map(extract_commit_message))
        .unwrap_or_default()
}

fn extract_commit_message(commit_body: &[u8]) -> String {
    if let Some(pos) = commit_body.windows(2).position(|w| w == b"\n\n") {
        String::from_utf8_lossy(&commit_body[pos + 2..]).into_owned()
    } else {
        String::new()
    }
}

fn split_rel_segments(rel_path: &[u8]) -> Vec<Vec<u8>> {
    rel_path.split(|&b| b == b'/').map(<[u8]>::to_vec).collect()
}

fn scanned_has_ancestor(prefix_scanned: &[ScannedWithMeta], rel_path: &[u8]) -> bool {
    let mut offset = 0;
    while let Some(pos) = rel_path[offset..].iter().position(|&b| b == b'/') {
        let cut = offset + pos;
        let ancestor = &rel_path[..cut];
        if prefix_scanned
            .binary_search_by(|(entry, _)| entry.path.as_bytes().cmp(ancestor))
            .is_ok()
        {
            return true;
        }
        offset = cut + 1;
    }
    false
}

/// Appends [`TreeMutation::Remove`] entries for every path present in sorted
/// `base_map` that is absent from (and has no surviving ancestor in)
/// bytewise-sorted `scanned`.
fn append_removed_mutations(
    base_map: &BTreeMap<Vec<u8>, TreeEntry>,
    scanned: &[ScannedWithMeta],
    mutations: &mut Vec<TreeMutation>,
) {
    let mut s_idx = 0_usize;
    for existing_path in base_map.keys() {
        let target = existing_path.as_slice();
        while let Some((entry, _)) = scanned.get(s_idx) {
            if entry.path.as_bytes() < target {
                s_idx += 1;
            } else {
                break;
            }
        }
        let present = scanned
            .get(s_idx)
            .is_some_and(|(entry, _)| entry.path.as_bytes() == target);
        if !present && !scanned_has_ancestor(&scanned[..s_idx], target) {
            mutations.push(TreeMutation::Remove {
                path: split_rel_segments(target),
            });
        }
    }
}

fn shown_paths(paths: &[TreePath]) -> Vec<String> {
    paths.iter().map(TreePath::shown).collect()
}

fn stale_refusal(branch: &str, kept: Option<&str>) -> WorkspaceError {
    let kept = kept.map_or_else(String::new, |commit| {
        format!(" Its state is kept off branch as {commit}.")
    });
    WorkspaceError::Refused {
        code: WORKSPACE_STALE.to_string(),
        message: format!(
            "workspace of {branch} could not follow moved branch.{kept} Re-mount to continue."
        ),
    }
}

fn is_pure_content_conflicts(conflicts: &[crate::merkle_merge::MergeConflict]) -> bool {
    !conflicts.is_empty()
        && conflicts
            .iter()
            .all(|c| matches!(c.kind, ConflictKind::Content | ConflictKind::AddAdd))
}

fn unresolved_conflicts(directory: &Path, files: &[(TreePath, usize)]) -> bool {
    files.iter().any(
        |(file, shortest)| match read_regular(directory, file, CONFLICT_READ_LIMIT) {
            Ok(Some((bytes, _, more))) => more || has_conflict_block_sized(&bytes, *shortest),
            Ok(None) | Err(AgentFileError::NotRegular(_) | AgentFileError::Unsafe(_)) => false,
            Err(AgentFileError::Failed(_)) => true,
        },
    )
}

fn clone_layer_to_writable(layer_dir: &Path, staged_dir: &Path) -> Result<(), WorkspaceError> {
    fs::create_dir(staged_dir).map_err(|err| {
        WorkspaceError::Unavailable(format!("create {}: {err}", staged_dir.display()))
    })?;
    fs::set_permissions(staged_dir, fs::Permissions::from_mode(0o755)).map_err(|err| {
        WorkspaceError::Unavailable(format!("chmod {}: {err}", staged_dir.display()))
    })?;
    copy_layer_recursive(layer_dir, staged_dir)
}

fn copy_layer_recursive(src_dir: &Path, dst_dir: &Path) -> Result<(), WorkspaceError> {
    let mut entries: Vec<fs::DirEntry> = Vec::new();
    for entry_res in fs::read_dir(src_dir)
        .map_err(|err| WorkspaceError::Unavailable(format!("read {}: {err}", src_dir.display())))?
    {
        let entry = entry_res.map_err(|err| {
            WorkspaceError::Unavailable(format!("read entry {}: {err}", src_dir.display()))
        })?;
        entries.push(entry);
    }
    entries.sort_by_key(fs::DirEntry::file_name);

    for entry in entries {
        let name = entry.file_name();
        let src = src_dir.join(&name);
        let dst = dst_dir.join(&name);
        let meta = fs::symlink_metadata(&src)
            .map_err(|err| WorkspaceError::Unavailable(format!("stat {}: {err}", src.display())))?;
        let ftype = meta.file_type();
        if ftype.is_dir() {
            fs::create_dir(&dst).map_err(|err| {
                WorkspaceError::Unavailable(format!("mkdir {}: {err}", dst.display()))
            })?;
            fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).map_err(|err| {
                WorkspaceError::Unavailable(format!("chmod {}: {err}", dst.display()))
            })?;
            copy_layer_recursive(&src, &dst)?;
        } else if ftype.is_symlink() {
            let target = fs::read_link(&src).map_err(|err| {
                WorkspaceError::Unavailable(format!("readlink {}: {err}", src.display()))
            })?;
            std::os::unix::fs::symlink(&target, &dst).map_err(|err| {
                WorkspaceError::Unavailable(format!("symlink {}: {err}", dst.display()))
            })?;
        } else if ftype.is_file() {
            clone_or_copy(&src, &dst).map_err(|err| {
                WorkspaceError::Unavailable(format!(
                    "clone {} -> {}: {err}",
                    src.display(),
                    dst.display()
                ))
            })?;
            let mode = meta.permissions().mode() & 0o777;
            fs::set_permissions(&dst, fs::Permissions::from_mode(mode)).map_err(|err| {
                WorkspaceError::Unavailable(format!("chmod {}: {err}", dst.display()))
            })?;
        }
    }
    Ok(())
}

/// Fail-closed two-tree working directory updater matching `git read-tree -m -u from to`:
/// refuses with `WorkspaceDiffers` and zero disk writes if any path modified/removed between
/// `from` and `to` diverges on disk, or if any newly added path collides on disk.
fn apply_two_tree_update(
    store: &CasMerkleStore,
    directory: &Path,
    from_tree: &Digest,
    to_tree: &Digest,
) -> Result<Vec<String>, WorkspaceError> {
    apply_two_tree_update_as(
        store,
        directory,
        from_tree,
        to_tree,
        &write_run_id(),
        || Ok(()),
    )
}

/// [`apply_two_tree_update`] by run `run`: the temporary files it writes
/// before renaming them into place are named after it
/// ([`write_temp_path`]), so a fast-forward that records the run removes
/// what a crash left of them, and nothing else. `before_mutate` runs once
/// every check passed and before the first byte on disk changes (not at
/// all when nothing differs); its error refuses the update untouched.
fn apply_two_tree_update_as(
    store: &CasMerkleStore,
    directory: &Path,
    from_tree: &Digest,
    to_tree: &Digest,
    run: &str,
    before_mutate: impl FnOnce() -> Result<(), WorkspaceError>,
) -> Result<Vec<String>, WorkspaceError> {
    if from_tree == to_tree {
        return Ok(Vec::new());
    }
    let raw_diffs = store
        .diff_tree_entries(from_tree, to_tree)
        .map_err(map_store_err)?;
    let mut diff_paths = Vec::with_capacity(raw_diffs.len());
    for (path, f_ent, t_ent) in raw_diffs {
        if !path.is_safe() {
            return Err(WorkspaceError::Unavailable(format!(
                "disallowed path {path} in tree update"
            )));
        }
        diff_paths.push((path, f_ent, t_ent));
    }
    if diff_paths.is_empty() {
        return Ok(Vec::new());
    }

    let removed_set: HashSet<Vec<u8>> = diff_paths
        .iter()
        .filter(|(_, f, t)| f.is_some() && t.is_none())
        .map(|(p, _, _)| p.as_bytes().to_vec())
        .collect();

    // Phase 1: verify clean workspace preconditions without mutating a single byte.
    for (path, f_opt, t_opt) in &diff_paths {
        let full = directory.join(path.as_path());
        // Below a file or a link the update removes, nothing is there yet
        // (only through a link, which is never followed), so nothing at
        // `path` is looked for.
        let under_removed =
            t_opt.is_some() && verify_parent_chain_clear_for_write(directory, path, &removed_set)?;
        match f_opt {
            Some(expected) => {
                verify_disk_matches_entry(store, directory, path, &full, expected)?;
                // A gitlink's directory that goes (removed, or a file, a
                // link or tracked children in its place) must be empty: what
                // is in it is no tree's, and is never wiped.
                if expected.kind == TreeEntryKind::Gitlink
                    && t_opt
                        .as_ref()
                        .is_none_or(|target| target.kind != TreeEntryKind::Gitlink)
                {
                    verify_gitlink_directory_empty(path, &full)?;
                }
            }
            None if under_removed => {}
            None => {
                // Newly added by merge/set-aside: must not overwrite an untracked entry on disk,
                // except an existing directory whose entire contents are scheduled for removal.
                if let Ok(meta) = fs::symlink_metadata(&full) {
                    let replacing_cleared_dir = !meta.file_type().is_symlink()
                        && meta.is_dir()
                        && dir_contains_only_removed(&full, path.as_bytes(), &removed_set);
                    if !replacing_cleared_dir {
                        return Err(workspace_differs(format!(
                            "untracked entry already exists at {path}"
                        )));
                    }
                }
            }
        }
    }

    before_mutate()?;

    // Phase 2: apply removals + empty parent pruning first, then creations/updates.
    for (path, f_opt, t_opt) in &diff_paths {
        if let Some(removed) = f_opt
            && t_opt.is_none()
        {
            let full = directory.join(path.as_path());
            if removed.kind == TreeEntryKind::Gitlink {
                remove_empty_dir_nofollow(&full)?;
            } else {
                remove_path_nofollow(&full)?;
            }
            prune_empty_parents(directory, &full);
        }
    }

    for (path, _, t_opt) in &diff_paths {
        let Some(target) = t_opt else {
            continue;
        };
        let full = directory.join(path.as_path());
        write_entry_from_cas(store, directory, &full, path, target, run)?;
    }

    Ok(diff_paths.into_iter().map(|(p, _, _)| p.shown()).collect())
}

fn dir_contains_only_removed(
    dir: &Path,
    rel_prefix: &[u8],
    removed_set: &HashSet<Vec<u8>>,
) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry_res in entries {
        let Ok(entry) = entry_res else {
            return false;
        };
        let os_name = entry.file_name();
        let mut child_rel = Vec::with_capacity(rel_prefix.len() + 1 + os_name.len());
        child_rel.extend_from_slice(rel_prefix);
        child_rel.push(b'/');
        child_rel.extend_from_slice(os_name.as_bytes());
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            return false;
        };
        if meta.is_dir() && !meta.file_type().is_symlink() {
            if !removed_set.contains(&child_rel)
                && !dir_contains_only_removed(&entry.path(), &child_rel, removed_set)
            {
                return false;
            }
        } else if !removed_set.contains(&child_rel) {
            return false;
        }
    }
    true
}

fn workspace_differs(detail: String) -> WorkspaceError {
    WorkspaceError::Refused {
        code: "WorkspaceDiffers".to_string(),
        message: detail,
    }
}

fn verify_disk_matches_entry(
    _store: &CasMerkleStore,
    directory: &Path,
    rel: &TreePath,
    full: &Path,
    expected: &TreeEntry,
) -> Result<(), WorkspaceError> {
    // Reject any symlink on parent components from `directory`.
    let mut prefix = PathBuf::new();
    let comps: Vec<&[u8]> = rel.components().collect();
    for seg in &comps[..comps.len().saturating_sub(1)] {
        prefix.push(OsStr::from_bytes(seg));
        let p = directory.join(&prefix);
        match fs::symlink_metadata(&p) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                return Err(workspace_differs(format!(
                    "parent component {} differs from tracked tree",
                    p.display()
                )));
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(workspace_differs(format!("tracked path {rel} was deleted")));
            }
            Err(err) => {
                return Err(WorkspaceError::Unavailable(format!(
                    "stat {}: {err}",
                    p.display()
                )));
            }
        }
    }

    let meta = match fs::symlink_metadata(full) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(workspace_differs(format!("tracked path {rel} was deleted")));
        }
        Err(err) => {
            return Err(WorkspaceError::Unavailable(format!(
                "stat {}: {err}",
                full.display()
            )));
        }
    };

    match expected.kind {
        TreeEntryKind::Gitlink => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(workspace_differs(format!(
                    "gitlink directory {rel} is no longer a directory"
                )));
            }
        }
        TreeEntryKind::Symlink => {
            if !meta.file_type().is_symlink() {
                return Err(workspace_differs(format!(
                    "symlink {rel} was replaced on disk"
                )));
            }
            let target = fs::read_link(full).map_err(|err| {
                WorkspaceError::Unavailable(format!("readlink {}: {err}", full.display()))
            })?;
            let digest = sha256_of(target.as_os_str().as_bytes());
            if digest.as_bytes() != expected.id {
                return Err(workspace_differs(format!(
                    "symlink {rel} has uncommitted edits"
                )));
            }
        }
        TreeEntryKind::File | TreeEntryKind::Executable => {
            if !meta.file_type().is_file() || meta.len() != expected.size {
                return Err(workspace_differs(format!(
                    "file {rel} has uncommitted edits"
                )));
            }
            let is_exec = meta.permissions().mode() & 0o111 != 0;
            if is_exec != (expected.kind == TreeEntryKind::Executable) {
                return Err(workspace_differs(format!(
                    "file {rel} mode changed in workspace"
                )));
            }
            let mut f = open_regular_file_nofollow(full)?;
            let digest = sha256_reader(&mut f).map_err(|err| {
                WorkspaceError::Unavailable(format!("hash {}: {err}", full.display()))
            })?;
            if digest.as_bytes() != expected.id {
                return Err(workspace_differs(format!(
                    "file {rel} has uncommitted edits"
                )));
            }
        }
        TreeEntryKind::Dir => {}
    }
    Ok(())
}

/// Refuse a write of `rel` under `directory` that a file or a link in the
/// way of one of its parents blocks, unless the update removes that one
/// (`removed_set`). Whether one it removes is there: then nothing below it
/// is there yet (Phase 2 removes it, never followed, before anything below
/// it is made), and nothing at `rel` is looked for.
fn verify_parent_chain_clear_for_write(
    directory: &Path,
    rel: &TreePath,
    removed_set: &HashSet<Vec<u8>>,
) -> Result<bool, WorkspaceError> {
    let comps: Vec<&[u8]> = rel.components().collect();
    let mut cur = Vec::new();
    for seg in &comps[..comps.len().saturating_sub(1)] {
        if !cur.is_empty() {
            cur.push(b'/');
        }
        cur.extend_from_slice(seg);
        let p = directory.join(OsStr::from_bytes(&cur));
        match fs::symlink_metadata(&p) {
            Ok(meta) => {
                if !meta.file_type().is_symlink() && meta.is_dir() {
                    continue;
                }
                // A file or a link the update removes goes (never
                // followed) before anything below it is made: nothing
                // below it is there to check.
                if removed_set.contains(&cur) {
                    return Ok(true);
                }
                return Err(workspace_differs(format!(
                    "non-directory path at ancestor {} blocks writing {rel}",
                    String::from_utf8_lossy(&cur)
                )));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(WorkspaceError::Unavailable(format!(
                    "stat {}: {err}",
                    p.display()
                )));
            }
        }
    }
    Ok(false)
}

fn write_entry_from_cas(
    store: &CasMerkleStore,
    directory: &Path,
    full: &Path,
    rel: &TreePath,
    entry: &TreeEntry,
    run: &str,
) -> Result<(), WorkspaceError> {
    if let Some(parent) = full.parent()
        && parent != directory
    {
        fs::create_dir_all(parent).map_err(|err| {
            WorkspaceError::Unavailable(format!("mkdir {}: {err}", parent.display()))
        })?;
    }
    match entry.kind {
        // A gitlink's directory already there (a pointer moved) is kept as
        // it is, with what is in it: only a file or a link in its place is
        // removed, and a directory made where there is none.
        TreeEntryKind::Gitlink if is_real_directory(full) => {}
        TreeEntryKind::Gitlink => {
            remove_path_nofollow(full)?;
            fs::create_dir_all(full)
                .map_err(|err| WorkspaceError::Unavailable(format!("mkdir {rel}: {err}")))?;
            fs::set_permissions(full, fs::Permissions::from_mode(0o755))
                .map_err(|err| WorkspaceError::Unavailable(format!("chmod {rel}: {err}")))?;
        }
        // A link or a file is made under a fresh name beside it and renamed
        // over what is there: a write a crash cuts short leaves the old
        // entry or the new one whole, never part of one (a fast-forward
        // takes the workspace up again on that, [`D6Workspace::fast_forward_branch`]).
        TreeEntryKind::Symlink => {
            let digest = entry.digest().ok_or_else(|| {
                WorkspaceError::Unavailable(format!("symlink {rel} missing digest"))
            })?;
            let bytes = store.cas().read_blob(&digest).map_err(map_cas_err)?;
            let tmp = write_temp_path(full, run);
            std::os::unix::fs::symlink(OsStr::from_bytes(&bytes), &tmp)
                .map_err(|err| WorkspaceError::Unavailable(format!("symlink {rel}: {err}")))?;
            rename_over(&tmp, full, rel)?;
        }
        TreeEntryKind::File | TreeEntryKind::Executable => {
            let mode = if entry.kind == TreeEntryKind::Executable {
                0o755
            } else {
                0o644
            };
            let digest = entry
                .digest()
                .ok_or_else(|| WorkspaceError::Unavailable(format!("file {rel} missing digest")))?;
            let tmp = write_temp_path(full, run);
            if let Err(err) = write_blob_file(store, &tmp, &digest, mode, rel) {
                let _ = fs::remove_file(&tmp);
                return Err(err);
            }
            rename_over(&tmp, full, rel)?;
        }
        TreeEntryKind::Dir => remove_path_nofollow(full)?,
    }
    Ok(())
}

/// A fresh name beside `full` for its replacement to be made under by run
/// `run` before it is renamed over `full` (`.spawn-d6-tmp-<run>-<n>`):
/// short and of a fixed form, never `full`'s own name, so a name at the
/// filesystem's limit (255 bytes) is written as any other.
fn write_temp_path(full: &Path, run: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    full.with_file_name(format!(
        "{}{}",
        write_temp_prefix(run),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

/// How the name of every temporary file run `run` writes starts
/// ([`write_temp_path`]).
fn write_temp_prefix(run: &str) -> String {
    format!("{WRITE_TEMP_PREFIX}{run}-")
}

/// A run's id, which its temporary files are named after
/// ([`write_temp_path`]): hex digits of the time, this process and a
/// count, so no two runs share one.
fn write_run_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format!(
        "{:x}{:08x}{:08x}{:x}",
        now.as_secs(),
        now.subsec_nanos(),
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// Whether `run` is a run id a marker may name: letters and digits only
/// (it starts names the sweep matches, [`write_temp_prefix`]).
fn is_run_id(run: &str) -> bool {
    !run.is_empty() && run.len() <= 64 && run.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

/// `directory` joined with the relative `parent` when `directory` itself
/// and each component of `parent` there is a directory and none a link, so
/// a sweep never leaves the workspace through one; `None` otherwise.
fn real_directory_within(directory: &Path, parent: &Path) -> Option<PathBuf> {
    if !is_real_directory(directory) {
        return None;
    }
    let mut at = directory.to_path_buf();
    for component in parent.components() {
        let std::path::Component::Normal(name) = component else {
            return None;
        };
        at.push(name);
        let meta = fs::symlink_metadata(&at).ok()?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return None;
        }
    }
    Some(at)
}

/// Whether `path` is a directory and not a link to one.
fn is_real_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink())
}

/// Whether the entries trees hold at one path (`entries`) go between one
/// backed by a directory (a gitlink, a directory) and one that is not: a
/// write between them removes the old before it makes the new, so a crash
/// may leave neither.
fn replaces_a_directory(entries: &[Option<&TreeEntry>]) -> bool {
    let backed =
        |entry: &&TreeEntry| matches!(entry.kind, TreeEntryKind::Gitlink | TreeEntryKind::Dir);
    entries.iter().flatten().any(backed) && entries.iter().flatten().any(|entry| !backed(entry))
}

/// The blob `digest` written to the new file `path` with `mode`, never
/// through a link.
fn write_blob_file(
    store: &CasMerkleStore,
    path: &Path,
    digest: &Digest,
    mode: u32,
    rel: &TreePath,
) -> Result<(), WorkspaceError> {
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|err| WorkspaceError::Unavailable(format!("create {rel}: {err}")))?;
    store
        .cas()
        .stream_blob(digest, &mut out)
        .map_err(map_cas_err)?;
    out.set_permissions(fs::Permissions::from_mode(mode))
        .map_err(|err| WorkspaceError::Unavailable(format!("chmod {rel}: {err}")))
}

/// `tmp` renamed over `full`: a directory there is removed first (a rename
/// does not replace one), only when empty ([`remove_empty_dir_nofollow`]:
/// a gitlink's directory a file or a link takes the place of, checked empty
/// before); a file or a link is replaced at once. `tmp` is removed when
/// that fails.
fn rename_over(tmp: &Path, full: &Path, rel: &TreePath) -> Result<(), WorkspaceError> {
    let replaced = if is_real_directory(full) {
        remove_empty_dir_nofollow(full)
    } else {
        Ok(())
    }
    .and_then(|()| {
        fs::rename(tmp, full)
            .map_err(|err| WorkspaceError::Unavailable(format!("rename {rel}: {err}")))
    });
    if replaced.is_err() {
        let _ = fs::remove_file(tmp);
    }
    replaced
}

/// Whether the gitlink directory at `full` (`rel`) is empty, as it must be
/// before it goes: anything in it (tracked by no tree of this workspace's,
/// ignored or not) is refused, and kept.
fn verify_gitlink_directory_empty(rel: &TreePath, full: &Path) -> Result<(), WorkspaceError> {
    match fs::read_dir(full) {
        Ok(mut entries) => match entries.next() {
            None => Ok(()),
            Some(_) => Err(workspace_differs(format!(
                "gitlink directory {rel} is non-empty"
            ))),
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(WorkspaceError::Unavailable(format!(
            "read {}: {err}",
            full.display()
        ))),
    }
}

/// Whether every entry under the directory `full` (`rel` in the tree),
/// read raw (no ignore rule, runtime-file rule or size bound leaves one
/// out) and never through a link, is a file or a link one of `targets`
/// tracks at its path as one, an empty directory one of them tracks as a
/// gitlink, or a directory holding entries one of them tracks something
/// under. Anything else (an ignored or oversized file no target has, an
/// empty directory no target has a gitlink at, an untracked directory, a
/// special file) refuses. The number of entries `full` holds.
fn verify_raw_entries_tracked(
    full: &Path,
    rel: &[u8],
    targets: &[BTreeMap<Vec<u8>, TreeEntry>],
) -> Result<usize, WorkspaceError> {
    let unreadable =
        |err: io::Error| WorkspaceError::Unavailable(format!("read {}: {err}", full.display()));
    let mut held = 0;
    for entry in fs::read_dir(full).map_err(unreadable)? {
        let entry = entry.map_err(unreadable)?;
        held += 1;
        let mut child = rel.to_vec();
        child.push(b'/');
        child.extend_from_slice(entry.file_name().as_bytes());
        let path = entry.path();
        let kind = fs::symlink_metadata(&path).map_err(unreadable)?.file_type();
        let tracked_as = |want: &[TreeEntryKind]| {
            targets.iter().any(|target| {
                target
                    .get(&child)
                    .is_some_and(|tracked| want.contains(&tracked.kind))
            })
        };
        let tracked = if kind.is_dir() {
            let gitlink = tracked_as(&[TreeEntryKind::Gitlink]);
            let below = targets.iter().any(|target| has_descendant(target, &child));
            // Empty, it is a gitlink's directory; holding entries (each
            // checked in turn), one a target tracks files in.
            if gitlink || below {
                let inside = verify_raw_entries_tracked(&path, &child, targets)?;
                if inside == 0 { gitlink } else { below }
            } else {
                false
            }
        } else if kind.is_file() {
            tracked_as(&[TreeEntryKind::File, TreeEntryKind::Executable])
        } else if kind.is_symlink() {
            tracked_as(&[TreeEntryKind::Symlink])
        } else {
            false
        };
        if !tracked {
            return Err(WorkspaceError::Unavailable(format!(
                "{} holds {}, which no target of the fast-forward taken up again tracks: not \
                 taken for its write",
                full.display(),
                String::from_utf8_lossy(&child)
            )));
        }
    }
    Ok(held)
}

/// Remove, bottom-up, each empty directory under the directory `full`
/// (`rel` in the tree) that a target has files below and none has a
/// gitlink at: a parent an earlier write made for files it never wrote (a
/// crash cut it short). A nested gitlink's directory a target also has
/// files below (one target's gitlink, another's files) is gone through
/// like any, its empty parents removed, and is itself kept even when that
/// leaves it empty. Only `fs::remove_dir`, only of a directory found
/// empty, and never through a link: a directory no target has anything
/// below (untracked), an empty nested gitlink's, and `full` itself stay.
fn prune_written_parents(
    full: &Path,
    rel: &[u8],
    targets: &[BTreeMap<Vec<u8>, TreeEntry>],
) -> Result<(), WorkspaceError> {
    let failed = |what: &str, at: &Path, err: io::Error| {
        WorkspaceError::Unavailable(format!("{what} {}: {err}", at.display()))
    };
    let entries = fs::read_dir(full)
        .and_then(Iterator::collect::<io::Result<Vec<_>>>)
        .map_err(|err| failed("read", full, err))?;
    for entry in entries {
        let is_dir = entry
            .file_type()
            .map_err(|err| failed("read", full, err))?
            .is_dir();
        let mut child = rel.to_vec();
        child.push(b'/');
        child.extend_from_slice(entry.file_name().as_bytes());
        let written = targets.iter().any(|target| has_descendant(target, &child));
        let gitlink = targets.iter().any(|target| {
            target
                .get(&child)
                .is_some_and(|tracked| tracked.kind == TreeEntryKind::Gitlink)
        });
        if !is_dir || !written {
            continue;
        }
        let path = entry.path();
        prune_written_parents(&path, &child, targets)?;
        if gitlink {
            continue;
        }
        let empty = fs::read_dir(&path)
            .map_err(|err| failed("read", &path, err))?
            .next()
            .is_none();
        if empty {
            fs::remove_dir(&path).map_err(|err| failed("remove", &path, err))?;
        }
    }
    Ok(())
}

/// Remove the empty directory at `path` (`fs::remove_dir`: the kernel
/// refuses one that is not empty, so nothing in it is ever wiped), or the
/// link or file there; nothing there is fine.
fn remove_empty_dir_nofollow(path: &Path) -> Result<(), WorkspaceError> {
    let removed = if is_real_directory(path) {
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    };
    match removed {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(WorkspaceError::Unavailable(format!(
            "remove {}: {err}",
            path.display()
        ))),
    }
}

fn remove_path_nofollow(path: &Path) -> Result<(), WorkspaceError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.is_dir() && !meta.file_type().is_symlink() {
                fs::remove_dir_all(path).map_err(|err| {
                    WorkspaceError::Unavailable(format!("rmdir {}: {err}", path.display()))
                })?;
            } else {
                fs::remove_file(path).map_err(|err| {
                    WorkspaceError::Unavailable(format!("rm {}: {err}", path.display()))
                })?;
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(WorkspaceError::Unavailable(format!(
            "stat {}: {err}",
            path.display()
        ))),
    }
}

fn prune_empty_parents(root: &Path, file_path: &Path) {
    let mut cur = file_path.parent();
    while let Some(dir) = cur {
        if dir == root {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break;
        }
        cur = dir.parent();
    }
}

fn open_regular_file_nofollow(path: &Path) -> Result<fs::File, WorkspaceError> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|err| WorkspaceError::Unavailable(format!("open {}: {err}", path.display())))?;
    let meta = file
        .metadata()
        .map_err(|err| WorkspaceError::Unavailable(format!("stat {}: {err}", path.display())))?;
    if !meta.is_file() {
        return Err(WorkspaceError::Unavailable(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    Ok(file)
}

enum SmallFileOutcome {
    Resolved(Option<TreeMutation>),
    SizeChanged,
}

fn cached_stat_for(
    meta: &fs::Metadata,
    kind: TreeEntryKind,
    size: u64,
    digest: &Digest,
    fence: (i64, i64),
) -> CachedStatEntry {
    CachedStatEntry {
        dev: meta.dev(),
        ino: meta.ino(),
        size,
        kind,
        mtime: (meta.mtime(), meta.mtime_nsec()),
        ctime: (meta.ctime(), meta.ctime_nsec()),
        blob_id: digest.as_bytes(),
        fence,
    }
}

/// Intentional negative-test helper: scans a workspace while bypassing `.gitignore`
/// filtering (still excluding `.git` internal components, `.spawn/`, `target/`, and
/// `ENGINE_RUNTIME_FILES` unless tracked in both `base_tree` and `main_tree`) so the
/// shadow oracle can prove fail-closed detection of ignored untracked leaks.
fn scan_without_gitignore(
    workspace_dir: &Path,
    base_tree: Option<&Digest>,
    main_tree: Option<&Digest>,
    store: &CasMerkleStore,
) -> Result<Vec<ScannedEntry>, WorkspaceError> {
    let base_map = match base_tree {
        Some(t) => store.flatten_tree_arc(t).map_err(map_store_err)?,
        None => Arc::new(BTreeMap::new()),
    };
    let main_map = match main_tree {
        Some(t) => store.flatten_tree_arc(t).map_err(map_store_err)?,
        None => Arc::new(BTreeMap::new()),
    };
    let mut entries = Vec::new();
    walk_unfiltered(workspace_dir, b"", &base_map, &main_map, &mut entries)?;
    entries.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
    Ok(entries)
}

fn walk_unfiltered(
    dir: &Path,
    rel_dir: &[u8],
    base_map: &BTreeMap<Vec<u8>, TreeEntry>,
    main_map: &BTreeMap<Vec<u8>, TreeEntry>,
    out: &mut Vec<ScannedEntry>,
) -> Result<(), WorkspaceError> {
    let mut children = Vec::new();
    for entry_res in fs::read_dir(dir)
        .map_err(|err| WorkspaceError::Unavailable(format!("read_dir {}: {err}", dir.display())))?
    {
        children.push(entry_res.map_err(|err| {
            WorkspaceError::Unavailable(format!("read_dir entry {}: {err}", dir.display()))
        })?);
    }
    children.sort_by_key(fs::DirEntry::file_name);

    for entry in children {
        let os_name = entry.file_name();
        let name = os_name.as_bytes();
        if !is_valid_entry_name(name) {
            continue;
        }
        let mut rel = Vec::with_capacity(rel_dir.len() + 1 + name.len());
        if !rel_dir.is_empty() {
            rel.extend_from_slice(rel_dir);
            rel.push(b'/');
        }
        rel.extend_from_slice(name);

        let meta = fs::symlink_metadata(entry.path()).map_err(|err| {
            WorkspaceError::Unavailable(format!("stat {}: {err}", entry.path().display()))
        })?;
        let ftype = meta.file_type();
        if ftype.is_dir() {
            if let Some(base_ent) = base_map.get(&rel)
                && base_ent.kind == TreeEntryKind::Gitlink
                && let Some(oid) = base_ent.gitlink_oid()
            {
                out.push(ScannedEntry {
                    path: TreePath::from_bytes(rel),
                    kind: ScannedKind::Gitlink { oid: oid.to_vec() },
                });
                continue;
            }
            let in_both = has_descendant(base_map, &rel) && has_descendant(main_map, &rel);
            if (is_build_output(&rel) || is_engine_runtime(&rel)) && !in_both {
                continue;
            }
            walk_unfiltered(&entry.path(), &rel, base_map, main_map, out)?;
        } else if ftype.is_symlink() {
            let in_both = base_map.contains_key(&rel) && main_map.contains_key(&rel);
            if (is_build_output(&rel) || is_engine_runtime(&rel)) && !in_both {
                continue;
            }
            out.push(ScannedEntry {
                path: TreePath::from_bytes(rel),
                kind: ScannedKind::Symlink,
            });
        } else if ftype.is_file() {
            let in_both = base_map.contains_key(&rel) && main_map.contains_key(&rel);
            if (is_build_output(&rel) || is_engine_runtime(&rel)) && !in_both {
                continue;
            }
            let kind = if meta.permissions().mode() & 0o111 != 0 {
                ScannedKind::Executable
            } else {
                ScannedKind::File
            };
            out.push(ScannedEntry {
                path: TreePath::from_bytes(rel),
                kind,
            });
        }
    }
    Ok(())
}

fn has_descendant(map: &BTreeMap<Vec<u8>, TreeEntry>, rel_dir: &[u8]) -> bool {
    let mut prefix = Vec::with_capacity(rel_dir.len() + 1);
    prefix.extend_from_slice(rel_dir);
    prefix.push(b'/');
    map.range(prefix.clone()..)
        .next()
        .is_some_and(|(k, _)| k.starts_with(&prefix))
}

fn is_build_output(rel: &[u8]) -> bool {
    D6_BUILD_OUTPUT.iter().any(|root| {
        let p = root.as_bytes();
        rel == p || (rel.starts_with(p) && rel.get(p.len()) == Some(&b'/'))
    })
}

fn is_engine_runtime(rel: &[u8]) -> bool {
    ENGINE_RUNTIME_FILES.iter().any(|entry| {
        let p = entry.strip_suffix('/').unwrap_or(entry).as_bytes();
        if rel == p || (rel.starts_with(p) && rel.get(p.len()) == Some(&b'/')) {
            return true;
        }
        let mut offset = 0;
        while let Some(pos) = rel[offset..].iter().position(|&b| b == b'/') {
            let tail = &rel[offset + pos + 1..];
            if tail == p || (tail.starts_with(p) && tail.get(p.len()) == Some(&b'/')) {
                return true;
            }
            offset += pos + 1;
        }
        false
    })
}

#[derive(Clone, Copy)]
struct ValidSpawnRef<'a>(&'a str);

impl<'a> ValidSpawnRef<'a> {
    fn parse(target: &'a str) -> Result<Self, WorkspaceError> {
        let Some(suffix) = target.strip_prefix("refs/spawn/") else {
            return Err(WorkspaceError::Unavailable(format!(
                "refusing to pin worker HEAD outside refs/spawn/: {target}"
            )));
        };
        if suffix.is_empty()
            || suffix.starts_with('/')
            || suffix.ends_with('/')
            || suffix.contains("//")
            || suffix.contains("..")
            || suffix.contains("@{")
            || !suffix.split('/').all(is_valid_git_ref_component)
        {
            return Err(WorkspaceError::Unavailable(format!(
                "invalid spawn target ref {target:?}"
            )));
        }
        Ok(Self(target))
    }

    const fn as_str(self) -> &'a str {
        self.0
    }
}

fn is_valid_git_ref_component(seg: &str) -> bool {
    if seg.is_empty()
        || seg == "@"
        || seg.starts_with('.')
        || seg.starts_with('-')
        || seg.ends_with('.')
        || seg.contains("..")
        || seg.contains("@{")
        || Path::new(seg)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lock"))
    {
        return false;
    }
    seg.bytes().all(|b| {
        (0x21..=0x7e).contains(&b) && !matches!(b, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
    })
}

fn validate_pin_worker_head_args<'a>(
    branch: &str,
    target_refs: &[&'a str],
) -> Result<Vec<ValidSpawnRef<'a>>, WorkspaceError> {
    let worker_ref = worker_head_ref(branch);
    if branch.is_empty()
        || !is_plain_name(branch)
        || !is_valid_git_ref_component(branch)
        || ValidSpawnRef::parse(&worker_ref).is_err()
    {
        return Err(WorkspaceError::Unavailable(format!(
            "invalid branch name {branch:?}"
        )));
    }
    target_refs
        .iter()
        .copied()
        .map(ValidSpawnRef::parse)
        .collect()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

    use spawn_cas::Tree;

    use super::*;
    use crate::Scratch;
    use crate::cas_merkle::InMemoryRefLedger;

    fn test_workspace() -> (
        Scratch,
        Arc<CasMerkleStore>,
        Arc<InMemoryRefLedger>,
        D6Workspace<InMemoryRefLedger>,
        Arc<AtomicI64>,
    ) {
        test_workspace_bounded(crate::workspace_rules::DEFAULT_MAX_FILE_BYTES)
    }

    /// [`test_workspace`] whose files past `max_file_bytes` are oversized.
    fn test_workspace_bounded(
        max_file_bytes: u64,
    ) -> (
        Scratch,
        Arc<CasMerkleStore>,
        Arc<InMemoryRefLedger>,
        D6Workspace<InMemoryRefLedger>,
        Arc<AtomicI64>,
    ) {
        let scratch = Scratch::new("d6-ws-unit");
        let cas = Arc::new(CasMerkleStore::open(scratch.join("cas")).expect("open cas"));
        let ledger = Arc::new(InMemoryRefLedger::new());
        let clock_ms = Arc::new(AtomicI64::new(1_700_000_000_000));
        let c = clock_ms.clone();
        let ws = D6Workspace::new(
            "proj",
            scratch.join("work"),
            cas.clone(),
            ledger.clone(),
            max_file_bytes,
        )
        .with_clock_ms(Arc::new(move || c.fetch_add(1_000, Ordering::Relaxed)));
        (scratch, cas, ledger, ws, clock_ms)
    }

    /// A branch `agent_ff` mounted at a checkpoint of its own (C1:
    /// `README.md`, `gone.txt`, `kept.txt`, `sub/inner.txt`), and a target
    /// descending from it (branch `agent_ff_target`, C2: `README.md` and
    /// `sub/inner.txt` edited, `added.txt` added, `gone.txt` removed): the
    /// workspace, its directory, C1 and C2.
    fn fast_forward_fixture(
        store: &D6Workspace<InMemoryRefLedger>,
    ) -> (WorkspaceId, PathBuf, LedgerSnapshot, LedgerSnapshot) {
        let branch = BranchName::new("agent_ff").expect("branch");
        store.ensure_branch(&branch, None).expect("ensure_branch");
        let ws = store.mount(&branch).expect("mount");
        let dir = PathBuf::from(ws.path());
        fs::write(dir.join("README.md"), "C1\n").expect("write");
        fs::write(dir.join("gone.txt"), "going\n").expect("write");
        fs::write(dir.join("kept.txt"), "kept\n").expect("write");
        fs::create_dir_all(dir.join("sub")).expect("sub");
        fs::write(dir.join("sub/inner.txt"), "inner C1\n").expect("write");
        assert!(matches!(
            store.checkpoint(&ws, "C1").expect("checkpoint"),
            Commit::Created(_)
        ));
        let head = store
            .branch_snapshot("agent_ff")
            .expect("read")
            .expect("C1");
        let helper = BranchName::new("agent_ff_target").expect("branch");
        store
            .ensure_branch(&helper, Some("agent_ff"))
            .expect("fork");
        let hw = store.mount(&helper).expect("mount");
        let hdir = PathBuf::from(hw.path());
        fs::write(hdir.join("README.md"), "C2\n").expect("write");
        fs::write(hdir.join("added.txt"), "added\n").expect("write");
        fs::remove_file(hdir.join("gone.txt")).expect("remove");
        fs::write(hdir.join("sub/inner.txt"), "inner C2\n").expect("write");
        assert!(matches!(
            store.checkpoint(&hw, "C2").expect("checkpoint"),
            Commit::Created(_)
        ));
        let target = store
            .branch_snapshot("agent_ff_target")
            .expect("read")
            .expect("C2");
        (ws, dir, head, target)
    }

    /// The marker a fast-forward of `agent_ff` from `head` to `target`, run
    /// `r1`, writes before it changes the workspace.
    fn fast_forward_marker_of(head: &LedgerSnapshot, target: &LedgerSnapshot) -> FastForward {
        FastForward::over(head, target, "r1".to_string(), None)
    }

    /// A branch `name` forked from `from`, changed by `change` in its
    /// mounted workspace and checkpointed: its head.
    fn target_from(
        store: &D6Workspace<InMemoryRefLedger>,
        from: &str,
        name: &str,
        change: impl FnOnce(&Path),
    ) -> LedgerSnapshot {
        let branch = BranchName::new(name).expect("branch");
        store.ensure_branch(&branch, Some(from)).expect("fork");
        let ws = store.mount(&branch).expect("mount");
        change(Path::new(ws.path()));
        assert!(matches!(
            store.checkpoint(&ws, name).expect("checkpoint"),
            Commit::Created(_)
        ));
        store.branch_snapshot(name).expect("read").expect("a head")
    }

    /// A branch `name` at a new commit of `tree` over `parents`, made
    /// through main (main landed there, the branch made at it, main put
    /// back), so neither main nor a checkpoint has to track what only
    /// `tree` does.
    fn branch_at_tree(
        store: &D6Workspace<InMemoryRefLedger>,
        cas: &CasMerkleStore,
        name: &str,
        tree: Digest,
        parents: Vec<Digest>,
    ) -> LedgerSnapshot {
        let body = format_commit_body(
            "spawn <s@l> 1700000030 +0000",
            "spawn <s@l> 1700000030 +0000",
            &format!("{name}\n"),
        );
        let snap = cas
            .cas()
            .put_merkle_snapshot(&Snapshot {
                tree,
                parents,
                commit_body: body,
            })
            .expect("put snap");
        let main0 = store.main_snapshot().expect("main").expect("present");
        store
            .land_main_snapshot(Some(&main0.id), &snap, Some(1), "test: through main")
            .expect("main at the commit");
        store
            .ensure_branch(&BranchName::new(name).expect("branch"), None)
            .expect("the branch");
        let landed = store.main_snapshot().expect("main").expect("present");
        store
            .land_main_snapshot(Some(&landed.id), &main0.id, Some(2), "test: main back")
            .expect("main put back");
        store
            .branch_snapshot(name)
            .expect("read")
            .expect("the branch")
    }

    /// A file upsert of `bytes` at `path` (its segments), its blob stored.
    fn upsert(cas: &CasMerkleStore, path: &[&str], bytes: &[u8]) -> TreeMutation {
        upsert_as(cas, path, TreeEntryKind::File, bytes)
    }

    /// An upsert of a `kind` entry at `path` (its segments): a gitlink's
    /// `bytes` are its oid; any other's are its blob, stored (a link's
    /// target).
    fn upsert_as(
        cas: &CasMerkleStore,
        path: &[&str],
        kind: TreeEntryKind,
        bytes: &[u8],
    ) -> TreeMutation {
        let (id, size) = if kind == TreeEntryKind::Gitlink {
            let entry = TreeEntry::gitlink(b"gitlink".to_vec(), bytes).expect("gitlink");
            (entry.id, entry.size)
        } else {
            let (digest, size) = cas.put_bytes_blob(bytes).expect("put blob");
            (digest.as_bytes(), size)
        };
        TreeMutation::Upsert {
            path: path
                .iter()
                .map(|segment| segment.as_bytes().to_vec())
                .collect(),
            kind,
            id,
            size,
        }
    }

    /// A branch `agent_gs` at a head of `README.md`, a `.gitignore` of
    /// `*.log` and a gitlink `sub`, mounted (`sub` an empty directory), and
    /// a branch `gs_target` past it that replaces the gitlink with
    /// `sub/a.txt` and `sub/b.txt`: the workspace, its directory, the head
    /// and the target.
    fn gitlink_and_files(
        store: &D6Workspace<InMemoryRefLedger>,
        cas: &CasMerkleStore,
    ) -> (WorkspaceId, PathBuf, LedgerSnapshot, LedgerSnapshot) {
        let seed = BranchName::new("agent_seed").expect("branch");
        store.ensure_branch(&seed, None).expect("ensure_branch");
        let main0 = store.main_snapshot().expect("main").expect("present");
        let (readme, readme_len) = cas.put_bytes_blob(b"base\n").expect("put blob");
        let (ignore, ignore_len) = cas.put_bytes_blob(b"*.log\n").expect("put blob");
        let with_gitlink = cas
            .put_tree_cached(
                &Tree::from_entries(vec![
                    TreeEntry::file(b".gitignore".to_vec(), &ignore, ignore_len),
                    TreeEntry::file(b"README.md".to_vec(), &readme, readme_len),
                    TreeEntry::gitlink(b"sub".to_vec(), &[0xAB_u8; 20]).expect("gitlink"),
                ])
                .expect("tree"),
            )
            .expect("put tree");
        let head = branch_at_tree(store, cas, "agent_gs", with_gitlink, vec![main0.id]);
        let ws = store
            .mount(&BranchName::new("agent_gs").expect("branch"))
            .expect("mount");
        let dir = PathBuf::from(ws.path());
        assert!(
            is_real_directory(&dir.join("sub")),
            "the gitlink's directory"
        );
        let files = cas
            .apply_mutations(
                &head.tree,
                &[
                    TreeMutation::Remove {
                        path: vec![b"sub".to_vec()],
                    },
                    upsert(cas, &["sub", "a.txt"], b"a\n"),
                    upsert(cas, &["sub", "b.txt"], b"b\n"),
                ],
            )
            .expect("the target's tree");
        let target = branch_at_tree(store, cas, "gs_target", files, vec![head.id.clone()]);
        (ws, dir, head, target)
    }

    /// [`gitlink_and_files`] with the fast-forward to the target cut
    /// short: its marker written, the gitlink's directory gone and made
    /// again, and `sub/a.txt` written into it.
    fn gitlink_to_files_cut_short(
        store: &D6Workspace<InMemoryRefLedger>,
        cas: &CasMerkleStore,
    ) -> (WorkspaceId, PathBuf, LedgerSnapshot, LedgerSnapshot) {
        let (ws, dir, head, target) = gitlink_and_files(store, cas);
        store
            .write_fast_forward(
                "agent_gs",
                &FastForward::over(&head, &target, "r1".to_string(), None),
            )
            .expect("marker");
        fs::remove_dir(dir.join("sub")).expect("the gitlink's directory went");
        fs::create_dir(dir.join("sub")).expect("made again for its files");
        fs::write(dir.join("sub/a.txt"), "a\n").expect("one file written");
        store.invalidate_stat_cache("agent_gs", Some(&dir));
        (ws, dir, head, target)
    }

    /// [`gitlink_and_files`]'s head, and a branch `name` past it that
    /// replaces the gitlink with `entries`, the fast-forward to it cut
    /// short: its marker written, the gitlink's directory gone and made
    /// again, and `write` run on it. The workspace, its directory, the head
    /// and the target.
    fn gitlink_replaced_cut_short(
        store: &D6Workspace<InMemoryRefLedger>,
        cas: &CasMerkleStore,
        name: &str,
        entries: Vec<TreeMutation>,
        write: impl FnOnce(&Path),
    ) -> (WorkspaceId, PathBuf, LedgerSnapshot, LedgerSnapshot) {
        let (ws, dir, head, _files) = gitlink_and_files(store, cas);
        let mut mutations = vec![TreeMutation::Remove {
            path: vec![b"sub".to_vec()],
        }];
        mutations.extend(entries);
        let tree = cas
            .apply_mutations(&head.tree, &mutations)
            .expect("the target's tree");
        let target = branch_at_tree(store, cas, name, tree, vec![head.id.clone()]);
        store
            .write_fast_forward(
                "agent_gs",
                &FastForward::over(&head, &target, "r1".to_string(), None),
            )
            .expect("marker");
        fs::remove_dir(dir.join("sub")).expect("the gitlink's directory went");
        fs::create_dir(dir.join("sub")).expect("made again");
        write(&dir.join("sub"));
        store.invalidate_stat_cache("agent_gs", Some(&dir));
        (ws, dir, head, target)
    }

    /// The fast-forward [`gitlink_to_files_cut_short`] left, taken up
    /// again while `local` (no target's) sits in the directory: refused
    /// by name, the branch left at `head`, `local` kept, nothing written.
    fn assert_not_taken_up(
        store: &D6Workspace<InMemoryRefLedger>,
        ws: &WorkspaceId,
        dir: &Path,
        head: &LedgerSnapshot,
        local: &str,
    ) {
        let refused = store.fast_forward_branch("agent_gs", "gs_target", Some(ws), &|| Ok(()));
        assert!(
            matches!(&refused, Err(WorkspaceError::Unavailable(message)) if message.contains(local)),
            "{refused:?}"
        );
        let now = store
            .branch_snapshot("agent_gs")
            .expect("read")
            .expect("head");
        assert_eq!(now.id, head.id);
        assert!(dir.join(local).is_file(), "{local} kept");
        assert!(!dir.join("sub/b.txt").exists(), "nothing written");
    }

    /// The temporary files of any write run left in `directory`.
    fn write_temps_in(directory: &Path) -> Vec<PathBuf> {
        fs::read_dir(directory)
            .expect("list")
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .as_bytes()
                    .starts_with(WRITE_TEMP_PREFIX.as_bytes())
            })
            .map(|entry| entry.path())
            .collect()
    }

    /// `agent_ff` and its workspace at the target, its marker gone.
    fn assert_fast_forwarded(
        store: &D6Workspace<InMemoryRefLedger>,
        dir: &Path,
        target: &LedgerSnapshot,
    ) {
        let now = store
            .branch_snapshot("agent_ff")
            .expect("read")
            .expect("head");
        assert_eq!(now.id, target.id, "the branch at the target");
        assert_eq!(
            fs::read_to_string(dir.join("README.md")).expect("README"),
            "C2\n"
        );
        assert_eq!(
            fs::read_to_string(dir.join("added.txt")).expect("added"),
            "added\n"
        );
        assert!(!dir.join("gone.txt").exists(), "removed");
        assert_eq!(
            fs::read_to_string(dir.join("kept.txt")).expect("kept"),
            "kept\n"
        );
        assert_eq!(
            fs::read_to_string(dir.join("sub/inner.txt")).expect("inner"),
            "inner C2\n"
        );
        assert_eq!(
            store.fast_forward_marker("agent_ff").expect("read"),
            None,
            "the marker gone"
        );
        for directory in [dir.to_path_buf(), dir.join("sub")] {
            let leftovers = write_temps_in(&directory);
            assert!(leftovers.is_empty(), "{leftovers:?}");
        }
    }

    /// A fast-forward a crash cut short after the workspace was brought to
    /// the target, before the ref moved (its marker left), is taken up
    /// again: the ref moves, the marker goes.
    #[test]
    fn a_fast_forward_cut_short_after_its_update_is_taken_up_again() {
        let (_scratch, _cas, _ledger, store, _clock) = test_workspace();
        let (ws, dir, head, target) = fast_forward_fixture(&store);
        store
            .write_fast_forward("agent_ff", &fast_forward_marker_of(&head, &target))
            .expect("marker");
        apply_two_tree_update(&store.store, &dir, &head.tree, &target.tree).expect("updated");
        store.invalidate_stat_cache("agent_ff", Some(&dir));
        assert!(
            store
                .fast_forward_branch("agent_ff", "agent_ff_target", Some(&ws), &|| Ok(()))
                .expect("taken up")
        );
        assert_fast_forwarded(&store, &dir, &target);
    }

    /// A fast-forward a crash cut short in the middle of its update (one
    /// file written, one removed, one not yet added, a write's temporary
    /// file left), its marker left, is taken up again and ends at the
    /// target.
    #[test]
    fn a_fast_forward_cut_short_in_its_update_converges_on_the_target() {
        let (_scratch, _cas, _ledger, store, _clock) = test_workspace();
        let (ws, dir, head, target) = fast_forward_fixture(&store);
        store
            .write_fast_forward("agent_ff", &fast_forward_marker_of(&head, &target))
            .expect("marker");
        fs::write(dir.join("README.md"), "C2\n").expect("written");
        fs::remove_file(dir.join("gone.txt")).expect("removed");
        fs::write(write_temp_path(&dir.join("added.txt"), "r1"), "add").expect("a write cut short");
        store.invalidate_stat_cache("agent_ff", Some(&dir));
        assert!(
            store
                .fast_forward_branch("agent_ff", "agent_ff_target", Some(&ws), &|| Ok(()))
                .expect("taken up")
        );
        assert_fast_forwarded(&store, &dir, &target);
    }

    /// A fast-forward a crash cut short after its ref moved, before its
    /// marker went, leaves nothing behind: the next one finds the branch at
    /// the target and removes the marker.
    #[test]
    fn a_fast_forward_cut_short_after_its_ref_moved_clears_its_marker() {
        let (_scratch, _cas, _ledger, store, _clock) = test_workspace();
        let (ws, dir, head, target) = fast_forward_fixture(&store);
        assert!(
            store
                .fast_forward_branch("agent_ff", "agent_ff_target", Some(&ws), &|| Ok(()))
                .expect("moved")
        );
        store
            .write_fast_forward("agent_ff", &fast_forward_marker_of(&head, &target))
            .expect("the marker a crash left");
        assert!(
            !store
                .fast_forward_branch("agent_ff", "agent_ff_target", Some(&ws), &|| Ok(()))
                .expect("at the target")
        );
        assert_fast_forwarded(&store, &dir, &target);
    }

    /// A marker never excuses work no checkpoint took: an untracked file,
    /// an edit of a path the fast-forward does not touch, and a touched
    /// path that is neither the head's nor the target's each fail closed,
    /// nothing moved; once the workspace holds only what the fast-forward
    /// wrote, it goes.
    #[test]
    fn a_fast_forward_marker_never_excuses_unrelated_changes() {
        let (_scratch, _cas, _ledger, store, _clock) = test_workspace();
        let (ws, dir, head, target) = fast_forward_fixture(&store);
        store
            .write_fast_forward("agent_ff", &fast_forward_marker_of(&head, &target))
            .expect("marker");
        fs::write(dir.join("README.md"), "C2\n").expect("half updated");
        for (path, body, then) in [
            ("notes.txt", "mine\n", None),
            ("kept.txt", "edited\n", Some("kept\n")),
            ("README.md", "neither\n", Some("C2\n")),
        ] {
            fs::write(dir.join(path), body).expect("a change");
            store.invalidate_stat_cache("agent_ff", Some(&dir));
            let refused =
                store.fast_forward_branch("agent_ff", "agent_ff_target", Some(&ws), &|| Ok(()));
            assert!(
                matches!(&refused, Err(error) if error.to_string().contains("no checkpoint took")),
                "{path}: {refused:?}"
            );
            let now = store
                .branch_snapshot("agent_ff")
                .expect("read")
                .expect("head");
            assert_eq!(now.id, head.id, "{path}: nothing moved");
            match then {
                Some(restored) => fs::write(dir.join(path), restored).expect("restore"),
                None => fs::remove_file(dir.join(path)).expect("remove"),
            }
        }
        store.invalidate_stat_cache("agent_ff", Some(&dir));
        assert!(
            store
                .fast_forward_branch("agent_ff", "agent_ff_target", Some(&ws), &|| Ok(()))
                .expect("taken up")
        );
        assert_fast_forwarded(&store, &dir, &target);
    }

    /// A name at the filesystem's limit (255 bytes) the target adds is
    /// written as any other: its temporary file's name is short and never
    /// its own.
    #[test]
    fn a_fast_forward_writes_a_name_at_the_filesystems_limit() {
        let (_scratch, _cas, _ledger, store, _clock) = test_workspace();
        let (ws, dir, _head, _target) = fast_forward_fixture(&store);
        let long = format!("{}.txt", "n".repeat(251));
        assert_eq!(long.len(), 255);
        let target = target_from(&store, "agent_ff_target", "ff_long", |hdir| {
            fs::write(hdir.join(&long), "long\n").expect("write");
        });
        assert!(
            store
                .fast_forward_branch("agent_ff", "ff_long", Some(&ws), &|| Ok(()))
                .expect("moved")
        );
        assert_eq!(
            fs::read_to_string(dir.join(&long)).expect("the long name"),
            "long\n"
        );
        let now = store
            .branch_snapshot("agent_ff")
            .expect("read")
            .expect("head");
        assert_eq!(now.id, target.id);
        assert!(write_temps_in(&dir).is_empty());
    }

    /// Taking a fast-forward up again removes only its own runs' temporary
    /// files: a hidden file of another form, or of another run, stays and
    /// is work no checkpoint took (fail closed); a link where the workspace
    /// has a directory is never followed out of it.
    #[test]
    fn a_fast_forward_sweeps_only_its_own_temporary_files() {
        let (scratch, _cas, _ledger, store, _clock) = test_workspace();
        let (ws, dir, head, target) = fast_forward_fixture(&store);
        store
            .write_fast_forward("agent_ff", &fast_forward_marker_of(&head, &target))
            .expect("marker");
        fs::write(dir.join("README.md"), "C2\n").expect("half updated");
        let attempt = || {
            store.invalidate_stat_cache("agent_ff", Some(&dir));
            store.fast_forward_branch("agent_ff", "agent_ff_target", Some(&ws), &|| Ok(()))
        };
        for stranger in [".foo.spawn-d6-write.1.0", ".spawn-d6-tmp-other-0"] {
            fs::write(dir.join(stranger), "not ours\n").expect("a stranger");
            let refused = attempt();
            assert!(
                matches!(&refused, Err(error) if error.to_string().contains("no checkpoint took")),
                "{stranger}: {refused:?}"
            );
            assert!(dir.join(stranger).exists(), "{stranger} kept");
            fs::remove_file(dir.join(stranger)).expect("remove");
        }

        let outside = scratch.join("outside");
        fs::create_dir_all(&outside).expect("outside");
        let theirs = outside.join(format!("{WRITE_TEMP_PREFIX}r1-0"));
        fs::write(&theirs, "outside\n").expect("a file outside");
        fs::remove_dir_all(dir.join("sub")).expect("remove sub");
        std::os::unix::fs::symlink(&outside, dir.join("sub")).expect("a link for sub");
        let refused = attempt();
        assert!(refused.is_err(), "a link for sub: {refused:?}");
        assert!(theirs.exists(), "nothing removed through the link");
        fs::remove_file(dir.join("sub")).expect("unlink");
        fs::create_dir_all(dir.join("sub")).expect("sub");
        fs::write(dir.join("sub/inner.txt"), "inner C1\n").expect("restore");

        fs::write(write_temp_path(&dir.join("sub/inner.txt"), "r1"), "cut").expect("ours");
        store.invalidate_stat_cache("agent_ff", Some(&dir));
        assert!(
            store
                .fast_forward_branch("agent_ff", "agent_ff_target", Some(&ws), &|| Ok(()))
                .expect("taken up")
        );
        assert_fast_forwarded(&store, &dir, &target);
    }

    /// A fast-forward toward B cut short with the workspace at B, then one
    /// toward C (the source moved on) cut short right after its marker,
    /// the workspace still at B: the second marker carries B and the first
    /// run, so the last attempt takes the workspace from B to C. Without
    /// them, B's entries would be work no checkpoint took.
    #[test]
    fn a_fast_forward_cut_short_twice_toward_a_moving_target_converges() {
        let (_scratch, _cas, _ledger, store, _clock) = test_workspace();
        let (ws, dir, head, b) = fast_forward_fixture(&store);
        let c = target_from(&store, "agent_ff_target", "ff_next", |hdir| {
            fs::write(hdir.join("README.md"), "C3\n").expect("write");
            fs::write(hdir.join("third.txt"), "third\n").expect("write");
        });
        let first = fast_forward_marker_of(&head, &b);
        store
            .write_fast_forward("agent_ff", &first)
            .expect("marker");
        apply_two_tree_update_as(
            &store.store,
            &dir,
            &head.tree,
            &b.tree,
            &first.run_id,
            || Ok(()),
        )
        .expect("the workspace at B");

        let second = FastForward::over(&head, &c, "r2".to_string(), Some(&first));
        assert_eq!(second.prior_trees, vec![b.tree.clone()]);
        assert_eq!(second.prior_run_ids, vec!["r1".to_string()]);
        assert_eq!(
            FastForward::over(&head, &c, "r3".to_string(), Some(&second)).prior_run_ids,
            vec!["r1".to_string(), "r2".to_string()],
            "carried again by a third"
        );

        let bare = FastForward::over(&head, &c, "r2".to_string(), None);
        store.write_fast_forward("agent_ff", &bare).expect("marker");
        store.invalidate_stat_cache("agent_ff", Some(&dir));
        let refused = store.fast_forward_branch("agent_ff", "ff_next", Some(&ws), &|| Ok(()));
        assert!(
            matches!(&refused, Err(error) if error.to_string().contains("no checkpoint took")),
            "{refused:?}"
        );

        store
            .write_fast_forward("agent_ff", &second)
            .expect("marker");
        assert_eq!(
            store.fast_forward_marker("agent_ff").expect("read"),
            Some(second.clone()),
            "read back as written"
        );
        fs::write(write_temp_path(&dir.join("third.txt"), "r1"), "cut")
            .expect("the first run's write cut short");
        store.invalidate_stat_cache("agent_ff", Some(&dir));
        assert!(
            store
                .fast_forward_branch("agent_ff", "ff_next", Some(&ws), &|| Ok(()))
                .expect("taken up")
        );
        let now = store
            .branch_snapshot("agent_ff")
            .expect("read")
            .expect("head");
        assert_eq!(now.id, c.id, "the branch at C");
        for (path, body) in [
            ("README.md", "C3\n"),
            ("third.txt", "third\n"),
            ("added.txt", "added\n"),
            ("sub/inner.txt", "inner C2\n"),
        ] {
            assert_eq!(fs::read_to_string(dir.join(path)).expect(path), body);
        }
        assert!(!dir.join("gone.txt").exists());
        assert_eq!(store.fast_forward_marker("agent_ff").expect("read"), None);
        assert!(write_temps_in(&dir).is_empty());
    }

    /// A fast-forward replacing a gitlink's directory with a file, cut
    /// short between the directory's removal and the file's rename (the
    /// path missing), is taken up again and ends at the target.
    #[test]
    fn a_fast_forward_cut_short_between_a_gitlink_and_a_file_converges() {
        let (_scratch, cas, _ledger, store, _clock) = test_workspace();
        let seed = BranchName::new("agent_seed").expect("branch");
        store.ensure_branch(&seed, None).expect("ensure_branch");
        let (readme, readme_len) = cas.put_bytes_blob(b"base\n").expect("put blob");
        let tree = cas
            .put_tree_cached(
                &Tree::from_entries(vec![
                    TreeEntry::file(b"README.md".to_vec(), &readme, readme_len),
                    TreeEntry::gitlink(b"module".to_vec(), &[0xAB_u8; 20]).expect("gitlink"),
                ])
                .expect("tree"),
            )
            .expect("put tree");
        let main0 = store.main_snapshot().expect("main").expect("present");
        let body = format_commit_body(
            "spawn <s@l> 1700000010 +0000",
            "spawn <s@l> 1700000010 +0000",
            "a module\n",
        );
        let snap = cas
            .cas()
            .put_merkle_snapshot(&Snapshot {
                tree,
                parents: vec![main0.id.clone()],
                commit_body: body,
            })
            .expect("put snap");
        store
            .land_main_snapshot(Some(&main0.id), &snap, Some(1), "test seed")
            .expect("land main");
        let branch = BranchName::new("agent_gl").expect("branch");
        store.ensure_branch(&branch, None).expect("ensure_branch");
        let ws = store.mount(&branch).expect("mount");
        let dir = PathBuf::from(ws.path());
        assert!(dir.join("module").is_dir(), "the gitlink's directory");
        let head = store
            .branch_snapshot("agent_gl")
            .expect("read")
            .expect("head");
        let target = target_from(&store, "agent_gl", "gl_target", |hdir| {
            fs::remove_dir_all(hdir.join("module")).expect("remove");
            fs::write(hdir.join("module"), "a file now\n").expect("write");
        });
        let flat = cas.flatten_tree(&target.tree).expect("flatten");
        assert_eq!(flat[b"module".as_slice()].kind, TreeEntryKind::File);

        store
            .write_fast_forward(
                "agent_gl",
                &FastForward::over(&head, &target, "r1".to_string(), None),
            )
            .expect("marker");
        fs::remove_dir_all(dir.join("module")).expect("removed, the file not renamed in yet");
        store.invalidate_stat_cache("agent_gl", Some(&dir));
        assert!(
            store
                .fast_forward_branch("agent_gl", "gl_target", Some(&ws), &|| Ok(()))
                .expect("taken up")
        );
        assert_eq!(
            fs::read_to_string(dir.join("module")).expect("the file"),
            "a file now\n"
        );
        let now = store
            .branch_snapshot("agent_gl")
            .expect("read")
            .expect("head");
        assert_eq!(now.id, target.id);
        assert_eq!(store.fast_forward_marker("agent_gl").expect("read"), None);
    }

    /// A fast-forward whose target tracks a file an ignore rule matches
    /// (tracked before the rule came back), cut short after the file was
    /// written and before the ref moved, is taken up again: the file is
    /// read as the target's, not refused as an untracked one in the way.
    #[test]
    fn a_fast_forward_cut_short_after_writing_a_tracked_ignored_file_converges() {
        let (_scratch, _cas, _ledger, store, _clock) = test_workspace();
        let branch = BranchName::new("agent_ig").expect("branch");
        store.ensure_branch(&branch, None).expect("ensure_branch");
        let ws = store.mount(&branch).expect("mount");
        let dir = PathBuf::from(ws.path());
        fs::write(dir.join(".gitignore"), "*.log\n").expect("write");
        fs::write(dir.join("README.md"), "C1\n").expect("write");
        assert!(matches!(
            store.checkpoint(&ws, "C1").expect("checkpoint"),
            Commit::Created(_)
        ));
        let head = store
            .branch_snapshot("agent_ig")
            .expect("read")
            .expect("C1");
        target_from(&store, "agent_ig", "agent_ig_unruled", |hdir| {
            fs::remove_file(hdir.join(".gitignore")).expect("remove");
            fs::write(hdir.join("forced.log"), "forced\n").expect("write");
        });
        let target = target_from(&store, "agent_ig_unruled", "ig_target", |hdir| {
            fs::write(hdir.join(".gitignore"), "*.log\n").expect("write");
        });
        let flat = store.store.flatten_tree(&target.tree).expect("flatten");
        assert!(
            flat.contains_key(b"forced.log".as_slice()),
            "tracked though ignored"
        );
        assert!(flat.contains_key(b".gitignore".as_slice()));

        store
            .write_fast_forward(
                "agent_ig",
                &FastForward::over(&head, &target, "r1".to_string(), None),
            )
            .expect("marker");
        fs::write(dir.join("forced.log"), "forced\n").expect("written, the ref not moved yet");
        store.invalidate_stat_cache("agent_ig", Some(&dir));
        assert!(
            store
                .fast_forward_branch("agent_ig", "ig_target", Some(&ws), &|| Ok(()))
                .expect("taken up")
        );
        let now = store
            .branch_snapshot("agent_ig")
            .expect("read")
            .expect("head");
        assert_eq!(now.id, target.id);
        assert_eq!(
            fs::read_to_string(dir.join("forced.log")).expect("the file"),
            "forced\n"
        );
        assert_eq!(store.fast_forward_marker("agent_ig").expect("read"), None);
    }

    /// Moving a gitlink's pointer keeps its directory as it is: a local
    /// file in it stays, and the update succeeds.
    #[test]
    fn a_gitlink_pointer_update_keeps_its_directory_and_what_is_in_it() {
        let (scratch, cas, _ledger, _store, _clock) = test_workspace();
        let (readme, readme_len) = cas.put_bytes_blob(b"base\n").expect("put blob");
        let tree = |oid: u8| {
            cas.put_tree_cached(
                &Tree::from_entries(vec![
                    TreeEntry::file(b"README.md".to_vec(), &readme, readme_len),
                    TreeEntry::gitlink(b"module".to_vec(), &[oid; 20]).expect("gitlink"),
                ])
                .expect("tree"),
            )
            .expect("put tree")
        };
        let (from, to) = (tree(0xAB), tree(0xCD));
        let dir = scratch.join("gitlink-update");
        fs::create_dir_all(dir.join("module")).expect("the gitlink's directory");
        fs::write(dir.join("README.md"), "base\n").expect("write");
        fs::write(dir.join("module/local.txt"), "mine\n").expect("a local file");
        let changed = apply_two_tree_update(&cas, &dir, &from, &to).expect("updated");
        assert_eq!(changed, vec!["module".to_string()]);
        assert!(is_real_directory(&dir.join("module")));
        assert_eq!(
            fs::read_to_string(dir.join("module/local.txt")).expect("kept"),
            "mine\n"
        );
    }

    /// A fast-forward whose target tracks an engine's runtime file neither
    /// the head nor main tracks (`.claude/settings.local.json`), cut short
    /// after the file was written and before the ref moved, is taken up
    /// again: the file is read as the target's, neither skipped nor
    /// refused as a leak.
    #[test]
    fn a_fast_forward_cut_short_after_writing_a_tracked_runtime_file_converges() {
        let (_scratch, cas, _ledger, store, _clock) = test_workspace();
        let branch = BranchName::new("agent_rt").expect("branch");
        store.ensure_branch(&branch, None).expect("ensure_branch");
        let ws = store.mount(&branch).expect("mount");
        let dir = PathBuf::from(ws.path());
        fs::write(dir.join("README.md"), "C1\n").expect("write");
        assert!(matches!(
            store.checkpoint(&ws, "C1").expect("checkpoint"),
            Commit::Created(_)
        ));
        let head = store
            .branch_snapshot("agent_rt")
            .expect("read")
            .expect("C1");
        let (settings, settings_len) = cas.put_bytes_blob(b"{}\n").expect("put blob");
        let tree = cas
            .apply_mutations(
                &head.tree,
                &[TreeMutation::Upsert {
                    path: vec![b".claude".to_vec(), b"settings.local.json".to_vec()],
                    kind: TreeEntryKind::File,
                    id: settings.as_bytes(),
                    size: settings_len,
                }],
            )
            .expect("the target's tree");
        let body = format_commit_body(
            "spawn <s@l> 1700000020 +0000",
            "spawn <s@l> 1700000020 +0000",
            "runtime settings\n",
        );
        let snap = cas
            .cas()
            .put_merkle_snapshot(&Snapshot {
                tree,
                parents: vec![head.id.clone()],
                commit_body: body,
            })
            .expect("put snap");
        // A branch names it through main for a moment; main is put back,
        // so neither the head nor main tracks the file.
        let main0 = store.main_snapshot().expect("main").expect("present");
        store
            .land_main_snapshot(Some(&main0.id), &snap, Some(1), "test target")
            .expect("land the target");
        store
            .ensure_branch(&BranchName::new("rt_target").expect("branch"), None)
            .expect("the target's branch");
        let landed = store.main_snapshot().expect("main").expect("present");
        store
            .land_main_snapshot(Some(&landed.id), &main0.id, Some(2), "test back")
            .expect("main put back");
        let target = store
            .branch_snapshot("rt_target")
            .expect("read")
            .expect("the target");
        let main_now = store.main_snapshot().expect("main").expect("present");
        assert_eq!(main_now.id, main0.id);
        let in_main = cas.flatten_tree(&main_now.tree).expect("flatten");
        assert!(!in_main.contains_key(b".claude/settings.local.json".as_slice()));

        store
            .write_fast_forward(
                "agent_rt",
                &FastForward::over(&head, &target, "r1".to_string(), None),
            )
            .expect("marker");
        fs::create_dir_all(dir.join(".claude")).expect(".claude");
        fs::write(dir.join(".claude/settings.local.json"), "{}\n")
            .expect("written, the ref not moved yet");
        store.invalidate_stat_cache("agent_rt", Some(&dir));
        assert!(
            store
                .fast_forward_branch("agent_rt", "rt_target", Some(&ws), &|| Ok(()))
                .expect("taken up")
        );
        let now = store
            .branch_snapshot("agent_rt")
            .expect("read")
            .expect("head");
        assert_eq!(now.id, target.id);
        assert_eq!(store.fast_forward_marker("agent_rt").expect("read"), None);
    }

    /// A workspace whose root is a link to a directory elsewhere is never
    /// fast-forwarded nor swept: a file there named like the marked run's
    /// temporary files stays, and nothing moves. Once the workspace is its
    /// own directory again, the fast-forward is taken up.
    #[test]
    fn a_fast_forward_refuses_a_workspace_root_that_is_a_link() {
        let (scratch, _cas, _ledger, store, _clock) = test_workspace();
        let (ws, dir, head, target) = fast_forward_fixture(&store);
        store
            .write_fast_forward("agent_ff", &fast_forward_marker_of(&head, &target))
            .expect("marker");
        let outside = scratch.join("outside-root");
        fs::create_dir_all(&outside).expect("outside");
        let theirs = outside.join(format!("{WRITE_TEMP_PREFIX}r1-0"));
        fs::write(&theirs, "outside\n").expect("a file outside");
        let aside = scratch.join("workspace-aside");
        fs::rename(&dir, &aside).expect("the workspace moved aside");
        std::os::unix::fs::symlink(&outside, &dir).expect("a link for the root");
        let refused =
            store.fast_forward_branch("agent_ff", "agent_ff_target", Some(&ws), &|| Ok(()));
        assert!(refused.is_err(), "{refused:?}");
        assert!(theirs.exists(), "nothing removed through the link");
        let now = store
            .branch_snapshot("agent_ff")
            .expect("read")
            .expect("head");
        assert_eq!(now.id, head.id, "nothing moved");

        fs::remove_file(&dir).expect("unlink");
        fs::rename(&aside, &dir).expect("the workspace back");
        store.invalidate_stat_cache("agent_ff", Some(&dir));
        assert!(
            store
                .fast_forward_branch("agent_ff", "agent_ff_target", Some(&ws), &|| Ok(()))
                .expect("taken up")
        );
        assert_fast_forwarded(&store, &dir, &target);
    }

    /// A gitlink's directory holding a local file is never removed, nor
    /// replaced with a file: both updates are refused and the file stays.
    /// Empty, it goes either way.
    #[test]
    fn a_gitlink_directory_holding_local_files_is_never_removed_or_replaced() {
        let (scratch, cas, _ledger, _store, _clock) = test_workspace();
        let (readme, readme_len) = cas.put_bytes_blob(b"base\n").expect("put blob");
        let (file, file_len) = cas.put_bytes_blob(b"a file now\n").expect("put blob");
        let tree = |module: Option<TreeEntry>| {
            let mut entries = vec![TreeEntry::file(b"README.md".to_vec(), &readme, readme_len)];
            entries.extend(module);
            cas.put_tree_cached(&Tree::from_entries(entries).expect("tree"))
                .expect("put tree")
        };
        let gitlink = tree(Some(
            TreeEntry::gitlink(b"module".to_vec(), &[0xAB_u8; 20]).expect("gitlink"),
        ));
        let removed = tree(None);
        let replaced = tree(Some(TreeEntry::file(b"module".to_vec(), &file, file_len)));
        let dir = scratch.join("gitlink-goes");
        fs::create_dir_all(dir.join("module")).expect("the gitlink's directory");
        fs::write(dir.join("README.md"), "base\n").expect("write");
        fs::write(dir.join("module/local.txt"), "mine\n").expect("a local file");
        for to in [&removed, &replaced] {
            let refused = apply_two_tree_update(&cas, &dir, &gitlink, to);
            assert!(
                matches!(&refused, Err(error) if error.to_string().contains("is non-empty")),
                "{refused:?}"
            );
            assert_eq!(
                fs::read_to_string(dir.join("module/local.txt")).expect("kept"),
                "mine\n"
            );
        }

        fs::remove_file(dir.join("module/local.txt")).expect("remove");
        apply_two_tree_update(&cas, &dir, &gitlink, &replaced).expect("replaced");
        assert_eq!(
            fs::read_to_string(dir.join("module")).expect("the file"),
            "a file now\n"
        );
        fs::remove_file(dir.join("module")).expect("remove");
        fs::create_dir(dir.join("module")).expect("an empty gitlink directory");
        apply_two_tree_update(&cas, &dir, &gitlink, &removed).expect("removed");
        assert!(fs::symlink_metadata(dir.join("module")).is_err(), "gone");
    }

    /// A fast-forward replacing a gitlink with tracked files, cut short
    /// after the gitlink's directory went and one file was written, is
    /// taken up again: the directory is read for that file, and only the
    /// other is written.
    #[test]
    fn a_fast_forward_cut_short_replacing_a_gitlink_with_files_converges() {
        let (_scratch, cas, _ledger, store, _clock) = test_workspace();
        let (ws, dir, _head, target) = gitlink_to_files_cut_short(&store, &cas);
        assert!(
            store
                .fast_forward_branch("agent_gs", "gs_target", Some(&ws), &|| Ok(()))
                .expect("taken up")
        );
        let now = store
            .branch_snapshot("agent_gs")
            .expect("read")
            .expect("head");
        assert_eq!(now.id, target.id);
        assert_eq!(fs::read_to_string(dir.join("sub/a.txt")).expect("a"), "a\n");
        assert_eq!(fs::read_to_string(dir.join("sub/b.txt")).expect("b"), "b\n");
        assert_eq!(store.fast_forward_marker("agent_gs").expect("read"), None);
    }

    /// A fast-forward its checks refuse (a gitlink's directory holding a
    /// local file the target tracks, the same bytes) leaves no marker: a
    /// later one, to a target past it that drops the directory, is refused
    /// too, and never takes the local file for the first one's write.
    #[test]
    fn a_fast_forward_refused_by_its_checks_leaves_no_marker_to_misread_a_local_file() {
        let (_scratch, cas, _ledger, store, _clock) = test_workspace();
        let (ws, dir, head, files) = gitlink_and_files(&store, &cas);
        fs::write(dir.join("sub/a.txt"), "a\n").expect("a local file");
        store.invalidate_stat_cache("agent_gs", Some(&dir));
        let refused = store.fast_forward_branch("agent_gs", "gs_target", Some(&ws), &|| Ok(()));
        assert!(
            matches!(&refused, Err(error) if error.to_string().contains("is non-empty")),
            "{refused:?}"
        );
        assert_eq!(store.fast_forward_marker("agent_gs").expect("read"), None);

        let dropped = cas
            .apply_mutations(
                &files.tree,
                &[
                    TreeMutation::Remove {
                        path: vec![b"sub".to_vec()],
                    },
                    upsert(&cas, &["c.txt"], b"c\n"),
                ],
            )
            .expect("the later target's tree");
        branch_at_tree(&store, &cas, "gs_later", dropped, vec![files.id.clone()]);
        let again = store.fast_forward_branch("agent_gs", "gs_later", Some(&ws), &|| Ok(()));
        assert!(
            matches!(&again, Err(error) if error.to_string().contains("is non-empty")),
            "{again:?}"
        );
        assert_eq!(
            fs::read_to_string(dir.join("sub/a.txt")).expect("kept"),
            "a\n"
        );
        let now = store
            .branch_snapshot("agent_gs")
            .expect("read")
            .expect("head");
        assert_eq!(now.id, head.id);
        assert_eq!(store.fast_forward_marker("agent_gs").expect("read"), None);
    }

    /// A fast-forward replacing a gitlink with files, taken up again while
    /// the directory also holds a file an ignore rule matches and no target
    /// has (`sub/private.log`), is refused: the directory is read raw.
    #[test]
    fn a_gitlink_taken_up_again_holding_an_ignored_file_is_refused() {
        let (_scratch, cas, _ledger, store, _clock) = test_workspace();
        let (ws, dir, head, _target) = gitlink_to_files_cut_short(&store, &cas);
        fs::write(dir.join("sub/private.log"), "mine\n").expect("an ignored file");
        store.invalidate_stat_cache("agent_gs", Some(&dir));
        assert_not_taken_up(&store, &ws, &dir, &head, "sub/private.log");
    }

    /// As [`a_gitlink_taken_up_again_holding_an_ignored_file_is_refused`],
    /// the extra file past the size bound (`sub/huge.bin`), which no target
    /// has: refused, never left out as oversized.
    #[test]
    fn a_gitlink_taken_up_again_holding_an_oversized_file_is_refused() {
        let (_scratch, cas, _ledger, store, _clock) = test_workspace_bounded(64);
        let (ws, dir, head, _target) = gitlink_to_files_cut_short(&store, &cas);
        fs::write(dir.join("sub/huge.bin"), vec![b'x'; 256]).expect("an oversized file");
        store.invalidate_stat_cache("agent_gs", Some(&dir));
        assert_not_taken_up(&store, &ws, &dir, &head, "sub/huge.bin");
    }

    /// A fast-forward that makes a tracked file `p` a directory holding
    /// `p/q/r` goes at its first try: `p` goes before anything is made
    /// below it, so nothing below it is looked for.
    #[test]
    fn a_fast_forward_turning_a_file_into_a_deep_directory_goes_at_once() {
        let (_scratch, _cas, _ledger, store, _clock) = test_workspace();
        let branch = BranchName::new("agent_pq").expect("branch");
        store.ensure_branch(&branch, None).expect("ensure_branch");
        let ws = store.mount(&branch).expect("mount");
        let dir = PathBuf::from(ws.path());
        fs::write(dir.join("p"), "a file\n").expect("write");
        assert!(matches!(
            store.checkpoint(&ws, "C1").expect("checkpoint"),
            Commit::Created(_)
        ));
        let target = target_from(&store, "agent_pq", "pq_target", |hdir| {
            fs::remove_file(hdir.join("p")).expect("remove");
            fs::create_dir_all(hdir.join("p/q")).expect("mkdir");
            fs::write(hdir.join("p/q/r"), "deep\n").expect("write");
        });
        assert!(
            store
                .fast_forward_branch("agent_pq", "pq_target", Some(&ws), &|| Ok(()))
                .expect("at the first try")
        );
        let now = store
            .branch_snapshot("agent_pq")
            .expect("read")
            .expect("head");
        assert_eq!(now.id, target.id);
        assert_eq!(fs::read_to_string(dir.join("p/q/r")).expect("r"), "deep\n");
    }

    /// A gitlink `p/sub` a first target made files, and a later one, cut
    /// short, put a link at `p` (to a directory outside holding
    /// `sub/extra.txt`): the fast-forward taken up again never reads
    /// through the link for what the first one wrote, and goes.
    #[test]
    fn a_gitlink_below_a_link_a_later_target_made_is_never_read_through_it() {
        let (scratch, cas, _ledger, store, _clock) = test_workspace();
        let seed = BranchName::new("agent_seed").expect("branch");
        store.ensure_branch(&seed, None).expect("ensure_branch");
        let main0 = store.main_snapshot().expect("main").expect("present");
        let outside = scratch.join("outside");
        fs::create_dir_all(outside.join("sub")).expect("outside");
        fs::write(outside.join("sub/extra.txt"), "theirs\n").expect("write");
        let link = outside.to_string_lossy().into_owned();
        let tree = cas
            .apply_mutations(
                &main0.tree,
                &[
                    upsert(&cas, &["README.md"], b"base\n"),
                    upsert_as(&cas, &["p", "sub"], TreeEntryKind::Gitlink, &[0xAB_u8; 20]),
                ],
            )
            .expect("the head's tree");
        let head = branch_at_tree(&store, &cas, "agent_pl", tree, vec![main0.id.clone()]);
        let ws = store
            .mount(&BranchName::new("agent_pl").expect("branch"))
            .expect("mount");
        let dir = PathBuf::from(ws.path());
        let tree = cas
            .apply_mutations(
                &head.tree,
                &[
                    TreeMutation::Remove {
                        path: vec![b"p".to_vec(), b"sub".to_vec()],
                    },
                    upsert(&cas, &["p", "sub", "a.txt"], b"a\n"),
                ],
            )
            .expect("the first target's tree");
        let files = branch_at_tree(&store, &cas, "pl_files", tree, vec![head.id.clone()]);
        let tree = cas
            .apply_mutations(
                &files.tree,
                &[TreeMutation::Remove {
                    path: vec![b"p".to_vec()],
                }],
            )
            .expect("p gone");
        let tree = cas
            .apply_mutations(
                &tree,
                &[upsert_as(
                    &cas,
                    &["p"],
                    TreeEntryKind::Symlink,
                    link.as_bytes(),
                )],
            )
            .expect("the later target's tree");
        let linked = branch_at_tree(&store, &cas, "pl_linked", tree, vec![files.id.clone()]);

        let first = FastForward::over(&head, &files, "r1".to_string(), None);
        store
            .write_fast_forward(
                "agent_pl",
                &FastForward::over(&head, &linked, "r2".to_string(), Some(&first)),
            )
            .expect("marker");
        fs::remove_dir_all(dir.join("p")).expect("p went");
        std::os::unix::fs::symlink(&outside, dir.join("p")).expect("p made a link");
        store.invalidate_stat_cache("agent_pl", Some(&dir));
        assert!(
            store
                .fast_forward_branch("agent_pl", "pl_linked", Some(&ws), &|| Ok(()))
                .expect("taken up")
        );
        let now = store
            .branch_snapshot("agent_pl")
            .expect("read")
            .expect("head");
        assert_eq!(now.id, linked.id);
        assert_eq!(
            fs::read_to_string(outside.join("sub/extra.txt")).expect("theirs"),
            "theirs\n"
        );
        assert_eq!(store.fast_forward_marker("agent_pl").expect("read"), None);
    }

    /// A fast-forward replacing a gitlink with files, cut short with an
    /// empty directory in it that no target has anything below
    /// (`sub/stray`: no write made it, so it is no one's), is refused when
    /// taken up again: an empty directory is only ever a gitlink's. An
    /// empty one a target does have files below (`sub/dir`, the target's
    /// `sub/dir/f.txt`) is a parent the cut-short write made, and is
    /// removed first ([`prune_written_parents`]), whatever follows.
    #[test]
    fn a_gitlink_taken_up_again_holding_an_empty_directory_is_refused() {
        let (_scratch, cas, _ledger, store, _clock) = test_workspace();
        let entries = vec![
            upsert(&cas, &["sub", "a.txt"], b"a\n"),
            upsert(&cas, &["sub", "dir", "f.txt"], b"f\n"),
        ];
        let (ws, dir, head, _target) =
            gitlink_replaced_cut_short(&store, &cas, "gs_deep", entries, |sub| {
                fs::write(sub.join("a.txt"), "a\n").expect("one file written");
                fs::create_dir(sub.join("dir")).expect("the parent the write made");
                fs::create_dir(sub.join("stray")).expect("an untracked empty directory");
            });
        let refused = store.fast_forward_branch("agent_gs", "gs_deep", Some(&ws), &|| Ok(()));
        assert!(
            matches!(&refused, Err(WorkspaceError::Unavailable(message)) if message.contains("sub/stray")),
            "{refused:?}"
        );
        assert!(is_real_directory(&dir.join("sub/stray")), "kept");
        assert!(!dir.join("sub/dir").exists(), "the written parent removed");
        let now = store
            .branch_snapshot("agent_gs")
            .expect("read")
            .expect("head");
        assert_eq!(now.id, head.id);
        assert!(!dir.join("sub/dir/f.txt").exists(), "nothing written");
    }

    /// A fast-forward replacing a gitlink with a file deep below it
    /// (`sub/deep/file`), cut short once the write made `sub/deep` and
    /// before the file, is taken up again toward that target, and toward a
    /// later one that drops `sub`: the empty parent the cut-short write made
    /// is removed first ([`prune_written_parents`]), so neither is refused,
    /// and nothing empty is left behind.
    #[test]
    fn a_gitlink_replaced_by_a_deep_file_cut_short_converges_toward_it_or_past_it() {
        for later in [false, true] {
            let (_scratch, cas, _ledger, store, _clock) = test_workspace();
            let entries = vec![upsert(&cas, &["sub", "deep", "file"], b"deep\n")];
            let (ws, dir, _head, target) =
                gitlink_replaced_cut_short(&store, &cas, "gs_deep", entries, |sub| {
                    fs::create_dir(sub.join("deep")).expect("the parent the write made");
                });
            let (name, goal) = if later {
                let tree = cas
                    .apply_mutations(
                        &target.tree,
                        &[
                            TreeMutation::Remove {
                                path: vec![b"sub".to_vec()],
                            },
                            upsert(&cas, &["c.txt"], b"c\n"),
                        ],
                    )
                    .expect("the later target's tree");
                let past = branch_at_tree(&store, &cas, "gs_later", tree, vec![target.id.clone()]);
                ("gs_later", past)
            } else {
                ("gs_deep", target)
            };
            assert!(
                store
                    .fast_forward_branch("agent_gs", name, Some(&ws), &|| Ok(()))
                    .expect("taken up"),
                "{name}"
            );
            let now = store
                .branch_snapshot("agent_gs")
                .expect("read")
                .expect("head");
            assert_eq!(now.id, goal.id, "{name}");
            if later {
                assert!(fs::symlink_metadata(dir.join("sub")).is_err(), "sub gone");
                assert_eq!(fs::read_to_string(dir.join("c.txt")).expect("c"), "c\n");
            } else {
                assert_eq!(
                    fs::read_to_string(dir.join("sub/deep/file")).expect("the file"),
                    "deep\n"
                );
            }
            assert_eq!(store.fast_forward_marker("agent_gs").expect("read"), None);
        }
    }

    /// A gitlink `sub` replaced by a nested gitlink `sub/nested` (a
    /// fast-forward cut short, its marker the prior one), then by a file
    /// deep below it (`sub/nested/deep/file`), cut short once the write
    /// made `sub/nested/deep` and before the file: taken up again, the
    /// empty parent is removed ([`prune_written_parents`] goes through the
    /// nested gitlink's directory) and `sub/nested`, the prior target's
    /// gitlink, is kept, even when a stray directory then refuses the
    /// fast-forward; once it is gone, the fast-forward converges toward
    /// the target, or toward a later one that drops `sub`.
    #[test]
    fn a_nested_gitlink_replaced_by_a_deep_file_cut_short_keeps_it_and_converges() {
        for later in [false, true] {
            let (_scratch, cas, _ledger, store, _clock) = test_workspace();
            let (ws, dir, head, _files) = gitlink_and_files(&store, &cas);
            let nested = upsert_as(
                &cas,
                &["sub", "nested"],
                TreeEntryKind::Gitlink,
                &[0xCD_u8; 20],
            );
            let tree = cas
                .apply_mutations(
                    &head.tree,
                    &[
                        TreeMutation::Remove {
                            path: vec![b"sub".to_vec()],
                        },
                        nested,
                    ],
                )
                .expect("the nested gitlink's tree");
            let prior = branch_at_tree(&store, &cas, "gs_nested", tree, vec![head.id.clone()]);
            let tree = cas
                .apply_mutations(
                    &prior.tree,
                    &[
                        TreeMutation::Remove {
                            path: vec![b"sub".to_vec(), b"nested".to_vec()],
                        },
                        upsert(&cas, &["sub", "nested", "deep", "file"], b"deep\n"),
                    ],
                )
                .expect("the deep file's tree");
            let target =
                branch_at_tree(&store, &cas, "gs_nested_deep", tree, vec![prior.id.clone()]);
            let first = FastForward::over(&head, &prior, "r1".to_string(), None);
            store
                .write_fast_forward(
                    "agent_gs",
                    &FastForward::over(&head, &target, "r2".to_string(), Some(&first)),
                )
                .expect("marker");
            fs::create_dir_all(dir.join("sub/nested/deep")).expect("the parent the write made");
            fs::create_dir(dir.join("sub/stray")).expect("an untracked empty directory");
            store.invalidate_stat_cache("agent_gs", Some(&dir));

            let (name, goal) = if later {
                let tree = cas
                    .apply_mutations(
                        &target.tree,
                        &[
                            TreeMutation::Remove {
                                path: vec![b"sub".to_vec()],
                            },
                            upsert(&cas, &["c.txt"], b"c\n"),
                        ],
                    )
                    .expect("the later target's tree");
                let past = branch_at_tree(&store, &cas, "gs_later", tree, vec![target.id.clone()]);
                ("gs_later", past)
            } else {
                ("gs_nested_deep", target)
            };
            let refused = store.fast_forward_branch("agent_gs", name, Some(&ws), &|| Ok(()));
            assert!(
                matches!(&refused, Err(WorkspaceError::Unavailable(message)) if message.contains("sub/stray")),
                "{name}: {refused:?}"
            );
            assert!(!dir.join("sub/nested/deep").exists(), "{name}: pruned");
            assert!(is_real_directory(&dir.join("sub/nested")), "{name}: kept");

            fs::remove_dir(dir.join("sub/stray")).expect("the stray goes");
            store.invalidate_stat_cache("agent_gs", Some(&dir));
            assert!(
                store
                    .fast_forward_branch("agent_gs", name, Some(&ws), &|| Ok(()))
                    .expect("taken up"),
                "{name}"
            );
            let now = store
                .branch_snapshot("agent_gs")
                .expect("read")
                .expect("head");
            assert_eq!(now.id, goal.id, "{name}");
            if later {
                assert!(fs::symlink_metadata(dir.join("sub")).is_err(), "sub gone");
                assert_eq!(fs::read_to_string(dir.join("c.txt")).expect("c"), "c\n");
            } else {
                assert_eq!(
                    fs::read_to_string(dir.join("sub/nested/deep/file")).expect("the file"),
                    "deep\n"
                );
            }
            assert_eq!(store.fast_forward_marker("agent_gs").expect("read"), None);
        }
    }

    /// A fast-forward replacing a tracked file `sub` with a gitlink, cut
    /// short once the gitlink's empty directory was made, is taken up
    /// again: the head's file there hides nothing of the target's gitlink
    /// (each tracked tree is read apart), and the directory is that
    /// gitlink.
    #[test]
    fn a_file_replaced_by_a_gitlink_cut_short_converges() {
        let (_scratch, cas, _ledger, store, _clock) = test_workspace();
        let seed = BranchName::new("agent_seed").expect("branch");
        store.ensure_branch(&seed, None).expect("ensure_branch");
        let main0 = store.main_snapshot().expect("main").expect("present");
        let tree = cas
            .apply_mutations(&main0.tree, &[upsert(&cas, &["sub"], b"a file\n")])
            .expect("the head's tree");
        let head = branch_at_tree(&store, &cas, "agent_fg", tree, vec![main0.id.clone()]);
        let ws = store
            .mount(&BranchName::new("agent_fg").expect("branch"))
            .expect("mount");
        let dir = PathBuf::from(ws.path());
        let gitlink = upsert_as(&cas, &["sub"], TreeEntryKind::Gitlink, &[0xAB_u8; 20]);
        let tree = cas
            .apply_mutations(&head.tree, &[gitlink])
            .expect("the target's tree");
        let target = branch_at_tree(&store, &cas, "fg_target", tree, vec![head.id.clone()]);
        store
            .write_fast_forward(
                "agent_fg",
                &FastForward::over(&head, &target, "r1".to_string(), None),
            )
            .expect("marker");
        fs::remove_file(dir.join("sub")).expect("the file went");
        fs::create_dir(dir.join("sub")).expect("the gitlink's directory made");
        store.invalidate_stat_cache("agent_fg", Some(&dir));

        assert!(
            store
                .fast_forward_branch("agent_fg", "fg_target", Some(&ws), &|| Ok(()))
                .expect("taken up")
        );
        let now = store
            .branch_snapshot("agent_fg")
            .expect("read")
            .expect("head");
        assert_eq!(now.id, target.id);
        assert!(is_real_directory(&dir.join("sub")));
        assert_eq!(store.fast_forward_marker("agent_fg").expect("read"), None);
    }

    /// A fast-forward replacing a tracked `.gitignore` file with a tracked
    /// link, cut short once the link was in place, is taken up again: the
    /// head's file there hides nothing of the target's link (each tracked
    /// tree is read apart), so the link is no rule file, and the
    /// fast-forward goes.
    #[test]
    fn a_gitignore_file_replaced_by_a_link_cut_short_converges() {
        let (_scratch, cas, _ledger, store, _clock) = test_workspace();
        let seed = BranchName::new("agent_seed").expect("branch");
        store.ensure_branch(&seed, None).expect("ensure_branch");
        let main0 = store.main_snapshot().expect("main").expect("present");
        let tree = cas
            .apply_mutations(
                &main0.tree,
                &[
                    upsert(&cas, &[".gitignore"], b"*.log\n"),
                    upsert(&cas, &["README.md"], b"base\n"),
                ],
            )
            .expect("the head's tree");
        let head = branch_at_tree(&store, &cas, "agent_gl", tree, vec![main0.id.clone()]);
        let ws = store
            .mount(&BranchName::new("agent_gl").expect("branch"))
            .expect("mount");
        let dir = PathBuf::from(ws.path());
        let link = upsert_as(
            &cas,
            &[".gitignore"],
            TreeEntryKind::Symlink,
            b"shared-rules",
        );
        let tree = cas
            .apply_mutations(&head.tree, &[link])
            .expect("the target's tree");
        let target = branch_at_tree(&store, &cas, "gl_link", tree, vec![head.id.clone()]);
        store
            .write_fast_forward(
                "agent_gl",
                &FastForward::over(&head, &target, "r1".to_string(), None),
            )
            .expect("marker");
        fs::remove_file(dir.join(".gitignore")).expect("the file went");
        std::os::unix::fs::symlink("shared-rules", dir.join(".gitignore")).expect("the link made");
        store.invalidate_stat_cache("agent_gl", Some(&dir));

        assert!(
            store
                .fast_forward_branch("agent_gl", "gl_link", Some(&ws), &|| Ok(()))
                .expect("taken up")
        );
        let now = store
            .branch_snapshot("agent_gl")
            .expect("read")
            .expect("head");
        assert_eq!(now.id, target.id);
        assert_eq!(
            fs::read_link(dir.join(".gitignore")).expect("the link"),
            Path::new("shared-rules")
        );
    }

    /// A fast-forward replacing a gitlink with a file and a nested gitlink
    /// (`sub/a.txt`, `sub/nested`), cut short once the nested gitlink's
    /// empty directory was made, is taken up again: that directory is the
    /// nested gitlink, and only the file is written.
    #[test]
    fn a_gitlink_replaced_by_a_file_and_a_nested_gitlink_cut_short_converges() {
        let (_scratch, cas, _ledger, store, _clock) = test_workspace();
        let entries = vec![
            upsert(&cas, &["sub", "a.txt"], b"a\n"),
            upsert_as(
                &cas,
                &["sub", "nested"],
                TreeEntryKind::Gitlink,
                &[0xCD_u8; 20],
            ),
        ];
        let (ws, dir, _head, target) =
            gitlink_replaced_cut_short(&store, &cas, "gs_nested", entries, |sub| {
                fs::create_dir(sub.join("nested")).expect("the nested gitlink's directory");
            });
        assert!(
            store
                .fast_forward_branch("agent_gs", "gs_nested", Some(&ws), &|| Ok(()))
                .expect("taken up")
        );
        let now = store
            .branch_snapshot("agent_gs")
            .expect("read")
            .expect("head");
        assert_eq!(now.id, target.id);
        assert_eq!(fs::read_to_string(dir.join("sub/a.txt")).expect("a"), "a\n");
        assert!(is_real_directory(&dir.join("sub/nested")));
        assert_eq!(store.fast_forward_marker("agent_gs").expect("read"), None);
    }

    /// A fast-forward adding a gitlink the head lacks (`newmod`), cut short
    /// once its directory was made, is taken up again only while that
    /// directory is empty: a file in it, ignored or not, is no gitlink's
    /// and refuses (kept); empty, the directory is the gitlink, and the
    /// fast-forward goes.
    #[test]
    fn a_new_gitlink_taken_up_again_goes_only_while_its_directory_is_empty() {
        let (_scratch, cas, _ledger, store, _clock) = test_workspace();
        let seed = BranchName::new("agent_seed").expect("branch");
        store.ensure_branch(&seed, None).expect("ensure_branch");
        let main0 = store.main_snapshot().expect("main").expect("present");
        let tree = cas
            .apply_mutations(
                &main0.tree,
                &[
                    upsert(&cas, &[".gitignore"], b"*.log\n"),
                    upsert(&cas, &["README.md"], b"base\n"),
                ],
            )
            .expect("the head's tree");
        let head = branch_at_tree(&store, &cas, "agent_nm", tree, vec![main0.id.clone()]);
        let ws = store
            .mount(&BranchName::new("agent_nm").expect("branch"))
            .expect("mount");
        let dir = PathBuf::from(ws.path());
        let tree = cas
            .apply_mutations(
                &head.tree,
                &[upsert_as(
                    &cas,
                    &["newmod"],
                    TreeEntryKind::Gitlink,
                    &[0xEF_u8; 20],
                )],
            )
            .expect("the target's tree");
        let target = branch_at_tree(&store, &cas, "nm_target", tree, vec![head.id.clone()]);
        store
            .write_fast_forward(
                "agent_nm",
                &FastForward::over(&head, &target, "r1".to_string(), None),
            )
            .expect("marker");
        fs::create_dir(dir.join("newmod")).expect("the gitlink's directory made");
        let take_up = || {
            store.invalidate_stat_cache("agent_nm", Some(&dir));
            store.fast_forward_branch("agent_nm", "nm_target", Some(&ws), &|| Ok(()))
        };

        for (local, why) in [
            ("local.log", "untracked entry already exists"),
            ("local.txt", "no checkpoint took"),
        ] {
            let path = dir.join("newmod").join(local);
            fs::write(&path, "mine\n").expect("a local file");
            let refused = take_up();
            assert!(
                matches!(&refused, Err(error) if error.to_string().contains(why)),
                "{local}: {refused:?}"
            );
            assert_eq!(fs::read_to_string(&path).expect("kept"), "mine\n");
            fs::remove_file(&path).expect("remove");
        }
        let now = store
            .branch_snapshot("agent_nm")
            .expect("read")
            .expect("head");
        assert_eq!(now.id, head.id, "nothing moved while refused");

        assert!(take_up().expect("taken up"));
        let now = store
            .branch_snapshot("agent_nm")
            .expect("read")
            .expect("head");
        assert_eq!(now.id, target.id);
        assert!(is_real_directory(&dir.join("newmod")));
        assert_eq!(store.fast_forward_marker("agent_nm").expect("read"), None);
    }

    /// A fast-forward replacing a gitlink with a file and a tracked link
    /// `sub/.gitignore`, cut short once the link was written, is taken up
    /// again: a `.gitignore` a target tracks as a link is no rule file (as
    /// in git), so it never stops the scan, and the file is written.
    #[test]
    fn a_gitlink_replaced_by_a_file_and_a_linked_gitignore_cut_short_converges() {
        let (_scratch, cas, _ledger, store, _clock) = test_workspace();
        let entries = vec![
            upsert(&cas, &["sub", "a.txt"], b"a\n"),
            upsert_as(
                &cas,
                &["sub", ".gitignore"],
                TreeEntryKind::Symlink,
                b"target",
            ),
        ];
        let (ws, dir, _head, target) =
            gitlink_replaced_cut_short(&store, &cas, "gs_ignore", entries, |sub| {
                std::os::unix::fs::symlink("target", sub.join(".gitignore"))
                    .expect("the link written");
            });
        assert!(
            store
                .fast_forward_branch("agent_gs", "gs_ignore", Some(&ws), &|| Ok(()))
                .expect("taken up")
        );
        let now = store
            .branch_snapshot("agent_gs")
            .expect("read")
            .expect("head");
        assert_eq!(now.id, target.id);
        assert_eq!(fs::read_to_string(dir.join("sub/a.txt")).expect("a"), "a\n");
        assert_eq!(
            fs::read_link(dir.join("sub/.gitignore")).expect("the link"),
            Path::new("target")
        );
    }

    /// A fast-forward replacing a tracked link `p` (to a directory outside
    /// that already holds `q/r`) with a tracked file `p/q/r` goes: nothing
    /// at `p/q/r` is looked for through the link, the link goes, and the
    /// file is made in the workspace, the one outside left as it was.
    #[test]
    fn a_link_replaced_by_a_deep_file_goes_without_reading_through_it() {
        let (scratch, cas, _ledger, store, _clock) = test_workspace();
        let seed = BranchName::new("agent_seed").expect("branch");
        store.ensure_branch(&seed, None).expect("ensure_branch");
        let main0 = store.main_snapshot().expect("main").expect("present");
        let outside = scratch.join("outside");
        fs::create_dir_all(outside.join("q")).expect("outside");
        fs::write(outside.join("q/r"), "theirs\n").expect("write");
        let link = outside.to_string_lossy().into_owned();
        let tree = cas
            .apply_mutations(
                &main0.tree,
                &[upsert_as(
                    &cas,
                    &["p"],
                    TreeEntryKind::Symlink,
                    link.as_bytes(),
                )],
            )
            .expect("the head's tree");
        let head = branch_at_tree(&store, &cas, "agent_lq", tree, vec![main0.id.clone()]);
        let ws = store
            .mount(&BranchName::new("agent_lq").expect("branch"))
            .expect("mount");
        let dir = PathBuf::from(ws.path());
        assert!(fs::symlink_metadata(dir.join("p")).expect("p").is_symlink());
        let tree = cas
            .apply_mutations(
                &head.tree,
                &[TreeMutation::Remove {
                    path: vec![b"p".to_vec()],
                }],
            )
            .expect("p gone");
        let tree = cas
            .apply_mutations(&tree, &[upsert(&cas, &["p", "q", "r"], b"mine\n")])
            .expect("the target's tree");
        let target = branch_at_tree(&store, &cas, "lq_target", tree, vec![head.id.clone()]);

        assert!(
            store
                .fast_forward_branch("agent_lq", "lq_target", Some(&ws), &|| Ok(()))
                .expect("goes")
        );
        let now = store
            .branch_snapshot("agent_lq")
            .expect("read")
            .expect("head");
        assert_eq!(now.id, target.id);
        assert!(is_real_directory(&dir.join("p")), "p made a directory");
        assert_eq!(fs::read_to_string(dir.join("p/q/r")).expect("r"), "mine\n");
        assert_eq!(
            fs::read_to_string(outside.join("q/r")).expect("theirs"),
            "theirs\n"
        );
    }

    /// A fast-forward from a head that tracks an engine's runtime file
    /// main does not (`.claude/settings.local.json`) reads the workspace
    /// as its head's, not as holding changes no checkpoint took, and goes.
    #[test]
    fn a_fast_forward_from_a_head_tracking_a_runtime_file_goes() {
        let (_scratch, cas, _ledger, store, _clock) = test_workspace();
        let seed = BranchName::new("agent_seed").expect("branch");
        store.ensure_branch(&seed, None).expect("ensure_branch");
        let main0 = store.main_snapshot().expect("main").expect("present");
        let tree = cas
            .apply_mutations(
                &main0.tree,
                &[
                    upsert(&cas, &[".claude", "settings.local.json"], b"{}\n"),
                    upsert(&cas, &["README.md"], b"C1\n"),
                ],
            )
            .expect("the head's tree");
        let head = branch_at_tree(&store, &cas, "agent_rh", tree, vec![main0.id.clone()]);
        let ws = store
            .mount(&BranchName::new("agent_rh").expect("branch"))
            .expect("mount");
        let dir = PathBuf::from(ws.path());
        assert!(dir.join(".claude/settings.local.json").is_file());
        let next = cas
            .apply_mutations(&head.tree, &[upsert(&cas, &["next.txt"], b"next\n")])
            .expect("the target's tree");
        let target = branch_at_tree(&store, &cas, "rh_target", next, vec![head.id.clone()]);
        let main_now = store.main_snapshot().expect("main").expect("present");
        let in_main = cas.flatten_tree(&main_now.tree).expect("flatten");
        assert!(!in_main.contains_key(b".claude/settings.local.json".as_slice()));

        assert!(
            store
                .fast_forward_branch("agent_rh", "rh_target", Some(&ws), &|| Ok(()))
                .expect("moved")
        );
        let now = store
            .branch_snapshot("agent_rh")
            .expect("read")
            .expect("head");
        assert_eq!(now.id, target.id);
        assert_eq!(
            fs::read_to_string(dir.join("next.txt")).expect("next"),
            "next\n"
        );
        assert!(dir.join(".claude/settings.local.json").is_file());
    }

    /// A fast-forward adding a tracked file past the size bound (main does
    /// not have it), cut short after the file was written and before the
    /// ref moved, is taken up again: the file is the target's, not an
    /// oversized one left out (and then in the way).
    #[test]
    fn a_fast_forward_cut_short_after_writing_an_oversized_tracked_file_converges() {
        let (_scratch, cas, _ledger, store, _clock) = test_workspace_bounded(64);
        let branch = BranchName::new("agent_big").expect("branch");
        store.ensure_branch(&branch, None).expect("ensure_branch");
        let ws = store.mount(&branch).expect("mount");
        let dir = PathBuf::from(ws.path());
        fs::write(dir.join("README.md"), "C1\n").expect("write");
        assert!(matches!(
            store.checkpoint(&ws, "C1").expect("checkpoint"),
            Commit::Created(_)
        ));
        let head = store
            .branch_snapshot("agent_big")
            .expect("read")
            .expect("C1");
        let big = vec![b'x'; 256];
        let tree = cas
            .apply_mutations(&head.tree, &[upsert(&cas, &["big.bin"], &big)])
            .expect("the target's tree");
        let target = branch_at_tree(&store, &cas, "big_target", tree, vec![head.id.clone()]);

        store
            .write_fast_forward(
                "agent_big",
                &FastForward::over(&head, &target, "r1".to_string(), None),
            )
            .expect("marker");
        fs::write(dir.join("big.bin"), &big).expect("written, the ref not moved yet");
        store.invalidate_stat_cache("agent_big", Some(&dir));
        assert!(
            store
                .fast_forward_branch("agent_big", "big_target", Some(&ws), &|| Ok(()))
                .expect("taken up")
        );
        let now = store
            .branch_snapshot("agent_big")
            .expect("read")
            .expect("head");
        assert_eq!(now.id, target.id);
        assert_eq!(fs::read(dir.join("big.bin")).expect("big"), big);
        assert_eq!(store.fast_forward_marker("agent_big").expect("read"), None);
    }

    #[test]
    fn pure_rust_d6_workspace_lifecycle_warm_layer0_merge_set_aside_and_discard() {
        let (_scratch, cas, _ledger, store, clock) = test_workspace();
        let b1 = BranchName::new("agent_1").expect("branch");
        let made = store.ensure_branch(&b1, None).expect("ensure_branch");
        assert!(matches!(made, Branch::Created(_)));
        assert_eq!(
            store.ensure_branch(&b1, None).expect("idempotent"),
            Branch::Existing
        );

        // Seed main with initial files using land_main_snapshot
        let (readme_d, readme_len) = cas.put_bytes_blob(b"base\n").expect("put blob");
        let (ignore_d, ignore_len) = cas.put_bytes_blob(b".env\n").expect("put gitignore");
        let t0 = cas
            .put_tree_cached(
                &Tree::from_entries(vec![
                    TreeEntry::file(b".gitignore".to_vec(), &ignore_d, ignore_len),
                    TreeEntry::file(b"README.md".to_vec(), &readme_d, readme_len),
                ])
                .expect("tree"),
            )
            .expect("put tree");
        let main0 = store.main_snapshot().expect("main0").expect("present");
        let body = format_commit_body(
            "spawn <s@l> 1700000010 +0000",
            "spawn <s@l> 1700000010 +0000",
            "seed files\n",
        );
        let snap1 = cas
            .cas()
            .put_merkle_snapshot(&Snapshot {
                tree: t0.clone(),
                parents: vec![main0.id.clone()],
                commit_body: body,
            })
            .expect("put snap");
        store
            .land_main_snapshot(Some(&main0.id), &snap1, Some(1), "test seed")
            .expect("land main");

        let b2 = BranchName::new("agent_2").expect("branch 2");
        store.ensure_branch(&b2, None).expect("ensure branch 2");
        let ws2 = store.mount(&b2).expect("mount b2");
        assert!(store.is_mounted(&ws2));
        let ws2_dir = PathBuf::from(ws2.path());

        // Check warm layer materialized & never hard-linked to CAS objects
        let layer_file = store.layer_path(&t0).join("README.md");
        let cas_obj = cas.cas().object_path(&readme_d);
        assert_ne!(
            fs::symlink_metadata(&layer_file).expect("layer meta").ino(),
            fs::symlink_metadata(&cas_obj).expect("cas meta").ino()
        );

        // Write ignored .env + tracked executable + symlink, verify commit omits .env
        fs::write(ws2_dir.join(".env"), "SECRET=1\n").expect("write .env");
        fs::write(ws2_dir.join("run.sh"), "#!/bin/sh\necho hi\n").expect("write sh");
        fs::set_permissions(ws2_dir.join("run.sh"), fs::Permissions::from_mode(0o755))
            .expect("chmod");
        std::os::unix::fs::symlink("README.md", ws2_dir.join("link.txt")).expect("symlink");
        fs::write(ws2_dir.join("README.md"), "branch edit\n").expect("edit");

        let c1 = store.checkpoint(&ws2, "work 1").expect("checkpoint");
        assert!(matches!(c1, Commit::Created(_)));
        assert_eq!(store.commit(&ws2, "noop").expect("noop"), Commit::Unchanged);
        let head2 = store
            .branch_snapshot("agent_2")
            .expect("get")
            .expect("head");
        let flat2 = cas.flatten_tree(&head2.tree).expect("flatten");
        assert!(!flat2.contains_key(b".env".as_slice()));
        assert_eq!(flat2[b"run.sh".as_slice()].kind, TreeEntryKind::Executable);
        assert_eq!(flat2[b"link.txt".as_slice()].kind, TreeEntryKind::Symlink);

        // Next mount reuses incremental nearest warm layer
        let ws3_branch = BranchName::new("agent_3").expect("b3");
        store
            .ensure_branch(&ws3_branch, Some("agent_2"))
            .expect("fork from agent_2");
        let ws3 = store.mount(&ws3_branch).expect("mount b3");
        let report3 = store.last_layer0_report().expect("layer0 report");
        assert!(report3.hardlinked_from_nearest >= 1 || report3.reused_existing_dest);
        store.discard(&ws3).expect("discard ws3");
        assert!(!store.is_mounted(&ws3));

        // Advance main conflictingly and test merge_base -> diff3 markers -> resolution
        verify_conflict_merge_hold_and_set_aside(
            &cas, &store, &clock, &b2, &ws2, &ws2_dir, &t0, &snap1,
        );
    }

    #[expect(clippy::too_many_arguments)]
    fn verify_conflict_merge_hold_and_set_aside(
        cas: &CasMerkleStore,
        store: &D6Workspace<InMemoryRefLedger>,
        clock: &AtomicI64,
        b2: &BranchName,
        ws2: &WorkspaceId,
        ws2_dir: &Path,
        t0: &Digest,
        snap1: &Digest,
    ) {
        let (main_edit_d, main_edit_len) = cas.put_bytes_blob(b"main edit\n").expect("blob");
        let t_main2 = cas
            .apply_mutations(
                t0,
                &[TreeMutation::Upsert {
                    path: vec![b"README.md".to_vec()],
                    kind: TreeEntryKind::File,
                    id: main_edit_d.as_bytes(),
                    size: main_edit_len,
                }],
            )
            .expect("apply");
        let ts = clock.fetch_add(1_000, Ordering::Relaxed);
        let body2 = format_commit_body(
            &format!("spawn <s@l> {} +0000", ts / 1000),
            &format!("spawn <s@l> {} +0000", ts / 1000),
            "main conflict\n",
        );
        let snap_main2 = cas
            .cas()
            .put_merkle_snapshot(&Snapshot {
                tree: t_main2,
                parents: vec![snap1.clone()],
                commit_body: body2,
            })
            .expect("put main2");
        store
            .land_main_snapshot(Some(snap1), &snap_main2, Some(2), "main2")
            .expect("land main2");

        let merge_res = store.merge_base(ws2).expect("merge_base");
        assert!(matches!(
            merge_res,
            BaseMerge::Conflicted { marked: true, .. }
        ));
        assert!(store.has_pending_merge("agent_2"));
        let marked_txt = fs::read_to_string(ws2_dir.join("README.md")).expect("read conflict");
        assert!(
            marked_txt.contains("<<<<<<<")
                && marked_txt.contains("|||||||")
                && marked_txt.contains(">>>>>>>")
        );

        // Hold lock blocks concurrent merge_base_when until dropped
        let guard = store.hold(ws2);
        assert!(guard.is_some());
        drop(guard);

        fs::write(ws2_dir.join("README.md"), "resolved both\n").expect("resolve");
        let resolved = store.commit(ws2, "resolved").expect("commit resolved");
        assert!(matches!(resolved, Commit::Created(_)));
        assert!(!store.has_pending_merge("agent_2"));
        let resolved_snap = store
            .branch_snapshot("agent_2")
            .expect("get")
            .expect("head");
        assert_eq!(resolved_snap.parents.len(), 2);

        // Set aside back to snap_main2 (merge base with main) and verify idempotency
        let sa1 = store
            .set_aside_when(b2, None, "cancel task", &|| Ok(()))
            .expect("set_aside");
        assert!(matches!(sa1, SetAside::Created { .. }));
        let sa2 = store
            .set_aside_when(b2, None, "cancel task", &|| Ok(()))
            .expect("idempotent retry");
        assert_eq!(sa1, sa2);

        store.unmount(ws2).expect("unmount ws2");
        assert!(!store.is_mounted(ws2));
    }

    #[test]
    fn l1_meminfo_reserve_floor_and_flush_thresholds() {
        let parsed = parse_proc_meminfo_bytes(
            "MemTotal:       2113187020 kB
MemFree:        146260292 kB
MemAvailable:   2087943188 kB
",
        )
        .expect("parse meminfo");
        assert_eq!(parsed.0, 2_113_187_020_u64 * 1024);
        assert_eq!(parsed.1, 2_087_943_188_u64 * 1024);

        let policy =
            L1TmpfsPolicy::new("/dev/shm/d6-test", 512).with_per_workspace_quota_bytes(1000);
        // 128 GiB host -> max(min(64 GiB, 64 GiB), 19.2 GiB) = 64 GiB
        assert_eq!(
            policy.host_reserve_bytes(128 * 1024 * 1024 * 1024),
            DEFAULT_L1_MIN_HOST_RESERVE_BYTES
        );
        // 1 TiB host -> max(64 GiB, 153.6 GiB) = 15% of 1 TiB
        let one_tib = 1024_u64 * 1024 * 1024 * 1024;
        assert_eq!(
            policy.host_reserve_bytes(one_tib),
            u64::try_from(u128::from(one_tib) * 15 / 100).unwrap()
        );
        // 18 GiB host (primary VM) -> max(min(64 GiB, 9 GiB), 2.7 GiB) = 9 GiB
        let gib = 1024_u64 * 1024 * 1024;
        assert_eq!(policy.host_reserve_bytes(18 * gib), 9 * gib);
        assert!(policy.host_reserve_bytes(18 * gib) < 18 * gib);
        // 16 GiB host (container) -> max(min(64 GiB, 8 GiB), 2.4 GiB) = 8 GiB
        assert_eq!(policy.host_reserve_bytes(16 * gib), 8 * gib);

        let mut acc = L1WorkspaceAccounting {
            branch: "b".to_string(),
            workspace_dir: PathBuf::from("/dev/shm/d6-test/b"),
            quota_bytes: 1000,
            baseline_bytes: 200,
            used_bytes: 799,
            dirty_bytes: 599,
            last_flush_ms: 10_000,
            flush_count: 0,
        };
        assert_eq!(acc.needs_flush(69_999, &policy), None);
        assert!(matches!(
            acc.needs_flush(70_000, &policy),
            Some(L1FlushReason::IntervalElapsed {
                elapsed_ms: 60_000,
                interval_ms: 60_000
            })
        ));
        acc.used_bytes = 800;
        assert!(matches!(
            acc.needs_flush(20_000, &policy),
            Some(L1FlushReason::UsageThreshold {
                usage_pct: 80,
                threshold_pct: 80,
                ..
            })
        ));
    }

    #[test]
    fn stat_cache_catches_racy_same_tick_modification() {
        let (_scratch, _cas, _ledger, store, _clock) = test_workspace();
        let b = BranchName::new("stat_racy").expect("branch");
        store.ensure_branch(&b, None).expect("ensure");
        let ws = store.mount(&b).expect("mount");
        let file = PathBuf::from(ws.path()).join("data.txt");

        fs::write(&file, b"aaaa").expect("write 1");
        assert!(matches!(
            store.checkpoint(&ws, "c1").expect("c1"),
            Commit::Created(_)
        ));
        // Overwrite with identical length inside same/next tick and confirm checkpoint still sees change
        fs::write(&file, b"bbbb").expect("write 2");
        assert!(matches!(
            store.checkpoint(&ws, "c2").expect("c2"),
            Commit::Created(_)
        ));
        assert_eq!(
            store.checkpoint(&ws, "noop").expect("noop"),
            Commit::Unchanged
        );
    }

    #[test]
    fn head_clean_merge_and_prior_has_work_inspect_merkle_history() {
        let (_scratch, cas, _ledger, store, _clock) = test_workspace();
        let seed_branch = BranchName::new("seed_branch").expect("branch");
        store.ensure_branch(&seed_branch, None).expect("seed");
        let main0 = store.main_snapshot().expect("main0").expect("present");

        let (readme_d, readme_len) = cas.put_bytes_blob(b"base\n").expect("put blob");
        let t0 = cas
            .put_tree_cached(
                &Tree::from_entries(vec![TreeEntry::file(
                    b"README.md".to_vec(),
                    &readme_d,
                    readme_len,
                )])
                .expect("tree"),
            )
            .expect("put tree");
        let body1 = format_commit_body(
            "spawn <s@l> 1700000010 +0000",
            "spawn <s@l> 1700000010 +0000",
            "seed files\n",
        );
        let snap1 = cas
            .cas()
            .put_merkle_snapshot(&Snapshot {
                tree: t0.clone(),
                parents: vec![main0.id.clone()],
                commit_body: body1,
            })
            .expect("put snap1");
        store
            .land_main_snapshot(Some(&main0.id), &snap1, Some(1), "test seed")
            .expect("land snap1");

        let main1 = store.main_snapshot().expect("main1").expect("present");
        assert!(
            !store
                .prior_has_work(&main1.git_oid.to_hex())
                .expect("main has no extra work")
        );
        assert!(store.prior_has_work("not-hex").is_err());

        let work_branch = BranchName::new("agent_work").expect("work branch");
        store.ensure_branch(&work_branch, None).expect("ensure");
        let ws = store.mount(&work_branch).expect("mount");
        fs::write(PathBuf::from(ws.path()).join("README.md"), "worker edit\n").expect("write");
        let Commit::Created(work_commit) = store.commit(&ws, "worker commit").expect("commit")
        else {
            panic!("expected created commit");
        };
        assert!(
            store
                .prior_has_work(work_commit.as_str())
                .expect("worker has work")
        );
        assert_eq!(store.head_clean_merge("agent_work"), None);

        let (other_d, other_len) = cas.put_bytes_blob(b"from main\n").expect("put other");
        let t_main2 = cas
            .apply_mutations(
                &t0,
                &[TreeMutation::Upsert {
                    path: vec![b"OTHER.txt".to_vec()],
                    kind: TreeEntryKind::File,
                    id: other_d.as_bytes(),
                    size: other_len,
                }],
            )
            .expect("apply mutation");
        let body2 = format_commit_body(
            "spawn <s@l> 1700000020 +0000",
            "spawn <s@l> 1700000020 +0000",
            "advance main\n",
        );
        let snap2 = cas
            .cas()
            .put_merkle_snapshot(&Snapshot {
                tree: t_main2,
                parents: vec![snap1.clone()],
                commit_body: body2,
            })
            .expect("put snap2");
        store
            .land_main_snapshot(Some(&snap1), &snap2, Some(2), "advance main")
            .expect("land snap2");

        let BaseMerge::Merged { commit, files } = store.merge_base(&ws).expect("merge_base") else {
            panic!("expected clean merge");
        };
        assert_eq!(files, vec!["OTHER.txt".to_string()]);
        assert_eq!(
            store.head_clean_merge("agent_work"),
            Some((commit.as_str().to_string(), files))
        );
    }

    #[test]
    fn pin_worker_head_validates_args_boundaries_and_unborn_workspace() {
        let (scratch, _cas, _ledger, store, _clock) = test_workspace();

        let bad_branch_empty = store.pin_worker_head("", None, &[]).unwrap_err();
        assert!(bad_branch_empty.to_string().contains("invalid branch name"));

        for bad_branch in [
            "-evil",
            "a:b",
            "x.lock",
            "café",
            "a~1",
            "a..b",
            "a@{b",
            "foo..bar",
            "foo@{0}",
            "@",
            "trailing.",
        ] {
            let err = store.pin_worker_head(bad_branch, None, &[]).unwrap_err();
            assert!(
                err.to_string().contains("invalid branch name"),
                "{bad_branch}: {err}"
            );
        }

        let bad_target = store
            .pin_worker_head("agent_1", None, &["refs/heads/main"])
            .unwrap_err();
        assert!(bad_target.to_string().contains("refs/spawn/"));

        for bad_spawn_ref in [
            "refs/spawn/",
            "refs/spawn//x",
            "refs/spawn/tasks/../x",
            "refs/spawn/tasks/42/",
            "refs/spawn/tasks/42/with space",
            "refs/spawn/tasks/42\0x",
            "refs/spawn/a:b",
            "refs/spawn/a~1",
            "refs/spawn/@{x}",
            "refs/spawn/a*",
            "refs/spawn/x.lock",
            "refs/spawn/-x",
            "refs/spawn/a\\b",
            "refs/spawn/a^b",
            "refs/spawn/a?b",
            "refs/spawn/a[b",
            "refs/spawn/.hidden",
            "refs/spawn/trailing.",
            "refs/spawn/@",
            "refs/spawn/café",
            "refs/spawn/a\x7fb",
        ] {
            let err = store
                .pin_worker_head("agent_1", None, &[bad_spawn_ref])
                .unwrap_err();
            assert!(
                err.to_string().contains("invalid spawn target ref"),
                "{bad_spawn_ref}: {err}"
            );
        }

        // Absent branch and None directory -> Ok(None).
        assert_eq!(
            store
                .pin_worker_head("agent_missing", None, &["refs/spawn/tasks/1/head"])
                .expect("none"),
            None
        );

        // Unborn empty workspace directory -> Ok(None) without publishing refs.
        let unborn_dir = scratch.join("unborn");
        fs::create_dir_all(unborn_dir.join(".git")).expect("mkdir unborn .git");
        assert_eq!(
            store
                .pin_worker_head(
                    "agent_unborn",
                    Some(&unborn_dir),
                    &["refs/spawn/tasks/2/head"]
                )
                .expect("unborn ok"),
            None
        );
        assert_eq!(
            store
                .branch_snapshot("refs/spawn/workers/agent_unborn/head")
                .expect("worker ref"),
            None
        );

        // Symlink workspace directory -> fail closed.
        let ws_link = scratch.join("ws-symlink");
        std::os::unix::fs::symlink(&unborn_dir, &ws_link).expect("symlink dir");
        let link_err = store
            .pin_worker_head("agent_unborn", Some(&ws_link), &[])
            .unwrap_err();
        assert!(link_err.to_string().contains("symlink"), "{link_err}");
    }

    #[test]
    fn pin_worker_head_ignores_gitdir_pointer_files_like_checkpoint() {
        let (scratch, cas, _ledger, store, _clock) = test_workspace();
        let outside = scratch.join("outside.git");
        fs::create_dir_all(&outside).expect("mkdir outside");
        fs::write(outside.join("secret.txt"), "secret\n").expect("write secret");
        let branch = BranchName::new("agent_gitfile").expect("branch");
        store.ensure_branch(&branch, None).expect("ensure_branch");
        let ws = store.mount(&branch).expect("mount");
        let ws_dir = PathBuf::from(ws.path());
        fs::write(ws_dir.join("work.rs"), "pub fn ok() -> bool { true }\n").expect("write work");
        fs::write(
            ws_dir.join(".git"),
            format!("gitdir: {}\n", outside.display()),
        )
        .expect("write gitdir");
        assert!(store.checkpoint(&ws, "ckpt with gitdir file").is_ok());
        let task_ref = "refs/spawn/tasks/99/head";
        let pinned = store
            .pin_worker_head(branch.as_str(), Some(&ws_dir), &[task_ref])
            .expect("pin ignores gitdir file")
            .expect("pinned commit");
        let pinned_snap = store
            .branch_snapshot(task_ref)
            .expect("task lookup")
            .expect("present");
        assert_eq!(pinned_snap.git_oid.to_hex(), pinned.as_str());
        let flat = cas.flatten_tree(&pinned_snap.tree).expect("flatten");
        assert!(flat.contains_key(b"work.rs".as_slice()));
        assert!(!flat.contains_key(b".git".as_slice()));
        assert!(!flat.contains_key(b"secret.txt".as_slice()));

        // Empty `.git` file likewise succeeds just like `checkpoint`.
        fs::write(ws_dir.join(".git"), "").expect("empty .git");
        assert!(store.checkpoint(&ws, "ckpt empty gitfile").is_ok());
        assert!(
            store
                .pin_worker_head(branch.as_str(), Some(&ws_dir), &[task_ref])
                .is_ok()
        );

        // Symlink .git -> fail closed via workspace scanner.
        fs::remove_file(ws_dir.join(".git")).expect("rm .git");
        std::os::unix::fs::symlink(&outside, ws_dir.join(".git")).expect("symlink .git");
        let sym_dot_git_err = store
            .pin_worker_head(branch.as_str(), Some(&ws_dir), &[])
            .unwrap_err();
        assert!(
            sym_dot_git_err.to_string().contains(".git")
                && sym_dot_git_err.to_string().contains("symlink"),
            "{sym_dot_git_err}"
        );
    }

    /// D1: a row recorded by another project is storage, not a grant. Its
    /// OID and digest are invisible to a project whose refs do not reach it,
    /// for a fork, a direct lookup and a set-aside start alike.
    #[test]
    fn a_project_cannot_name_another_projects_commit_by_oid_or_digest() {
        let scratch = Scratch::new("d6-ws-other-project");
        let cas = Arc::new(CasMerkleStore::open(scratch.join("cas")).expect("open cas"));
        let ledger = Arc::new(InMemoryRefLedger::new());
        let a = D6Workspace::new(
            "proj-a",
            scratch.join("a"),
            cas.clone(),
            ledger.clone(),
            crate::workspace_rules::DEFAULT_MAX_FILE_BYTES,
        );
        let _b = D6Workspace::new(
            "proj-b",
            scratch.join("b"),
            cas.clone(),
            ledger.clone(),
            crate::workspace_rules::DEFAULT_MAX_FILE_BYTES,
        );
        let a_branch = BranchName::new("agent_a").expect("branch");
        a.ensure_branch(&a_branch, None).expect("a main/branch");
        let a_head = a.branch_snapshot("agent_a").expect("head").expect("head");

        let other_id = sha256_of(b"another project's commit");
        let foreign_oid = GitOid::parse_hex(&"ab".repeat(20)).expect("oid");
        let other_tree = sha256_of(b"another project's tree");
        ledger
            .record_snapshot(&other_id, &foreign_oid, &other_tree, &[], "proj-b", 1)
            .expect("record B's row in the shared ledger");

        assert!(
            a.try_resolve_snapshot(&foreign_oid.to_hex())
                .expect("oid lookup")
                .is_none(),
            "another project's OID is not visible"
        );
        assert!(
            a.try_resolve_snapshot(&format!("sha256:{}", other_id.hex()))
                .expect("digest lookup")
                .is_none(),
            "another project's digest is not visible"
        );
        let forked = a
            .resolve_from(&foreign_oid.to_hex())
            .expect_err("fork refuses");
        assert!(
            matches!(&forked, WorkspaceError::Refused { code, .. } if code == "NoSuchFrom"),
            "{forked:?}"
        );
        // A fork names a digest as its 64 hex digits; a set-aside start
        // names it with the algorithm prefix (each entry point's syntax).
        let other_hex = other_id.hex();
        let forked = a.resolve_from(other_hex).expect_err("digest fork refuses");
        assert!(
            matches!(&forked, WorkspaceError::Refused { code, .. } if code == "NoSuchFrom"),
            "{forked:?}"
        );
        let digest_rev = format!("sha256:{}", other_id.hex());
        let aside = a
            .set_aside_start("agent_a", &a_head, Some(&digest_rev))
            .expect_err("set-aside start refuses");
        assert!(
            matches!(&aside, WorkspaceError::Refused { code, .. } if code == "NoSuchFrom"),
            "{aside:?}"
        );
    }

    /// D3: a row whose CAS envelope is absent fails at the point of use with
    /// the project, the revision, the Git OID and the missing digest (a
    /// fresh root sharing a ledger can hold another root's native v2 row).
    #[test]
    fn a_missing_cas_envelope_names_the_project_reference_oid_and_digest() {
        let scratch = Scratch::new("d6-ws-missing-envelope");
        let cas = Arc::new(CasMerkleStore::open(scratch.join("cas")).expect("open cas"));
        let ledger = Arc::new(InMemoryRefLedger::new());
        let ws = D6Workspace::new(
            "fresh-project",
            scratch.join("work"),
            cas,
            ledger.clone(),
            crate::workspace_rules::DEFAULT_MAX_FILE_BYTES,
        );
        let digest = sha256_of(b"a native v2 envelope this root does not have");
        let oid = GitOid::parse_hex(&"cd".repeat(20)).expect("oid");
        ledger
            .record_snapshot(&digest, &oid, &sha256_of(b"tree"), &[], "old-project", 1)
            .expect("the ledger's row");
        ledger
            .cas_ref(
                "fresh-project",
                "agent_x",
                D6RefKind::Branch,
                None,
                &digest,
                "native checkpoint",
            )
            .expect("the project's own ref names the row");

        let full = format!("sha256:{}", digest.hex());
        let error = ws
            .resolve_snapshot("agent_x")
            .expect_err("no envelope, no use");
        let message = error.to_string();
        assert!(message.contains("fresh-project"), "{message}");
        assert!(message.contains("agent_x"), "{message}");
        assert!(message.contains(&oid.to_hex()), "{message}");
        assert!(message.contains(&full), "{message}");
        let by_oid = ws
            .resolve_snapshot(&oid.to_hex())
            .expect_err("the OID fails the same way");
        assert!(by_oid.to_string().contains(&full), "{by_oid}");
    }

    /// P1-2: a root moved aside keeps its ledger, and its CAS envelopes stay
    /// behind. A new branch is published only from a snapshot this root
    /// holds whole: forked from the ledger's main (no `from`) or from an
    /// agent's branch, a snapshot whose envelope only the old root had is
    /// refused naming the project, the ref, the Git OID and the missing
    /// digest, and no ref is written for it.
    #[test]
    fn a_fork_from_a_snapshot_whose_envelope_this_root_lacks_is_refused_by_name() {
        let (scratch, _cas, ledger, old_root, _clock) = test_workspace();
        let agent = BranchName::new("agent_1").expect("branch");
        assert!(matches!(
            old_root
                .ensure_branch(&agent, None)
                .expect("a fork on the old root"),
            Branch::Created(_)
        ));
        let main = old_root.main_snapshot().expect("main").expect("seeded");
        let fresh = D6Workspace::new(
            "proj",
            scratch.join("work-fresh"),
            Arc::new(CasMerkleStore::open(scratch.join("cas-fresh")).expect("open the fresh cas")),
            ledger,
            crate::workspace_rules::DEFAULT_MAX_FILE_BYTES,
        );
        let oid = main.git_oid.to_hex();
        let digest = main.id.to_string();
        for (branch, from, reference) in [
            ("agent_2", None, "refs/heads/main"),
            ("agent_3", Some("agent_1"), "refs/heads/agent_1"),
        ] {
            let name = BranchName::new(branch).expect("branch");
            let message = fresh
                .ensure_branch(&name, from)
                .expect_err("no envelope, no fork")
                .to_string();
            for needle in ["proj's snapshot", reference, oid.as_str(), digest.as_str()] {
                assert!(message.contains(needle), "{needle}: {message}");
            }
            assert!(
                fresh.branch_snapshot(branch).expect("read").is_none(),
                "{branch} was never published"
            );
        }
    }

    /// P1-2: a branch whose envelope and root tree survive while a deeper
    /// object of its content is gone (a blob, then the subtree above it) is
    /// never answered `Existing`, and its cold mount fails naming the
    /// project, the ref, the Git OID and the missing digest, not ENOENT.
    #[test]
    fn a_branch_missing_a_blob_or_a_subtree_is_neither_existing_nor_mounted() {
        let (_scratch, cas, _ledger, store, _clock) = test_workspace();
        let main0 = store.ensure_base_seeded().expect("seeded main");
        let (readme, readme_len) = cas.put_bytes_blob(b"base\n").expect("readme");
        let (guide, guide_len) = cas.put_bytes_blob(b"guide\n").expect("guide");
        let docs = cas
            .put_tree_cached(
                &Tree::from_entries(vec![TreeEntry::file(
                    b"guide.md".to_vec(),
                    &guide,
                    guide_len,
                )])
                .expect("docs tree"),
            )
            .expect("put docs");
        let tree = cas
            .put_tree_cached(
                &Tree::from_entries(vec![
                    TreeEntry::file(b"README.md".to_vec(), &readme, readme_len),
                    TreeEntry::dir(b"docs".to_vec(), &docs),
                ])
                .expect("root tree"),
            )
            .expect("put root");
        let body = format_commit_body(
            "spawn <s@l> 1700000010 +0000",
            "spawn <s@l> 1700000010 +0000",
            "docs\n",
        );
        let snap = cas
            .cas()
            .put_merkle_snapshot(&Snapshot {
                tree,
                parents: vec![main0.id.clone()],
                commit_body: body,
            })
            .expect("put snap");
        store
            .land_main_snapshot(Some(&main0.id), &snap, Some(1), "test seed")
            .expect("land main");
        let agent = BranchName::new("agent_1").expect("branch");
        assert!(matches!(
            store
                .ensure_branch(&agent, None)
                .expect("a fork of the whole main"),
            Branch::Created(_)
        ));
        let head = store
            .branch_snapshot("agent_1")
            .expect("read")
            .expect("published");
        let oid = head.git_oid.to_hex();

        fs::remove_file(cas.cas().object_path(&guide)).expect("remove the blob");
        let guide_digest = guide.to_string();
        let named = |message: &str, missing: &str| {
            for needle in [
                "proj's snapshot",
                "refs/heads/agent_1",
                oid.as_str(),
                missing,
            ] {
                assert!(message.contains(needle), "{needle}: {message}");
            }
        };
        let existing = store
            .ensure_branch(&agent, None)
            .expect_err("never Existing without its blob")
            .to_string();
        named(existing.as_str(), guide_digest.as_str());
        let mounted = store
            .mount(&agent)
            .expect_err("a cold mount cannot read the blob")
            .to_string();
        named(mounted.as_str(), guide_digest.as_str());

        fs::remove_file(cas.cas().object_path(&docs)).expect("remove the subtree");
        let existing = store
            .ensure_branch(&agent, None)
            .expect_err("never Existing without its subtree")
            .to_string();
        named(existing.as_str(), docs.to_string().as_str());
    }

    /// Ledger whose `snapshots_by_ids` always fails, standing in for a
    /// transient PostgreSQL error on the batched fallback read.
    struct FailingBatchLedger {
        inner: InMemoryRefLedger,
    }

    impl RefLedger for FailingBatchLedger {
        fn record_snapshot(
            &self,
            id: &Digest,
            git_oid: &GitOid,
            tree: &Digest,
            parents: &[Digest],
            project: &str,
            created_at_ms: i64,
        ) -> Result<Digest, D6StoreError> {
            self.inner
                .record_snapshot(id, git_oid, tree, parents, project, created_at_ms)
        }

        fn get_snapshot(&self, id: &Digest) -> Result<Option<LedgerSnapshot>, D6StoreError> {
            self.inner.get_snapshot(id)
        }

        fn get_snapshot_by_oid(
            &self,
            git_oid: &GitOid,
        ) -> Result<Option<LedgerSnapshot>, D6StoreError> {
            self.inner.get_snapshot_by_oid(git_oid)
        }

        fn snapshots_by_ids(
            &self,
            _ids: &[Digest],
        ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
            Err(D6StoreError::Ledger(
                "transient snapshots_by_ids failure".to_string(),
            ))
        }

        fn cas_ref(
            &self,
            project: &str,
            name: &str,
            kind: D6RefKind,
            expected: Option<&Digest>,
            new_snapshot: &Digest,
            reason: &str,
        ) -> Result<u64, D6StoreError> {
            self.inner
                .cas_ref(project, name, kind, expected, new_snapshot, reason)
        }

        fn land_main_ref(
            &self,
            project: &str,
            name: &str,
            expected_base: Option<&Digest>,
            new_snapshot: &Digest,
            task_id: Option<i64>,
            reason: &str,
        ) -> Result<u64, D6StoreError> {
            self.inner
                .land_main_ref(project, name, expected_base, new_snapshot, task_id, reason)
        }

        fn list_refs(&self, project: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError> {
            self.inner.list_refs(project)
        }
    }

    /// Ledger whose closure prefetch fails while the per-id batch succeeds, so
    /// the walk reaches `depth >= 2` and the prefetch error is the one
    /// `is_ancestor` must ignore. `closure_calls` counts every
    /// `reachable_snapshot_rows` invocation, so a test can prove the prefetch
    /// actually ran.
    struct ClosureFailLedger {
        inner: InMemoryRefLedger,
        closure_calls: AtomicUsize,
    }

    impl RefLedger for ClosureFailLedger {
        fn record_snapshot(
            &self,
            id: &Digest,
            git_oid: &GitOid,
            tree: &Digest,
            parents: &[Digest],
            project: &str,
            created_at_ms: i64,
        ) -> Result<Digest, D6StoreError> {
            self.inner
                .record_snapshot(id, git_oid, tree, parents, project, created_at_ms)
        }

        fn get_snapshot(&self, id: &Digest) -> Result<Option<LedgerSnapshot>, D6StoreError> {
            self.inner.get_snapshot(id)
        }

        fn get_snapshot_by_oid(
            &self,
            git_oid: &GitOid,
        ) -> Result<Option<LedgerSnapshot>, D6StoreError> {
            self.inner.get_snapshot_by_oid(git_oid)
        }

        fn snapshots_by_ids(
            &self,
            ids: &[Digest],
        ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
            self.inner.snapshots_by_ids(ids)
        }

        fn reachable_snapshot_rows(
            &self,
            _roots: &[Digest],
        ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
            self.closure_calls.fetch_add(1, Ordering::SeqCst);
            Err(D6StoreError::Ledger(
                "transient reachable_snapshot_rows failure".to_string(),
            ))
        }

        fn cas_ref(
            &self,
            project: &str,
            name: &str,
            kind: D6RefKind,
            expected: Option<&Digest>,
            new_snapshot: &Digest,
            reason: &str,
        ) -> Result<u64, D6StoreError> {
            self.inner
                .cas_ref(project, name, kind, expected, new_snapshot, reason)
        }

        fn land_main_ref(
            &self,
            project: &str,
            name: &str,
            expected_base: Option<&Digest>,
            new_snapshot: &Digest,
            task_id: Option<i64>,
            reason: &str,
        ) -> Result<u64, D6StoreError> {
            self.inner
                .land_main_ref(project, name, expected_base, new_snapshot, task_id, reason)
        }

        fn list_refs(&self, project: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError> {
            self.inner.list_refs(project)
        }
    }

    /// A commit object stored only in CAS (no ledger row), of `tree` over
    /// `parents`, distinguished by `label` so two commits of the same shape
    /// never collide on one digest. `snapshot_reaches` therefore answers
    /// `Ok(false)` and the ancestry question falls through to the CAS walk.
    fn cas_only_commit(
        cas: &CasMerkleStore,
        tree: &Digest,
        parents: Vec<Digest>,
        label: &str,
    ) -> Digest {
        cas.cas()
            .put_merkle_snapshot(&Snapshot {
                tree: tree.clone(),
                parents,
                commit_body: format_commit_body(
                    "spawn <s@l> 1700000090 +0000",
                    "spawn <s@l> 1700000090 +0000",
                    &format!("cas only {label}\n"),
                ),
            })
            .expect("put cas-only commit")
    }

    /// Parent 1 of `desc` is present in CAS and names `ancestor` directly; a
    /// later sibling of the same level is absent from CAS. A
    /// `snapshots_by_ids` error on that later sibling must not hide the
    /// earlier sibling's `Ok(true)`.
    #[test]
    fn is_ancestor_defers_ledger_batch_error_behind_earlier_cas_sibling() {
        let (scratch, cas, _ledger, _ws, _clock) = test_workspace();
        let store = D6Workspace::new(
            "proj",
            scratch.join("work-batch"),
            cas.clone(),
            Arc::new(FailingBatchLedger {
                inner: InMemoryRefLedger::new(),
            }),
            crate::workspace_rules::DEFAULT_MAX_FILE_BYTES,
        );
        let tree = cas.cas().put_empty_tree().expect("empty tree");
        let ancestor = cas_only_commit(&cas, &tree, Vec::new(), "ancestor");
        let earlier = cas_only_commit(&cas, &tree, vec![ancestor.clone()], "earlier");
        let absent = Digest::from_raw_sha256([0xab; 32]);
        let desc = cas_only_commit(&cas, &tree, vec![earlier, absent], "desc");

        assert!(store.is_ancestor(&ancestor, &desc).expect("proved"));
    }

    /// No earlier sibling names `ancestor`, so FIFO replay reaches the
    /// CAS-missing sibling and the deferred `snapshots_by_ids` error is
    /// propagated instead of the CAS not-found.
    #[test]
    fn is_ancestor_propagates_deferred_ledger_error_when_no_sibling_matches() {
        let (scratch, cas, _ledger, _ws, _clock) = test_workspace();
        let store = D6Workspace::new(
            "proj",
            scratch.join("work-batch-neg"),
            cas.clone(),
            Arc::new(FailingBatchLedger {
                inner: InMemoryRefLedger::new(),
            }),
            crate::workspace_rules::DEFAULT_MAX_FILE_BYTES,
        );
        let tree = cas.cas().put_empty_tree().expect("empty tree");
        let ancestor = cas_only_commit(&cas, &tree, Vec::new(), "ancestor");
        // The earlier sibling is present in CAS but names something other
        // than `ancestor`, so FIFO replay must continue to the absent sibling
        // and apply the deferred ledger error there.
        let other = cas_only_commit(&cas, &tree, Vec::new(), "other");
        let earlier = cas_only_commit(&cas, &tree, vec![other.clone()], "earlier");
        let absent = Digest::from_raw_sha256([0xcd; 32]);
        let desc = cas_only_commit(&cas, &tree, vec![earlier.clone(), absent.clone()], "desc");

        let err = store
            .is_ancestor(&ancestor, &desc)
            .expect_err("the batch error survives until the missing sibling");
        let WorkspaceError::Unavailable(message) = err else {
            panic!("ledger error maps to Unavailable, got {err}");
        };
        assert!(
            message.contains("transient snapshots_by_ids failure"),
            "{message}"
        );
    }

    /// At `depth >= 2` the optional closure prefetch fails while a CAS-missing
    /// sibling is still on that level. The chain is in CAS, so ancestry is
    /// `Ok(true)` and the prefetch error is ignored — and the counter proves
    /// `reachable_snapshot_rows` was actually called.
    #[test]
    fn is_ancestor_ignores_closure_prefetch_error_when_cas_proves_ancestry() {
        let (scratch, cas, _ledger, _ws, _clock) = test_workspace();
        let tree = cas.cas().put_empty_tree().expect("empty tree");
        let ancestor = cas_only_commit(&cas, &tree, Vec::new(), "ancestor");
        // `desc -> [grandchild]` at depth 0, `grandchild -> [child, absent]`
        // at depth 1, so the level at depth 2 is `[child, absent]`. `child`
        // is in CAS and names `ancestor`; `absent` is not, so `cas_missing`
        // is non-empty exactly when `depth >= 2` makes the prefetch fire.
        let child = cas_only_commit(&cas, &tree, vec![ancestor.clone()], "child");
        let absent = Digest::from_raw_sha256([0xef; 32]);
        let grandchild = cas_only_commit(&cas, &tree, vec![child, absent.clone()], "grandchild");
        let desc = cas_only_commit(&cas, &tree, vec![grandchild], "desc");

        let ledger = Arc::new(ClosureFailLedger {
            inner: InMemoryRefLedger::new(),
            closure_calls: AtomicUsize::new(0),
        });
        ledger
            .record_snapshot(&absent, &GitOid::from_bytes([0; 20]), &tree, &[], "proj", 0)
            .expect("record the dangling sibling so the walk continues");
        let store = D6Workspace::new(
            "proj",
            scratch.join("work-prefetch"),
            cas.clone(),
            ledger.clone(),
            crate::workspace_rules::DEFAULT_MAX_FILE_BYTES,
        );

        assert!(store.is_ancestor(&ancestor, &desc).expect("proved"));
        assert_eq!(ledger.closure_calls.load(Ordering::SeqCst), 1);
    }
}
