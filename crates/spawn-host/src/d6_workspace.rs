//! Pure-Rust [`D6Workspace`] adapter implementing [`spawn_core::port::WorkspaceStore`]
//! over `CasMerkleStore`, `d6_layer0`, `merkle_merge`, and `L: RefLedger`.
//!
//! Safety invariants: zero unsafe code, zero database driver imports, zero `git` subprocess calls,
//! warm Layer 0 baselines never hard-link against `<cas>/objects`, and writable mounts are isolated
//! via `clone_or_copy`.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use spawn_cas::{
    Algo, CommitActor, CommitIntent, CommitObject, CommitOrigin, CommitV2, Digest, GitOid,
    JournalEntry, TreeEntry, TreeEntryKind, TreeMutation, WorkBoundary, WorkChange,
    empty_tree_digest, sha256_of, sha256_reader,
};
use spawn_core::event::Fork;
use spawn_core::id::{BranchName, CommitId, WorkspaceId};
use spawn_core::port::{
    BaseMerge, Branch, Commit, ForkFrom, Hold, MERGE_WAITS, MOUNT_CANCELLED, SetAside,
    WORKSPACE_STALE, WorkspaceError, WorkspaceStore,
};

use crate::agent_files::{AgentFileError, read_regular, rename_within, replace_with};
use crate::cas_merkle::{
    CasMerkleStore, D6RefKind, D6StoreError, LedgerSnapshot, PublishCommitV2Request,
    PublishedSnapshot, RefLedger, RefsJournalLock, ScannedEntry, ScannedKind, TrackedSetPolicy,
    VerifiedCasObjects, has_descendant, lock_unpoison, open_regular_nofollow,
    remove_existing_entry, split_path,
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
    CONFLICT_MARKER_SIZE, LARGE_FILE_TRAILER, MAIN_COPIES, OVERSIZED_RECORD_LIMIT, Oversized,
    SET_ASIDE_FILES, SET_ASIDE_WAITS, encode_oversized, has_conflict_block_sized, is_plain_name,
    lock_file, names_files_outside_git, oversized_digest, oversized_file, oversized_notice_message,
    parse_oversized, set_aside_kept_message, worker_head_ref,
};

type ScannedWithMeta = (ScannedEntry, Option<fs::Metadata>);
type BranchAndMain = (Option<LedgerSnapshot>, Option<LedgerSnapshot>);
type FlatTreeMap = Arc<BTreeMap<Vec<u8>, TreeEntry>>;
type ScannedTreeWithBytes = (Digest, Vec<(TreePath, u64)>, Option<Digest>, u64);
type FilteredScanWithBytes = (Vec<ScannedWithMeta>, Vec<(TreePath, u64)>, u64);
type StatCacheKey = (String, PathBuf);

const BASE_BRANCH: &str = "main";
const D6_META_DIR: &str = ".d6";
const LAYERS_SUBDIR: &str = "layers";
const LOCKS_SUBDIR: &str = "locks";
const MOUNT_SUBDIR: &str = "mount";
const NEAREST_POINTER_FILE: &str = ".nearest";
const PENDING_TAG: &str = "pending-merge";
const FAST_FORWARD_TAG: &str = "fast-forward-v2";
const WRITE_TEMP_PREFIX: &str = ".spawn-d6-tmp-";
const COPIES_TAG: &str = "main-copies";
const CONFLICT_READ_LIMIT: u64 = 64 << 20;
const VERIFIED_CLEAN_CAP: usize = 64;
const DEFAULT_L1_MIN_HOST_RESERVE_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const DEFAULT_L1_HOST_RESERVE_PCT: u8 = 15;
const DEFAULT_L1_FLUSH_THRESHOLD_PCT: u8 = 80;
const DEFAULT_L1_FLUSH_INTERVAL_MS: i64 = 60_000;

static D6_STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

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
    fn over(
        head: &LedgerSnapshot,
        target: &LedgerSnapshot,
        run_id: String,
        resumed: Option<&Self>,
    ) -> Self {
        let mut prior_trees = Vec::new();
        let mut prior_run_ids = Vec::new();
        if let Some(resumed) = resumed {
            for tree in resumed.prior_trees.iter().chain([&resumed.target_tree]) {
                if *tree != head.tree && *tree != target.tree && !prior_trees.contains(tree) {
                    prior_trees.push(tree.clone());
                }
            }
            for run in resumed.prior_run_ids.iter().chain([&resumed.run_id]) {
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

    fn targets(&self) -> impl Iterator<Item = &Digest> {
        std::iter::once(&self.target_tree).chain(&self.prior_trees)
    }

    fn trees(&self) -> impl Iterator<Item = &Digest> {
        std::iter::once(&self.from_tree).chain(self.targets())
    }

    fn runs(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.run_id.as_str()).chain(self.prior_run_ids.iter().map(String::as_str))
    }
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
    /// Create an L1 policy backed by `tmpfs_root` with a `tmpfs_budget_mb` global cap and default thresholds.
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
    pub fn host_reserve_bytes(&self, total_ram_bytes: u64) -> u64 {
        let pct_bytes = u64::try_from(
            u128::from(total_ram_bytes).saturating_mul(u128::from(self.host_reserve_pct)) / 100,
        )
        .unwrap_or(u64::MAX);
        self.min_host_reserve_bytes
            .min(total_ram_bytes / 2)
            .max(pct_bytes)
    }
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

    /// Evaluate whether pressure threshold or interval requires flushing dirty state to CAS + `RefLedger`.
    pub fn needs_flush(&self, now_ms: i64, policy: &L1TmpfsPolicy) -> Option<L1FlushReason> {
        let threshold_pct = policy.flush_threshold_pct.clamp(1, 100);
        if exceeds_threshold_pct(self.used_bytes, self.quota_bytes, threshold_pct) {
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

/// Pure-Rust CAS + transactional [`RefLedger`] workspace backend.
pub struct D6Workspace<L: RefLedger> {
    project: String,
    root: PathBuf,
    store: Arc<CasMerkleStore>,
    ledger: Arc<L>,
    max_file_bytes: u64,
    extra_exclude_files: Vec<PathBuf>,
    l1_policy: Option<L1TmpfsPolicy>,
    l1_state: Mutex<L1RuntimeState>,
    stat_cache: Mutex<HashMap<StatCacheKey, HashMap<Vec<u8>, CachedStatEntry>>>,
    verified_clean: Mutex<VecDeque<(Digest, Option<Digest>)>>,
}

impl<L: RefLedger> std::fmt::Debug for D6Workspace<L> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("D6Workspace")
            .field("project", &self.project)
            .field("root", &self.root)
            .field("l1_enabled", &self.l1_policy.is_some())
            .finish_non_exhaustive()
    }
}

trait WsRes<T> {
    fn ws(self) -> Result<T, WorkspaceError>;
}

impl<T> WsRes<T> for Result<T, D6StoreError> {
    fn ws(self) -> Result<T, WorkspaceError> {
        self.map_err(map_store_err)
    }
}

impl<T> WsRes<T> for Result<T, spawn_cas::CasError> {
    fn ws(self) -> Result<T, WorkspaceError> {
        self.map_err(|err| WorkspaceError::Unavailable(err.to_string()))
    }
}

trait IoWs<T> {
    fn io(self, verb: &str, path: &Path) -> Result<T, WorkspaceError>;
}

impl<T> IoWs<T> for io::Result<T> {
    fn io(self, verb: &str, path: &Path) -> Result<T, WorkspaceError> {
        self.map_err(|err| io_err(verb, path, &err))
    }
}

fn unavail(msg: impl Into<String>) -> WorkspaceError {
    WorkspaceError::Unavailable(msg.into())
}

fn refused(code: &str, msg: impl Into<String>) -> WorkspaceError {
    WorkspaceError::Refused {
        code: code.to_string(),
        message: msg.into(),
    }
}

fn work_intent(change: WorkChange, boundary: WorkBoundary, message: String) -> CommitIntent {
    CommitIntent {
        origin: CommitOrigin::Work { change, boundary },
        task_id: None,
        transcript_ref: None,
        message,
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
}

struct CommitMeta<'a> {
    envelope: &'a PublishEnvelope<'a>,
    at_ms: i64,
    reason: &'a str,
}

struct PublishRef<'a> {
    name: &'a str,
    kind: D6RefKind,
    expected: Option<&'a Digest>,
    tree: &'a Digest,
    parents: &'a [Digest],
    at_ms: i64,
    reason: &'a str,
}

type CasSnapTarget<'a> = (&'a Digest, &'a Digest, &'a [Digest], GitOid);

struct FileTarget<'a> {
    rel: &'a [u8],
    disk_path: &'a Path,
    want_kind: TreeEntryKind,
}

enum SmallFileOutcome {
    Resolved(Option<TreeMutation>),
    SizeChanged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct D6PendingMerge {
    main: Digest,
    written_over: Digest,
    files: Vec<TreePath>,
}

struct ScanMutationCtx<'a> {
    store: &'a CasMerkleStore,
    directory: &'a Path,
    scan_fence: (i64, i64),
}

impl<L: RefLedger> D6Workspace<L> {
    fn meta_path(&self, dir: &str, branch: &str) -> PathBuf {
        self.root.join(dir).join(branch)
    }

    fn clear_meta(&self, dir: &str, branch: &str) {
        let _ = fs::remove_file(self.meta_path(dir, branch));
    }

    fn ensure_cas_synced(&self, synced: &mut bool) -> Result<(), WorkspaceError> {
        if !*synced {
            self.store.cas().sync_store().ws()?;
            *synced = true;
        }
        Ok(())
    }

    fn append_journal(
        &self,
        seq: u64,
        ref_target: (&str, D6RefKind),
        old: Option<&Digest>,
        new: (&Digest, GitOid),
        at_ms: i64,
    ) -> Result<(), WorkspaceError> {
        self.store
            .cas()
            .append_ref_journal(&JournalEntry {
                seq,
                project: self.project.clone(),
                name: ref_target.0.to_string(),
                kind: ref_target.1.as_str().to_string(),
                old_snapshot: old.cloned(),
                new_snapshot: new.0.clone(),
                git_oid: new.1,
                at_ms,
            })
            .ws()
    }

    fn cas_branch_ref_locked(
        &self,
        u: &BranchRefUpdate<'_>,
        synced: &mut bool,
        _journal_lock: &RefsJournalLock,
    ) -> Result<u64, WorkspaceError> {
        self.ensure_cas_synced(synced)?;
        let seq = self
            .ledger
            .cas_ref(
                &self.project,
                u.ref_name,
                D6RefKind::Branch,
                u.expected,
                u.new_snapshot,
                u.reason,
            )
            .ws()?;
        self.append_journal(
            seq,
            (u.ref_name, D6RefKind::Branch),
            u.journal_old,
            (u.new_snapshot, u.git_oid),
            u.at_ms,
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
            extra_exclude_files: Vec::new(),
            l1_policy: None,
            l1_state: Mutex::new(L1RuntimeState::default()),
            stat_cache: Mutex::new(HashMap::new()),
            verified_clean: Mutex::new(VecDeque::new()),
        }
    }

    /// Open a CAS store at `cas_root` and construct a [`D6Workspace`].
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

    /// Configure extra ignore files evaluated alongside `.gitignore` during checkpoint scans.
    #[must_use]
    pub fn with_extra_exclude_files(mut self, files: Vec<PathBuf>) -> Self {
        self.extra_exclude_files = files;
        self
    }

    /// Enable bounded L1 `tmpfs` upperdir admission, pressure flushing, and automatic disk fallback.
    #[must_use]
    pub fn with_l1_policy(mut self, policy: L1TmpfsPolicy) -> Self {
        self.l1_policy = Some(policy);
        self
    }

    /// Configured L1 `tmpfs` policy, if enabled.
    pub const fn l1_policy(&self) -> Option<&L1TmpfsPolicy> {
        self.l1_policy.as_ref()
    }

    /// Current L1 accounting snapshot for an active `tmpfs`-mounted `branch`, if any.
    pub fn l1_accounting(&self, branch: &str) -> Option<L1WorkspaceAccounting> {
        lock_unpoison(&self.l1_state).active.get(branch).cloned()
    }

    /// Total L1 bytes currently reserved across active `tmpfs`-mounted branches.
    pub fn l1_total_reserved_bytes(&self) -> u64 {
        lock_unpoison(&self.l1_state).total_reserved_bytes()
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

    /// Whether a merge of `main` into `branch` is waiting on conflict marker resolution.
    pub fn has_pending_merge(&self, branch: &str) -> bool {
        self.pending_merge(branch).is_some()
    }

    /// Non-marker conflict `main` copies recorded for `branch`, if any.
    pub fn main_copies(&self, branch: &str) -> Option<(String, Vec<String>)> {
        self.read_main_copies(branch)
            .map(|(main, files)| (main, shown_paths(&files)))
    }

    /// Resolve `rev` (40-hex commit OID, `refs/heads/<branch>`, or `<branch>`) to its [`LedgerSnapshot`].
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

    /// Resolve `rev` through the ledger and enforce project authorization without reading CAS.
    pub fn try_resolve_authorized_snapshot(
        &self,
        rev: &str,
    ) -> Result<Option<LedgerSnapshot>, WorkspaceError> {
        if let Some(snap) = self.lookup_by_oid_or_digest(rev)? {
            return Ok(self.project_authorizes(&snap)?.then_some(snap));
        }
        if GitOid::parse_hex(rev).is_ok() || Digest::parse(rev).is_ok() {
            return Ok(None);
        }
        let branch = rev.strip_prefix("refs/heads/").unwrap_or(rev);
        if let Some(snap) = self.branch_snapshot(branch)? {
            return Ok(Some(snap));
        }
        if branch != rev {
            return self.branch_snapshot(rev);
        }
        Ok(None)
    }

    fn lookup_by_oid_or_digest(&self, rev: &str) -> Result<Option<LedgerSnapshot>, WorkspaceError> {
        if let Ok(oid) = GitOid::parse_hex(rev) {
            self.ledger.get_snapshot_by_oid(&oid).ws()
        } else if let Ok(digest) = Digest::parse(rev) {
            self.ledger.get_snapshot(&digest).ws()
        } else {
            Ok(None)
        }
    }

    fn project_authorizes(&self, snap: &LedgerSnapshot) -> Result<bool, WorkspaceError> {
        if snap.project == self.project.as_str() {
            return Ok(true);
        }
        let refs = self.ledger.list_refs(Some(&self.project)).ws()?;
        let mut roots: Vec<Digest> = refs.into_iter().map(|r| r.snapshot).collect();
        let tracked = !roots.is_empty()
            || self
                .ledger
                .list_projects()
                .ws()?
                .iter()
                .any(|p| p == &self.project);
        if tracked {
            let oids: Vec<GitOid> = crate::cas_merkle::mirror_ref_oids(Path::new(&self.project))
                .ws()?
                .into_iter()
                .collect();
            roots.extend(
                self.ledger
                    .recorded_snapshots(&oids)
                    .ws()?
                    .into_values()
                    .map(|r| r.id),
            );
        }
        self.ledger.snapshot_reaches(&roots, &snap.id).ws()
    }

    fn require_snapshot_object(
        &self,
        snap: &LedgerSnapshot,
        reference: &str,
    ) -> Result<(), WorkspaceError> {
        match self.store.cas().open_object(&snap.id) {
            Ok(_) => Ok(()),
            Err(e) if e.is_not_found() => Err(self.missing_refusal(snap, reference, &snap.id)),
            Err(e) => Err(unavail(e.to_string())),
        }
    }

    fn require_snapshot_content(
        &self,
        snap: &LedgerSnapshot,
        reference: &str,
    ) -> Result<(), WorkspaceError> {
        match self
            .store
            .missing_object(&snap.id, &snap.tree, &mut VerifiedCasObjects::default())
            .ws()?
        {
            None => Ok(()),
            Some(missing) => Err(self.missing_refusal(snap, reference, &missing)),
        }
    }

    fn missing_refusal(
        &self,
        snap: &LedgerSnapshot,
        reference: &str,
        missing: &Digest,
    ) -> WorkspaceError {
        unavail(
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
            WorkspaceError::Unavailable(text) => unavail(format!(
                "mount {reference} of project {} (snapshot {}, Git commit {}): {text}",
                self.project, head.id, head.git_oid
            )),
            refused @ WorkspaceError::Refused { .. } => refused,
        }
    }

    /// Fast-forward `branch` to `target_rev` under the branch's lock, crash-safely updating
    /// any mounted `workspace` before advancing the ref via CAS.
    pub fn fast_forward_branch(
        &self,
        branch: &str,
        target_rev: &str,
        workspace: Option<&WorkspaceId>,
        ready: &dyn Fn() -> Result<(), String>,
    ) -> Result<bool, WorkspaceError> {
        let directory = match workspace {
            Some(ws) if ws.sandbox() != branch => {
                return Err(unavail(format!("workspace {ws} is not branch {branch}'s")));
            }
            Some(ws) => Some(self.checked_path(ws)?),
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
            if let Some(m) = &marker
                && self.is_ancestor(&m.target_head, &head.id)?
            {
                self.clear_fast_forward(branch);
            }
            return Ok(false);
        }
        if !self.is_ancestor(&head.id, &target.id)? {
            return Err(unavail(format!("{branch} has diverged from {target_rev}")));
        }
        self.require_snapshot_content(&target, target_rev)?;
        ready().map_err(|why| refused(MERGE_WAITS, why))?;
        if let Some(dir) = &directory {
            self.fast_forward_workspace(branch, dir, &head, &target, marker.as_ref())?;
        }
        let now_ms = commit_now_ms();
        if let Err(err) = self.commit_snapshot_cas(
            branch,
            &head.id,
            (&target.id, &target.tree, &target.parents, target.git_oid),
            now_ms,
            "d6:fast_forward",
        ) {
            let Some(dir) = &directory else {
                return Err(err);
            };
            let followed = self.follow_moved_branch(branch, dir, &target.tree, &err);
            let moved_past = self
                .branch_snapshot(branch)
                .ok()
                .flatten()
                .is_some_and(|n| {
                    n.id != head.id && matches!(self.is_ancestor(&head.id, &n.id), Ok(true))
                });
            if moved_past && !self.is_stale(branch) {
                self.clear_fast_forward(branch);
            }
            return Err(followed);
        }
        self.clear_fast_forward(branch);
        Ok(true)
    }

    fn fast_forward_workspace(
        &self,
        branch: &str,
        directory: &Path,
        head: &LedgerSnapshot,
        target: &LedgerSnapshot,
        marker: Option<&FastForward>,
    ) -> Result<(), WorkspaceError> {
        if self.pending_merge(branch).is_some() {
            return Err(unavail(format!(
                "{branch}'s workspace holds a merge of main to resolve: not fast-forwarded to {}",
                target.git_oid
            )));
        }
        if !is_real_directory(directory) {
            return Err(unavail(format!(
                "{branch}'s workspace {} is not a directory of its own (a link, or gone): not \
                 fast-forwarded to {}",
                directory.display(),
                target.git_oid
            )));
        }
        let resumed = marker.filter(|m| m.from_head == head.id && m.from_tree == head.tree);
        if let Some(m) = resumed {
            self.sweep_fast_forward_temps(directory, m)?;
            self.invalidate_stat_cache(branch, Some(directory));
            self.verify_converted_gitlinks(directory, &head.tree, m)?;
        }
        let tracked: Vec<&Digest> = std::iter::once(&head.tree)
            .chain(resumed.into_iter().flat_map(FastForward::targets))
            .collect();
        let (work_tree, _) = self.mounted_work_tree_tracking(directory, &head.tree, &tracked)?;
        if work_tree != head.tree && !self.interrupted_fast_forward(resumed, &work_tree)? {
            return Err(unavail(format!(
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

    fn verify_converted_gitlinks(
        &self,
        directory: &Path,
        head_tree: &Digest,
        marker: &FastForward,
    ) -> Result<(), WorkspaceError> {
        let head = self.store.flatten_tree(head_tree).ws()?;
        let targets = marker
            .targets()
            .map(|t| self.store.flatten_tree(t).ws())
            .collect::<Result<Vec<_>, _>>()?;
        for (path, entry) in &head {
            if entry.kind == TreeEntryKind::Gitlink
                && targets.iter().any(|t| has_descendant(t, path))
                && let Some(full) =
                    real_directory_within(directory, Path::new(OsStr::from_bytes(path)))
            {
                prune_written_parents(&full, path, &targets)?;
                verify_raw_entries_tracked(&full, path, &targets)?;
            }
        }
        Ok(())
    }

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
            .map(|t| self.store.flatten_tree(t).ws())
            .collect::<Result<Vec<_>, _>>()?;
        let work = self.store.flatten_tree(work_tree).ws()?;
        let keys: BTreeSet<&Vec<u8>> = trees
            .iter()
            .flat_map(BTreeMap::keys)
            .chain(work.keys())
            .collect();
        Ok(keys.into_iter().all(|key| {
            let now = work.get(key);
            let allowed: Vec<Option<&TreeEntry>> = trees.iter().map(|t| t.get(key)).collect();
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
            unavail(format!("{what} {rev} missing from D6 RefLedger"))
        })
    }

    /// The files `commit` changes against `base` that hold a whole conflict marker block.
    pub fn conflict_markers(
        &self,
        base: &str,
        commit: &str,
    ) -> Result<Vec<String>, WorkspaceError> {
        let base_flat = self
            .store
            .flatten_tree(&self.resolve_snapshot(base)?.tree)
            .ws()?;
        let commit_flat = self
            .store
            .flatten_tree(&self.resolve_snapshot(commit)?.tree)
            .ws()?;
        let files: Vec<TreePath> = commit_flat
            .iter()
            .filter(|(p, e)| {
                matches!(e.kind, TreeEntryKind::File | TreeEntryKind::Executable)
                    && base_flat.get(*p) != Some(*e)
            })
            .map(|(p, _)| TreePath::from_bytes(p.clone()))
            .collect();
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let shortest =
            self.shortest_markers_in_trees(&[&base_flat, &commit_flat], &files, false)?;
        let mut marked = Vec::new();
        for (path, min_marker) in files.into_iter().zip(shortest) {
            if let Some(digest) = commit_flat[path.as_bytes()].digest() {
                let bytes = self.store.cas().read_blob(&digest).ws()?;
                if has_conflict_block_sized(&bytes, min_marker) {
                    marked.push(path.shown());
                }
            }
        }
        Ok(marked)
    }

    /// Whether `branch`'s head is `rev` or descends from it.
    pub fn branch_reaches(&self, branch: &str, rev: &str) -> Result<bool, WorkspaceError> {
        let (Some(head), Some(commit)) = (
            self.branch_snapshot(branch)?,
            self.try_resolve_snapshot(rev)?,
        ) else {
            return Ok(false);
        };
        self.is_ancestor(&commit.id, &head.id)
    }

    /// Look up the current [`LedgerSnapshot`] of `branch`.
    pub fn branch_snapshot(&self, branch: &str) -> Result<Option<LedgerSnapshot>, WorkspaceError> {
        let Some(r) = self.find_ref(branch)? else {
            return Ok(None);
        };
        self.fetch_snapshot_required(branch, &r.snapshot).map(Some)
    }

    /// Look up the current [`LedgerSnapshot`] of project `main`.
    pub fn main_snapshot(&self) -> Result<Option<LedgerSnapshot>, WorkspaceError> {
        self.branch_snapshot(BASE_BRANCH)
    }

    /// Inspect `branch`'s head snapshot as a clean merge of `main`, returning `(oid_hex, changed_files)`.
    pub fn head_clean_merge(&self, branch: &str) -> Option<(String, Vec<String>)> {
        let snap = self.branch_snapshot(branch).ok().flatten()?;
        let obj = self.store.cas().get_commit_object(&snap.id).ok()?;
        let parents = obj.parents();
        if parents.len() != 2 || !obj.message_subject()?.starts_with("spawn: merge main ") {
            return None;
        }
        let parent_tree = self.snapshot_tree(&parents[0]).ok()?;
        let files = self.diff_tree_paths(&parent_tree, &snap.tree).ok()?;
        Some((snap.git_oid.to_hex(), files))
    }

    /// Whether `prior_commit` introduces any tree changes relative to its merge base with `main`.
    pub fn prior_has_work(&self, prior_commit: &str) -> Result<bool, WorkspaceError> {
        let main_snap = self
            .main_snapshot()?
            .ok_or_else(|| unavail("project has no main snapshot in D6 ledger"))?;
        let prior_oid = GitOid::parse_hex(prior_commit).map_err(|e| unavail(e.to_string()))?;
        let prior_snap = self
            .ledger
            .get_snapshot_by_oid(&prior_oid)
            .ws()?
            .ok_or_else(|| {
                unavail(format!(
                    "prior commit {prior_commit} missing from D6 ledger"
                ))
            })?;
        let base_id = find_single_merge_base(&self.store, &main_snap.id, &prior_snap.id)
            .map_err(|e| unavail(e.to_string()))?;
        Ok(self.snapshot_tree(&base_id)? != prior_snap.tree)
    }

    fn ensure_warm_layer(
        &self,
        tree: &Digest,
        preferred_nearest: Option<&Digest>,
    ) -> Result<(PathBuf, Layer0MaterializeReport), WorkspaceError> {
        let layers_root = self.layers_dir();
        fs::create_dir_all(&layers_root).io("create", &layers_root)?;
        let _layer_lock = lock_file(&self.locks_dir().join(format!("layer-{}.lock", tree.hex())))?;
        let dest_dir = self.layer_path(tree);
        let nearest = self.pick_nearest_layer(tree, preferred_nearest);
        let options = Layer0Options {
            nearest: nearest.as_ref().map(|(d, p)| (d, p.as_path())),
            if_exists: ExistingDestPolicy::ReuseIfPresent,
        };
        let report = materialize_layer0(&self.store, tree, &dest_dir, &options).ws()?;
        if !report.reused_existing_dest {
            let _ = atomic_write_bytes(
                &layers_root.join(NEAREST_POINTER_FILE),
                format!("{tree}\n").as_bytes(),
                false,
            );
        }
        Ok((dest_dir, report))
    }

    /// Publish a new snapshot onto project `main` (`kind = Main`) through the D6 durability sequence.
    pub fn land_main_snapshot(
        &self,
        expected_base: Option<&Digest>,
        new_snapshot: &Digest,
        task_id: Option<i64>,
        reason: &str,
    ) -> Result<u64, WorkspaceError> {
        let commit = self.store.cas().get_commit_object(new_snapshot).ws()?;
        if let Some(base) = expected_base
            && task_id.is_some()
            && let Some(existing) = self.find_ref(BASE_BRANCH)?
            && existing.kind == D6RefKind::Main
            && &existing.snapshot != base
            && self.ledger.get_snapshot(base).ws()?.is_some()
        {
            return Err(map_store_err(D6StoreError::Ledger(format!(
                "main ref CAS mismatch on ({}, {})",
                self.project, BASE_BRANCH
            ))));
        }
        let parent_oids = self
            .store
            .resolve_parent_oids(self.ledger.as_ref(), commit.parents())
            .ws()?;
        let git_oid = self
            .store
            .project_commit_object_oid(&commit, &parent_oids)
            .ws()?;
        self.store.cas().sync_store().ws()?;
        let (canonical, at_ms) =
            if let Some(existing) = self.ledger.get_snapshot(new_snapshot).ws()? {
                (new_snapshot.clone(), existing.created_at_ms)
            } else {
                let ts = commit
                    .created_at_ms()
                    .filter(|&ms| ms > 0)
                    .unwrap_or_else(now_ms);
                let id = self
                    .ledger
                    .record_snapshot(
                        new_snapshot,
                        &git_oid,
                        commit.tree(),
                        commit.parents(),
                        &self.project,
                        ts,
                    )
                    .ws()?;
                (id, ts)
            };
        let _journal_lock = self.store.lock_refs_journal().ws()?;
        let seq = self
            .ledger
            .land_main_ref(
                &self.project,
                BASE_BRANCH,
                expected_base,
                &canonical,
                task_id,
                reason,
            )
            .ws()?;
        self.append_journal(
            seq,
            (BASE_BRANCH, D6RefKind::Main),
            expected_base,
            (&canonical, git_oid),
            at_ms,
        )?;
        Ok(seq)
    }

    fn commit_workspace(
        &self,
        workspace: &WorkspaceId,
        take_back: &dyn Fn() -> Result<(), WorkspaceError>,
        meta: &CommitMeta<'_>,
    ) -> Result<Commit, WorkspaceError> {
        let branch = workspace.sandbox();
        let directory = self.checked_path(workspace)?;
        let _lock = self.lock_branch(branch)?;
        self.commit_locked_inner(branch, &directory, take_back, meta)
    }

    /// Checkpoint the mounted `workspace` directory cleanly under `WorkspaceStore::commit`.
    pub fn checkpoint(
        &self,
        workspace: &WorkspaceId,
        message: &str,
    ) -> Result<Commit, WorkspaceError> {
        self.commit_or_take_back(workspace, message, &|| Ok(()))
    }

    /// Commit `workspace` natively as a [`CommitV2`] object with typed `actor` and `intent`.
    pub fn commit_v2(
        &self,
        workspace: &WorkspaceId,
        actor: &CommitActor,
        intent: &CommitIntent,
        reason: &str,
    ) -> Result<Commit, WorkspaceError> {
        let env = PublishEnvelope::ExplicitV2 { actor, intent };
        self.commit_workspace(
            workspace,
            &|| Ok(()),
            &CommitMeta {
                envelope: &env,
                at_ms: commit_now_ms(),
                reason,
            },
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
        let env = PublishEnvelope::DefaultV2 {
            actor: agent_actor(),
            message: sanitize_commit_v2_message(message, "spawn: checkpoint"),
        };
        self.commit_workspace(
            workspace,
            take_back,
            &CommitMeta {
                envelope: &env,
                at_ms: commit_now_ms(),
                reason: "d6:checkpoint",
            },
        )
    }

    /// [`WorkspaceStore::set_aside`] guarded by `ready()` asked under the branch's lock.
    pub fn set_aside_when(
        &self,
        branch: &BranchName,
        start: Option<&str>,
        message: &str,
        ready: &dyn Fn() -> Result<(), String>,
    ) -> Result<SetAside, WorkspaceError> {
        self.set_aside_since(branch.as_str(), start, message, ready)
    }

    /// Persist worker workspace changes/HEAD into `refs/spawn/workers/<branch>/head` and
    /// every `refs/spawn/...` target ref in `target_refs` without modifying `refs/heads/*`.
    pub fn pin_worker_head(
        &self,
        branch: &str,
        directory: Option<&Path>,
        target_refs: &[&str],
    ) -> Result<Option<CommitId>, WorkspaceError> {
        validate_pin_worker_head_args(branch, target_refs)?;
        let _lock = self.lock_branch(branch)?;
        let worker_ref = worker_head_ref(branch);
        let (branch_snap, main_snap) = self.branch_and_main_snapshots(branch)?;
        let existing_worker_snap = self.branch_snapshot(&worker_ref)?;

        let dir_target = match directory {
            Some(dir) => match fs::symlink_metadata(dir) {
                Ok(m) if m.file_type().is_symlink() => {
                    return Err(unavail(format!(
                        "refusing symlink workspace directory: {}",
                        dir.display()
                    )));
                }
                Ok(m) if !m.is_dir() => {
                    return Err(unavail(format!(
                        "workspace path is not a directory: {}",
                        dir.display()
                    )));
                }
                Ok(_) => Some(dir),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(io_err("stat workspace directory", dir, &e)),
            },
            None => None,
        };

        let Some((snapshot_digest, commit_oid, worker_updated)) = (if let Some(dir) = dir_target {
            self.resolve_dir_worker_pin(
                branch,
                &worker_ref,
                dir,
                branch_snap.as_ref(),
                existing_worker_snap.as_ref(),
                main_snap.as_ref(),
            )?
        } else {
            branch_snap
                .as_ref()
                .or(existing_worker_snap.as_ref())
                .map(|s| (s.id.clone(), s.git_oid, false))
        }) else {
            return Ok(None);
        };

        let mut synced = false;
        let mut seen_refs = BTreeSet::from([worker_ref.as_str()]);
        if !worker_updated {
            self.pin_ref_to_snapshot(&worker_ref, &snapshot_digest, commit_oid, &mut synced)?;
        }
        for &target in target_refs {
            if seen_refs.insert(target) {
                self.pin_ref_to_snapshot(target, &snapshot_digest, commit_oid, &mut synced)?;
            }
        }
        commit_id_of(commit_oid).map(Some)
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
        let (next_tree, oversized, resolved_merge_main, _) =
            self.scan_directory_tree_with_heads(branch, dir, base_head, main_snap)?;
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
            self.ensure_cas_synced(&mut synced)?;
            let journal_lock = self.store.lock_refs_journal().ws()?;
            self.ensure_ref_journal_healed_locked(
                worker_ref,
                &w.id,
                w.git_oid,
                &mut synced,
                &journal_lock,
            )?;
        }
        let actor = agent_actor();
        let intent = work_intent(
            WorkChange::Edit,
            WorkBoundary::Submit,
            sanitize_commit_v2_message(
                &format!("spawn: pin worker head for {branch}"),
                "spawn: pin worker head",
            ),
        );
        let published = self.publish_v2_ref(
            &PublishRef {
                name: worker_ref,
                kind: D6RefKind::Branch,
                expected: existing_worker_snap.map(|s| &s.id),
                tree: &next_tree,
                parents: &parents,
                at_ms: commit_now_ms(),
                reason: "d6:pin_worker_head",
            },
            &actor,
            &intent,
        )?;
        Ok(Some((published.snapshot, published.git_oid, true)))
    }

    fn ensure_ref_journal_healed_locked(
        &self,
        ref_name: &str,
        snapshot: &Digest,
        git_oid: GitOid,
        synced: &mut bool,
        journal_lock: &RefsJournalLock,
    ) -> Result<(), WorkspaceError> {
        let journal_snap = self
            .store
            .cas()
            .read_ref_journal()
            .ws()?
            .into_iter()
            .rev()
            .find(|e| e.project == self.project && e.name == ref_name)
            .map(|e| e.new_snapshot);
        if journal_snap.as_ref() == Some(snapshot) {
            return Ok(());
        }
        self.cas_branch_ref_locked(
            &BranchRefUpdate {
                ref_name,
                expected: Some(snapshot),
                journal_old: journal_snap.as_ref(),
                new_snapshot: snapshot,
                git_oid,
                at_ms: now_ms(),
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
        let journal_lock = self.store.lock_refs_journal().ws()?;
        let existing = self.branch_snapshot(ref_name)?;
        if let Some(ex) = &existing {
            if ex.id == *snapshot {
                return self.ensure_ref_journal_healed_locked(
                    ref_name,
                    snapshot,
                    git_oid,
                    synced,
                    &journal_lock,
                );
            }
            self.ensure_ref_journal_healed_locked(
                ref_name,
                &ex.id,
                ex.git_oid,
                synced,
                &journal_lock,
            )?;
        }
        let old = existing.map(|s| s.id);
        self.cas_branch_ref_locked(
            &BranchRefUpdate {
                ref_name,
                expected: old.as_ref(),
                journal_old: old.as_ref(),
                new_snapshot: snapshot,
                git_oid,
                at_ms: now_ms(),
                reason: "d6:pin_worker_head",
            },
            synced,
            &journal_lock,
        )?;
        Ok(())
    }

    /// Refresh L1 usage accounting and report whether flush is required.
    pub fn l1_needs_flush(
        &self,
        workspace: &WorkspaceId,
    ) -> Result<Option<L1FlushReason>, WorkspaceError> {
        let Some(policy) = &self.l1_policy else {
            return Ok(None);
        };
        let directory = self.checked_path(workspace)?;
        if !self.is_l1_dir(&directory) {
            return Ok(None);
        }
        let measured = measure_dir_bytes(&directory)?;
        let now_ms = now_ms();
        let mut guard = lock_unpoison(&self.l1_state);
        let Some(entry) = guard.active.get_mut(workspace.sandbox()) else {
            return Ok(None);
        };
        entry.used_bytes = measured;
        entry.dirty_bytes = measured.saturating_sub(entry.baseline_bytes);
        Ok(entry.needs_flush(now_ms, policy))
    }

    /// Flush dirty state of an L1-mounted `workspace` into CAS + [`RefLedger`] and reclaim L1 space.
    pub fn flush_l1_workspace(
        &self,
        workspace: &WorkspaceId,
        message: &str,
        reason: L1FlushReason,
    ) -> Result<L1FlushOutcome, WorkspaceError>
    where
        L: Send + Sync,
    {
        let policy = self
            .l1_policy
            .as_ref()
            .ok_or_else(|| unavail("L1 tmpfs policy is not configured"))?;
        let branch = workspace.sandbox();
        let directory = self.checked_path(workspace)?;
        if !self.is_l1_dir(&directory) {
            return Err(unavail(format!(
                "workspace {} is not mounted on L1 tmpfs",
                directory.display()
            )));
        }
        let commit = self.checkpoint(workspace, message)?;
        let used_after = measure_dir_bytes(&directory)?;
        let demote = matches!(reason, L1FlushReason::UsageThreshold { .. })
            || exceeds_threshold_pct(
                used_after,
                policy.workspace_quota_bytes(),
                policy.flush_threshold_pct.clamp(1, 100),
            );
        if demote {
            let disk_ws = self.demote_l1_dir_to_disk(branch, &directory)?;
            return Ok(L1FlushOutcome {
                commit,
                reason,
                reclaimed_bytes: used_after,
                demoted_to_disk: Some(disk_ws),
            });
        }
        let now_ms = now_ms();
        if let Some(entry) = lock_unpoison(&self.l1_state).active.get_mut(branch) {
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

    /// Discard a branch's local mounted workspace directory and sidecar state under its lock.
    pub fn discard(&self, workspace: &WorkspaceId) -> Result<(), WorkspaceError> {
        let branch = workspace.sandbox();
        let directory = self.checked_path(workspace)?;
        let _lock = self.lock_branch(branch)?;
        self.cleanup_workspace_dir(branch, &directory, "discard remove")?;
        self.clear_meta(".merge", branch);
        self.clear_meta(".main-copies", branch);
        let _ = fs::remove_file(oversized_file(&self.root, branch));
        let worker_ref = worker_head_ref(branch);
        if let (Some(worker_snap), Some(branch_snap)) = (
            self.branch_snapshot(&worker_ref)?,
            self.branch_snapshot(branch)?,
        ) && worker_snap.id != branch_snap.id
        {
            let mut synced = false;
            self.ensure_cas_synced(&mut synced)?;
            let journal_lock = self.store.lock_refs_journal().ws()?;
            self.ensure_ref_journal_healed_locked(
                &worker_ref,
                &worker_snap.id,
                worker_snap.git_oid,
                &mut synced,
                &journal_lock,
            )?;
            self.cas_branch_ref_locked(
                &BranchRefUpdate {
                    ref_name: &worker_ref,
                    expected: Some(&worker_snap.id),
                    journal_old: Some(&worker_snap.id),
                    new_snapshot: &branch_snap.id,
                    git_oid: branch_snap.git_oid,
                    at_ms: now_ms(),
                    reason: "d6:discard_reset_worker_head",
                },
                &mut synced,
                &journal_lock,
            )?;
        }
        Ok(())
    }

    fn cleanup_workspace_dir(
        &self,
        branch: &str,
        directory: &Path,
        label: &str,
    ) -> Result<(), WorkspaceError> {
        Self::remove_workspace_tree(directory, label)?;
        self.remove_counterpart_dir_if_exists(branch, directory)?;
        self.invalidate_stat_cache(branch, Some(directory));
        self.release_l1_branch(branch);
        self.clear_meta(".stale", branch);
        Ok(())
    }

    fn scan_directory_tree_with_heads(
        &self,
        branch: &str,
        directory: &Path,
        head: Option<&LedgerSnapshot>,
        main_snap: Option<&LedgerSnapshot>,
    ) -> Result<ScannedTreeWithBytes, WorkspaceError> {
        let pending = self.pending_merge(branch);
        let resolved_merge_main = pending.as_ref().and_then(|p| {
            if head.is_some_and(|h| matches!(self.is_ancestor(&p.main, &h.id), Ok(true))) {
                return None;
            }
            let shortest = self
                .shortest_markers(std::slice::from_ref(&p.main), &p.files)
                .ok()?;
            (!unresolved_conflicts(directory, &shortest)).then(|| p.main.clone())
        });

        let main_tree = main_snap.map(|s| s.tree.clone());
        let pending_main_tree = pending
            .as_ref()
            .map(|p| self.snapshot_tree(&p.main))
            .transpose()?;
        let base_tree = head.map(|s| s.tree.clone());
        let policy = TrackedSetPolicy {
            base_tree: base_tree.as_ref(),
            main_tree: main_tree.as_ref(),
            extra_exclude_files: self.extra_exclude_files.clone(),
        };
        let scan_fence = self.probe_fs_fence_for(directory);
        let scanned = self
            .store
            .scan_workspace_tree_tracking_with_meta(
                directory,
                &policy,
                pending_main_tree.as_ref().as_slice(),
                false,
            )
            .ws()?;
        let (filtered, oversized, measured_bytes) = self.filter_oversized_collecting_meta(
            directory,
            scanned,
            main_tree.as_ref(),
            pending_main_tree.as_ref().as_slice(),
        )?;
        let base_digest = base_tree.clone().unwrap_or_else(empty_tree_digest);
        let mutations =
            self.build_mutations(Some(branch), directory, &base_digest, &filtered, scan_fence)?;
        let next_tree = if mutations.is_empty() {
            base_digest
        } else {
            self.store
                .apply_mutations_deferred(&base_digest, &mutations)
                .ws()?
        };
        let skip_leak_check = mutations.is_empty()
            && resolved_merge_main.is_none()
            && pending_main_tree.is_none()
            && self.is_verified_clean(&next_tree, main_tree.as_ref());
        if !skip_leak_check {
            self.store
                .verify_no_ignored_untracked_leaks_tracking(
                    directory,
                    &next_tree,
                    &policy,
                    pending_main_tree.as_ref().as_slice(),
                    false,
                )
                .ws()?;
            if pending_main_tree.is_none() {
                self.mark_verified_clean(&next_tree, main_tree.as_ref());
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
            return Err(unavail(format!("invalid branch name {branch}")));
        }
        if branch.as_str() == BASE_BRANCH {
            return Err(refused(
                "ReservedBranch",
                "main cannot be created as an agent branch",
            ));
        }
        let _lock = self.lock_branch(branch.as_str())?;
        let main_snap = self.ensure_base_seeded()?;
        if let Some(head) = self.branch_snapshot(branch.as_str())? {
            self.require_snapshot_content(&head, &format!("refs/heads/{branch}"))?;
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
        self.require_snapshot_content(&target, &reference)?;
        let mut synced = false;
        self.ensure_cas_synced(&mut synced)?;
        let journal_lock = self.store.lock_refs_journal().ws()?;
        self.cas_branch_ref_locked(
            &BranchRefUpdate {
                ref_name: branch.as_str(),
                expected: None,
                journal_old: None,
                new_snapshot: &target.id,
                git_oid: target.git_oid,
                at_ms: now_ms(),
                reason: "d6:ensure_branch",
            },
            &mut synced,
            &journal_lock,
        )?;
        Ok(Branch::Created(Fork {
            from: label,
            commit: commit_id_of(target.git_oid)?,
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
            return Err(unavail(format!("invalid branch name {branch}")));
        }
        let head = self.require_branch_snapshot(branch.as_str())?;
        let reference = format!("refs/heads/{branch}");
        self.require_snapshot_object(&head, &reference)?;
        self.refuse_files_outside_d6(&head.id)?;
        let parent_tree = head
            .parents
            .first()
            .and_then(|pid| self.snapshot_tree(pid).ok());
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
                    self.mounted_work_tree_tracking(&directory, &head.tree, &[])
                        .is_ok_and(|(work_tree, _)| work_tree == head.tree)
                },
            );
        }
        self.cleanup_workspace_dir(branch, &directory, "remove")
    }

    fn is_mounted(&self, workspace: &WorkspaceId) -> bool {
        self.checked_path(workspace)
            .is_ok_and(|directory| directory.is_dir())
    }

    fn merge_main_clean(&self, branch: &BranchName) -> Result<BaseMerge, WorkspaceError> {
        let _lock = self.lock_branch(branch.as_str())?;
        let head = self.require_branch_snapshot(branch.as_str())?;
        self.refuse_files_outside_d6(&head.id)?;
        let Some((main_snap, report)) = self.merge_main_report(&head, None)? else {
            return Ok(BaseMerge::Current);
        };
        if !report.is_clean() {
            let files = report.conflicts.iter().map(|c| c.path.shown()).collect();
            let marked = is_pure_content_conflicts(&report.conflicts);
            self.follow_main_copies(branch.as_str(), &main_snap.id, &report.conflicts, marked)?;
            return Ok(BaseMerge::Conflicted {
                files,
                marked: false,
            });
        }
        let files = self.diff_tree_paths(&head.tree, &report.tree)?;
        let now_ms = commit_now_ms();
        let built =
            self.build_clean_merge_v2(branch.as_str(), &head, &main_snap, &report.tree, now_ms)?;
        self.commit_snapshot_cas(
            branch.as_str(),
            &head.id,
            (
                &built.snapshot_id,
                &built.commit.tree,
                &built.commit.parents,
                built.git_oid,
            ),
            now_ms,
            "d6:merge_main_clean",
        )?;
        Ok(BaseMerge::Merged {
            commit: commit_id_of(built.git_oid)?,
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
        self.branch_snapshot(branch.as_str())?
            .map(|snap| commit_id_of(snap.git_oid))
            .transpose()
    }
}

impl<L: RefLedger> D6Workspace<L> {
    fn publish_v2_ref(
        &self,
        r: &PublishRef<'_>,
        actor: &CommitActor,
        intent: &CommitIntent,
    ) -> Result<PublishedSnapshot, WorkspaceError> {
        self.store
            .publish_commit_v2(
                self.ledger.as_ref(),
                &PublishCommitV2Request {
                    project: &self.project,
                    ref_name: r.name,
                    kind: r.kind,
                    expected_ref: r.expected,
                    tree: r.tree,
                    parents: r.parents,
                    created_at_ms: r.at_ms,
                    actor,
                    intent,
                    git_compat_body: None,
                    reason: r.reason,
                    landing_task_id: None,
                },
            )
            .ws()
    }

    fn publish_branch_envelope(
        &self,
        r: &PublishRef<'_>,
        envelope: &PublishEnvelope<'_>,
        is_merge: bool,
    ) -> Result<PublishedSnapshot, WorkspaceError> {
        match envelope {
            PublishEnvelope::DefaultV2 { actor, message } => {
                let change = if is_merge {
                    WorkChange::Derive
                } else {
                    WorkChange::Edit
                };
                let intent = work_intent(change, WorkBoundary::Checkpoint, message.clone());
                self.publish_v2_ref(r, actor, &intent)
            }
            PublishEnvelope::ExplicitV2 { actor, intent } => self.publish_v2_ref(r, actor, intent),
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
        .ws()
    }

    fn locks_dir(&self) -> PathBuf {
        self.root.join(D6_META_DIR).join(LOCKS_SUBDIR)
    }

    fn lock_branch(&self, branch: &str) -> Result<fs::File, WorkspaceError> {
        if !is_plain_name(branch) {
            return Err(unavail(format!("invalid branch lock name {branch:?}")));
        }
        lock_file(&self.locks_dir().join(format!("{branch}.lock")))
    }

    fn checked_path(&self, workspace: &WorkspaceId) -> Result<PathBuf, WorkspaceError> {
        let dir = PathBuf::from(workspace.path());
        if dir.starts_with(&self.root) {
            return Ok(dir);
        }
        self.l1_branch_dir_if_matches(workspace.sandbox(), &dir)
            .or_else(|| legacy_workspace(&self.root, workspace.sandbox(), &dir))
            .ok_or_else(|| {
                unavail(format!(
                    "workspace {} is outside {}",
                    dir.display(),
                    self.root.display()
                ))
            })
    }

    fn require_branch_snapshot(&self, branch: &str) -> Result<LedgerSnapshot, WorkspaceError> {
        self.branch_snapshot(branch)?
            .ok_or_else(|| unavail(format!("branch {branch} has no snapshot")))
    }

    fn branch_and_main_snapshots(&self, branch: &str) -> Result<BranchAndMain, WorkspaceError> {
        let refs = self.ledger.list_refs(Some(&self.project)).ws()?;
        let head = refs
            .iter()
            .find(|r| r.name == branch)
            .map(|r| self.fetch_snapshot_required(branch, &r.snapshot))
            .transpose()?;
        let main = match refs.iter().find(|r| r.name == BASE_BRANCH) {
            Some(mr) if head.as_ref().is_some_and(|h| h.id == mr.snapshot) => head.clone(),
            Some(mr) => Some(self.fetch_snapshot_required(BASE_BRANCH, &mr.snapshot)?),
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
            .ws()?
            .ok_or_else(|| unavail(format!("ref {ref_name} points to missing snapshot {id}")))
    }

    fn find_ref(
        &self,
        branch: &str,
    ) -> Result<Option<crate::cas_merkle::LedgerRef>, WorkspaceError> {
        Ok(self
            .ledger
            .list_refs(Some(&self.project))
            .ws()?
            .into_iter()
            .find(|r| r.name == branch))
    }

    fn ensure_base_seeded(&self) -> Result<LedgerSnapshot, WorkspaceError> {
        if let Some(existing) = self.main_snapshot()? {
            return Ok(existing);
        }
        let _base_lock = lock_file(&self.locks_dir().join("main.lock"))?;
        if let Some(existing) = self.main_snapshot()? {
            return Ok(existing);
        }
        let empty_tree = self.store.cas().put_empty_tree().ws()?;
        let actor = system_actor();
        let intent = CommitIntent {
            origin: CommitOrigin::Import {},
            task_id: None,
            transcript_ref: None,
            message: "spawn: base".to_string(),
        };
        let published = self.publish_v2_ref(
            &PublishRef {
                name: BASE_BRANCH,
                kind: D6RefKind::Main,
                expected: None,
                tree: &empty_tree,
                parents: &[],
                at_ms: commit_now_ms(),
                reason: "d6:seed_base",
            },
            &actor,
            &intent,
        )?;
        self.ledger
            .get_snapshot(&published.snapshot)
            .ws()?
            .ok_or_else(|| unavail("newly seeded main snapshot vanished"))
    }

    fn resolve_from(&self, from: &str) -> Result<(LedgerSnapshot, String), WorkspaceError> {
        match ForkFrom::parse(from)? {
            ForkFrom::Agent(agent) => self
                .branch_snapshot(agent.as_str())?
                .map(|snap| (snap, format!("refs/heads/{agent}")))
                .ok_or_else(|| {
                    refused(
                        "NoSuchFrom",
                        format!("{agent} has no branch in {}", self.project),
                    )
                }),
            ForkFrom::Commit(commit) => {
                let (found, kind) = if let Ok(oid) = GitOid::parse_hex(commit.as_str()) {
                    (self.ledger.get_snapshot_by_oid(&oid).ws()?, "commit")
                } else if let Ok(digest) = Digest::from_parts(Algo::Sha256, commit.as_str()) {
                    (self.ledger.get_snapshot(&digest).ws()?, "snapshot")
                } else {
                    (None, "commit")
                };
                let snap = found.ok_or_else(|| {
                    refused(
                        "NoSuchFrom",
                        format!("no commit {commit} in {}", self.project),
                    )
                })?;
                if !self.project_authorizes(&snap)? {
                    return Err(refused(
                        "NoSuchFrom",
                        format!("{kind} {commit} is not reachable from {}", self.project),
                    ));
                }
                Ok((snap, commit.as_str().to_string()))
            }
        }
    }

    fn snapshot_tree(&self, snap_id: &Digest) -> Result<Digest, WorkspaceError> {
        if let Some(row) = self.ledger.get_snapshot(snap_id).ws()? {
            return Ok(row.tree);
        }
        Ok(self
            .store
            .cas()
            .get_commit_object(snap_id)
            .ws()?
            .tree()
            .clone())
    }

    fn refuse_files_outside_d6(&self, snap_id: &Digest) -> Result<(), WorkspaceError> {
        let commit = self.store.cas().get_commit_object(snap_id).ws()?;
        if names_files_outside_git(&commit_object_message_lossy(&commit)) {
            return Err(refused(
                "FilesOutsideGit",
                format!("snapshot {snap_id} names large files outside git ({LARGE_FILE_TRAILER})"),
            ));
        }
        Ok(())
    }

    fn pick_nearest_layer(
        &self,
        target_tree: &Digest,
        preferred: Option<&Digest>,
    ) -> Option<(Digest, PathBuf)> {
        let check = |d: &Digest| {
            if d == target_tree {
                return None;
            }
            let dir = self.layer_path(d);
            is_real_directory(&dir).then(|| (d.clone(), dir))
        };
        preferred.and_then(check).or_else(|| {
            let raw = fs::read_to_string(self.layers_dir().join(NEAREST_POINTER_FILE)).ok()?;
            check(&Digest::parse(raw.trim()).ok()?)
        })
    }

    fn staging_path_in(
        base_root: &Path,
        branch: &str,
        what: &str,
    ) -> Result<PathBuf, WorkspaceError> {
        let staging = base_root.join(D6_META_DIR).join(MOUNT_SUBDIR);
        fs::create_dir_all(&staging).io("create", &staging)?;
        let prefix = format!("{branch}.");
        let ours = format!("{branch}.{}.", std::process::id());
        if let Ok(entries) = fs::read_dir(&staging) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with(&prefix) && !name.starts_with(&ours) {
                    let _ = if entry.file_type().is_ok_and(|k| k.is_dir()) {
                        fs::remove_dir_all(entry.path())
                    } else {
                        fs::remove_file(entry.path())
                    };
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
        ready().map_err(|why| refused(MOUNT_CANCELLED, why))?;
        let current = self.require_branch_snapshot(branch)?;
        if &current.id != expected_head {
            return Err(refused(
                MOUNT_CANCELLED,
                format!("branch {branch} moved during mount"),
            ));
        }
        let directory = base_root.join(branch);
        self.keep_stale_locked(branch, &directory)?;
        self.remove_counterpart_dir_if_exists(branch, &directory)?;
        self.settle_pending(branch);
        self.restore_main_copies(branch, staged)?;
        Self::replace_workspace_in(base_root, branch, staged, &directory)?;
        self.clear_meta(".stale", branch);
        self.invalidate_stat_cache(branch, Some(&directory));
        WorkspaceId::new(format!("{branch}:{}", directory.display()))
            .map_err(|e| unavail(e.to_string()))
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
                fs::rename(directory, &aside).io("move aside", directory)?;
                Some(aside)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(io_err("stat", directory, &err)),
        };
        if let Err(err) = fs::rename(staged, directory) {
            if let Some(aside) = &replaced {
                let _ = fs::rename(aside, directory);
            }
            return Err(io_err("move staged mount to", directory, &err));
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
        meta: &CommitMeta<'_>,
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
            return self.recreate(branch, directory, meta);
        };
        let (next_tree, oversized, resolved_merge_main, measured_bytes) =
            self.scan_directory_tree_with_heads(branch, directory, Some(&head), main_opt.as_ref())?;
        self.update_l1_usage_from_scan(branch, directory, measured_bytes);
        self.record_oversized(branch, directory, &oversized);

        let merged_second = resolved_merge_main.clone().filter(|m| m != &head.id);
        if next_tree == head.tree && merged_second.is_none() {
            if resolved_merge_main.is_some() {
                self.clear_meta(".merge", branch);
            }
            return Ok(Commit::Unchanged);
        }
        let mut parents = vec![head.id.clone()];
        let is_merge = merged_second.is_some();
        if let Some(m) = merged_second {
            parents.push(m);
        }
        let published = self.publish_branch_envelope(
            &PublishRef {
                name: branch,
                kind: D6RefKind::Branch,
                expected: Some(&head.id),
                tree: &next_tree,
                parents: &parents,
                at_ms: meta.at_ms,
                reason: meta.reason,
            },
            meta.envelope,
            is_merge,
        )?;
        if resolved_merge_main.is_some() {
            self.clear_meta(".merge", branch);
        }
        commit_id_of(published.git_oid).map(Commit::Created)
    }

    fn recreate(
        &self,
        branch: &str,
        directory: &Path,
        meta: &CommitMeta<'_>,
    ) -> Result<Commit, WorkspaceError> {
        let main_snap = self.main_snapshot()?;
        let main_tree = main_snap.as_ref().map(|m| &m.tree);
        let base_tree = main_tree.cloned().unwrap_or_else(empty_tree_digest);
        let (next_tree, oversized) =
            self.scan_tree_simple(directory, main_tree, main_tree, &base_tree, &[], true)?;
        self.record_oversized(branch, directory, &oversized);
        let parents: Vec<Digest> = main_snap.iter().map(|m| m.id.clone()).collect();
        let published = self.publish_branch_envelope(
            &PublishRef {
                name: branch,
                kind: D6RefKind::Branch,
                expected: None,
                tree: &next_tree,
                parents: &parents,
                at_ms: meta.at_ms,
                reason: meta.reason,
            },
            meta.envelope,
            false,
        )?;
        self.clear_meta(".merge", branch);
        Ok(Commit::Recreated {
            commit: commit_id_of(published.git_oid)?,
            parent: main_snap.map(|m| commit_id_of(m.git_oid)).transpose()?,
        })
    }

    fn scan_tree_simple(
        &self,
        directory: &Path,
        policy_base: Option<&Digest>,
        main_tree: Option<&Digest>,
        base_digest: &Digest,
        tracked: &[&Digest],
        verify_leaks: bool,
    ) -> Result<(Digest, Vec<(TreePath, u64)>), WorkspaceError> {
        let policy = TrackedSetPolicy {
            base_tree: policy_base,
            main_tree,
            extra_exclude_files: self.extra_exclude_files.clone(),
        };
        let with_meta = self
            .store
            .scan_workspace_tree_tracking_with_meta(
                directory,
                &policy,
                tracked,
                !tracked.is_empty(),
            )
            .ws()?;
        let (filtered, oversized, _) =
            self.filter_oversized_collecting_meta(directory, with_meta, main_tree, tracked)?;
        let scan_fence = self.probe_fs_fence_for(directory);
        let mutations =
            self.build_mutations(None, directory, base_digest, &filtered, scan_fence)?;
        let tree = self
            .store
            .apply_mutations_deferred(base_digest, &mutations)
            .ws()?;
        if verify_leaks {
            self.store
                .verify_no_ignored_untracked_leaks_tracking(
                    directory,
                    &tree,
                    &policy,
                    tracked,
                    !tracked.is_empty(),
                )
                .ws()?;
        }
        Ok((tree, oversized))
    }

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
            if !matches!(entry.kind, ScannedKind::File | ScannedKind::Executable) {
                filtered.push((entry, None));
                continue;
            }
            let meta = if let Some(m) = meta_opt {
                m
            } else {
                let full = directory.join(entry.path.as_path());
                fs::symlink_metadata(&full).io("stat", &full)?
            };
            if meta.file_type().is_file() {
                measured_bytes = measured_bytes.saturating_add(meta.len());
                if meta.len() > self.max_file_bytes {
                    let maps = match &source_maps {
                        Some(cached) => cached,
                        None => source_maps.insert(self.load_source_maps(main_tree, exempt_trees)?),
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
        for tree in main_tree.into_iter().chain(
            exempt_trees
                .iter()
                .copied()
                .filter(|&t| main_tree != Some(t)),
        ) {
            maps.push(self.flatten_tree_cached(tree)?);
        }
        Ok(maps)
    }

    fn build_mutations(
        &self,
        cache_branch: Option<&str>,
        directory: &Path,
        base_tree: &Digest,
        scanned: &[ScannedWithMeta],
        scan_fence: (i64, i64),
    ) -> Result<Vec<TreeMutation>, WorkspaceError> {
        let base_map = self.flatten_tree_cached(base_tree)?;
        let prev_cache = cache_branch
            .and_then(|b| {
                lock_unpoison(&self.stat_cache).remove(&(b.to_string(), directory.to_path_buf()))
            })
            .unwrap_or_default();
        let mut next_cache = cache_branch.map(|_| HashMap::with_capacity(scanned.len()));
        let mut mutations = Vec::new();
        let ctx = ScanMutationCtx {
            store: &self.store,
            directory,
            scan_fence,
        };
        for (item, meta_opt) in scanned {
            let rel = item.path.as_bytes();
            let mut updated_entry = None;
            if let Some(mutation) = ctx.mutation_for_item(
                rel,
                item,
                meta_opt.as_ref(),
                base_map.get(rel),
                prev_cache.get(rel),
                &mut updated_entry,
            )? {
                mutations.push(mutation);
            }
            if let (Some(cache), Some(entry)) = (&mut next_cache, updated_entry) {
                cache.insert(rel.to_vec(), entry);
            }
        }
        append_removed_mutations(&base_map, scanned, &mut mutations);
        if let (Some(b), Some(cache)) = (cache_branch, next_cache) {
            lock_unpoison(&self.stat_cache).insert((b.to_string(), directory.to_path_buf()), cache);
        }
        Ok(mutations)
    }

    fn merge_main_report(
        &self,
        head: &LedgerSnapshot,
        clear_copies_branch: Option<&str>,
    ) -> Result<Option<(LedgerSnapshot, crate::merkle_merge::MergeReport)>, WorkspaceError> {
        let Some(main_snap) = self.main_snapshot()? else {
            return Ok(None);
        };
        if self.is_ancestor(&main_snap.id, &head.id)? {
            if let Some(branch) = clear_copies_branch {
                self.clear_meta(".main-copies", branch);
            }
            return Ok(None);
        }
        match merge_snapshots(&self.store, &main_snap.id, &head.id, None) {
            Ok((_base, report)) => Ok(Some((main_snap, report))),
            Err(MergeBaseError::NoCommonAncestor { .. }) => Ok(None),
            Err(err) => Err(unavail(err.to_string())),
        }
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
        let head = self.require_branch_snapshot(&branch)?;
        let Some((main_snap, report)) = self.merge_main_report(&head, Some(&branch))? else {
            return Ok(BaseMerge::Current);
        };
        ready().map_err(|why| refused(MERGE_WAITS, why))?;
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
                self.clear_meta(".main-copies", &branch);
            } else {
                let copied = self.materialize_main_copies(
                    &directory,
                    &main_snap.tree,
                    &conflict_paths,
                    "copy main",
                )?;
                self.record_main_copies(&branch, &main_snap.id, &copied)?;
            }
            return Ok(BaseMerge::Conflicted {
                files: shown_paths(&conflict_paths),
                marked,
            });
        }
        self.invalidate_stat_cache(&branch, Some(&directory));
        let changed_files =
            apply_two_tree_update(&self.store, &directory, &head.tree, &report.tree)?;
        let now_ms = commit_now_ms();
        let built = self.build_clean_merge_v2(&branch, &head, &main_snap, &report.tree, now_ms)?;
        if let Err(err) = self.commit_snapshot_cas(
            &branch,
            &head.id,
            (
                &built.snapshot_id,
                &built.commit.tree,
                &built.commit.parents,
                built.git_oid,
            ),
            now_ms,
            "d6:merge_base",
        ) {
            return Err(self.follow_moved_branch(&branch, &directory, &report.tree, &err));
        }
        self.clear_meta(".main-copies", &branch);
        Ok(BaseMerge::Merged {
            commit: commit_id_of(built.git_oid)?,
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
        ready().map_err(|why| refused(SET_ASIDE_WAITS, why))?;
        self.refuse_stale(branch)?;
        let mut head = self.require_branch_snapshot(branch)?;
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
        let now_ms = commit_now_ms();
        let commit = CommitV2 {
            tree: start_snap.tree.clone(),
            parents: vec![head.id.clone()],
            at_ms: now_ms,
            actor: system_actor(),
            intent: work_intent(
                WorkChange::Revert,
                WorkBoundary::Checkpoint,
                sanitize_commit_v2_message(message, "spawn: set aside"),
            ),
            git_compat_body: None,
        };
        let snap_id = self
            .store
            .cas()
            .put_commit_v2_with_barrier(&commit, spawn_cas::WriteBarrier::DeferredToSyncStore)
            .ws()?;
        let commit_oid = self
            .store
            .project_commit_object_oid(&CommitObject::V2(commit.clone()), &[head.git_oid])
            .ws()?;
        if let Err(err) = self.commit_snapshot_cas(
            branch,
            &head.id,
            (&snap_id, &commit.tree, &commit.parents, commit_oid),
            now_ms,
            "d6:set_aside",
        ) {
            return Err(if mounted {
                self.follow_moved_branch(branch, &directory, &start_snap.tree, &err)
            } else {
                err
            });
        }
        self.clear_meta(".merge", branch);
        Ok(SetAside::Created {
            commit: commit_id_of(commit_oid)?,
            kept: commit_id_of(head.git_oid)?,
            files,
        })
    }

    fn mounted_work_tree_tracking(
        &self,
        directory: &Path,
        head_tree: &Digest,
        tracked: &[&Digest],
    ) -> Result<(Digest, Vec<(TreePath, u64)>), WorkspaceError> {
        let main_tree = self.main_snapshot()?.map(|m| m.tree);
        self.scan_tree_simple(
            directory,
            Some(head_tree),
            main_tree.as_ref(),
            head_tree,
            tracked,
            true,
        )
    }

    fn scan_and_keep_mounted_for_set_aside(
        &self,
        branch: &str,
        directory: &Path,
        mut head: LedgerSnapshot,
        start_tree: &Digest,
    ) -> Result<LedgerSnapshot, WorkspaceError> {
        let (work_tree, oversized) = self.mounted_work_tree_tracking(directory, &head.tree, &[])?;
        if work_tree != head.tree {
            let envelope = PublishEnvelope::DefaultV2 {
                actor: agent_actor(),
                message: sanitize_commit_v2_message(
                    &set_aside_kept_message(branch),
                    "spawn: set aside kept",
                ),
            };
            let published = self.publish_branch_envelope(
                &PublishRef {
                    name: branch,
                    kind: D6RefKind::Branch,
                    expected: Some(&head.id),
                    tree: &work_tree,
                    parents: std::slice::from_ref(&head.id),
                    at_ms: commit_now_ms(),
                    reason: "d6:set_aside_kept",
                },
                &envelope,
                false,
            )?;
            head = self
                .ledger
                .get_snapshot(&published.snapshot)
                .ws()?
                .ok_or_else(|| unavail("kept snapshot vanished"))?;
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
            if Digest::parse(spec).is_err() && GitOid::parse_hex(spec).is_err() {
                return Err(refused(
                    "NoSuchFrom",
                    format!("invalid set_aside start {spec:?}"),
                ));
            }
            let resolved = self
                .lookup_by_oid_or_digest(spec)?
                .ok_or_else(|| refused("NoSuchFrom", format!("unknown snapshot/commit {spec}")))?;
            if !self.project_authorizes(&resolved)? {
                return Err(refused(
                    "NoSuchFrom",
                    format!(
                        "set_aside start {spec} is not reachable from {}",
                        self.project
                    ),
                ));
            }
            self.require_snapshot_object(&resolved, spec)?;
            resolved
        } else {
            let main_snap = self
                .main_snapshot()?
                .ok_or_else(|| unavail("project main snapshot missing"))?;
            let base_id = find_single_merge_base(&self.store, &main_snap.id, &head.id)
                .map_err(|e| unavail(e.to_string()))?;
            self.ledger
                .get_snapshot(&base_id)
                .ws()?
                .ok_or_else(|| unavail(format!("missing merge-base snapshot {base_id}")))?
        };
        if !self.is_ancestor(&resolved.id, &head.id)? {
            return Err(refused(
                "NotAncestor",
                format!(
                    "{} is not a commit of branch {branch} (head {})",
                    resolved.git_oid, head.git_oid
                ),
            ));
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
            .ws()?
            .ok_or_else(|| unavail(format!("missing kept snapshot {kept_id}")))?;
        if kept_snap.tree == *start_tree {
            return Ok(None);
        }
        let raw_commit = self.store.cas().get_commit_object(&head.id).ws()?;
        if commit_object_message_lossy(&raw_commit).trim()
            != sanitize_commit_v2_message(message, "spawn: set aside").trim()
        {
            return Ok(None);
        }
        Ok(Some(SetAside::Created {
            commit: commit_id_of(head.git_oid)?,
            kept: commit_id_of(kept_snap.git_oid)?,
            files: self.diff_tree_paths(&kept_snap.tree, start_tree)?,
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
        let start_flat = self.store.flatten_tree(start_tree).ws()?;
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
            rename_within(directory, path, &TreePath::from_bytes(aside)).map_err(|err| {
                unavail(format!(
                    "make way for files of {} in {branch}: {err}",
                    kept.git_oid
                ))
            })?;
        }
        self.record_oversized(branch, directory, &stay);
        Ok(())
    }

    fn commit_snapshot_cas(
        &self,
        branch: &str,
        expected_old: &Digest,
        target: CasSnapTarget<'_>,
        at_ms: i64,
        reason: &str,
    ) -> Result<u64, WorkspaceError> {
        let (snap_id, tree, parents, git_oid) = target;
        self.store.cas().sync_store().ws()?;
        let canonical = self
            .ledger
            .record_snapshot(snap_id, &git_oid, tree, parents, &self.project, at_ms)
            .ws()?;
        let mut synced = true;
        let journal_lock = self.store.lock_refs_journal().ws()?;
        self.cas_branch_ref_locked(
            &BranchRefUpdate {
                ref_name: branch,
                expected: Some(expected_old),
                journal_old: Some(expected_old),
                new_snapshot: &canonical,
                git_oid,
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
            let now = opt.ok_or_else(|| unavail(format!("branch {branch} disappeared")))?;
            apply_two_tree_update(&self.store, directory, merged_tree, &now.tree)?;
            Ok(now.git_oid)
        });
        match followed {
            Ok(now_oid) => unavail(format!(
                "{lost} (branch moved under the merge; workspace follows head {now_oid})"
            )),
            Err(err) => {
                let marked = self.mark_stale(branch);
                unavail(format!(
                    "{lost} (branch moved and workspace cannot follow head: {err}; marked stale{})",
                    marked.err().map_or(String::new(), |e| format!(", {e}"))
                ))
            }
        }
    }

    fn is_ancestor(&self, ancestor: &Digest, desc: &Digest) -> Result<bool, WorkspaceError> {
        if ancestor == desc
            || self
                .ledger
                .snapshot_reaches(std::slice::from_ref(desc), ancestor)
                .ws()?
        {
            return Ok(true);
        }
        self.is_ancestor_cas_fallback(ancestor, desc)
    }

    fn is_ancestor_cas_fallback(
        &self,
        ancestor: &Digest,
        desc: &Digest,
    ) -> Result<bool, WorkspaceError> {
        let mut seen = HashSet::from([desc.clone()]);
        let mut frontier = vec![desc.clone()];
        let mut ledger_rows: HashMap<Digest, LedgerSnapshot> = HashMap::new();
        let mut prefetched = false;
        for depth in 0_u32.. {
            if frontier.is_empty() {
                break;
            }
            let mut resolved = Vec::with_capacity(frontier.len());
            let mut cas_missing = Vec::new();
            for id in std::mem::take(&mut frontier) {
                match self.store.cas().get_commit_object(&id) {
                    Ok(c) => resolved.push((id, Ok(c.parents().to_vec()))),
                    Err(e) => {
                        if e.is_not_found() {
                            cas_missing.push(id.clone());
                        }
                        resolved.push((id, Err(e)));
                    }
                }
            }
            let missing_ids: Vec<Digest> = cas_missing
                .iter()
                .filter(|id| !ledger_rows.contains_key(*id))
                .cloned()
                .collect();
            let batch_err = (!missing_ids.is_empty())
                .then(|| self.ledger.snapshots_by_ids(&missing_ids))
                .and_then(|res| match res {
                    Ok(fetched) => {
                        ledger_rows.extend(fetched);
                        None
                    }
                    Err(err) => Some(map_store_err(err)),
                });
            if depth >= 2 && !prefetched && !cas_missing.is_empty() {
                prefetched = true;
                if let Ok(closure) = self.ledger.reachable_snapshot_rows(&cas_missing) {
                    for (id, row) in closure {
                        ledger_rows.entry(id).or_insert(row);
                    }
                }
            }
            for (id, cas_res) in resolved {
                if id == *ancestor {
                    return Ok(true);
                }
                let parents = match cas_res {
                    Ok(p) => p,
                    Err(e) if e.is_not_found() => match ledger_rows.get(&id) {
                        Some(row) => row.parents.clone(),
                        None if missing_ids.contains(&id) => {
                            return Err(batch_err
                                .clone()
                                .unwrap_or_else(|| unavail(e.to_string())));
                        }
                        None => return Err(unavail(e.to_string())),
                    },
                    Err(e) => return Err(unavail(e.to_string())),
                };
                for p in parents {
                    if p == *ancestor {
                        return Ok(true);
                    }
                    if seen.insert(p.clone()) {
                        frontier.push(p);
                    }
                }
            }
        }
        Ok(false)
    }

    fn diff_tree_paths(&self, a: &Digest, b: &Digest) -> Result<Vec<String>, WorkspaceError> {
        Ok(self
            .store
            .changed_paths(a, b)
            .ws()?
            .iter()
            .map(TreePath::shown)
            .collect())
    }

    // ---- Stale tracking ----

    fn mark_stale(&self, branch: &str) -> Result<(), WorkspaceError> {
        let path = self.meta_path(".stale", branch);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).io("create", parent)?;
        }
        fs::write(&path, b"").io("write", &path)
    }

    fn is_stale(&self, branch: &str) -> bool {
        self.meta_path(".stale", branch).exists()
    }

    fn refuse_stale(&self, branch: &str) -> Result<(), WorkspaceError> {
        if self.is_stale(branch) {
            Err(stale_refusal(branch, None))
        } else {
            Ok(())
        }
    }

    fn keep_stale_locked(&self, branch: &str, directory: &Path) -> Result<(), WorkspaceError> {
        if !self.is_stale(branch) || fs::symlink_metadata(directory).is_err() {
            return Ok(());
        }
        self.keep_stale(branch, directory).map(|_| ())
    }

    fn keep_stale(&self, branch: &str, directory: &Path) -> Result<String, WorkspaceError> {
        let head = self.require_branch_snapshot(branch)?;
        let main_tree = self.main_snapshot()?.map(|m| m.tree);
        let (stale_tree, oversized) = self.scan_tree_simple(
            directory,
            Some(&head.tree),
            main_tree.as_ref(),
            &head.tree,
            &[],
            false,
        )?;
        self.record_oversized(branch, directory, &oversized);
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
        let actor = agent_actor();
        let intent = work_intent(
            WorkChange::Edit,
            WorkBoundary::Checkpoint,
            sanitize_commit_v2_message(
                &format!("spawn: stale workspace of {branch}, kept off the branch"),
                "spawn: keep stale workspace",
            ),
        );
        let published = self.publish_v2_ref(
            &PublishRef {
                name: &stale_ref_name,
                kind: D6RefKind::Wip,
                expected: prev.as_ref().map(|p| &p.id),
                tree: &stale_tree,
                parents: &parents,
                at_ms: commit_now_ms(),
                reason: "d6:keep_stale",
            },
            &actor,
            &intent,
        )?;
        Ok(published.git_oid.to_hex())
    }

    // ---- Pending merge, fast-forward marker & main copies ----

    fn pending_merge(&self, branch: &str) -> Option<D6PendingMerge> {
        let bytes = fs::read(self.meta_path(".merge", branch)).ok()?;
        let mut fields = nul_fields(&bytes);
        if fields.next()? != PENDING_TAG.as_bytes() {
            return None;
        }
        let main = parse_nul_digest(fields.next()?)?;
        let written_over = parse_nul_digest(fields.next()?)?;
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
        write_nul_paths(
            &self.meta_path(".merge", branch),
            format!("{PENDING_TAG}\0{main}\0{head}\0"),
            files.iter(),
        )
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
            self.clear_meta(".merge", branch);
        }
    }

    fn fast_forward_path(&self, branch: &str) -> Option<PathBuf> {
        (is_plain_name(branch) && !branch.starts_with('-'))
            .then(|| self.meta_path(".fast-forward", branch))
    }

    fn fast_forward_marker(&self, branch: &str) -> Result<Option<FastForward>, WorkspaceError> {
        let path = self
            .fast_forward_path(branch)
            .ok_or_else(|| unavail(format!("invalid branch name {branch}")))?;
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(io_err("read", &path, &err)),
        };
        let corrupt = || unavail(format!("{} is corrupt", path.display()));
        let mut fields = nul_fields(&bytes);
        if fields.next() != Some(FAST_FORWARD_TAG.as_bytes()) {
            return Err(corrupt());
        }
        let digest = |f: Option<&[u8]>| f.and_then(parse_nul_digest).ok_or_else(corrupt);
        let run = |f: Option<&[u8]>| {
            f.and_then(|b| std::str::from_utf8(b).ok())
                .filter(|r| is_run_id(r))
                .map(str::to_string)
                .ok_or_else(corrupt)
        };
        let mut marker = FastForward {
            from_head: digest(fields.next())?,
            from_tree: digest(fields.next())?,
            target_head: digest(fields.next())?,
            target_tree: digest(fields.next())?,
            run_id: run(fields.next().and_then(|f| f.strip_prefix(b"run:")))?,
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

    fn write_fast_forward(&self, branch: &str, marker: &FastForward) -> Result<(), WorkspaceError> {
        let path = self
            .fast_forward_path(branch)
            .ok_or_else(|| unavail(format!("invalid branch name {branch}")))?;
        let mut payload = format!(
            "{FAST_FORWARD_TAG}\0{}\0{}\0{}\0{}\0run:{}\0",
            marker.from_head,
            marker.from_tree,
            marker.target_head,
            marker.target_tree,
            marker.run_id
        );
        for tree in &marker.prior_trees {
            let _ = write!(payload, "tree:{tree}\0");
        }
        for run in &marker.prior_run_ids {
            let _ = write!(payload, "prior-run:{run}\0");
        }
        atomic_write_bytes(&path, payload.as_bytes(), true)
    }

    fn clear_fast_forward(&self, branch: &str) {
        if let Some(path) = self.fast_forward_path(branch) {
            let _ = fs::remove_file(path);
        }
    }

    fn sweep_fast_forward_temps(
        &self,
        directory: &Path,
        marker: &FastForward,
    ) -> Result<(), WorkspaceError> {
        let trees = marker
            .trees()
            .map(|t| self.store.flatten_tree(t).ws())
            .collect::<Result<Vec<_>, _>>()?;
        let Some((from, others)) = trees.split_first() else {
            return Ok(());
        };
        let mut parents = BTreeSet::new();
        for key in trees.iter().flat_map(BTreeMap::keys) {
            if others.iter().all(|t| t.get(key) == from.get(key)) {
                continue;
            }
            let path = TreePath::from_bytes(key.clone());
            if path.is_safe()
                && let Some(parent) = path.as_path().parent()
            {
                parents.insert(parent.to_path_buf());
            }
        }
        let prefixes: Vec<String> = marker
            .runs()
            .map(|r| format!("{WRITE_TEMP_PREFIX}{r}-"))
            .collect();
        for parent in parents {
            let Some(parent) = real_directory_within(directory, &parent) else {
                continue;
            };
            let Ok(entries) = fs::read_dir(&parent) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                if prefixes
                    .iter()
                    .any(|p| name.as_bytes().starts_with(p.as_bytes()))
                    && entry
                        .file_type()
                        .is_ok_and(|k| k.is_file() || k.is_symlink())
                {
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
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let flats: Vec<BTreeMap<Vec<u8>, TreeEntry>> = sources
            .iter()
            .map(|s| {
                let tree = self.snapshot_tree(s)?;
                self.store.flatten_tree(&tree).ws()
            })
            .collect::<Result<_, _>>()?;
        let refs: Vec<&BTreeMap<Vec<u8>, TreeEntry>> = flats.iter().collect();
        let lengths = self.shortest_markers_in_trees(&refs, paths, true)?;
        Ok(paths.iter().cloned().zip(lengths).collect())
    }

    fn shortest_markers_in_trees(
        &self,
        flats: &[&BTreeMap<Vec<u8>, TreeEntry>],
        paths: &[TreePath],
        strict_parse: bool,
    ) -> Result<Vec<usize>, WorkspaceError> {
        let mut shortest = vec![CONFLICT_MARKER_SIZE; paths.len()];
        let load_attrs = |flat: &BTreeMap<Vec<u8>, TreeEntry>,
                          key: &[u8]|
         -> Result<Option<GitAttributes>, WorkspaceError> {
            let Some(digest) = flat.get(key).and_then(TreeEntry::digest) else {
                return Ok(None);
            };
            let raw = self.store.cas().read_blob(&digest).ws()?;
            match GitAttributes::from_root_str(&String::from_utf8_lossy(&raw), &[]) {
                Ok(attrs) => Ok(Some(attrs)),
                Err(e) if strict_parse => Err(map_store_err(e)),
                Err(_) => Ok(None),
            }
        };
        for flat in flats {
            if let Some(attrs) = load_attrs(flat, b".gitattributes")? {
                for (slot, path) in shortest.iter_mut().zip(paths) {
                    *slot = (*slot).min(attrs.resolve_path(path.as_bytes()).conflict_marker_size);
                }
            }
            for (slot, path) in shortest.iter_mut().zip(paths) {
                let bytes = path.as_bytes();
                let mut offset = 0;
                while let Some(pos) = bytes[offset..].iter().position(|&b| b == b'/') {
                    let cut = offset + pos;
                    let attr_path = [&bytes[..cut], b"/.gitattributes"].concat();
                    if let Some(nested) = load_attrs(flat, &attr_path)? {
                        *slot = (*slot)
                            .min(nested.resolve_path(&bytes[cut + 1..]).conflict_marker_size);
                    }
                    offset = cut + 1;
                }
            }
        }
        Ok(shortest)
    }

    fn read_main_copies(&self, branch: &str) -> Option<(String, Vec<TreePath>)> {
        let bytes = fs::read(self.meta_path(".main-copies", branch)).ok()?;
        let mut fields = nul_fields(&bytes);
        if fields.next()? != COPIES_TAG.as_bytes() {
            return None;
        }
        let main = std::str::from_utf8(fields.next()?).ok()?.to_string();
        Digest::parse(&main).ok()?;
        Some((main, fields.map(TreePath::from_bytes).collect()))
    }

    fn materialize_main_copies<'a>(
        &self,
        directory: &Path,
        main_tree: &Digest,
        files: &'a [TreePath],
        verb: &str,
    ) -> Result<Vec<&'a TreePath>, WorkspaceError> {
        let flat = self.store.flatten_tree(main_tree).ws()?;
        let mut copied = Vec::new();
        for file in files {
            if let Some(entry) = flat.get(file.as_bytes())
                && matches!(entry.kind, TreeEntryKind::File | TreeEntryKind::Executable)
                && let Some(digest) = entry.digest()
            {
                let bytes = self.store.cas().read_blob(&digest).ws()?;
                let copy = [MAIN_COPIES.as_bytes(), b"/", file.as_bytes()].concat();
                replace_with(directory, &TreePath::from_bytes(copy), &bytes)
                    .map_err(|err| unavail(format!("{verb} {file}: {err}")))?;
                copied.push(file);
            }
        }
        Ok(copied)
    }

    fn record_main_copies(
        &self,
        branch: &str,
        main_id: &Digest,
        copied: &[&TreePath],
    ) -> Result<(), WorkspaceError> {
        write_nul_paths(
            &self.meta_path(".main-copies", branch),
            format!("{COPIES_TAG}\0{main_id}\0"),
            copied.iter().copied(),
        )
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
            self.clear_meta(".main-copies", branch);
        }
        if marked {
            return Ok(());
        }
        let flat = self
            .store
            .flatten_tree(&self.snapshot_tree(main_id)?)
            .ws()?;
        let copied: Vec<&TreePath> = conflicts
            .iter()
            .filter(|c| {
                flat.get(c.path.as_bytes()).is_some_and(|e| {
                    matches!(e.kind, TreeEntryKind::File | TreeEntryKind::Executable)
                })
            })
            .map(|c| &c.path)
            .collect();
        self.record_main_copies(branch, main_id, &copied)
    }

    fn restore_main_copies(&self, branch: &str, directory: &Path) -> Result<(), WorkspaceError> {
        let Some((main_str, files)) = self.read_main_copies(branch) else {
            return Ok(());
        };
        let Ok(main_id) = Digest::parse(&main_str) else {
            self.clear_meta(".main-copies", branch);
            return Ok(());
        };
        if let Ok(Some(head)) = self.branch_snapshot(branch)
            && matches!(self.is_ancestor(&main_id, &head.id), Ok(true))
        {
            self.clear_meta(".main-copies", branch);
            return Ok(());
        }
        let main_tree = self.snapshot_tree(&main_id)?;
        let _ = self.materialize_main_copies(directory, &main_tree, &files, "restore")?;
        Ok(())
    }

    // ---- Oversized tracking & notices ----

    fn read_oversized(&self, branch: &str) -> BTreeMap<TreePath, Oversized> {
        if !is_plain_name(branch) {
            return BTreeMap::new();
        }
        let Ok(bytes) = fs::read(oversized_file(&self.root, branch)) else {
            return BTreeMap::new();
        };
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > OVERSIZED_RECORD_LIMIT {
            return BTreeMap::new();
        }
        parse_oversized(&bytes)
    }

    fn write_oversized(&self, branch: &str, record: &BTreeMap<TreePath, Oversized>) {
        let path = oversized_file(&self.root, branch);
        if record.is_empty() {
            let _ = fs::remove_file(&path);
        } else {
            let _ = atomic_write_bytes(&path, &encode_oversized(record), false);
        }
    }

    fn record_oversized(&self, branch: &str, directory: &Path, oversized: &[(TreePath, u64)]) {
        let path = oversized_file(&self.root, branch);
        if oversized.is_empty() && fs::symlink_metadata(&path).is_err() {
            return;
        }
        let before = self.read_oversized(branch);
        let written = fs::metadata(&path).and_then(|meta| meta.modified()).ok();
        let record: BTreeMap<TreePath, Oversized> = oversized
            .iter()
            .map(|(p, size)| {
                let earlier = before.get(p);
                (
                    p.clone(),
                    Oversized {
                        size: *size,
                        told: earlier.is_some_and(|e| e.told),
                        digest: oversized_digest(directory, p, *size, earlier, written),
                    },
                )
            })
            .collect();
        if record != before {
            self.write_oversized(branch, &record);
        }
    }

    fn untold_oversized(&self, branch: &str) -> Vec<String> {
        self.read_oversized(branch)
            .iter()
            .filter(|(_, e)| !e.told)
            .map(|(path, e)| oversized_notice_message(path, e.size, self.max_file_bytes))
            .collect()
    }

    fn oversized_told(&self, branch: &str, notices: &[String]) {
        let Ok(_lock) = self.lock_branch(branch) else {
            return;
        };
        let mut record = self.read_oversized(branch);
        let mut changed = false;
        for (path, entry) in &mut record {
            if !entry.told
                && notices.contains(&oversized_notice_message(
                    path,
                    entry.size,
                    self.max_file_bytes,
                ))
            {
                entry.told = true;
                changed = true;
            }
        }
        if changed {
            self.write_oversized(branch, &record);
        }
    }

    // ---- L1 tmpfs & caches ----

    fn is_l1_dir(&self, directory: &Path) -> bool {
        self.l1_policy
            .as_ref()
            .is_some_and(|p| directory.starts_with(&p.tmpfs_root))
    }

    fn l1_branch_dir_if_matches(&self, branch: &str, directory: &Path) -> Option<PathBuf> {
        let policy = self.l1_policy.as_ref()?;
        let expected =
            is_plain_name(branch).then(|| canonical_root(&policy.tmpfs_root).join(branch))?;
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
        self.l1_policy
            .as_ref()
            .map(|p| canonical_root(&p.tmpfs_root).join(branch))
            .filter(|d| d.is_dir())
            .unwrap_or(disk_dir)
    }

    fn remove_workspace_tree(directory: &Path, label: &str) -> Result<(), WorkspaceError> {
        let rm = |p: &Path| match fs::remove_dir_all(p) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        };
        match rm(directory) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                crate::reflink::target_cache::remove_tree_forced(directory);
                rm(directory).io(label, directory)
            }
            Err(e) => Err(io_err(label, directory, &e)),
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
        let (disk_dir, l1_dir) = (
            self.root.join(branch),
            canonical_root(&policy.tmpfs_root).join(branch),
        );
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
                    let actual = measure_dir_bytes(Path::new(ws_id.path())).unwrap_or(est_bytes);
                    let now_ms = now_ms();
                    if let Some(entry) = lock_unpoison(&self.l1_state).active.get_mut(branch) {
                        entry.workspace_dir = PathBuf::from(ws_id.path());
                        entry.quota_bytes = quota_bytes;
                        entry.baseline_bytes = actual.max(est_bytes);
                        entry.used_bytes = actual;
                        entry.dirty_bytes = actual.saturating_sub(entry.baseline_bytes);
                        entry.last_flush_ms = now_ms;
                    }
                    return Ok(ws_id);
                }
                Err(err @ WorkspaceError::Refused { .. }) => {
                    self.release_l1_branch(branch);
                    return Err(err);
                }
                Err(_) => self.release_l1_branch(branch),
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
        let (budget_bytes, quota_bytes) = (policy.budget_bytes(), policy.workspace_quota_bytes());
        if budget_bytes == 0 || quota_bytes == 0 {
            self.release_l1_branch(branch);
            return Ok(None);
        }
        let estimated = self.estimate_tree_bytes(tree)?;
        let requested = estimated.max(1);
        let fits_host = probe_host_memory(&tmpfs_root).is_some_and(|(total, avail, fs_avail)| {
            let reserve = policy.host_reserve_bytes(total);
            avail >= reserve
                && avail.saturating_sub(requested) >= reserve
                && fs_avail.is_none_or(|f| f >= requested)
                && estimated <= quota_bytes
        });
        if !fits_host {
            self.release_l1_branch(branch);
            return Ok(None);
        }
        let mut guard = lock_unpoison(&self.l1_state);
        let prev = guard
            .active
            .get(branch)
            .map_or(0, |a| a.used_bytes.max(a.baseline_bytes));
        let other_used = guard.total_reserved_bytes().saturating_sub(prev);
        if other_used.saturating_add(estimated) > budget_bytes {
            guard.active.remove(branch);
            return Ok(None);
        }
        guard.active.insert(
            branch.to_string(),
            L1WorkspaceAccounting {
                branch: branch.to_string(),
                workspace_dir: tmpfs_root.join(branch),
                quota_bytes,
                baseline_bytes: estimated,
                used_bytes: estimated,
                dirty_bytes: 0,
                last_flush_ms: now_ms(),
                flush_count: 0,
            },
        );
        Ok(Some((tmpfs_root, estimated, quota_bytes)))
    }

    fn release_l1_branch(&self, branch: &str) {
        lock_unpoison(&self.l1_state).active.remove(branch);
    }

    fn update_l1_usage_from_scan(&self, branch: &str, directory: &Path, measured_bytes: u64) {
        if self.is_l1_dir(directory)
            && let Some(entry) = lock_unpoison(&self.l1_state).active.get_mut(branch)
        {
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
        if let Err(err) = clone_layer_to_writable(l1_dir, &disk_staged)
            .and_then(|()| Self::replace_workspace_in(&self.root, branch, &disk_staged, &disk_dir))
        {
            let _ = fs::remove_dir_all(&disk_staged);
            return Err(err);
        }
        Self::remove_workspace_tree(l1_dir, "reclaim l1")?;
        self.invalidate_stat_cache(branch, Some(l1_dir));
        self.release_l1_branch(branch);
        WorkspaceId::new(format!("{branch}:{}", disk_dir.display()))
            .map_err(|e| unavail(e.to_string()))
    }

    fn estimate_tree_bytes(&self, tree: &Digest) -> Result<u64, WorkspaceError> {
        let map = self.flatten_tree_cached(tree)?;
        Ok(map.values().fold(0_u64, |acc, e| {
            acc.saturating_add(match e.kind {
                TreeEntryKind::File | TreeEntryKind::Executable | TreeEntryKind::Symlink => e.size,
                TreeEntryKind::Dir | TreeEntryKind::Gitlink => 0,
            })
        }))
    }

    fn flatten_tree_cached(&self, tree: &Digest) -> Result<FlatTreeMap, WorkspaceError> {
        self.store.flatten_tree_arc(tree).ws()
    }

    fn is_verified_clean(&self, tree: &Digest, main_tree: Option<&Digest>) -> bool {
        let key = (tree.clone(), main_tree.cloned());
        lock_unpoison(&self.verified_clean)
            .iter()
            .any(|x| x == &key)
    }

    fn mark_verified_clean(&self, tree: &Digest, main_tree: Option<&Digest>) {
        let key = (tree.clone(), main_tree.cloned());
        let mut cache = lock_unpoison(&self.verified_clean);
        if !cache.contains(&key) {
            if cache.len() >= VERIFIED_CLEAN_CAP {
                cache.pop_front();
            }
            cache.push_back(key);
        }
    }

    fn invalidate_stat_cache(&self, branch: &str, directory: Option<&Path>) {
        let mut cache = lock_unpoison(&self.stat_cache);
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

impl ScanMutationCtx<'_> {
    fn same_blob(
        &self,
        prev: Option<&TreeEntry>,
        kind: TreeEntryKind,
        size: u64,
        digest: &Digest,
    ) -> bool {
        prev.is_some_and(|e| {
            e.kind == kind
                && e.size == size
                && e.id == digest.as_bytes()
                && self.store.cas().has_blob(digest)
        })
    }

    fn set_cache(
        &self,
        out_cache: &mut Option<CachedStatEntry>,
        meta: &fs::Metadata,
        kind: TreeEntryKind,
        size: u64,
        digest: &Digest,
    ) {
        *out_cache = Some(CachedStatEntry {
            dev: meta.dev(),
            ino: meta.ino(),
            size,
            kind,
            mtime: (meta.mtime(), meta.mtime_nsec()),
            ctime: (meta.ctime(), meta.ctime_nsec()),
            blob_id: digest.as_bytes(),
            fence: self.scan_fence,
        });
    }

    fn upsert(rel: &[u8], kind: TreeEntryKind, id: [u8; 32], size: u64) -> TreeMutation {
        TreeMutation::Upsert {
            path: split_path(rel),
            kind,
            id,
            size,
        }
    }

    fn mutation_for_item(
        &self,
        rel: &[u8],
        item: &ScannedEntry,
        meta_opt: Option<&fs::Metadata>,
        prev: Option<&TreeEntry>,
        cached: Option<&CachedStatEntry>,
        out_cache: &mut Option<CachedStatEntry>,
    ) -> Result<Option<TreeMutation>, WorkspaceError> {
        let disk_path = self.directory.join(item.path.as_path());
        match &item.kind {
            ScannedKind::File | ScannedKind::Executable => self.mutation_for_regular_file(
                &FileTarget {
                    rel,
                    disk_path: &disk_path,
                    want_kind: if item.kind == ScannedKind::Executable {
                        TreeEntryKind::Executable
                    } else {
                        TreeEntryKind::File
                    },
                },
                meta_opt,
                prev,
                cached,
                out_cache,
            ),
            ScannedKind::Symlink => {
                let target = fs::read_link(&disk_path).io("readlink", &disk_path)?;
                let bytes = target.as_os_str().as_bytes();
                let size = u64::try_from(bytes.len())
                    .map_err(|_| unavail("symlink target length overflow"))?;
                let digest = sha256_of(bytes);
                if self.same_blob(prev, TreeEntryKind::Symlink, size, &digest) {
                    return Ok(None);
                }
                let (stored, stored_size) = self.store.put_bytes_blob(bytes).ws()?;
                Ok(Some(Self::upsert(
                    rel,
                    TreeEntryKind::Symlink,
                    stored.as_bytes(),
                    stored_size,
                )))
            }
            ScannedKind::Gitlink { oid } => {
                let entry = TreeEntry::gitlink(b"x".to_vec(), oid).ws()?;
                if prev.is_some_and(|e| {
                    e.kind == TreeEntryKind::Gitlink && e.id == entry.id && e.size == entry.size
                }) {
                    return Ok(None);
                }
                Ok(Some(Self::upsert(
                    rel,
                    TreeEntryKind::Gitlink,
                    entry.id,
                    entry.size,
                )))
            }
        }
    }

    fn mutation_for_regular_file(
        &self,
        target: &FileTarget<'_>,
        meta_opt: Option<&fs::Metadata>,
        prev: Option<&TreeEntry>,
        cached: Option<&CachedStatEntry>,
        out_cache: &mut Option<CachedStatEntry>,
    ) -> Result<Option<TreeMutation>, WorkspaceError> {
        let want_kind = target.want_kind;
        if let (Some(meta), Some(hit), Some(prev_ent)) = (meta_opt, cached, prev) {
            let mtime = (meta.mtime(), meta.mtime_nsec());
            let ctime = (meta.ctime(), meta.ctime_nsec());
            if mtime.max(ctime) < hit.fence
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
        let mut file = open_regular_nofollow(target.disk_path).ws()?;
        let fmeta = file.metadata().io("stat", target.disk_path)?;
        let size = fmeta.len();
        if size <= u64::try_from(spawn_cas::CHUNK_MAX).unwrap_or(u64::MAX) {
            match self.mutation_for_small_file(target, &mut file, &fmeta, prev, out_cache)? {
                SmallFileOutcome::Resolved(res) => return Ok(res),
                SmallFileOutcome::SizeChanged => {}
            }
        } else if prev.is_some_and(|e| {
            e.kind == want_kind
                && e.size == size
                && e.digest().is_some_and(|d| self.store.cas().has_blob(&d))
        }) {
            let digest = sha256_reader(&mut file).io("hash", target.disk_path)?;
            if prev.is_some_and(|e| e.id == digest.as_bytes()) {
                self.set_cache(out_cache, &fmeta, want_kind, size, &digest);
                return Ok(None);
            }
        }
        drop(file);
        let (digest, stored_size) = self.store.put_file_blob(target.disk_path).ws()?;
        self.set_cache(out_cache, &fmeta, want_kind, stored_size, &digest);
        Ok(Some(Self::upsert(
            target.rel,
            want_kind,
            digest.as_bytes(),
            stored_size,
        )))
    }

    fn mutation_for_small_file(
        &self,
        target: &FileTarget<'_>,
        file: &mut fs::File,
        fmeta: &fs::Metadata,
        prev: Option<&TreeEntry>,
        out_cache: &mut Option<CachedStatEntry>,
    ) -> Result<SmallFileOutcome, WorkspaceError> {
        use std::io::Read as _;
        let want_kind = target.want_kind;
        let size = fmeta.len();
        let mut bytes = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
        file.by_ref()
            .take(size + 1)
            .read_to_end(&mut bytes)
            .io("read", target.disk_path)?;
        if u64::try_from(bytes.len()).ok() != Some(size) {
            return Ok(SmallFileOutcome::SizeChanged);
        }
        let hashed = spawn_cas::HashedBytes::sha256(&bytes);
        let digest = hashed.digest();
        if self.same_blob(prev, want_kind, size, digest) {
            self.set_cache(out_cache, fmeta, want_kind, size, digest);
            return Ok(SmallFileOutcome::Resolved(None));
        }
        let (stored, stored_size) = self.store.put_small_hashed_bytes_deferred(&hashed).ws()?;
        self.store
            .cache_blob_git_oid(&stored, spawn_cas::git_blob_oid_of_bytes(&bytes));
        self.set_cache(out_cache, fmeta, want_kind, stored_size, &stored);
        Ok(SmallFileOutcome::Resolved(Some(Self::upsert(
            target.rel,
            want_kind,
            stored.as_bytes(),
            stored_size,
        ))))
    }
}

fn io_err(verb: &str, path: &Path, err: &dyn std::fmt::Display) -> WorkspaceError {
    unavail(format!("{verb} {}: {err}", path.display()))
}

fn commit_id_of(oid: GitOid) -> Result<CommitId, WorkspaceError> {
    CommitId::new(oid.to_hex()).map_err(|e| unavail(e.to_string()))
}

fn parse_nul_digest(raw: &[u8]) -> Option<Digest> {
    Digest::parse(std::str::from_utf8(raw).ok()?).ok()
}

fn write_nul_paths<'a>(
    path: &Path,
    header: String,
    files: impl Iterator<Item = &'a TreePath>,
) -> Result<(), WorkspaceError> {
    let mut payload = header.into_bytes();
    for f in files {
        payload.extend_from_slice(f.as_bytes());
        payload.push(0);
    }
    atomic_write_bytes(path, &payload, false)
}

fn join_rel_bytes(parent: &[u8], name: &OsStr) -> Vec<u8> {
    let mut out = Vec::with_capacity(parent.len() + 1 + name.len());
    out.extend_from_slice(parent);
    out.push(b'/');
    out.extend_from_slice(name.as_bytes());
    out
}

fn mkdir_755(path: &Path) -> Result<(), WorkspaceError> {
    fs::create_dir(path).io("mkdir", path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).io("chmod", path)
}

fn exceeds_threshold_pct(used: u64, quota: u64, threshold_pct: u8) -> bool {
    quota > 0
        && u128::from(used).saturating_mul(100)
            >= u128::from(quota).saturating_mul(u128::from(threshold_pct))
}

fn atomic_write_bytes(path: &Path, payload: &[u8], sync: bool) -> Result<(), WorkspaceError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).io("create", parent)?;
    }
    let tmp = path.with_extension(format!(
        "tmp.{}.{}",
        std::process::id(),
        D6_STAGE_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let written = if sync {
        fs::File::create(&tmp).and_then(|mut f| {
            io::Write::write_all(&mut f, payload)?;
            f.sync_all()
        })
    } else {
        fs::write(&tmp, payload)
    };
    if let Err(err) = written.and_then(|()| fs::rename(&tmp, path)) {
        let _ = fs::remove_file(&tmp);
        return Err(io_err("write", path, &err));
    }
    Ok(())
}

fn probe_host_memory(tmpfs_root: &Path) -> Option<(u64, u64, Option<u64>)> {
    let meminfo = fs::read_to_string("/proc/meminfo").ok()?;
    let parse_kb = |prefix: &str| {
        meminfo.lines().find_map(|l| {
            l.strip_prefix(prefix)?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
        })
    };
    Some((
        parse_kb("MemTotal:")?.saturating_mul(1024),
        parse_kb("MemAvailable:")?.saturating_mul(1024),
        probe_fs_available_bytes(tmpfs_root),
    ))
}

#[expect(clippy::useless_conversion)]
fn probe_fs_available_bytes(path: &Path) -> Option<u64> {
    let stat = rustix::fs::statvfs(path.ancestors().find(|a| a.exists())?).ok()?;
    Some(
        u64::try_from(stat.f_bavail)
            .ok()?
            .saturating_mul(u64::try_from(stat.f_frsize).ok()?),
    )
}

fn measure_dir_bytes(root: &Path) -> Result<u64, WorkspaceError> {
    let (mut total, mut stack) = (0_u64, vec![root.to_path_buf()]);
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(it) => it,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(io_err("read", &dir, &err)),
        };
        for entry_res in entries {
            let path = entry_res.io("read entry", &dir)?.path();
            let meta = fs::symlink_metadata(&path).io("stat", &path)?;
            if meta.file_type().is_dir() {
                stack.push(path);
            } else if meta.file_type().is_file() || meta.file_type().is_symlink() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    Ok(total)
}

fn map_store_err(err: D6StoreError) -> WorkspaceError {
    match err {
        D6StoreError::IgnoredLeak { path, rule } => refused(
            "TrackedSetLeak",
            format!("untracked ignored file {path:?} matched {rule:?}"),
        ),
        other => unavail(other.to_string()),
    }
}

fn sanitize_commit_v2_message(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .replace("\r\n", "\n")
        .replace('\r', "\n")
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

fn now_ms() -> i64 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(dur.as_millis()).unwrap_or(i64::MAX)
}

fn commit_now_ms() -> i64 {
    now_ms().div_euclid(1000).saturating_mul(1000)
}

fn agent_actor() -> CommitActor {
    CommitActor::Agent {
        id: "spawn".to_string(),
        execution_id: None,
        model_label: None,
        preset_id: None,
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
        .or_else(|| {
            obj.git_compat_body().map(|body| {
                body.windows(2)
                    .position(|w| w == b"\n\n")
                    .map_or_else(String::new, |pos| {
                        String::from_utf8_lossy(&body[pos + 2..]).into_owned()
                    })
            })
        })
        .unwrap_or_default()
}

fn scanned_has_ancestor(prefix_scanned: &[ScannedWithMeta], rel_path: &[u8]) -> bool {
    let mut offset = 0;
    while let Some(pos) = rel_path[offset..].iter().position(|&b| b == b'/') {
        let cut = offset + pos;
        if prefix_scanned
            .binary_search_by(|(e, _)| e.path.as_bytes().cmp(&rel_path[..cut]))
            .is_ok()
        {
            return true;
        }
        offset = cut + 1;
    }
    false
}

fn append_removed_mutations(
    base_map: &BTreeMap<Vec<u8>, TreeEntry>,
    scanned: &[ScannedWithMeta],
    mutations: &mut Vec<TreeMutation>,
) {
    let mut s_idx = 0_usize;
    for existing_path in base_map.keys() {
        let target = existing_path.as_slice();
        while scanned
            .get(s_idx)
            .is_some_and(|(e, _)| e.path.as_bytes() < target)
        {
            s_idx += 1;
        }
        let present = scanned
            .get(s_idx)
            .is_some_and(|(e, _)| e.path.as_bytes() == target);
        if !present && !scanned_has_ancestor(&scanned[..s_idx], target) {
            mutations.push(TreeMutation::Remove {
                path: split_path(target),
            });
        }
    }
}

fn shown_paths(paths: &[TreePath]) -> Vec<String> {
    paths.iter().map(TreePath::shown).collect()
}

fn stale_refusal(branch: &str, kept: Option<&str>) -> WorkspaceError {
    let kept = kept.map_or_else(String::new, |c| {
        format!(" Its state is kept off branch as {c}.")
    });
    refused(
        WORKSPACE_STALE,
        format!("workspace of {branch} could not follow moved branch.{kept} Re-mount to continue."),
    )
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
    mkdir_755(staged_dir)?;
    copy_layer_recursive(layer_dir, staged_dir)
}

fn copy_layer_recursive(src_dir: &Path, dst_dir: &Path) -> Result<(), WorkspaceError> {
    let mut entries: Vec<fs::DirEntry> = fs::read_dir(src_dir)
        .io("read", src_dir)?
        .collect::<io::Result<_>>()
        .io("read entry", src_dir)?;
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name();
        let (src, dst) = (src_dir.join(&name), dst_dir.join(&name));
        let meta = fs::symlink_metadata(&src).io("stat", &src)?;
        let ftype = meta.file_type();
        if ftype.is_dir() {
            mkdir_755(&dst)?;
            copy_layer_recursive(&src, &dst)?;
        } else if ftype.is_symlink() {
            let target = fs::read_link(&src).io("readlink", &src)?;
            std::os::unix::fs::symlink(&target, &dst).io("symlink", &dst)?;
        } else if ftype.is_file() {
            clone_or_copy(&src, &dst).map_err(|e| {
                unavail(format!("clone {} -> {}: {e}", src.display(), dst.display()))
            })?;
            fs::set_permissions(
                &dst,
                fs::Permissions::from_mode(meta.permissions().mode() & 0o777),
            )
            .io("chmod", &dst)?;
        }
    }
    Ok(())
}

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
    let diff_paths = store.diff_tree_entries(from_tree, to_tree).ws()?;
    for (path, _, _) in &diff_paths {
        if !path.is_safe() {
            return Err(unavail(format!("disallowed path {path} in tree update")));
        }
    }
    if diff_paths.is_empty() {
        return Ok(Vec::new());
    }
    let removed_set: HashSet<Vec<u8>> = diff_paths
        .iter()
        .filter(|(_, f, t)| f.is_some() && t.is_none())
        .map(|(p, _, _)| p.as_bytes().to_vec())
        .collect();

    for (path, f_opt, t_opt) in &diff_paths {
        let full = directory.join(path.as_path());
        let under_removed =
            t_opt.is_some() && verify_parent_chain_clear_for_write(directory, path, &removed_set)?;
        match f_opt {
            Some(expected) => {
                verify_disk_matches_entry(directory, path, &full, expected)?;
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
                if let Ok(meta) = fs::symlink_metadata(&full)
                    && (meta.file_type().is_symlink()
                        || !meta.is_dir()
                        || !dir_contains_only_removed(&full, path.as_bytes(), &removed_set))
                {
                    return Err(workspace_differs(format!(
                        "untracked entry already exists at {path}"
                    )));
                }
            }
        }
    }
    before_mutate()?;
    for (path, f_opt, t_opt) in &diff_paths {
        if let Some(removed) = f_opt
            && t_opt.is_none()
        {
            let full = directory.join(path.as_path());
            if removed.kind == TreeEntryKind::Gitlink {
                remove_empty_dir_nofollow(&full)?;
            } else {
                remove_existing_entry(&full).ws()?;
            }
            prune_empty_parents(directory, &full);
        }
    }
    for (path, _, t_opt) in &diff_paths {
        if let Some(target) = t_opt {
            write_entry_from_cas(
                store,
                directory,
                &directory.join(path.as_path()),
                path,
                target,
                run,
            )?;
        }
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
        let child_rel = join_rel_bytes(rel_prefix, &entry.file_name());
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            return false;
        };
        let kept = removed_set.contains(&child_rel)
            || (meta.is_dir()
                && !meta.file_type().is_symlink()
                && dir_contains_only_removed(&entry.path(), &child_rel, removed_set));
        if !kept {
            return false;
        }
    }
    true
}

fn workspace_differs(detail: String) -> WorkspaceError {
    refused("WorkspaceDiffers", detail)
}

fn verify_disk_matches_entry(
    directory: &Path,
    rel: &TreePath,
    full: &Path,
    expected: &TreeEntry,
) -> Result<(), WorkspaceError> {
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
            Err(err) => return Err(io_err("stat", &p, &err)),
        }
    }
    let meta = match fs::symlink_metadata(full) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(workspace_differs(format!("tracked path {rel} was deleted")));
        }
        Err(err) => return Err(io_err("stat", full, &err)),
    };
    match expected.kind {
        TreeEntryKind::Gitlink if meta.file_type().is_symlink() || !meta.is_dir() => Err(
            workspace_differs(format!("gitlink directory {rel} is no longer a directory")),
        ),
        TreeEntryKind::Symlink => {
            if !meta.file_type().is_symlink() {
                return Err(workspace_differs(format!(
                    "symlink {rel} was replaced on disk"
                )));
            }
            let target = fs::read_link(full).io("readlink", full)?;
            if sha256_of(target.as_os_str().as_bytes()).as_bytes() != expected.id {
                return Err(workspace_differs(format!(
                    "symlink {rel} has uncommitted edits"
                )));
            }
            Ok(())
        }
        TreeEntryKind::File | TreeEntryKind::Executable => {
            if !meta.file_type().is_file() || meta.len() != expected.size {
                return Err(workspace_differs(format!(
                    "file {rel} has uncommitted edits"
                )));
            }
            if (meta.permissions().mode() & 0o111 != 0)
                != (expected.kind == TreeEntryKind::Executable)
            {
                return Err(workspace_differs(format!(
                    "file {rel} mode changed in workspace"
                )));
            }
            let mut f = open_regular_nofollow(full).ws()?;
            if sha256_reader(&mut f).io("hash", full)?.as_bytes() != expected.id {
                return Err(workspace_differs(format!(
                    "file {rel} has uncommitted edits"
                )));
            }
            Ok(())
        }
        TreeEntryKind::Gitlink | TreeEntryKind::Dir => Ok(()),
    }
}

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
            Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {}
            Ok(_) if removed_set.contains(&cur) => return Ok(true),
            Ok(_) => {
                return Err(workspace_differs(format!(
                    "non-directory path at ancestor {} blocks writing {rel}",
                    String::from_utf8_lossy(&cur)
                )));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(io_err("stat", &p, &err)),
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
        fs::create_dir_all(parent).io("mkdir", parent)?;
    }
    match entry.kind {
        TreeEntryKind::Gitlink if is_real_directory(full) => {}
        TreeEntryKind::Gitlink => {
            remove_existing_entry(full).ws()?;
            fs::create_dir_all(full).map_err(|e| unavail(format!("mkdir {rel}: {e}")))?;
            fs::set_permissions(full, fs::Permissions::from_mode(0o755))
                .map_err(|e| unavail(format!("chmod {rel}: {e}")))?;
        }
        TreeEntryKind::Symlink => {
            let digest = entry
                .digest()
                .ok_or_else(|| unavail(format!("symlink {rel} missing digest")))?;
            let bytes = store.cas().read_blob(&digest).ws()?;
            let tmp = write_temp_path(full, run);
            std::os::unix::fs::symlink(OsStr::from_bytes(&bytes), &tmp)
                .map_err(|e| unavail(format!("symlink {rel}: {e}")))?;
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
                .ok_or_else(|| unavail(format!("file {rel} missing digest")))?;
            let tmp = write_temp_path(full, run);
            if let Err(err) = write_blob_file(store, &tmp, &digest, mode, rel) {
                let _ = fs::remove_file(&tmp);
                return Err(err);
            }
            rename_over(&tmp, full, rel)?;
        }
        TreeEntryKind::Dir => remove_existing_entry(full).ws()?,
    }
    Ok(())
}

fn write_temp_path(full: &Path, run: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    full.with_file_name(format!(
        "{WRITE_TEMP_PREFIX}{run}-{}",
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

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

fn is_run_id(run: &str) -> bool {
    !run.is_empty() && run.len() <= 64 && run.bytes().all(|b| b.is_ascii_alphanumeric())
}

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
        if !is_real_directory(&at) {
            return None;
        }
    }
    Some(at)
}

fn is_real_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
}

fn replaces_a_directory(entries: &[Option<&TreeEntry>]) -> bool {
    let backed = |e: &&TreeEntry| matches!(e.kind, TreeEntryKind::Gitlink | TreeEntryKind::Dir);
    entries.iter().flatten().any(backed) && entries.iter().flatten().any(|e| !backed(e))
}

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
        .map_err(|e| unavail(format!("create {rel}: {e}")))?;
    store.cas().stream_blob(digest, &mut out).ws()?;
    out.set_permissions(fs::Permissions::from_mode(mode))
        .map_err(|e| unavail(format!("chmod {rel}: {e}")))
}

fn rename_over(tmp: &Path, full: &Path, rel: &TreePath) -> Result<(), WorkspaceError> {
    let replaced = if is_real_directory(full) {
        remove_empty_dir_nofollow(full)
    } else {
        Ok(())
    }
    .and_then(|()| fs::rename(tmp, full).map_err(|e| unavail(format!("rename {rel}: {e}"))));
    if replaced.is_err() {
        let _ = fs::remove_file(tmp);
    }
    replaced
}

fn verify_gitlink_directory_empty(rel: &TreePath, full: &Path) -> Result<(), WorkspaceError> {
    match fs::read_dir(full) {
        Ok(mut entries) => match entries.next() {
            None => Ok(()),
            Some(_) => Err(workspace_differs(format!(
                "gitlink directory {rel} is non-empty"
            ))),
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(io_err("read", full, &err)),
    }
}

fn verify_raw_entries_tracked(
    full: &Path,
    rel: &[u8],
    targets: &[BTreeMap<Vec<u8>, TreeEntry>],
) -> Result<usize, WorkspaceError> {
    let mut held = 0;
    for entry in fs::read_dir(full).io("read", full)? {
        let entry = entry.io("read", full)?;
        held += 1;
        let child = join_rel_bytes(rel, &entry.file_name());
        let path = entry.path();
        let kind = fs::symlink_metadata(&path).io("read", full)?.file_type();
        let tracked_as = |want: &[TreeEntryKind]| {
            targets
                .iter()
                .any(|t| t.get(&child).is_some_and(|e| want.contains(&e.kind)))
        };
        let tracked = if kind.is_dir() {
            let gitlink = tracked_as(&[TreeEntryKind::Gitlink]);
            let below = targets.iter().any(|t| has_descendant(t, &child));
            if gitlink || below {
                if verify_raw_entries_tracked(&path, &child, targets)? == 0 {
                    gitlink
                } else {
                    below
                }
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
            return Err(unavail(format!(
                "{} holds {}, which no target of the fast-forward taken up again tracks: not \
                 taken for its write",
                full.display(),
                String::from_utf8_lossy(&child)
            )));
        }
    }
    Ok(held)
}

fn prune_written_parents(
    full: &Path,
    rel: &[u8],
    targets: &[BTreeMap<Vec<u8>, TreeEntry>],
) -> Result<(), WorkspaceError> {
    let entries = fs::read_dir(full)
        .and_then(Iterator::collect::<io::Result<Vec<_>>>)
        .io("read", full)?;
    for entry in entries {
        let is_dir = entry.file_type().io("read", full)?.is_dir();
        let child = join_rel_bytes(rel, &entry.file_name());
        if !is_dir || !targets.iter().any(|t| has_descendant(t, &child)) {
            continue;
        }
        let path = entry.path();
        prune_written_parents(&path, &child, targets)?;
        let gitlink = targets.iter().any(|t| {
            t.get(&child)
                .is_some_and(|e| e.kind == TreeEntryKind::Gitlink)
        });
        if !gitlink && fs::read_dir(&path).io("read", &path)?.next().is_none() {
            fs::remove_dir(&path).io("remove", &path)?;
        }
    }
    Ok(())
}

fn remove_empty_dir_nofollow(path: &Path) -> Result<(), WorkspaceError> {
    let removed = if is_real_directory(path) {
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    };
    match removed {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(io_err("remove", path, &err)),
    }
}

fn prune_empty_parents(root: &Path, file_path: &Path) {
    let mut cur = file_path.parent();
    while let Some(dir) = cur {
        if dir == root || fs::remove_dir(dir).is_err() {
            break;
        }
        cur = dir.parent();
    }
}

fn validate_spawn_ref(target: &str) -> Result<(), WorkspaceError> {
    let Some(suffix) = target.strip_prefix("refs/spawn/") else {
        return Err(unavail(format!(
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
        return Err(unavail(format!("invalid spawn target ref {target:?}")));
    }
    Ok(())
}

fn is_valid_git_ref_component(seg: &str) -> bool {
    if seg.is_empty()
        || seg == "@"
        || seg.starts_with(['.', '-'])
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

fn validate_pin_worker_head_args(branch: &str, target_refs: &[&str]) -> Result<(), WorkspaceError> {
    let worker_ref = worker_head_ref(branch);
    if branch.is_empty()
        || !is_plain_name(branch)
        || !is_valid_git_ref_component(branch)
        || validate_spawn_ref(&worker_ref).is_err()
    {
        return Err(unavail(format!("invalid branch name {branch:?}")));
    }
    target_refs.iter().try_for_each(|t| validate_spawn_ref(t))
}
