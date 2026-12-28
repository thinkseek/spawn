//! D6 GC Fence (`<cas_root>/.gc-fence`) and 2-round / 24h-grace persistent reachability GC.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::cas_gc_fence_verified::{
    SpawnCasGcFenceGcAction as GcAction, SpawnCasGcFenceObjectProtection as ObjectProtection,
    SpawnCasGcFenceStepDisposition as StepDisposition,
    SpawnCasGcFenceTrackingState as TrackingState,
    SpawnCasGcFenceUnreachStepInput as UnreachStepInput, spawn_cas_gc_fence_decide_gc_action,
    spawn_cas_gc_fence_step_unreach,
};
use crate::gc::{is_persistent_namespace, read_dir_or_empty, visit_access_dir};
use crate::store::{open_plain_file, remove_missing_ok, scan_sharded_files, sync_parent_dir};
use crate::{
    Algo, CHUNK_MAX, CasError, ChunkIndex, Digest, NS_BLOB, NS_TREE, Store, TreeEntryKind,
};

/// Typed extra GC roots advertised by durable ledger records.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtraGcRoots {
    /// Snapshot/commit digests (expanded through tree and first-parent chain).
    pub snapshots: Vec<Digest>,
    /// Root tree digests (expanded recursively).
    pub trees: Vec<Digest>,
    /// Standalone blob digests (expanded with chunk index + chunks).
    pub blobs: Vec<Digest>,
}

impl ExtraGcRoots {
    /// Total number of advertised roots across the three classes.
    pub fn total_len(&self) -> usize {
        self.snapshots.len() + self.trees.len() + self.blobs.len()
    }
}

pub(crate) const GC_FENCE_FILE: &str = ".gc-fence";
/// Persistent GC consecutive-unreachable round state under `tmp/`.
pub const GC_UNREACH_STATE_FILE: &str = ".gc-unreach-state.json";
/// Default minimum grace age before unreachable persistent objects are deleted (24 hours).
pub const DEFAULT_PERSISTENT_GC_GRACE: Duration = Duration::from_hours(24);

/// PostgreSQL cluster, database OID, and schema identity recorded in `.gc-fence`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcFenceBinding {
    /// Cluster `system_identifier` from `pg_control_system()`.
    pub db_system_id: String,
    /// Database `oid` from `pg_database`.
    pub db_oid: u32,
    /// PostgreSQL schema name holding `spawn_snapshots` / `spawn_refs`.
    pub schema_name: String,
}

impl GcFenceBinding {
    fn summary(&self) -> String {
        format!("{}:{}:{}", self.db_system_id, self.db_oid, self.schema_name)
    }

    fn validate(&self) -> Result<(), CasError> {
        if self.db_system_id.trim().is_empty() || self.schema_name.trim().is_empty() {
            return Err(CasError::BadFormat(
                "GC fence binding requires non-empty db_system_id and schema_name",
            ));
        }
        Ok(())
    }
}

/// Summary of one [`Store::gc_persistent`] pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PersistentGcReport {
    /// Number of root snapshots/extra roots passed in.
    pub roots: usize,
    /// Total reachable persistent object digests.
    pub reachable_objects: usize,
    /// Unreachable persistent object digests deleted in this pass.
    pub deleted_objects: Vec<Digest>,
    /// Unreachable chunk indices deleted in this pass.
    pub deleted_chunk_indices: Vec<Digest>,
    /// Unreachable persistent objects deferred.
    pub deferred_objects: usize,
    /// Unreachable chunk indices deferred.
    pub deferred_chunk_indices: usize,
    /// Bytes freed from deleted persistent objects and chunk indices.
    pub freed_bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct UnreachEntry {
    first_unreachable_ms: u64,
    #[serde(default)]
    first_unreachable_ns: u64,
    consecutive_rounds: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct UnreachState {
    objects: BTreeMap<Digest, UnreachEntry>,
    chunk_indices: BTreeMap<Digest, UnreachEntry>,
}

fn unix_ms_ns(time: SystemTime) -> (u64, u64) {
    let d = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    (
        u64::try_from(d.as_millis()).unwrap_or(u64::MAX),
        u64::try_from(d.as_nanos()).unwrap_or(u64::MAX),
    )
}

#[derive(Clone, Copy)]
struct UnreachClock {
    now: SystemTime,
    now_ms: u64,
    now_ns: u64,
    grace: Duration,
    grace_ms: u64,
}

fn ms_to_cairn(ms: u64) -> i64 {
    i64::try_from(ms).unwrap_or(-1)
}

impl UnreachClock {
    fn new(now: SystemTime, grace: Duration) -> Self {
        let (now_millis, now_nanos) = unix_ms_ns(now);
        Self {
            now,
            now_ms: now_millis,
            now_ns: now_nanos,
            grace,
            grace_ms: u64::try_from(grace.as_millis()).unwrap_or(u64::MAX),
        }
    }

    fn step(
        self,
        prev: Option<&UnreachEntry>,
        mtime: SystemTime,
        protection: ObjectProtection,
    ) -> (UnreachEntry, GcAction) {
        let (mtime_millis, mtime_nanos) = unix_ms_ns(mtime);
        let (tracking, prev_first_ms, prev_rounds, mtime_ns_advanced) = match prev {
            Some(p) => (
                TrackingState::Tracked,
                ms_to_cairn(p.first_unreachable_ms),
                i32::try_from(p.consecutive_rounds).unwrap_or(i32::MAX),
                p.first_unreachable_ns != 0 && mtime_nanos > p.first_unreachable_ns,
            ),
            None => (TrackingState::Untracked, 0, 0, false),
        };
        let step = spawn_cas_gc_fence_step_unreach(UnreachStepInput {
            tracking,
            prev_first_ms,
            prev_rounds,
            mtime_ms: ms_to_cairn(mtime_millis),
            mtime_ns_advanced,
            now_ms: ms_to_cairn(self.now_ms),
            grace_ms: ms_to_cairn(self.grace_ms),
        });
        let entry = match (step.disposition, prev) {
            (StepDisposition::Reset, _) | (_, None) => UnreachEntry {
                first_unreachable_ms: self.now_ms,
                first_unreachable_ns: self.now_ns,
                consecutive_rounds: u32::try_from(step.consecutive_rounds).unwrap_or(1),
            },
            (StepDisposition::ContinuedDeferred | StepDisposition::Eligible, Some(p)) => {
                UnreachEntry {
                    first_unreachable_ms: p.first_unreachable_ms,
                    first_unreachable_ns: p.first_unreachable_ns,
                    consecutive_rounds: u32::try_from(step.consecutive_rounds).unwrap_or(2),
                }
            }
        };
        let mtime_exact_grace_ok = self
            .now
            .duration_since(mtime)
            .is_ok_and(|age| age >= self.grace);
        let action =
            spawn_cas_gc_fence_decide_gc_action(protection, step.disposition, mtime_exact_grace_ok);
        (entry, action)
    }
}

fn write_atomic_0600(
    store: &Store,
    prefix: &str,
    target: &Path,
    bytes: &[u8],
) -> Result<(), CasError> {
    let staged = store.stage_temp_file(prefix, bytes, 0o600, true, false)?;
    if let Err(e) = fs::rename(&staged, target) {
        let _ = remove_missing_ok(&staged);
        return Err(e.into());
    }
    sync_parent_dir(target)
}

/// Persist `.gc-fence` at `<cas_root>/.gc-fence` idempotently.
pub fn bind_gc_fence(store: &Store, binding: &GcFenceBinding) -> Result<(), CasError> {
    store.bind_gc_fence(binding)
}

/// Verify `<cas_root>/.gc-fence` against `live_binding` and journal watermark.
pub fn verify_gc_fence(
    store: &Store,
    live_binding: &GcFenceBinding,
    pg_latest_ref_seq: u64,
    journal_latest_seq: u64,
) -> Result<(), CasError> {
    store.verify_gc_fence(live_binding, pg_latest_ref_seq, journal_latest_seq)
}

struct ReachableClosure {
    objects: BTreeSet<Digest>,
    chunk_indices: BTreeSet<Digest>,
}

fn collect_blob_root(
    store: &Store,
    blob: &Digest,
    visited_blobs: &mut BTreeSet<Digest>,
    closure: &mut ReachableClosure,
) -> Result<(), CasError> {
    if !visited_blobs.insert(blob.clone()) {
        return Ok(());
    }
    closure.objects.insert(blob.clone());
    let idx_path = store.chunk_index_path(blob);
    match fs::symlink_metadata(&idx_path) {
        Ok(meta) if !meta.is_file() => return Err(CasError::NotPlain(idx_path)),
        Ok(_) => {
            closure.chunk_indices.insert(blob.clone());
            closure.objects.extend(
                store
                    .read_chunk_index(blob)?
                    .chunks
                    .into_iter()
                    .map(|c| c.id),
            );
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

fn collect_reachable_typed(
    store: &Store,
    roots: &[Digest],
    extra: &ExtraGcRoots,
) -> Result<ReachableClosure, CasError> {
    let mut closure = ReachableClosure {
        objects: BTreeSet::new(),
        chunk_indices: BTreeSet::new(),
    };
    let (mut seen_snaps, mut seen_trees, mut seen_blobs) =
        (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    let mut snap_queue: VecDeque<Digest> = roots.iter().chain(&extra.snapshots).cloned().collect();
    let mut tree_queue: VecDeque<Digest> = extra.trees.iter().cloned().collect();

    while let Some(snap_digest) = snap_queue.pop_front() {
        if !seen_snaps.insert(snap_digest.clone()) {
            continue;
        }
        closure.objects.insert(snap_digest.clone());
        let commit = store.get_commit_object(&snap_digest)?;
        tree_queue.push_back(commit.tree().clone());
        for parent in commit.parents() {
            closure.objects.insert(parent.clone());
            if store.has(parent) {
                snap_queue.push_back(parent.clone());
            }
        }
    }
    while let Some(tree_digest) = tree_queue.pop_front() {
        if !seen_trees.insert(tree_digest.clone()) {
            continue;
        }
        closure.objects.insert(tree_digest.clone());
        for entry in store.read_tree(&tree_digest)?.entries {
            match entry.kind {
                TreeEntryKind::Dir => tree_queue.push_back(Digest::from_raw_sha256(entry.id)),
                TreeEntryKind::File | TreeEntryKind::Executable | TreeEntryKind::Symlink => {
                    collect_blob_root(
                        store,
                        &Digest::from_raw_sha256(entry.id),
                        &mut seen_blobs,
                        &mut closure,
                    )?;
                }
                TreeEntryKind::Gitlink => {}
            }
        }
    }
    for blob in &extra.blobs {
        collect_blob_root(store, blob, &mut seen_blobs, &mut closure)?;
    }
    Ok(closure)
}

fn load_unreach_state(path: &Path) -> Result<UnreachState, CasError> {
    let mut file = match open_plain_file(path) {
        Ok(f) => f,
        Err(e) if e.is_not_found() => return Ok(UnreachState::default()),
        Err(e) => return Err(e),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes).unwrap_or_default())
}

fn ephemeral_digests(store: &Store) -> Result<BTreeSet<Digest>, CasError> {
    let mut out = BTreeSet::new();
    for namespace in read_dir_or_empty(&store.root().join("access"))? {
        if !namespace.file_type()?.is_dir()
            || is_persistent_namespace(&namespace.file_name().to_string_lossy())
        {
            continue;
        }
        visit_access_dir(&namespace.path(), |digest, _, _| {
            out.insert(digest);
            Ok(())
        })?;
    }
    Ok(out)
}

impl Store {
    /// Path to `<cas_root>/.gc-fence`.
    pub fn gc_fence_path(&self) -> PathBuf {
        self.root().join(GC_FENCE_FILE)
    }

    /// Path to `<cas_root>/tmp/.gc-unreach-state.json`.
    pub fn gc_unreach_state_path(&self) -> PathBuf {
        self.tmp_dir().join(GC_UNREACH_STATE_FILE)
    }

    /// Read the stored `.gc-fence` binding if present.
    pub fn read_gc_fence(&self) -> Result<Option<GcFenceBinding>, CasError> {
        let bytes = match self.read_plain_bytes(&self.gc_fence_path()) {
            Ok(b) => b,
            Err(e) if e.is_not_found() => return Ok(None),
            Err(e) => return Err(e),
        };
        let binding: GcFenceBinding = serde_json::from_slice(&bytes)
            .map_err(|_| CasError::BadFormat("corrupt .gc-fence JSON"))?;
        binding.validate()?;
        Ok(Some(binding))
    }

    /// Bind `<cas_root>/.gc-fence` to `binding` idempotently.
    pub fn bind_gc_fence(&self, binding: &GcFenceBinding) -> Result<(), CasError> {
        binding.validate()?;
        let _lock = self.lock_gc()?;
        if let Some(existing) = self.read_gc_fence()? {
            return if &existing == binding {
                Ok(())
            } else {
                Err(CasError::GcFenceMismatch {
                    expected: existing.summary(),
                    actual: binding.summary(),
                })
            };
        }
        let bytes = serde_json::to_vec_pretty(binding)
            .map_err(|_| CasError::BadFormat("failed to serialize .gc-fence"))?;
        write_atomic_0600(self, "gc-fence", &self.gc_fence_path(), &bytes)
    }

    /// Verify `.gc-fence` matches `live_binding` and `pg_latest_ref_seq >= journal_latest_seq`.
    pub fn verify_gc_fence(
        &self,
        live_binding: &GcFenceBinding,
        pg_latest_ref_seq: u64,
        journal_latest_seq: u64,
    ) -> Result<(), CasError> {
        live_binding.validate()?;
        let stored = self
            .read_gc_fence()?
            .ok_or_else(|| CasError::GcFenceMissing(self.gc_fence_path()))?;
        if &stored != live_binding {
            return Err(CasError::GcFenceMismatch {
                expected: stored.summary(),
                actual: live_binding.summary(),
            });
        }
        if pg_latest_ref_seq < journal_latest_seq {
            return Err(CasError::GcFenceBehindJournal {
                pg_latest_ref_seq,
                journal_latest_seq,
            });
        }
        Ok(())
    }

    /// Run one persistent D6 reachability GC sweep with no extra roots.
    pub fn gc_persistent(
        &self,
        roots: &[Digest],
        live_binding: &GcFenceBinding,
        pg_latest_ref_seq: u64,
        grace: Duration,
    ) -> Result<PersistentGcReport, CasError> {
        self.gc_persistent_with_extra_roots(
            roots,
            &ExtraGcRoots::default(),
            live_binding,
            pg_latest_ref_seq,
            grace,
        )
    }

    /// Run one persistent GC sweep with typed extra roots.
    pub fn gc_persistent_with_extra_roots(
        &self,
        roots: &[Digest],
        extra: &ExtraGcRoots,
        live_binding: &GcFenceBinding,
        pg_latest_ref_seq: u64,
        grace: Duration,
    ) -> Result<PersistentGcReport, CasError> {
        let _lock = self.lock_gc()?;
        self.verify_gc_fence(live_binding, pg_latest_ref_seq, self.latest_seq()?)?;

        let (pinned, ephemeral) = (self.pinned()?, ephemeral_digests(self)?);
        let closure = collect_reachable_typed(self, roots, extra)?;
        let state_path = self.gc_unreach_state_path();
        let prev_state = load_unreach_state(&state_path)?;
        let mut next_state = UnreachState::default();
        let clock = UnreachClock::new(self.now(), grace);

        let mut report = PersistentGcReport {
            roots: roots.len() + extra.total_len(),
            reachable_objects: closure.objects.len(),
            ..PersistentGcReport::default()
        };

        let protected_by_retained_index = self.sweep_chunk_indices(
            &closure,
            (&pinned, &ephemeral),
            &prev_state,
            &mut next_state,
            clock,
            &mut report,
        )?;

        for digest in self.persistent_digests()? {
            let protection = if closure.objects.contains(&digest) {
                ObjectProtection::Reachable
            } else if pinned.contains(&digest) {
                ObjectProtection::Pinned
            } else if protected_by_retained_index.contains(&digest) {
                ObjectProtection::IndexProtected
            } else {
                ObjectProtection::Unprotected
            };
            if matches!(
                spawn_cas_gc_fence_decide_gc_action(protection, StepDisposition::Reset, false),
                GcAction::Keep
            ) {
                continue;
            }
            let obj_path = self.object_path(&digest);
            let obj_meta = match fs::symlink_metadata(&obj_path) {
                Ok(m) if m.is_file() => m,
                Ok(_) => return Err(CasError::NotPlain(obj_path)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    self.remove_persistent_access(&digest)?;
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            let (entry, action) = clock.step(
                prev_state.objects.get(&digest),
                obj_meta.modified()?,
                protection,
            );
            match action {
                GcAction::Delete => {
                    if !ephemeral.contains(&digest) {
                        let _repair_lock = self.lock_object_repair()?;
                        if remove_missing_ok(&obj_path)? {
                            report.freed_bytes += obj_meta.len();
                        }
                    }
                    self.remove_persistent_access(&digest)?;
                    report.deleted_objects.push(digest);
                }
                GcAction::Defer => {
                    next_state.objects.insert(digest, entry);
                    report.deferred_objects += 1;
                }
                GcAction::Keep => {}
            }
        }

        let encoded = serde_json::to_vec(&next_state)
            .map_err(|_| CasError::BadFormat("failed to serialize persistent GC state"))?;
        write_atomic_0600(self, "gc-state", &state_path, &encoded)?;
        Ok(report)
    }

    fn sweep_chunk_indices(
        &self,
        closure: &ReachableClosure,
        (pinned, ephemeral): (&BTreeSet<Digest>, &BTreeSet<Digest>),
        prev_state: &UnreachState,
        next_state: &mut UnreachState,
        clock: UnreachClock,
        report: &mut PersistentGcReport,
    ) -> Result<BTreeSet<Digest>, CasError> {
        let mut protected_by_retained_index = BTreeSet::new();
        for idx in scan_sharded_files(&self.root().join("chunk-index"), Algo::Sha256, true)? {
            if closure.chunk_indices.contains(&idx.digest) {
                continue;
            }
            let decoded = ChunkIndex::decode(&Self::read_plain_bytes_bounded(
                &idx.path,
                CHUNK_MAX as u64,
            )?)?;
            let ephemeral_hit = ephemeral.contains(&idx.digest)
                || decoded
                    .chunks
                    .iter()
                    .any(|chunk| ephemeral.contains(&chunk.id));
            let chunks = decoded.chunks.into_iter().map(|c| c.id);
            let protection = if pinned.contains(&idx.digest) || ephemeral_hit {
                ObjectProtection::Pinned
            } else {
                ObjectProtection::Unprotected
            };
            if matches!(
                spawn_cas_gc_fence_decide_gc_action(protection, StepDisposition::Reset, false),
                GcAction::Keep
            ) {
                protected_by_retained_index.extend(chunks);
                continue;
            }
            let (entry, action) = clock.step(
                prev_state.chunk_indices.get(&idx.digest),
                idx.meta.modified()?,
                protection,
            );
            match action {
                GcAction::Delete => {
                    if remove_missing_ok(&idx.path)? {
                        report.freed_bytes += idx.meta.len();
                        report.deleted_chunk_indices.push(idx.digest);
                    }
                }
                GcAction::Defer => {
                    protected_by_retained_index.extend(chunks);
                    next_state.chunk_indices.insert(idx.digest, entry);
                    report.deferred_chunk_indices += 1;
                }
                GcAction::Keep => protected_by_retained_index.extend(chunks),
            }
        }
        Ok(protected_by_retained_index)
    }

    fn remove_persistent_access(&self, digest: &Digest) -> Result<(), CasError> {
        for ns in [NS_TREE, NS_BLOB] {
            remove_missing_ok(&self.access_path(ns, digest))?;
        }
        Ok(())
    }
}
