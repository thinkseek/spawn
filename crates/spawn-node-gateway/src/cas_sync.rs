//! Cross-host D6 CAS incremental sync, batch get/put, and durable checkpoint endpoints.

use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use spawn_cas::{
    Algo, ChunkIndex, CommitObject, CommitV2, Digest, GitOid, GitOidCache, JournalEntry,
    MAX_VERIFIED_CHUNKED_FILE_BYTES, NS_BLOB, NS_TREE, OnDamage, Snapshot, Store, Tree,
    TreeEntryKind, WriteBarrier, project_snapshot_oid, sha256_of,
};
use spawn_node_proto::cas_batch::{
    BatchGetEncoder, CAS_BATCH_MAX_PAYLOAD_BYTES, CasBatchGetRequest, CasBatchPutEntry,
    CasBatchPutResponse, decode_batch_put,
};
use spawn_node_proto::cas_sync::{
    CAS_GLOBAL_MAX_STAGED_BYTES, CAS_JOB_MAX_STAGED_BYTES, CAS_MAX_OBJECT_BYTES,
    CAS_STAGING_TTL_MS, CasHaveRequest, CasHaveResponse, CasObjectKind, CasObjectPutResponse,
    CasObjectQuery, CheckpointReason, CheckpointRequest, CheckpointResponse,
};
use spawn_node_proto::{Checked, Refusal, VERSION, json};

use crate::gateway::{Answer, BAD, Flow, Gateway, Rid};
use crate::http::Response;
use crate::lock;

/// Configurable staging byte caps and idle TTL for [`StagingBudget`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StagingLimits {
    /// Maximum cumulative reserved bytes for one job/lease epoch.
    pub per_job_max: u64,
    /// Maximum cumulative reserved bytes across all jobs.
    pub global_max: u64,
    /// Idle milliseconds after which a job entry is evicted.
    pub ttl_ms: u64,
}

impl Default for StagingLimits {
    fn default() -> Self {
        Self {
            per_job_max: CAS_JOB_MAX_STAGED_BYTES,
            global_max: CAS_GLOBAL_MAX_STAGED_BYTES,
            ttl_ms: CAS_STAGING_TTL_MS,
        }
    }
}

impl StagingLimits {
    /// Builds explicit staging limits.
    pub fn with_limits(per_job_max: u64, global_max: u64, ttl_ms: u64) -> Self {
        Self {
            per_job_max,
            global_max,
            ttl_ms,
        }
    }
}

#[derive(Debug, Clone)]
struct JobStaging {
    node_id: String,
    lease_epoch: u64,
    generation: u64,
    bytes: u64,
    last_touch_ms: u64,
    pending: HashMap<u64, u64>,
    committed_staged: HashMap<Digest, u64>,
}

#[derive(Debug, Default)]
struct StagingState {
    jobs: HashMap<String, JobStaging>,
    total: u64,
    next_generation: u64,
    next_reserve_seq: u64,
}

/// Generation-guarded staging reservation token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagingReservation {
    /// Job identifier.
    pub job_id: String,
    /// Entry incarnation generation.
    pub generation: u64,
    /// Reserved byte count.
    pub bytes: u64,
    /// Monotonic reservation sequence.
    pub seq: u64,
}

/// Per-job and global staged CAS upload byte accounting with TTL eviction and lease fencing.
#[derive(Debug)]
pub struct StagingBudget {
    limits: StagingLimits,
    state: Mutex<StagingState>,
}

impl Default for StagingBudget {
    fn default() -> Self {
        Self::new(StagingLimits::default())
    }
}

impl StagingBudget {
    /// Builds a budget with explicit limits.
    pub fn new(limits: StagingLimits) -> Self {
        Self {
            limits,
            state: Mutex::default(),
        }
    }

    /// Builds a budget with explicit per-job cap, global cap, and idle TTL.
    pub fn with_limits(per_job_max: u64, global_max: u64, ttl_ms: u64) -> Self {
        Self::new(StagingLimits::with_limits(per_job_max, global_max, ttl_ms))
    }

    fn evict_expired(state: &mut StagingState, ttl_ms: u64, now_ms: u64) {
        let mut freed = 0u64;
        state.jobs.retain(|_, e| {
            let keep = now_ms.saturating_sub(e.last_touch_ms) < ttl_ms;
            if !keep {
                freed = freed.saturating_add(e.bytes);
            }
            keep
        });
        state.total = state.total.saturating_sub(freed);
    }

    /// Reserves `bytes` for `(job_id, node_id, lease_epoch)` at `now_ms`.
    pub fn reserve(
        &self,
        job_id: &str,
        node_id: &str,
        lease_epoch: u64,
        bytes: u64,
        now_ms: u64,
    ) -> Option<StagingReservation> {
        let mut state = lock(&self.state);
        Self::evict_expired(&mut state, self.limits.ttl_ms, now_ms);
        if let Some(entry) = state.jobs.get(job_id) {
            if entry.lease_epoch > lease_epoch
                || (entry.lease_epoch == lease_epoch && entry.node_id != node_id)
            {
                return None;
            }
            if entry.lease_epoch < lease_epoch
                && let Some(stale) = state.jobs.remove(job_id)
            {
                state.total = state.total.saturating_sub(stale.bytes);
            }
        }
        let used = state.jobs.get(job_id).map_or(0, |e| e.bytes);
        let next_job = used.checked_add(bytes)?;
        let next_total = state.total.checked_add(bytes)?;
        if next_job > self.limits.per_job_max || next_total > self.limits.global_max {
            return None;
        }
        state.total = next_total;
        let generation = if let Some(entry) = state.jobs.get(job_id) {
            entry.generation
        } else {
            state.next_generation = state.next_generation.checked_add(1)?;
            state.next_generation
        };
        let seq = state.next_reserve_seq.checked_add(1)?;
        state.next_reserve_seq = seq;
        let entry = state
            .jobs
            .entry(job_id.to_owned())
            .or_insert_with(|| JobStaging {
                node_id: node_id.to_owned(),
                lease_epoch,
                generation,
                bytes: 0,
                last_touch_ms: now_ms,
                pending: HashMap::new(),
                committed_staged: HashMap::new(),
            });
        entry.bytes = next_job;
        entry.last_touch_ms = now_ms;
        entry.pending.insert(seq, bytes);
        Some(StagingReservation {
            job_id: job_id.to_owned(),
            generation,
            bytes,
            seq,
        })
    }

    fn release_from(
        &self,
        job_id: &str,
        pred: impl FnOnce(&JobStaging) -> bool,
        take: impl FnOnce(&mut JobStaging) -> Option<u64>,
    ) {
        let mut state = lock(&self.state);
        let Some((freed, empty)) = state
            .jobs
            .get_mut(job_id)
            .filter(|e| pred(e))
            .and_then(|e| {
                let b = take(e)?;
                e.bytes = e.bytes.saturating_sub(b);
                Some((
                    b,
                    e.bytes == 0 && e.pending.is_empty() && e.committed_staged.is_empty(),
                ))
            })
        else {
            return;
        };
        state.total = state.total.saturating_sub(freed);
        if empty {
            state.jobs.remove(job_id);
        }
    }

    /// Releases an uncommitted pending reservation slice.
    pub fn release(&self, reservation: &StagingReservation) {
        self.release_from(
            &reservation.job_id,
            |e| e.generation == reservation.generation,
            |e| e.pending.remove(&reservation.seq),
        );
    }

    /// Moves a written reservation into `committed_staged`, refunding any superseded repair charge.
    pub fn commit_reservation(&self, reservation: &StagingReservation, digest: Digest) {
        let mut state = lock(&self.state);
        let superseded = state
            .jobs
            .get_mut(&reservation.job_id)
            .filter(|e| e.generation == reservation.generation)
            .and_then(|e| {
                let b = e.pending.remove(&reservation.seq)?;
                let prev = e.committed_staged.insert(digest, b);
                if let Some(p) = prev {
                    e.bytes = e.bytes.saturating_sub(p);
                }
                prev
            });
        if let Some(prev) = superseded {
            state.total = state.total.saturating_sub(prev);
        }
    }

    /// Commits a batch reservation split into individual stored `(digest, bytes)` charges in one lock.
    pub(crate) fn commit_split_reservation(
        &self,
        reservation: &StagingReservation,
        committed: &[(Digest, u64)],
    ) {
        let mut state = lock(&self.state);
        let Some((added, refunded, empty)) = state
            .jobs
            .get_mut(&reservation.job_id)
            .filter(|e| e.generation == reservation.generation)
            .and_then(|e| {
                let reserved = e.pending.remove(&reservation.seq)?;
                let mut added = 0u64;
                let mut refunded = reserved;
                for (digest, bytes) in committed {
                    added = added.saturating_add(*bytes);
                    if let Some(prev) = e.committed_staged.insert(digest.clone(), *bytes) {
                        refunded = refunded.saturating_add(prev);
                    }
                }
                e.bytes = e.bytes.saturating_add(added).saturating_sub(refunded);
                let empty = e.bytes == 0 && e.pending.is_empty() && e.committed_staged.is_empty();
                Some((added, refunded, empty))
            })
        else {
            return;
        };
        state.total = state.total.saturating_add(added).saturating_sub(refunded);
        if empty {
            state.jobs.remove(&reservation.job_id);
        }
    }

    /// Frees committed-staged bytes for `digests` pinned by a committed checkpoint.
    pub fn retire_digests(
        &self,
        job_id: &str,
        node_id: &str,
        lease_epoch: u64,
        pre_commit_generation: u64,
        digests: &HashSet<Digest>,
    ) {
        self.release_from(
            job_id,
            |e| {
                e.node_id == node_id
                    && e.lease_epoch == lease_epoch
                    && e.generation <= pre_commit_generation
            },
            |e| {
                let freed = digests.iter().fold(0u64, |acc, d| {
                    acc.saturating_add(e.committed_staged.remove(d).unwrap_or(0))
                });
                (freed > 0).then_some(freed)
            },
        );
    }

    /// Clears only the exact `(job_id, node_id, lease_epoch)` entry on terminal fencing.
    pub fn clear_job_owner_epoch(&self, job_id: &str, node_id: &str, lease_epoch: u64) {
        let mut state = lock(&self.state);
        if state
            .jobs
            .get(job_id)
            .is_some_and(|e| e.node_id == node_id && e.lease_epoch == lease_epoch)
            && let Some(entry) = state.jobs.remove(job_id)
        {
            state.total = state.total.saturating_sub(entry.bytes);
        }
    }

    pub(crate) fn generation_for_owner(
        &self,
        job_id: &str,
        node_id: &str,
        lease_epoch: u64,
    ) -> u64 {
        lock(&self.state)
            .jobs
            .get(job_id)
            .filter(|e| e.node_id == node_id && e.lease_epoch == lease_epoch)
            .map_or(0, |e| e.generation)
    }
}

fn cas_present_verified(cas: &Store, digest: &Digest) -> Result<u64, spawn_cas::CasError> {
    if cas.has(digest) {
        let bytes = cas.read_with(digest, OnDamage::Keep)?;
        return Ok(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
    }
    cas.verify_stored_chunk_index(digest)
}

/// Probes each unique digest at most once while preserving request order and
/// duplicate entries in the `have` / `missing` response arrays.
fn partition_cas_have(
    raw_digests: Vec<String>,
    mut probe: impl FnMut(&Digest) -> bool,
) -> Result<(Vec<String>, Vec<String>), Answer> {
    let mut probed: HashMap<Digest, bool> = HashMap::new();
    let (mut have, mut missing) = (Vec::new(), Vec::new());
    for raw in raw_digests {
        let digest = Digest::parse(&raw).map_err(|_| BAD)?;
        let present = if let Some(&present) = probed.get(&digest) {
            present
        } else {
            let present = probe(&digest);
            probed.insert(digest, present);
            present
        };
        if present {
            have.push(raw);
        } else {
            missing.push(raw);
        }
    }
    Ok((have, missing))
}

struct DecodedBatchPut {
    digests: Vec<Digest>,
    decoded: Vec<Option<ChunkIndex>>,
    total_bytes: u64,
}

fn decode_batch_put_entries(entries: &[CasBatchPutEntry]) -> Result<DecodedBatchPut, Answer> {
    let mut digests = Vec::with_capacity(entries.len());
    let mut decoded = Vec::with_capacity(entries.len());
    let mut total_bytes = 0u64;
    for entry in entries {
        let digest = Digest::from_raw_sha256(entry.digest);
        decoded.push(decode_cas_put_payload(entry.kind, &digest, &entry.payload)?);
        digests.push(digest);
        total_bytes =
            total_bytes.saturating_add(u64::try_from(entry.payload.len()).unwrap_or(u64::MAX));
    }
    Ok(DecodedBatchPut {
        digests,
        decoded,
        total_bytes,
    })
}

/// Pre-validates every batch entry before any entry is written to disk.
fn prevalidate_batch_entries(
    cas: &Store,
    entries: &[CasBatchPutEntry],
    decoded: &[Option<ChunkIndex>],
    digests: &[Digest],
) -> Result<(), Answer> {
    let mut earlier: HashMap<Digest, &[u8]> = HashMap::new();
    for ((entry, chunk_idx), digest) in entries.iter().zip(decoded).zip(digests) {
        if entry.kind == CasObjectKind::ChunkIndex {
            let idx = chunk_idx.as_ref().ok_or(BAD)?;
            validate_batch_chunk_index(cas, digest, idx, &earlier)?;
        } else if matches!(entry.kind, CasObjectKind::Blob | CasObjectKind::Chunk) {
            earlier.insert(digest.clone(), entry.payload.as_slice());
        }
    }
    Ok(())
}

/// Validates a batch-put `ChunkIndex` against existing CAS chunks plus earlier
/// Blob/Chunk entries in the same batch, before any entry is written to disk.
fn validate_batch_chunk_index(
    cas: &Store,
    digest: &Digest,
    idx: &ChunkIndex,
    earlier: &HashMap<Digest, &[u8]>,
) -> Result<(), Answer> {
    if &idx.file_id != digest || idx.file_size > MAX_VERIFIED_CHUNKED_FILE_BYTES {
        return Err(BAD);
    }
    let sum = idx
        .chunks
        .iter()
        .try_fold(0u64, |acc, chunk| acc.checked_add(u64::from(chunk.len)))
        .ok_or(BAD)?;
    if sum != idx.file_size {
        return Err(BAD);
    }
    let mut hasher = Algo::Sha256.hasher();
    for chunk in &idx.chunks {
        let bytes: Cow<'_, [u8]> = if let Some(bytes) = earlier.get(&chunk.id) {
            Cow::Borrowed(*bytes)
        } else {
            Cow::Owned(
                cas.read_with_bounded(&chunk.id, OnDamage::Keep, u64::from(chunk.len))
                    .map_err(|_| BAD)?,
            )
        };
        if u64::try_from(bytes.len()).ok() != Some(u64::from(chunk.len)) {
            return Err(BAD);
        }
        hasher.update(&bytes);
    }
    if hasher.finish() != *digest {
        return Err(BAD);
    }
    Ok(())
}

fn decode_cas_put_payload(
    kind: CasObjectKind,
    digest: &Digest,
    body: &[u8],
) -> Result<Option<ChunkIndex>, Answer> {
    if body.len() > CAS_MAX_OBJECT_BYTES {
        return Err(Refusal::TooLarge.into());
    }
    if kind == CasObjectKind::ChunkIndex {
        let idx = ChunkIndex::decode(body).map_err(|_| BAD)?;
        return (&idx.file_id == digest).then_some(Some(idx)).ok_or(BAD);
    }
    if &sha256_of(body) != digest {
        return Err(BAD);
    }
    let valid = match kind {
        CasObjectKind::Tree => Tree::decode(body).is_ok(),
        CasObjectKind::Snapshot => Snapshot::decode(body).is_ok(),
        CasObjectKind::Commit => CommitV2::decode(body).is_ok(),
        CasObjectKind::Blob | CasObjectKind::Chunk => true,
        CasObjectKind::ChunkIndex => unreachable!(),
    };
    valid.then_some(None).ok_or(BAD)
}

fn read_cas_get_bytes(
    cas: &Store,
    digest: &Digest,
    on_damage: OnDamage,
) -> Result<Option<Vec<u8>>, Answer> {
    let read = match cas.read_with(digest, on_damage) {
        Ok(bytes) => Ok(bytes),
        Err(err) if err.is_not_found() => cas.read_chunk_index_bytes(digest),
        Err(err) => Err(err),
    };
    match read {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.is_not_found() => Ok(None),
        Err(err) if on_damage == OnDamage::Keep && err.is_mismatch() => Ok(None),
        Err(_) => Err(Refusal::Unavailable.into()),
    }
}

/// Maximum time a leased object GET waits for a concurrently-fetched,
/// lease-authorized object to be published into the local CAS.
pub(crate) const LEASED_OBJECT_READ_TIMEOUT: Duration = Duration::from_secs(2);
/// Wake/poll slice when no publication signal arrives; also caps how long a
/// waiter can remain asleep after the deadline.
pub(crate) const LEASED_OBJECT_READ_POLL_SLICE: Duration = Duration::from_millis(25);

/// Read an object for a live lease, tolerating the fetch/populate race.
///
/// A node sandbox populates its CAS view through this endpoint while a gate
/// fetch may still be publishing closure leaves. The old handler did one
/// authorization check and one immediate read, so an object published a few
/// milliseconds later produced `populate_failed: open ... no such file`.
///
/// The wait is bounded and re-evaluates the grant view on every iteration:
/// closure expansion is retried (it is only cached on success), so a leaf
/// whose absence previously made the whole root closure unexpandable becomes
/// authorized once the fetch lands. Digests outside a fully-expanded grant
/// fail immediately to preserve the no-presence-oracle contract.
pub(crate) fn read_leased_object_wait(
    cas: &Store,
    grants: &JobGrants,
    job_id: &str,
    lease_epoch: u64,
    digest: &Digest,
    now_ms: u64,
    timeout: Duration,
) -> Result<Option<Vec<u8>>, Answer> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .unwrap_or_else(|| Instant::now() + Duration::from_secs(30));
    let mut seen_version = cas.publish_version();
    loop {
        let view = grants.view(cas, job_id, lease_epoch, now_ms);
        if view.allows(digest)
            && let Some(bytes) = read_cas_get_bytes(cas, digest, OnDamage::Remove)?
        {
            return Ok(Some(bytes));
        } else if !view.allows(digest) && view.closures_complete {
            // The whole grant graph expanded and the digest is not in it.
            return Ok(None);
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let slice = remaining.min(LEASED_OBJECT_READ_POLL_SLICE);
        seen_version = cas.wait_for_publish(seen_version, slice);
    }
}

pub(crate) const MAX_TREE_DEPTH: u32 = 128;
pub(crate) const MAX_LINEAGE_SNAPSHOTS: usize = 1_024;
pub(crate) const JOB_GRANT_TTL_MS: u64 = 600_000;
pub(crate) const MAX_TRACKED_JOBS: usize = 1_024;
pub(crate) const MAX_CACHED_ROOTS: usize = 2_048;
pub(crate) const MAX_CACHED_CLOSURE_DIGESTS: usize = 262_144;
pub(crate) const MAX_TOTAL_CACHED_DIGESTS: usize = 262_144;
pub(crate) const MAX_UPLOADED_DIGESTS_PER_JOB: usize = 262_144;

fn verify_blob_present_cas(
    cas: &Store,
    digest: &Digest,
    expected_size: Option<u64>,
    verified_sizes: &mut HashMap<Digest, u64>,
) -> Result<u64, spawn_cas::CasError> {
    let (size, reason) = if let Some(&cached) = verified_sizes.get(digest) {
        (
            cached,
            "tree entry declared size disagrees with the memoized verified size",
        )
    } else {
        let size = cas_present_verified(cas, digest)?;
        verified_sizes.insert(digest.clone(), size);
        (
            size,
            "tree entry declared size disagrees with the on-disk verified blob size",
        )
    };
    if expected_size.is_some_and(|want| size != want) {
        return Err(spawn_cas::CasError::CorruptIndex {
            want: digest.clone(),
            reason,
        });
    }
    Ok(size)
}

/// Reads a snapshot or commit envelope's `(tree, parents)` if `digest` decodes as either.
fn read_envelope_links(cas: &Store, digest: &Digest) -> Option<(Digest, Vec<Digest>)> {
    if let Ok(snap) = cas.read_merkle_snapshot(digest) {
        return Some((snap.tree, snap.parents));
    }
    cas.get_commit_object(digest)
        .ok()
        .map(|c| (c.tree().clone(), c.parents().to_vec()))
}

struct TreeWalker<'a> {
    cas: &'a Store,
    graph: HashSet<Digest>,
    sizes: HashMap<Digest, u64>,
    heights: HashMap<Digest, u32>,
    active: HashSet<Digest>,
    expanded_blobs: HashSet<Digest>,
}

impl<'a> TreeWalker<'a> {
    fn new(cas: &'a Store) -> Self {
        Self {
            cas,
            graph: HashSet::new(),
            sizes: HashMap::new(),
            heights: HashMap::new(),
            active: HashSet::new(),
            expanded_blobs: HashSet::new(),
        }
    }

    fn require_authorized_blob(
        &mut self,
        digest: &Digest,
        label: &str,
    ) -> Result<(), spawn_cas::CasError> {
        if !self.cas.has_blob(digest) {
            return Err(spawn_cas::CasError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("CAS {label} {digest} has neither object nor chunk index"),
            )));
        }
        self.collect_authorized_blob(digest)
    }

    fn collect_authorized_blob(&mut self, blob: &Digest) -> Result<(), spawn_cas::CasError> {
        self.graph.insert(blob.clone());
        if !self.expanded_blobs.insert(blob.clone()) {
            return Ok(());
        }
        if self.cas.chunk_index_path(blob).is_file() {
            let chunks = self.cas.read_chunk_index(blob)?.chunks;
            for chunk in chunks {
                self.graph.insert(chunk.id);
            }
        }
        Ok(())
    }

    fn visit(&mut self, tree_digest: &Digest, depth: u32) -> Result<u32, spawn_cas::CasError> {
        if depth > MAX_TREE_DEPTH {
            return Err(spawn_cas::CasError::BadFormat(
                "tree closure exceeds 128 directory edges",
            ));
        }
        if let Some(&cached_height) = self.heights.get(tree_digest) {
            if depth.saturating_add(cached_height) > MAX_TREE_DEPTH {
                return Err(spawn_cas::CasError::BadFormat(
                    "tree closure exceeds 128 directory edges on a diamond revisit",
                ));
            }
            return Ok(cached_height);
        }
        if !self.active.insert(tree_digest.clone()) {
            return Err(spawn_cas::CasError::BadFormat("cycle detected in tree DAG"));
        }
        self.graph.insert(tree_digest.clone());
        let tree = self.cas.read_tree(tree_digest)?;
        let mut height = 0u32;
        for entry in &tree.entries {
            let id = Digest::from_raw_sha256(entry.id);
            match entry.kind {
                TreeEntryKind::Dir => {
                    height = height.max(self.visit(&id, depth + 1)?.saturating_add(1));
                }
                TreeEntryKind::File | TreeEntryKind::Executable | TreeEntryKind::Symlink => {
                    verify_blob_present_cas(self.cas, &id, Some(entry.size), &mut self.sizes)?;
                    self.collect_authorized_blob(&id)?;
                }
                TreeEntryKind::Gitlink => {}
            }
        }
        self.active.remove(tree_digest);
        self.heights.insert(tree_digest.clone(), height);
        Ok(height)
    }
}

#[derive(Debug)]
pub(crate) struct ClosureGraph {
    pub digests: HashSet<Digest>,
    pub root_tree: Digest,
    pub parents: Vec<Digest>,
}

fn expand_root_into(
    walker: &mut TreeWalker<'_>,
    root: &Digest,
    seen_lineage: &mut HashSet<Digest>,
    lineage_visited: &mut usize,
) -> Result<(), spawn_cas::CasError> {
    walker.graph.insert(root.clone());
    let (mut seed_trees, mut lineage) = (Vec::new(), Vec::new());
    if walker.cas.read_tree(root).is_ok() {
        seed_trees.push(root.clone());
    } else if let Some((tree, parents)) = read_envelope_links(walker.cas, root) {
        walker.graph.insert(tree.clone());
        seed_trees.push(tree);
        lineage.extend(parents);
    } else {
        walker.require_authorized_blob(root, "root")?;
        return Ok(());
    }
    while let Some(parent) = lineage.pop() {
        if !seen_lineage.insert(parent.clone()) {
            continue;
        }
        *lineage_visited = lineage_visited.saturating_add(1);
        if *lineage_visited > MAX_LINEAGE_SNAPSHOTS {
            return Err(spawn_cas::CasError::BadFormat(
                "snapshot ancestor lineage exceeds the 1024-object cap",
            ));
        }
        walker.graph.insert(parent.clone());
        if let Some((tree, grandparents)) = read_envelope_links(walker.cas, &parent) {
            walker.graph.insert(tree.clone());
            seed_trees.push(tree);
            lineage.extend(grandparents);
        } else {
            walker.require_authorized_blob(&parent, "ancestor")?;
        }
    }
    for tree in seed_trees {
        walker.visit(&tree, 0)?;
    }
    Ok(())
}

fn expand_root_closure(cas: &Store, root: &Digest) -> Result<HashSet<Digest>, spawn_cas::CasError> {
    let mut walker = TreeWalker::new(cas);
    let mut seen_lineage = HashSet::new();
    let mut lineage_visited = 0usize;
    expand_root_into(&mut walker, root, &mut seen_lineage, &mut lineage_visited)?;
    Ok(walker.graph)
}

#[derive(Debug, Clone)]
struct JobGrant {
    node_id: String,
    roots: Arc<HashSet<Digest>>,
    uploaded: Arc<RwLock<HashSet<Digest>>>,
    pending_uploads: HashMap<Digest, usize>,
    last_touch_ms: u64,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct JobGrantView {
    roots: Arc<HashSet<Digest>>,
    uploaded: Arc<RwLock<HashSet<Digest>>>,
    closures: Vec<Arc<HashSet<Digest>>>,
    /// `false` when at least one root closure could not be expanded from the
    /// local CAS (typically because a concurrent fetch has not landed all
    /// leaves yet). A digest outside the currently expanded graph may still be
    /// inside such an incomplete closure, so leased reads may wait and retry.
    closures_complete: bool,
}

impl JobGrantView {
    pub(crate) fn allows(&self, digest: &Digest) -> bool {
        self.roots.contains(digest)
            || self
                .uploaded
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(digest)
            || self.closures.iter().any(|s| s.contains(digest))
    }
}

#[derive(Debug)]
struct ClosureCache {
    entries: HashMap<Digest, Arc<HashSet<Digest>>>,
    order: VecDeque<Digest>,
    total_digests: usize,
    max_roots: usize,
    max_total_digests: usize,
}

impl Default for ClosureCache {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            total_digests: 0,
            max_roots: MAX_CACHED_ROOTS,
            max_total_digests: MAX_TOTAL_CACHED_DIGESTS,
        }
    }
}

impl ClosureCache {
    fn get(&mut self, root: &Digest) -> Option<Arc<HashSet<Digest>>> {
        let arc = self.entries.get(root).cloned()?;
        if let Some(pos) = self.order.iter().position(|existing| existing == root) {
            self.order.remove(pos);
        }
        self.order.push_back(root.clone());
        Some(arc)
    }

    fn insert(&mut self, root: Digest, arc: Arc<HashSet<Digest>>) {
        self.remove(&root);
        let new_len = arc.len();
        if new_len > self.max_total_digests || self.max_roots == 0 {
            return;
        }
        while self.entries.len() >= self.max_roots
            || self.total_digests + new_len > self.max_total_digests
        {
            let Some(lru) = self.order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&lru) {
                self.total_digests -= evicted.len();
            }
        }
        self.total_digests += new_len;
        self.entries.insert(root.clone(), arc);
        self.order.push_back(root);
    }

    fn remove(&mut self, root: &Digest) {
        if let Some(old) = self.entries.remove(root) {
            self.total_digests -= old.len();
            if let Some(pos) = self.order.iter().position(|existing| existing == root) {
                self.order.remove(pos);
            }
        }
    }

    fn retain_excluding(&mut self, digests: &[Digest]) {
        let mut released = 0usize;
        self.entries.retain(|root, set| {
            let keep = digests.iter().all(|d| root != d && !set.contains(d));
            if !keep {
                released += set.len();
            }
            keep
        });
        self.total_digests -= released;
        self.order.retain(|root| self.entries.contains_key(root));
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.total_digests = 0;
    }
}

#[derive(Debug, Default)]
pub(crate) struct JobGrants {
    jobs: Mutex<HashMap<(String, u64), JobGrant>>,
    closures: Mutex<ClosureCache>,
}

impl JobGrants {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn evict_jobs(jobs: &mut HashMap<(String, u64), JobGrant>, now_ms: u64) {
        jobs.retain(|_, g| {
            !g.pending_uploads.is_empty()
                || now_ms.saturating_sub(g.last_touch_ms) < JOB_GRANT_TTL_MS
        });
        while jobs.len() > MAX_TRACKED_JOBS {
            let Some(key) = jobs
                .iter()
                .filter(|(_, g)| g.pending_uploads.is_empty())
                .min_by_key(|(_, g)| g.last_touch_ms)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            jobs.remove(&key);
        }
    }

    pub(crate) fn note_auth(
        &self,
        node_id: &str,
        job_id: &str,
        lease_epoch: u64,
        roots: HashSet<Digest>,
        now_ms: u64,
    ) {
        let mut jobs = lock(&self.jobs);
        Self::evict_jobs(&mut jobs, now_ms);
        let key = (job_id.to_owned(), lease_epoch);
        let fresh = JobGrant {
            node_id: node_id.to_owned(),
            roots: Arc::new(roots),
            uploaded: Arc::new(RwLock::new(HashSet::new())),
            pending_uploads: HashMap::new(),
            last_touch_ms: now_ms,
        };
        match jobs.entry(key) {
            Entry::Occupied(mut occ) if occ.get().node_id == node_id => {
                occ.get_mut().roots = fresh.roots;
                occ.get_mut().last_touch_ms = now_ms;
            }
            Entry::Occupied(occ) => *occ.into_mut() = fresh,
            Entry::Vacant(v) => {
                v.insert(fresh);
            }
        }
        jobs.retain(|(job, epoch), _| !(job == job_id && *epoch < lease_epoch));
    }

    pub(crate) fn reserve_upload_slot(
        &self,
        job_id: &str,
        lease_epoch: u64,
        digest: &Digest,
        now_ms: u64,
    ) -> Option<UploadSlot<'_>> {
        let mut jobs = lock(&self.jobs);
        Self::evict_jobs(&mut jobs, now_ms);
        let grant = jobs
            .entry((job_id.to_owned(), lease_epoch))
            .or_insert_with(|| JobGrant {
                node_id: String::new(),
                roots: Arc::new(HashSet::new()),
                uploaded: Arc::new(RwLock::new(HashSet::new())),
                pending_uploads: HashMap::new(),
                last_touch_ms: now_ms,
            });
        grant.last_touch_ms = now_ms;
        {
            let uploaded = grant
                .uploaded
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if uploaded.contains(digest) || grant.pending_uploads.contains_key(digest) {
                *grant.pending_uploads.entry(digest.clone()).or_insert(0) += 1;
            } else {
                let new_pending = grant
                    .pending_uploads
                    .keys()
                    .filter(|d| !uploaded.contains(*d))
                    .count();
                if uploaded.len().saturating_add(new_pending) >= MAX_UPLOADED_DIGESTS_PER_JOB {
                    return None;
                }
                grant.pending_uploads.insert(digest.clone(), 1);
            }
        }
        drop(jobs);
        Some(UploadSlot {
            grants: self,
            job_id: job_id.to_owned(),
            lease_epoch,
            digest: digest.clone(),
            committed: false,
        })
    }

    pub(crate) fn reserve_upload_slots_batch(
        &self,
        job_id: &str,
        lease_epoch: u64,
        digests: Vec<Digest>,
        now_ms: u64,
    ) -> Option<BatchUploadSlots<'_>> {
        let mut jobs = lock(&self.jobs);
        Self::evict_jobs(&mut jobs, now_ms);
        let grant = jobs
            .entry((job_id.to_owned(), lease_epoch))
            .or_insert_with(|| JobGrant {
                node_id: String::new(),
                roots: Arc::new(HashSet::new()),
                uploaded: Arc::new(RwLock::new(HashSet::new())),
                pending_uploads: HashMap::new(),
                last_touch_ms: now_ms,
            });
        grant.last_touch_ms = now_ms;
        {
            let uploaded = grant
                .uploaded
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let existing_new_pending = grant
                .pending_uploads
                .keys()
                .filter(|d| !uploaded.contains(*d))
                .count();
            let mut batch_new = HashSet::new();
            for d in &digests {
                if !uploaded.contains(d) && !grant.pending_uploads.contains_key(d) {
                    batch_new.insert(d);
                }
            }
            if uploaded
                .len()
                .saturating_add(existing_new_pending)
                .saturating_add(batch_new.len())
                > MAX_UPLOADED_DIGESTS_PER_JOB
            {
                return None;
            }
        }
        for d in &digests {
            *grant.pending_uploads.entry(d.clone()).or_insert(0) += 1;
        }
        drop(jobs);
        Some(BatchUploadSlots {
            grants: self,
            job_id: job_id.to_owned(),
            lease_epoch,
            digests,
            committed: false,
        })
    }

    fn complete_upload_slot(&self, job_id: &str, lease_epoch: u64, digest: &Digest, now_ms: u64) {
        let uploaded = {
            let mut jobs = lock(&self.jobs);
            let Some(grant) = jobs.get_mut(&(job_id.to_owned(), lease_epoch)) else {
                return;
            };
            grant.last_touch_ms = now_ms;
            release_pending_ref(&mut grant.pending_uploads, digest);
            Arc::clone(&grant.uploaded)
        };
        let mut set = uploaded
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set.insert(digest.clone());
    }

    fn complete_upload_slots_batch(
        &self,
        job_id: &str,
        lease_epoch: u64,
        digests: &[Digest],
        now_ms: u64,
    ) {
        self.complete_upload_slots_partial(job_id, lease_epoch, digests, digests, now_ms);
    }

    fn complete_upload_slots_partial(
        &self,
        job_id: &str,
        lease_epoch: u64,
        all: &[Digest],
        written: &[Digest],
        now_ms: u64,
    ) {
        let uploaded = {
            let mut jobs = lock(&self.jobs);
            let Some(grant) = jobs.get_mut(&(job_id.to_owned(), lease_epoch)) else {
                return;
            };
            grant.last_touch_ms = now_ms;
            for d in all {
                release_pending_ref(&mut grant.pending_uploads, d);
            }
            Arc::clone(&grant.uploaded)
        };
        let mut set = uploaded
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for d in written {
            set.insert(d.clone());
        }
    }

    fn rollback_upload_slot(&self, job_id: &str, lease_epoch: u64, digest: &Digest) {
        if let Some(grant) = lock(&self.jobs).get_mut(&(job_id.to_owned(), lease_epoch)) {
            release_pending_ref(&mut grant.pending_uploads, digest);
        }
    }

    fn rollback_upload_slots_batch(&self, job_id: &str, lease_epoch: u64, digests: &[Digest]) {
        if let Some(grant) = lock(&self.jobs).get_mut(&(job_id.to_owned(), lease_epoch)) {
            for d in digests {
                release_pending_ref(&mut grant.pending_uploads, d);
            }
        }
    }

    pub(crate) fn retire_uploaded(
        &self,
        job_id: &str,
        lease_epoch: u64,
        digests: &HashSet<Digest>,
    ) {
        if digests.is_empty() {
            return;
        }
        let Some(uploaded) = lock(&self.jobs)
            .get(&(job_id.to_owned(), lease_epoch))
            .map(|g| Arc::clone(&g.uploaded))
        else {
            return;
        };
        let mut set = uploaded
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for d in digests {
            set.remove(d);
        }
    }

    pub(crate) fn invalidate_closure(&self, digest: &Digest, structural: bool) {
        self.invalidate_closures_batch(std::slice::from_ref(digest), structural);
    }

    pub(crate) fn invalidate_closures_batch(&self, digests: &[Digest], any_structural: bool) {
        if !any_structural && digests.is_empty() {
            return;
        }
        let mut closures = lock(&self.closures);
        if any_structural {
            closures.clear();
        } else {
            closures.retain_excluding(digests);
        }
    }

    pub(crate) fn forget_job(&self, node_id: &str, job_id: &str, lease_epoch: u64) {
        let mut jobs = lock(&self.jobs);
        let key = (job_id.to_owned(), lease_epoch);
        if jobs.get(&key).is_some_and(|g| g.node_id == node_id) {
            jobs.remove(&key);
        }
    }

    fn closure_arc(&self, cas: &Store, root: &Digest) -> Option<Arc<HashSet<Digest>>> {
        if let Some(cached) = lock(&self.closures).get(root) {
            return Some(cached);
        }
        let arc = Arc::new(expand_root_closure(cas, root).ok()?);
        if arc.len() <= MAX_CACHED_CLOSURE_DIGESTS {
            lock(&self.closures).insert(root.clone(), Arc::clone(&arc));
        }
        Some(arc)
    }

    pub(crate) fn view(
        &self,
        cas: &Store,
        job_id: &str,
        lease_epoch: u64,
        now_ms: u64,
    ) -> JobGrantView {
        let (roots, uploaded) = {
            let mut jobs = lock(&self.jobs);
            Self::evict_jobs(&mut jobs, now_ms);
            let Some(grant) = jobs.get_mut(&(job_id.to_owned(), lease_epoch)) else {
                return JobGrantView::default();
            };
            grant.last_touch_ms = now_ms;
            (Arc::clone(&grant.roots), Arc::clone(&grant.uploaded))
        };
        let mut closures = Vec::new();
        let mut closures_complete = true;
        for root in roots.iter() {
            match self.closure_arc(cas, root) {
                Some(closure) => closures.push(closure),
                None => closures_complete = false,
            }
        }
        JobGrantView {
            roots,
            uploaded,
            closures,
            closures_complete,
        }
    }
}

fn release_pending_ref(pending: &mut HashMap<Digest, usize>, digest: &Digest) {
    if let Some(count) = pending.get_mut(digest) {
        *count = count.saturating_sub(1);
        if *count == 0 {
            pending.remove(digest);
        }
    }
}

pub(crate) struct UploadSlot<'a> {
    grants: &'a JobGrants,
    job_id: String,
    lease_epoch: u64,
    digest: Digest,
    committed: bool,
}

impl UploadSlot<'_> {
    pub(crate) fn commit(mut self, now_ms: u64) {
        self.committed = true;
        self.grants
            .complete_upload_slot(&self.job_id, self.lease_epoch, &self.digest, now_ms);
    }
}

impl Drop for UploadSlot<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.grants
                .rollback_upload_slot(&self.job_id, self.lease_epoch, &self.digest);
        }
    }
}

pub(crate) struct BatchUploadSlots<'a> {
    grants: &'a JobGrants,
    job_id: String,
    lease_epoch: u64,
    digests: Vec<Digest>,
    committed: bool,
}

impl BatchUploadSlots<'_> {
    pub(crate) fn commit(mut self, now_ms: u64) {
        self.committed = true;
        self.grants.complete_upload_slots_batch(
            &self.job_id,
            self.lease_epoch,
            &self.digests,
            now_ms,
        );
    }

    /// Releases every pending slot and marks only the already-written digests uploaded.
    pub(crate) fn commit_partial(mut self, written: &[Digest], now_ms: u64) {
        self.committed = true;
        self.grants.complete_upload_slots_partial(
            &self.job_id,
            self.lease_epoch,
            &self.digests,
            written,
            now_ms,
        );
    }
}

impl Drop for BatchUploadSlots<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.grants
                .rollback_upload_slots_batch(&self.job_id, self.lease_epoch, &self.digests);
        }
    }
}

struct StagingGuard<'a> {
    budget: &'a StagingBudget,
    reservation: Option<StagingReservation>,
}

impl StagingGuard<'_> {
    fn commit(mut self, digest: Digest) {
        if let Some(res) = self.reservation.take() {
            self.budget.commit_reservation(&res, digest);
        }
    }

    fn commit_split(mut self, committed: &[(Digest, u64)]) {
        if let Some(res) = self.reservation.take() {
            self.budget.commit_split_reservation(&res, committed);
        }
    }
}

impl Drop for StagingGuard<'_> {
    fn drop(&mut self) {
        if let Some(res) = self.reservation.take() {
            self.budget.release(&res);
        }
    }
}

struct PutEntry<'a> {
    node_id: &'a str,
    job_id: &'a str,
    lease_epoch: u64,
    digest: &'a Digest,
    kind: CasObjectKind,
    body: &'a [u8],
    chunk_idx: Option<ChunkIndex>,
    now: u64,
}

impl Gateway {
    fn cas_store(&self) -> Result<&Store, Answer> {
        self.cas
            .as_deref()
            .ok_or(Answer::Refuse(Refusal::Unavailable))
    }

    fn cas_ledger_call<E: std::fmt::Display>(
        &self,
        checked: &Checked<'_>,
        cached_key: Option<spawn_node_proto::PublicKey>,
        job_id: &str,
        lease_epoch: u64,
        call: impl FnOnce(
            &spawn_postgres::PostgresStore,
            &mut dyn FnMut(&serde_json::Value) -> bool,
        ) -> Result<spawn_postgres::Committed<serde_json::Value>, E>,
    ) -> Result<
        (
            spawn_postgres::Committed<serde_json::Value>,
            spawn_node_proto::PublicKey,
        ),
        Answer,
    > {
        let node_id = &checked.envelope.node_id;
        self.verified_ledger_call(checked, cached_key, true, call)
            .map_err(|(verified, err)| {
                if verified
                    && matches!(
                        err,
                        Answer::Refuse(
                            Refusal::LeaseFenced | Refusal::UnknownNode | Refusal::Revoked
                        )
                    )
                {
                    self.cas_staging
                        .clear_job_owner_epoch(job_id, node_id, lease_epoch);
                    self.cas_grants.forget_job(node_id, job_id, lease_epoch);
                }
                err
            })
    }

    fn reserve_staging(
        &self,
        entry: &PutEntry<'_>,
        len_u64: u64,
    ) -> Result<StagingGuard<'_>, Answer> {
        let res = self
            .cas_staging
            .reserve(
                entry.job_id,
                entry.node_id,
                entry.lease_epoch,
                len_u64,
                entry.now,
            )
            .ok_or(Refusal::TooLarge)?;
        Ok(StagingGuard {
            budget: &self.cas_staging,
            reservation: Some(res),
        })
    }

    fn authorize_cas_lease(
        &self,
        checked: &Checked<'_>,
        job_id: &str,
        lease_epoch: u64,
        write: bool,
        now: u64,
    ) -> Result<(HashMap<Digest, GitOid>, spawn_node_proto::PublicKey), Answer> {
        let cached_key = self.verify_cached(checked)?;
        let epoch_i64 = i64::try_from(lease_epoch).map_err(|_| BAD)?;
        let env = &checked.envelope;
        let (called, verified_key) =
            self.cas_ledger_call(checked, cached_key, job_id, lease_epoch, |l, c| {
                l.node_gw_cas_auth(&env.node_id, &env.boot_id, job_id, epoch_i64, write, c)
            })?;
        let roots = called.answer["authorized_roots"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().and_then(|s| Digest::parse(s).ok()))
                    .collect()
            })
            .unwrap_or_default();
        let known_oids = called.answer["known_snapshot_oids"]
            .as_object()
            .map(|map| {
                map.iter()
                    .filter_map(|(k, v)| {
                        Some((Digest::parse(k).ok()?, GitOid::parse_hex(v.as_str()?).ok()?))
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.cas_grants
            .note_auth(&env.node_id, job_id, lease_epoch, roots, now);
        Ok((known_oids, verified_key))
    }

    pub(crate) fn handle_cas_have(&self, checked: &Checked<'_>, now: u64, rid: &Rid) -> Flow {
        let req =
            CasHaveRequest::parse(checked.signed_body).map_err(|e| Answer::Refuse(e.refusal()))?;
        self.authorize_cas_lease(checked, &req.job_id, req.lease_epoch, false, now)?;
        let cas = self.cas_store()?;
        let view = self.cas_grants.view(cas, &req.job_id, req.lease_epoch, now);
        let (have, missing) = partition_cas_have(req.digests, |digest| {
            view.allows(digest) && cas_present_verified(cas, digest).is_ok()
        })?;
        let resp = CasHaveResponse {
            v: VERSION,
            have,
            missing,
            server_time_ms: now,
        };
        Ok(self.signed(200, rid, now, json::to_vec(&resp)))
    }

    pub(crate) fn handle_cas_object_get(
        &self,
        checked: &Checked<'_>,
        digest: &Digest,
        query: &CasObjectQuery,
        now: u64,
    ) -> Flow {
        self.authorize_cas_lease(checked, &query.job_id, query.lease_epoch, false, now)?;
        let cas = self.cas_store()?;
        let bytes = read_leased_object_wait(
            cas,
            &self.cas_grants,
            &query.job_id,
            query.lease_epoch,
            digest,
            now,
            LEASED_OBJECT_READ_TIMEOUT,
        )?
        .ok_or(Answer::NotFound)?;
        Ok(Response::bytes(200, bytes).header("Content-Type", "application/octet-stream"))
    }

    fn write_cas_entry_with_barrier(
        cas: &Store,
        entry: &PutEntry<'_>,
        barrier: WriteBarrier,
    ) -> Result<(bool, bool), Answer> {
        if entry.kind == CasObjectKind::ChunkIndex {
            let idx = entry.chunk_idx.as_ref().expect("chunk index decoded");
            if cas.verify_chunk_index(entry.digest, idx).is_err() {
                return Err(BAD);
            }
            if cas.verify_stored_chunk_index(entry.digest).is_ok() {
                return Ok((false, false));
            }
            if cas.put_chunk_index(NS_BLOB, idx).is_err() {
                return Err(Refusal::Unavailable.into());
            }
            return Ok((true, false));
        }
        let structural = matches!(
            entry.kind,
            CasObjectKind::Tree | CasObjectKind::Snapshot | CasObjectKind::Commit
        );
        let namespace = if structural { NS_TREE } else { NS_BLOB };
        let Ok((_, stored)) = cas.put_or_repair_hashed_bytes_with_barrier(
            namespace,
            entry.body,
            entry.digest,
            barrier,
        ) else {
            return Err(Refusal::Unavailable.into());
        };
        Ok((stored, structural))
    }

    fn commit_cas_put_entry(
        &self,
        cas: &Store,
        entry: &PutEntry<'_>,
        barrier: WriteBarrier,
    ) -> Result<(bool, bool), Answer> {
        let len_u64 =
            u64::try_from(entry.body.len()).map_err(|_| Answer::Refuse(Refusal::TooLarge))?;
        let reservation = match self.reserve_staging(entry, len_u64) {
            Ok(res) => res,
            Err(Answer::Refuse(Refusal::TooLarge)) => {
                let already_present = if entry.kind == CasObjectKind::ChunkIndex {
                    let idx = entry.chunk_idx.as_ref().expect("chunk index decoded");
                    if cas.verify_chunk_index(entry.digest, idx).is_err() {
                        return Err(BAD);
                    }
                    cas.verify_stored_chunk_index(entry.digest).is_ok()
                } else {
                    cas.has(entry.digest)
                        && cas
                            .read_with_bounded(entry.digest, OnDamage::Keep, len_u64)
                            .is_ok()
                };
                if already_present {
                    return Ok((false, false));
                }
                return Err(Refusal::TooLarge.into());
            }
            Err(err) => return Err(err),
        };
        let (stored, structural) = Self::write_cas_entry_with_barrier(cas, entry, barrier)?;
        if stored {
            reservation.commit(entry.digest.clone());
        }
        Ok((stored, structural))
    }

    pub(crate) fn handle_cas_object_put(
        &self,
        checked: &Checked<'_>,
        digest: &Digest,
        query: &CasObjectQuery,
        now: u64,
        rid: &Rid,
    ) -> Flow {
        let kind = query.kind.ok_or(BAD)?;
        self.authorize_cas_lease(checked, &query.job_id, query.lease_epoch, true, now)?;
        let cas = self.cas_store()?;
        let body = checked.signed_body;
        let chunk_idx = decode_cas_put_payload(kind, digest, body)?;
        let len_u64 = u64::try_from(body.len()).map_err(|_| Answer::Refuse(Refusal::TooLarge))?;
        let upload_slot = self
            .cas_grants
            .reserve_upload_slot(&query.job_id, query.lease_epoch, digest, now)
            .ok_or(Refusal::TooLarge)?;
        let (stored, structural) = self.commit_cas_put_entry(
            cas,
            &PutEntry {
                node_id: &checked.envelope.node_id,
                job_id: &query.job_id,
                lease_epoch: query.lease_epoch,
                digest,
                kind,
                body,
                chunk_idx,
                now,
            },
            WriteBarrier::Immediate,
        )?;
        if stored {
            self.cas_grants.invalidate_closure(digest, structural);
        }
        upload_slot.commit(now);
        let resp = CasObjectPutResponse {
            v: VERSION,
            digest: digest.to_string(),
            stored,
            bytes: len_u64,
            server_time_ms: now,
        };
        Ok(self.signed(200, rid, now, json::to_vec(&resp)))
    }

    pub(crate) fn handle_cas_batch_get(&self, checked: &Checked<'_>, now: u64, _rid: &Rid) -> Flow {
        let req = CasBatchGetRequest::parse(checked.signed_body)
            .map_err(|e| Answer::Refuse(e.refusal()))?;
        self.authorize_cas_lease(checked, &req.job_id, req.lease_epoch, false, now)?;
        let cas = self.cas_store()?;
        let view = self.cas_grants.view(cas, &req.job_id, req.lease_epoch, now);
        let raw_digests = req.raw_digests();
        let mut encoder = BatchGetEncoder::new(raw_digests.len());
        let (mut payload_total, mut truncated) = (0u64, false);
        for raw in &raw_digests {
            if truncated {
                encoder.push_truncated_retry(raw);
                continue;
            }
            let digest = Digest::from_raw_sha256(*raw);
            if !view.allows(&digest) {
                encoder.push_not_found(raw);
                continue;
            }
            match read_cas_get_bytes(cas, &digest, OnDamage::Keep) {
                Ok(Some(bytes)) => {
                    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
                    if payload_total.saturating_add(len) > CAS_BATCH_MAX_PAYLOAD_BYTES as u64 {
                        truncated = true;
                        encoder.push_truncated_retry(raw);
                    } else {
                        payload_total += len;
                        encoder.push_found(raw, &bytes);
                    }
                }
                Ok(None) | Err(_) => encoder.push_not_found(raw),
            }
        }
        Ok(Response::bytes(200, encoder.finish())
            .header("Content-Type", "application/octet-stream"))
    }

    pub(crate) fn handle_cas_batch_put(
        &self,
        checked: &Checked<'_>,
        query: &CasObjectQuery,
        now: u64,
        rid: &Rid,
    ) -> Flow {
        let batch = decode_batch_put(checked.signed_body).map_err(|_| BAD)?;
        let DecodedBatchPut {
            digests,
            decoded,
            total_bytes,
        } = decode_batch_put_entries(&batch.entries)?;
        self.authorize_cas_lease(checked, &query.job_id, query.lease_epoch, true, now)?;
        let cas = self.cas_store()?;
        prevalidate_batch_entries(cas, &batch.entries, &decoded, &digests)?;
        let upload_slots = self
            .cas_grants
            .reserve_upload_slots_batch(&query.job_id, query.lease_epoch, digests.clone(), now)
            .ok_or(Refusal::TooLarge)?;
        let (mut stored, mut deduped) = (0u64, 0u64);
        let (mut any_deferred, mut any_structural) = (false, false);
        let mut non_structural = Vec::new();
        let batch_reservation = self
            .cas_staging
            .reserve(
                &query.job_id,
                &checked.envelope.node_id,
                query.lease_epoch,
                total_bytes,
                now,
            )
            .map(|res| StagingGuard {
                budget: &self.cas_staging,
                reservation: Some(res),
            });
        let (mut batch_committed, mut written_digests, mut failure) =
            (Vec::new(), Vec::new(), None::<Answer>);
        for ((entry, chunk_idx), digest) in batch.entries.iter().zip(decoded).zip(digests) {
            let put_entry = PutEntry {
                node_id: &checked.envelope.node_id,
                job_id: &query.job_id,
                lease_epoch: query.lease_epoch,
                digest: &digest,
                kind: entry.kind,
                body: &entry.payload,
                chunk_idx,
                now,
            };
            let outcome = if batch_reservation.is_some() {
                Self::write_cas_entry_with_barrier(
                    cas,
                    &put_entry,
                    WriteBarrier::DeferredToSyncStore,
                )
            } else {
                self.commit_cas_put_entry(cas, &put_entry, WriteBarrier::DeferredToSyncStore)
            };
            let (was_stored, structural) = match outcome {
                Ok(result) => result,
                Err(err) => {
                    failure = Some(err);
                    break;
                }
            };
            if was_stored {
                stored += 1;
                written_digests.push(digest.clone());
                if entry.kind != CasObjectKind::ChunkIndex {
                    any_deferred = true;
                }
                if batch_reservation.is_some() {
                    batch_committed.push((
                        digest.clone(),
                        u64::try_from(entry.payload.len()).unwrap_or(u64::MAX),
                    ));
                }
                if structural {
                    any_structural = true;
                } else if !any_structural {
                    non_structural.push(digest);
                }
            } else {
                deduped += 1;
            }
        }
        if failure.is_none() && any_deferred && cas.sync_store().is_err() {
            failure = Some(Answer::Refuse(Refusal::Unavailable));
        }
        if let Some(guard) = batch_reservation {
            guard.commit_split(&batch_committed);
        }
        self.cas_grants
            .invalidate_closures_batch(&non_structural, any_structural);
        if let Some(err) = failure {
            upload_slots.commit_partial(&written_digests, now);
            return Err(err);
        }
        upload_slots.commit(now);
        let resp = CasBatchPutResponse {
            v: VERSION,
            stored,
            deduped,
            bytes: total_bytes,
            server_time_ms: now,
        };
        Ok(self.signed(200, rid, now, json::to_vec(&resp)))
    }

    fn verify_checkpoint_graph(
        &self,
        cas: &Store,
        job_id: &str,
        req: &CheckpointRequest,
        snapshot_digest: &Digest,
        now: u64,
    ) -> Result<ClosureGraph, Answer> {
        let snapshot = cas.read_merkle_snapshot(snapshot_digest).map_err(|_| BAD)?;
        if snapshot.parents.len() > MAX_LINEAGE_SNAPSHOTS {
            return Err(BAD);
        }
        let mut walker = TreeWalker::new(cas);
        walker.graph.insert(snapshot_digest.clone());
        walker.graph.insert(snapshot.tree.clone());
        walker.visit(&snapshot.tree, 0).map_err(|_| BAD)?;
        let mut seen_lineage = HashSet::new();
        let mut lineage = Vec::new();
        let mut lineage_visited = 0usize;
        for parent in &snapshot.parents {
            if !seen_lineage.insert(parent.clone()) {
                continue;
            }
            lineage_visited = lineage_visited.saturating_add(1);
            if lineage_visited > MAX_LINEAGE_SNAPSHOTS {
                return Err(BAD);
            }
            walker.graph.insert(parent.clone());
            let (tree, grandparents) = read_envelope_links(cas, parent).ok_or(BAD)?;
            walker.graph.insert(tree.clone());
            walker.visit(&tree, 0).map_err(|_| BAD)?;
            lineage.extend(grandparents);
        }
        while let Some(ancestor) = lineage.pop() {
            if !seen_lineage.insert(ancestor.clone()) {
                continue;
            }
            lineage_visited = lineage_visited.saturating_add(1);
            if lineage_visited > MAX_LINEAGE_SNAPSHOTS {
                return Err(BAD);
            }
            walker.graph.insert(ancestor.clone());
            if let Some((tree, grandparents)) = read_envelope_links(cas, &ancestor) {
                walker.graph.insert(tree.clone());
                walker.visit(&tree, 0).map_err(|_| BAD)?;
                lineage.extend(grandparents);
            } else {
                walker
                    .require_authorized_blob(&ancestor, "ancestor")
                    .map_err(|_| BAD)?;
            }
        }
        for raw in [
            req.context_bundle_digest.as_deref(),
            req.transcript_tail_digest.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            let digest = Digest::parse(raw).map_err(|_| BAD)?;
            if cas.read_tree(&digest).is_ok() || read_envelope_links(cas, &digest).is_some() {
                return Err(BAD);
            }
            verify_blob_present_cas(cas, &digest, None, &mut walker.sizes).map_err(|_| BAD)?;
            walker.collect_authorized_blob(&digest).map_err(|_| BAD)?;
        }
        if let Some(parent) = req.parent_snapshot.as_deref() {
            let parent_digest = Digest::parse(parent).map_err(|_| BAD)?;
            if read_envelope_links(cas, &parent_digest).is_none() {
                return Err(BAD);
            }
            walker.graph.insert(parent_digest.clone());
            if !seen_lineage.contains(&parent_digest)
                && parent_digest != *snapshot_digest
                && cas.has_blob(&parent_digest)
            {
                let mut parent_seen = HashSet::new();
                let mut parent_visited = 0usize;
                expand_root_into(
                    &mut walker,
                    &parent_digest,
                    &mut parent_seen,
                    &mut parent_visited,
                )
                .map_err(|_| BAD)?;
            }
        }
        let view = self.cas_grants.view(cas, job_id, req.lease_epoch, now);
        if walker.graph.iter().any(|d| !view.allows(d)) {
            return Err(BAD);
        }
        Ok(ClosureGraph {
            digests: walker.graph,
            root_tree: snapshot.tree,
            parents: snapshot.parents,
        })
    }

    pub(crate) fn handle_checkpoint(
        &self,
        checked: &Checked<'_>,
        job_id: &str,
        now: u64,
        rid: &Rid,
    ) -> Flow {
        let req = CheckpointRequest::parse_for_job(checked.signed_body, job_id)
            .map_err(|e| Answer::Refuse(e.refusal()))?;
        let (known_oids, verified_key) =
            self.authorize_cas_lease(checked, job_id, req.lease_epoch, true, now)?;
        let cas = self.cas_store()?;
        let snapshot_digest = Digest::parse(&req.snapshot).map_err(|_| BAD)?;
        let graph = self.verify_checkpoint_graph(cas, job_id, &req, &snapshot_digest, now)?;
        cas.sync_store()
            .map_err(|_| Answer::Refuse(Refusal::Unavailable))?;
        let canonical_git_oid = resolve_checkpoint_git_oid(
            cas,
            &snapshot_digest,
            &known_oids,
            &mut GitOidCache::new(),
            &mut HashMap::new(),
            &mut 0usize,
        )
        .map_err(|_| BAD)?;
        let epoch_i64 = i64::try_from(req.lease_epoch).map_err(|_| BAD)?;
        let payload = serde_json::json!({
            "turn_seq": req.turn_seq,
            "snapshot_digest": req.snapshot,
            "tree_digest": graph.root_tree.to_string(),
            "parent_snapshot_digest": req.parent_snapshot,
            "context_bundle_digest": req.context_bundle_digest,
            "transcript_tail_digest": req.transcript_tail_digest,
            "native_session_id": req.native_session_id,
            "source_event_id": req.source_event_id,
            "idempotency_key": req.idempotency_key,
            "reason": req.reason.unwrap_or(CheckpointReason::TurnEnd).as_str(),
            "summary": req.summary,
            "delta_bytes": req.delta_bytes,
            "git_oid": canonical_git_oid.to_hex(),
            "snapshot_parents": graph.parents.iter().map(Digest::to_string).collect::<Vec<_>>(),
        });
        let env = &checked.envelope;
        let journal_lock = cas
            .lock_refs_journal()
            .map_err(|_| Answer::Refuse(Refusal::Unavailable))?;
        let pre_commit_gen =
            self.cas_staging
                .generation_for_owner(job_id, &env.node_id, req.lease_epoch);
        let (called, _) = self.cas_ledger_call(
            checked,
            Some(verified_key),
            job_id,
            req.lease_epoch,
            |l, c| l.node_gw_checkpoint(&env.node_id, &env.boot_id, job_id, epoch_i64, &payload, c),
        )?;
        let recorded_at_ms = called.answer["recorded_at_ms"].as_u64().unwrap_or(now);
        let dedup = called.answer["dedup"].as_bool().unwrap_or(false);
        let journal_result = append_checkpoint_journal(cas, &called.answer, &snapshot_digest, now);
        if !dedup {
            self.cas_grants.invalidate_closure(&snapshot_digest, true);
        }
        drop(journal_lock);
        self.cas_grants
            .retire_uploaded(job_id, req.lease_epoch, &graph.digests);
        self.cas_staging.retire_digests(
            job_id,
            &env.node_id,
            req.lease_epoch,
            pre_commit_gen,
            &graph.digests,
        );
        if let Err(reason) = journal_result {
            eprintln!("spawn-node-gateway: checkpoint refs.journal failed job={job_id}: {reason}");
            return Err(Answer::Refuse(Refusal::Unavailable));
        }
        let resp = CheckpointResponse {
            v: VERSION,
            job_id: job_id.to_string(),
            lease_epoch: req.lease_epoch,
            turn_seq: req.turn_seq,
            snapshot: req.snapshot,
            tree_digest: graph.root_tree.to_string(),
            recorded_at_ms,
            dedup,
            server_time_ms: now,
        };
        Ok(self.signed(200, rid, now, json::to_vec(&resp)))
    }
}

fn append_checkpoint_journal(
    cas: &Store,
    answer: &serde_json::Value,
    new_snapshot: &Digest,
    now_ms: u64,
) -> Result<(), String> {
    let entry = checkpoint_journal_entry(answer, new_snapshot, now_ms)?;
    let latest = cas
        .latest_seq()
        .map_err(|e| format!("read refs.journal latest seq: {e}"))?;
    if latest < entry.seq {
        return cas
            .append_ref_journal(&entry)
            .map_err(|e| format!("append refs.journal seq {}: {e}", entry.seq));
    }
    let present = cas
        .read_ref_journal()
        .map_err(|e| format!("read refs.journal: {e}"))?
        .iter()
        .any(|e| e.seq == entry.seq);
    if present {
        Ok(())
    } else {
        Err(format!(
            "refs.journal missing checkpoint seq {} (latest {latest})",
            entry.seq
        ))
    }
}

fn checkpoint_journal_entry(
    answer: &serde_json::Value,
    new_snapshot: &Digest,
    now_ms: u64,
) -> Result<JournalEntry, String> {
    let seq = answer["ref_seq"]
        .as_i64()
        .ok_or_else(|| "answer missing integer ref_seq".to_owned())?;
    let seq = u64::try_from(seq).map_err(|_| "ref_seq negative".to_owned())?;
    if seq == 0 {
        return Err("ref_seq must be >= 1".to_owned());
    }
    let req_str = |k: &str| {
        answer[k]
            .as_str()
            .ok_or_else(|| format!("answer missing {k}"))
    };
    let project = req_str("ref_project")?.to_owned();
    let name = req_str("ref_name")?.to_owned();
    let old_snapshot = answer["old_snapshot"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(|s| Digest::parse(s).map_err(|e| format!("old_snapshot parse: {e}")))
        .transpose()?;
    let git_oid =
        GitOid::parse_hex(req_str("git_oid")?).map_err(|e| format!("git_oid parse: {e}"))?;
    let canonical_snapshot = match answer["ref_snapshot"].as_str().filter(|s| !s.is_empty()) {
        Some(raw) => Digest::parse(raw).map_err(|e| format!("ref_snapshot parse: {e}"))?,
        None => new_snapshot.clone(),
    };
    Ok(JournalEntry {
        seq,
        project,
        name,
        kind: "wip".to_owned(),
        old_snapshot,
        new_snapshot: canonical_snapshot,
        git_oid,
        at_ms: i64::try_from(now_ms).unwrap_or(i64::MAX),
    })
}

fn resolve_checkpoint_git_oid(
    cas: &Store,
    root: &Digest,
    known: &HashMap<Digest, GitOid>,
    oid_cache: &mut GitOidCache,
    memo: &mut HashMap<Digest, GitOid>,
    lineage_visited: &mut usize,
) -> Result<GitOid, spawn_cas::CasError> {
    if let Some(&oid) = known.get(root) {
        memo.insert(root.clone(), oid);
        return Ok(oid);
    }
    if let Some(&oid) = memo.get(root) {
        return Ok(oid);
    }
    *lineage_visited = lineage_visited.saturating_add(1);
    if *lineage_visited > MAX_LINEAGE_SNAPSHOTS {
        return Err(spawn_cas::CasError::BadFormat(
            "snapshot ancestor lineage exceeds the 1024-object OID cap",
        ));
    }
    let commit = cas.get_commit_object(root)?;
    let mut parent_oids = Vec::with_capacity(commit.parents().len());
    for parent in commit.parents() {
        parent_oids.push(resolve_checkpoint_git_oid(
            cas,
            parent,
            known,
            oid_cache,
            memo,
            lineage_visited,
        )?);
    }
    let oid = match &commit {
        CommitObject::V1(snapshot) => project_snapshot_oid(cas, snapshot, &parent_oids, oid_cache)?,
        CommitObject::V2(v2) => {
            let projected = Snapshot {
                tree: v2.tree.clone(),
                parents: v2.parents.clone(),
                commit_body: spawn_host::cas_merkle::project_commit_git_body(&commit),
            };
            project_snapshot_oid(cas, &projected, &parent_oids, oid_cache)?
        }
    };
    memo.insert(root.clone(), oid);
    Ok(oid)
}

#[cfg(test)]
mod leased_object_wait_tests {
    use super::*;
    use std::io::Cursor;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static CAS_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempCas {
        dir: PathBuf,
        cas: Arc<Store>,
    }

    impl TempCas {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "gw-leased-wait-{tag}-{}-{}",
                std::process::id(),
                CAS_SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let cas = Arc::new(Store::open(&dir).unwrap());
            Self { dir, cas }
        }
    }

    impl Drop for TempCas {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    const NOW_MS: u64 = 1_700_000_000_000;

    /// Regression for the controller_host_fault `populate_failed ... no such
    /// file` race: the leased sandbox read starts before a concurrent fetch has
    /// published the authorized object, and must wait for it instead of failing.
    #[test]
    fn leased_read_waits_for_concurrent_fetch_of_root_object() {
        let env = TempCas::new("root");
        let cas = Arc::clone(&env.cas);
        let payload = b"sha256 root-object payload used by the gate sandbox";
        let digest = sha256_of(payload);

        let grants = JobGrants::new();
        grants.note_auth(
            "node-1",
            "job-race",
            3,
            HashSet::from([digest.clone()]),
            NOW_MS,
        );

        let publisher_digest = digest.clone();
        let publisher = std::thread::spawn(move || {
            // Start the publish after the reader has entered its first miss;
            // the wait/retry loop bridges this window.
            std::thread::sleep(Duration::from_millis(200));
            cas.put(
                NS_BLOB,
                &mut Cursor::new(payload.to_vec()),
                &publisher_digest,
            )
            .expect("concurrent fetch publishes the object");
        });

        let got = read_leased_object_wait(
            &env.cas,
            &grants,
            "job-race",
            3,
            &digest,
            NOW_MS,
            Duration::from_secs(2),
        )
        .expect("read path does not error");
        publisher.join().unwrap();

        let bytes = got.expect("leased object must be returned after the fetch lands");
        assert_eq!(bytes, payload);
    }

    /// Same race through the real closure path: the granted root is a tree
    /// whose file leaf is not fetched yet, so `view()` cannot expand the
    /// closure on the first pass. The leaf arrives concurrently and the
    /// retry must authorize and return it.
    #[test]
    fn leased_read_retries_incomplete_closure_until_fetch_lands() {
        let env = TempCas::new("closure");
        let cas = Arc::clone(&env.cas);
        let payload = b"closure leaf payload for populate_failed regression";
        let leaf = sha256_of(payload);
        let tree = spawn_cas::Tree::from_entries(vec![spawn_cas::TreeEntry::file(
            "tool",
            &leaf,
            u64::try_from(payload.len()).unwrap(),
        )])
        .unwrap();
        let root = env.cas.put_tree(&tree).unwrap();

        let grants = JobGrants::new();
        grants.note_auth("node-1", "job-closure", 9, HashSet::from([root]), NOW_MS);

        // Sanity: before the fetch the closure cannot expand and the leaf is
        // not authorized.
        let before = grants.view(&env.cas, "job-closure", 9, NOW_MS);
        assert!(!before.allows(&leaf));
        assert!(!before.closures_complete);

        let publisher_leaf = leaf.clone();
        let publisher = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            cas.put(NS_BLOB, &mut Cursor::new(payload.to_vec()), &publisher_leaf)
                .expect("concurrent fetch publishes closure leaf");
        });

        let got = read_leased_object_wait(
            &env.cas,
            &grants,
            "job-closure",
            9,
            &leaf,
            NOW_MS,
            Duration::from_secs(2),
        )
        .expect("read path does not error");
        publisher.join().unwrap();

        assert_eq!(got.expect("closure leaf returned after fetch"), payload);

        let after = grants.view(&env.cas, "job-closure", 9, NOW_MS);
        assert!(after.allows(&leaf));
        assert!(after.closures_complete);
    }

    /// A digest outside a fully-expanded grant must still 404 immediately
    /// rather than waiting out the timeout (no presence oracle / no stall).
    #[test]
    fn unauthorized_digest_of_complete_grant_fails_fast() {
        let env = TempCas::new("deny");
        let allowed_payload = b"allowed object";
        let allowed = sha256_of(allowed_payload);
        env.cas
            .put(
                NS_BLOB,
                &mut Cursor::new(allowed_payload.to_vec()),
                &allowed,
            )
            .unwrap();
        let tree = spawn_cas::Tree::from_entries(vec![spawn_cas::TreeEntry::file(
            "ok.txt",
            &allowed,
            u64::try_from(allowed_payload.len()).unwrap(),
        )])
        .unwrap();
        let root = env.cas.put_tree(&tree).unwrap();
        let outsider = sha256_of(b"not part of the grant");

        let grants = JobGrants::new();
        grants.note_auth("node-1", "job-deny", 1, HashSet::from([root]), NOW_MS);

        let started = Instant::now();
        let got = read_leased_object_wait(
            &env.cas,
            &grants,
            "job-deny",
            1,
            &outsider,
            NOW_MS,
            Duration::from_secs(2),
        )
        .expect("read path does not error");
        let elapsed = started.elapsed();

        assert!(got.is_none(), "outsider digest must not be served");
        assert!(
            elapsed < Duration::from_millis(500),
            "unauthorized read must fail fast, elapsed={elapsed:?}"
        );
    }

    #[test]
    fn cas_have_probes_each_unique_digest_once_and_preserves_duplicates() {
        let a = sha256_of(b"have-a");
        let b = sha256_of(b"have-b");
        let mut calls = HashMap::new();
        let (have, missing) = partition_cas_have(
            vec![
                a.to_string(),
                a.to_string(),
                b.to_string(),
                a.to_string(),
                b.to_string(),
            ],
            |digest| {
                *calls.entry(digest.clone()).or_insert(0usize) += 1;
                digest == &a
            },
        )
        .unwrap();
        assert_eq!(have, vec![a.to_string(), a.to_string(), a.to_string()]);
        assert_eq!(missing, vec![b.to_string(), b.to_string()]);
        assert_eq!(calls.get(&a), Some(&1));
        assert_eq!(calls.get(&b), Some(&1));
    }

    #[test]
    fn tree_walker_expands_shared_chunked_blob_once_and_keeps_exact_graph() {
        let env = TempCas::new("memo");
        let cas = Arc::clone(&env.cas);
        let (c1, c2) = (&b"chunk-one"[..], &b"chunk-two"[..]);
        let whole = [c1, c2].concat();
        let file_id = sha256_of(&whole);
        let chunk1 = sha256_of(c1);
        let chunk2 = sha256_of(c2);
        cas.put(NS_BLOB, &mut &c1[..], &chunk1).unwrap();
        cas.put(NS_BLOB, &mut &c2[..], &chunk2).unwrap();
        let idx = ChunkIndex {
            file_id: file_id.clone(),
            file_size: u64::try_from(whole.len()).unwrap(),
            chunker: spawn_cas::CHUNKER_FASTCDC_V1,
            chunks: vec![
                spawn_cas::ChunkRef {
                    id: chunk1.clone(),
                    len: u32::try_from(c1.len()).unwrap(),
                },
                spawn_cas::ChunkRef {
                    id: chunk2.clone(),
                    len: u32::try_from(c2.len()).unwrap(),
                },
            ],
        };
        cas.put_chunk_index(NS_BLOB, &idx).unwrap();
        let entries = |prefix: &str| -> Vec<spawn_cas::TreeEntry> {
            (0..64)
                .map(|i| {
                    spawn_cas::TreeEntry::file(format!("{prefix}{i:02}"), &file_id, idx.file_size)
                })
                .collect()
        };
        let first = cas
            .put_tree(&spawn_cas::Tree::from_entries(entries("a")).unwrap())
            .unwrap();
        let second = cas
            .put_tree(&spawn_cas::Tree::from_entries(entries("b")).unwrap())
            .unwrap();

        let mut walker = TreeWalker::new(&cas);
        walker.visit(&first, 0).unwrap();
        let expected: HashSet<Digest> = [
            first.clone(),
            file_id.clone(),
            chunk1.clone(),
            chunk2.clone(),
        ]
        .into_iter()
        .collect();
        assert_eq!(walker.graph, expected);
        assert_eq!(walker.expanded_blobs.len(), 1);
        assert!(walker.expanded_blobs.contains(&file_id));

        // Corrupt the on-disk chunk index after the first expansion: a walk of
        // a second tree sharing the same chunked blob must reuse the memoized
        // expansion instead of re-reading and failing on the index.
        let idx_path = cas.chunk_index_path(&file_id);
        std::fs::set_permissions(
            &idx_path,
            std::os::unix::fs::PermissionsExt::from_mode(0o644),
        )
        .unwrap();
        std::fs::write(&idx_path, b"corrupt").unwrap();
        std::fs::set_permissions(
            &idx_path,
            std::os::unix::fs::PermissionsExt::from_mode(0o444),
        )
        .unwrap();

        walker.visit(&second, 0).unwrap();
        let expected: HashSet<Digest> = [first, second, file_id, chunk1, chunk2]
            .into_iter()
            .collect();
        assert_eq!(walker.graph, expected);
        assert_eq!(walker.expanded_blobs.len(), 1);
    }

    /// An authorized object that never arrives gives up at the bounded deadline.
    #[test]
    fn leased_read_times_out_bounded_when_object_never_published() {
        let env = TempCas::new("timeout");
        let digest = sha256_of(b"never published");
        let grants = JobGrants::new();
        grants.note_auth(
            "node-1",
            "job-timeout",
            2,
            HashSet::from([digest.clone()]),
            NOW_MS,
        );

        let started = Instant::now();
        let got = read_leased_object_wait(
            &env.cas,
            &grants,
            "job-timeout",
            2,
            &digest,
            NOW_MS,
            Duration::from_millis(120),
        )
        .expect("read path does not error");
        let elapsed = started.elapsed();

        assert!(got.is_none());
        assert!(elapsed >= Duration::from_millis(100));
        assert!(elapsed < Duration::from_secs(1));
    }
}
