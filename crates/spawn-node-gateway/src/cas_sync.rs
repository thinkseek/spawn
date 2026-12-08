//! Cross-host D6 CAS incremental sync & durable checkpoint endpoints
//! (`POST /node/v1/cas/have`, `GET|PUT /node/v1/cas/objects/<digest>`,
//! `POST /node/v1/jobs/<job_id>/checkpoint`).

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use spawn_cas::{
    ChunkIndex, CommitObject, CommitV2, Digest, GitOid, GitOidCache, JournalEntry, NS_BLOB,
    NS_TREE, OnDamage, Snapshot, Store, Tree, TreeEntryKind, WriteBarrier, project_snapshot_oid,
    sha256_of,
};
use spawn_node_proto::cas_batch::{
    BatchGetEncoder, CAS_BATCH_MAX_PAYLOAD_BYTES, CasBatchGetRequest, CasBatchPutResponse,
    decode_batch_put,
};
use spawn_node_proto::cas_sync::{
    CAS_GLOBAL_MAX_STAGED_BYTES, CAS_JOB_MAX_STAGED_BYTES, CAS_MAX_OBJECT_BYTES,
    CAS_STAGING_TTL_MS, CasHaveRequest, CasHaveResponse, CasObjectKind, CasObjectPutResponse,
    CasObjectQuery, CheckpointReason, CheckpointRequest, CheckpointResponse,
};
use spawn_node_proto::{Checked, Refusal, VERSION, json};

use crate::gateway::{Answer, BAD, Flow, Gateway, Rid, ledger_key};
use crate::http::Response;

/// Configurable staging budgets and idle TTL for [`StagingBudget`].
///
/// Production uses [`StagingLimits::default`] (256 MiB per job, 4 GiB
/// global, 10 min TTL); tests inject lowered caps and a deterministic clock
/// through [`StagingBudget::with_limits`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StagingLimits {
    /// Maximum cumulative reserved bytes for one job/lease epoch.
    pub per_job_max: u64,
    /// Maximum cumulative reserved bytes across all jobs.
    pub global_max: u64,
    /// Idle milliseconds after which a job's accounting is evicted.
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
    /// Builds explicit limits (lowered caps/TTL for tests and custom deployments).
    pub fn with_limits(per_job_max: u64, global_max: u64, ttl_ms: u64) -> Self {
        Self {
            per_job_max,
            global_max,
            ttl_ms,
        }
    }
}

/// One job's live staging accounting, bound to the authenticated node and
/// lease epoch that own it.
///
/// The charged bytes are split into two maps so the checkpoint path can
/// retire exactly the digests its committed closure pins (PR#399 R3 F3):
/// * `pending` holds in-flight reservation slices keyed by the monotonic
///   reservation sequence; a failed/duplicate PUT releases its slice;
/// * `committed_staged` holds digests whose PUT has written into the CAS
///   but whose bytes stay charged until the checkpoint that commits the
///   closure retires them.
#[derive(Debug, Clone)]
struct JobStaging {
    /// Authenticated node id that owns this entry (the ledger CAS auth pins
    /// the lease's node; the budget re-checks it on every mutation).
    node_id: String,
    /// Lease epoch the reservations belong to; a newer epoch invalidates it.
    lease_epoch: u64,
    /// Incarnation generation: minted whenever a *new* entry is created (first
    /// reserve, TTL-eviction replacement, epoch rollover). Accumulating
    /// reserves into one live entry share its generation.
    generation: u64,
    /// Bytes currently charged to this entry = the sum of `pending` and
    /// `committed_staged` values; maintained incrementally for O(1) caps.
    bytes: u64,
    /// Clock millis of the last *successful* reserve (each write PUT reserves
    /// immediately before its commit, at the same request clock); rejected
    /// reserves and releases never touch it, so repeated 413 retries cannot
    /// extend TTL.
    last_touch_ms: u64,
    /// In-flight reservation slices not yet committed or released:
    /// global reservation sequence -> reserved bytes.
    pending: HashMap<u64, u64>,
    /// Digests whose bytes have been written but not yet retired by a
    /// committed checkpoint closure: content digest -> charged bytes.
    committed_staged: HashMap<Digest, u64>,
}

#[derive(Debug, Default)]
struct StagingState {
    jobs: HashMap<String, JobStaging>,
    total: u64,
    /// Monotonic generator for entry incarnations; starts at 0 so the first
    /// generation is 1 and generations are never reused.
    next_generation: u64,
    /// Monotonic generator for reservation sequences; starts at 0 so the
    /// first reservation carries seq 1 and tokens are never reused.
    next_reserve_seq: u64,
}

/// A successful reservation token: the reserved slice, its exact entry
/// generation and its unique reservation sequence. A later release only
/// applies while the live entry still carries this generation and the
/// pending slice still exists, so a TTL replacement or epoch rollover can
/// never have its accounting subtracted by a stale slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagingReservation {
    /// Job identifier.
    pub job_id: String,
    /// Entry generation the slice was reserved under.
    pub generation: u64,
    /// Reserved byte count.
    pub bytes: u64,
    /// Unique reservation sequence within the budget process.
    pub seq: u64,
}

/// Tracks staged upload bytes per active leased job against both a per-job
/// cap (`CAS_JOB_MAX_STAGED_BYTES`, 256 MiB) and a global cap
/// (`CAS_GLOBAL_MAX_STAGED_BYTES`, 4 GiB).
///
/// The accounting is clock-driven, node-bound, lease-epoch-aware and
/// generation-guarded:
/// * idle entries past `ttl_ms` are evicted before every budget check;
/// * a reserve carrying a newer `lease_epoch` drops the stale epoch's bytes
///   and mints a fresh generation;
/// * a same-epoch reserve from a *different* authenticated node is rejected
///   without touching the owner's entry (a lease epoch belongs to one node);
/// * releases present a seq+generation token and only subtract the matching
///   pending slice from the matching incarnation;
/// * a committed checkpoint retires exactly the digests in its fully
///   verified closure via a generation captured before the ledger call;
///   terminal refusal clears only the exact `(job, node, epoch)` entry.
///
/// Without these rules a sync that died mid-checkpoint (failed commit,
/// fencing, crashed node) left its bytes counted forever and the job's next
/// lease hit a permanent 413 self-lock; and a stranger or non-owner call
/// could clear another node's live budget.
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

    /// Builds a budget with the given per-job cap, global cap and idle TTL.
    pub fn with_limits(per_job_max: u64, global_max: u64, ttl_ms: u64) -> Self {
        Self::new(StagingLimits::with_limits(per_job_max, global_max, ttl_ms))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, StagingState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Drops every job entry idle for at least `ttl_ms` at `now_ms`,
    /// returning the bytes removed from the global total.
    fn evict_expired(state: &mut StagingState, ttl_ms: u64, now_ms: u64) {
        let expired: Vec<String> = state
            .jobs
            .iter()
            .filter_map(|(job_id, entry)| {
                (now_ms.saturating_sub(entry.last_touch_ms) >= ttl_ms).then_some(job_id.clone())
            })
            .collect();
        for job_id in expired {
            if let Some(entry) = state.jobs.remove(&job_id) {
                state.total = state.total.saturating_sub(entry.bytes);
            }
        }
    }

    /// Reserves `bytes` for `job_id` owned by `node_id` under
    /// `lease_epoch` at `now_ms`.
    ///
    /// Returns the reservation token, or `None` (without mutating any
    /// accounting or touch time) when:
    /// * the carried epoch is older than the live entry's epoch (a stale
    ///   lease must never roll a newer lease's accounting backwards);
    /// * the live entry has the same epoch but a different owner node (the
    ///   non-owner race: no touch, no byte change);
    /// * the addition would exceed the per-job or global cap or overflow.
    ///
    /// A newer epoch drops the stale entry's bytes first and the new entry
    /// mints a fresh generation; accumulations into a live entry share its
    /// generation.
    pub fn reserve(
        &self,
        job_id: &str,
        node_id: &str,
        lease_epoch: u64,
        bytes: u64,
        now_ms: u64,
    ) -> Option<StagingReservation> {
        let mut state = self.lock();
        Self::evict_expired(&mut state, self.limits.ttl_ms, now_ms);

        if let Some(entry) = state.jobs.get(job_id) {
            if entry.lease_epoch > lease_epoch {
                // Stale epoch against a live newer lease: no mutation at all.
                return None;
            }
            if entry.lease_epoch == lease_epoch && entry.node_id != node_id {
                // Same epoch, different authenticated node: the lease epoch is
                // owned by exactly one node. Reject without touching the
                // owner's accounting or last_touch.
                return None;
            }
            if entry.lease_epoch < lease_epoch
                && let Some(stale) = state.jobs.remove(job_id)
            {
                // A newer lease epoch means the previous lease's staging is
                // stale: drop its bytes before counting the new reservation.
                state.total = state.total.saturating_sub(stale.bytes);
            }
        }

        let used = state.jobs.get(job_id).map_or(0, |entry| entry.bytes);
        let next_job = used.checked_add(bytes)?;
        let next_total = state.total.checked_add(bytes)?;
        if next_job > self.limits.per_job_max || next_total > self.limits.global_max {
            // Rejected: no insert, no byte change, no last_touch update.
            return None;
        }
        state.total = next_total;
        // Accumulating into the live entry keeps its generation; a freshly
        // created entry (first reserve / post-eviction / epoch rollover)
        // mints the next monotonic generation.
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
        // The cap arithmetic above already validated `next_job`; fold the
        // slice into the cached total and the seq-keyed pending map.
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

    /// Releases a previously reserved slice after a CAS write failure or a
    /// verified duplicate that never wrote. The exact seq-keyed pending slice
    /// is subtracted only if the live entry is still the exact generation
    /// incarnation the token was minted for; a replacement entry (TTL
    /// eviction, epoch rollover) is untouched.
    pub fn release(&self, reservation: &StagingReservation) {
        let mut state = self.lock();
        let (freed, remove_entry): (u64, bool) = {
            let Some(entry) = state.jobs.get_mut(&reservation.job_id) else {
                return;
            };
            if entry.generation != reservation.generation {
                return;
            }
            let Some(pending_bytes) = entry.pending.remove(&reservation.seq) else {
                // Already committed/released, or a foreign token: no-op.
                return;
            };
            entry.bytes = entry.bytes.saturating_sub(pending_bytes);
            let remove_entry =
                entry.bytes == 0 && entry.pending.is_empty() && entry.committed_staged.is_empty();
            (pending_bytes, remove_entry)
        };
        state.total = state.total.saturating_sub(freed);
        if remove_entry {
            state.jobs.remove(&reservation.job_id);
        }
    }

    /// Moves a successfully written reservation's pending slice into the
    /// committed-digest map. The newly committed bytes stay charged until the
    /// checkpoint that pins this digest's closure calls
    /// [`StagingBudget::retire_digests`].
    ///
    /// Replacement refund semantics (PR#399 R7 P1-3, issue #468): committing
    /// under a digest that already has a committed charge — a repair PUT of a
    /// corrupted on-disk object that reserves a fresh slice for the same bytes
    /// and commits it under the SAME digest key — supersedes the previous
    /// `committed_staged` entry. The superseded byte charge is refunded from
    /// `entry.bytes` inside the job entry and from `state.total` after the
    /// entry borrow ends, so the job is charged exactly once for the live
    /// object and a later retirement cannot leak the stale `prev` in the global
    /// total. A first commit (no prior charge) leaves both totals unchanged:
    /// the pending slice was already counted at reserve time and is merely
    /// relabelled committed. Generation-guarded like [`StagingBudget::release`].
    pub fn commit_reservation(&self, reservation: &StagingReservation, digest: Digest) {
        let mut state = self.lock();
        // PR#399 R7 P1-3: a repair PUT of a corrupted on-disk object reserves a
        // fresh slice for the same bytes and commits it under the SAME digest
        // key. The insert supersedes the previous committed charge; that `prev`
        // must be refunded from the per-job total here and from the global
        // total after the entry borrow ends, otherwise the job is charged twice
        // and a later retirement leaves the stale `prev` leaking in
        // `state.total` (the entry's bytes never return to zero).
        let superseded: Option<u64> = {
            let Some(entry) = state.jobs.get_mut(&reservation.job_id) else {
                return;
            };
            if entry.generation != reservation.generation {
                return;
            }
            let Some(pending_bytes) = entry.pending.remove(&reservation.seq) else {
                return;
            };
            let superseded = entry.committed_staged.insert(digest, pending_bytes);
            if let Some(prev) = superseded {
                entry.bytes = entry.bytes.saturating_sub(prev);
            }
            superseded
        };
        if let Some(prev) = superseded {
            state.total = state.total.saturating_sub(prev);
        }
    }

    /// Frees the staging bytes charged to the digests of a checkpoint's fully
    /// verified closure after the checkpoint commits durably.
    ///
    /// `pre_commit_generation` is the generation captured immediately before
    /// the ledger checkpoint call. The entry is touched only when it is still
    /// the exact owner `(node_id, lease_epoch)` incarnation and its generation
    /// is no newer than the captured one: a TTL replacement or epoch
    /// rollover that raced the checkpoint mints a newer generation and must
    /// survive untouched. Digests not currently charged (dedup uploads,
    /// objects published by another process, already retired) are ignored.
    pub fn retire_digests(
        &self,
        job_id: &str,
        node_id: &str,
        lease_epoch: u64,
        pre_commit_generation: u64,
        digests: &HashSet<Digest>,
    ) {
        let mut state = self.lock();
        let (freed, remove_entry): (u64, bool) = {
            let Some(entry) = state.jobs.get_mut(job_id) else {
                return;
            };
            if entry.node_id != node_id
                || entry.lease_epoch != lease_epoch
                || entry.generation > pre_commit_generation
            {
                return;
            }
            let mut freed = 0u64;
            for digest in digests {
                if let Some(bytes) = entry.committed_staged.remove(digest) {
                    freed = freed.saturating_add(bytes);
                }
            }
            if freed == 0 {
                return;
            }
            entry.bytes = entry.bytes.saturating_sub(freed);
            let remove_entry =
                entry.bytes == 0 && entry.pending.is_empty() && entry.committed_staged.is_empty();
            (freed, remove_entry)
        };
        state.total = state.total.saturating_sub(freed);
        if remove_entry {
            state.jobs.remove(job_id);
        }
    }

    /// Current total charged bytes (pending + committed-staged) for one job
    /// entry, or 0 when the job has no live budget entry. Observability hook
    /// for the PR#399 R5 full-lineage retire integration assertion.
    pub fn charged_bytes_for_job(&self, job_id: &str) -> u64 {
        self.lock().jobs.get(job_id).map_or(0, |entry| entry.bytes)
    }

    /// Clears only the exact `(job_id, node_id, lease_epoch)` entry. Used when
    /// the ledger refuses a CAS/checkpoint call with a terminal fencing
    /// status (`lease_fenced`, `unknown_node`, `revoked`): the refusing
    /// identity/epoch is dead, but the job's current owner (a different node
    /// or a newer epoch) must keep its accounting.
    pub fn clear_job_owner_epoch(&self, job_id: &str, node_id: &str, lease_epoch: u64) {
        let mut state = self.lock();
        if let Some(entry) = state.jobs.get(job_id)
            && entry.node_id == node_id
            && entry.lease_epoch == lease_epoch
        {
            let entry = state.jobs.remove(job_id).expect("entry present");
            state.total = state.total.saturating_sub(entry.bytes);
        }
    }

    /// Generation of the live entry owned by `(node_id, lease_epoch)` for
    /// `job_id`; `0` when no such entry exists (generations start at 1).
    pub(crate) fn generation_for_owner(
        &self,
        job_id: &str,
        node_id: &str,
        lease_epoch: u64,
    ) -> u64 {
        self.lock()
            .jobs
            .get(job_id)
            .filter(|entry| entry.node_id == node_id && entry.lease_epoch == lease_epoch)
            .map_or(0, |entry| entry.generation)
    }

    #[cfg(test)]
    fn job_bytes(&self, job_id: &str) -> Option<(String, u64, u64, u64)> {
        let state = self.lock();
        state.jobs.get(job_id).map(|entry| {
            (
                entry.node_id.clone(),
                entry.lease_epoch,
                entry.bytes,
                entry.last_touch_ms,
            )
        })
    }

    #[cfg(test)]
    fn total_bytes(&self) -> u64 {
        self.lock().total
    }
}

/// Verification-aware presence classification for `/cas/have` and GET
/// fallback:
/// * a plain object must exist and hash-verify (damaged bytes are kept, not
///   removed, so a repair PUT can replace the index/object);
/// * a chunked logical file must have a decodable stored chunk index whose
///   every chunk hash/length, the concatenated whole-file SHA and the total
///   size all verify (`Store::verify_stored_chunk_index`).
///
/// Returns the verified logical byte length.
fn cas_present_verified(cas: &Store, digest: &Digest) -> Result<u64, spawn_cas::CasError> {
    if cas.has(digest) {
        let bytes = cas.read_with(digest, OnDamage::Keep)?;
        return Ok(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
    }
    cas.verify_stored_chunk_index(digest)
}

/// Structural-only validation of a PUT payload against its declared kind.
///
/// Size, self-hash and wire-decode checks run BEFORE the budget reserve so a
/// malformed body is rejected cheaply. For `chunk_index` this decodes the
/// index and binds its `file_id` to the URL digest but does NOT verify the
/// referenced chunks: the full [`Store::verify_chunk_index`] runs after the
/// reservation is taken (PR#399 R3 F1b), with the reservation released on
/// verification failure.
fn decode_cas_put_payload(
    kind: CasObjectKind,
    digest: &Digest,
    body: &[u8],
) -> Result<Option<ChunkIndex>, Answer> {
    if body.len() > CAS_MAX_OBJECT_BYTES {
        return Err(Refusal::TooLarge.into());
    }
    match kind {
        CasObjectKind::ChunkIndex => {
            let idx = ChunkIndex::decode(body).map_err(|_| BAD)?;
            if &idx.file_id != digest {
                return Err(BAD);
            }
            Ok(Some(idx))
        }
        CasObjectKind::Tree => {
            if &sha256_of(body) != digest || Tree::decode(body).is_err() {
                return Err(BAD);
            }
            Ok(None)
        }
        CasObjectKind::Snapshot => {
            if &sha256_of(body) != digest || Snapshot::decode(body).is_err() {
                return Err(BAD);
            }
            Ok(None)
        }
        CasObjectKind::Commit => {
            if &sha256_of(body) != digest || CommitV2::decode(body).is_err() {
                return Err(BAD);
            }
            Ok(None)
        }
        CasObjectKind::Blob | CasObjectKind::Chunk => {
            if &sha256_of(body) != digest {
                return Err(BAD);
            }
            Ok(None)
        }
    }
}

/// Reads the bytes a CAS GET serves for `digest`, identical to
/// [`Gateway::handle_cas_object_get`]: a whole stored object first, then
/// the raw `spawn-chunks-v1` chunk-index bytes fallback for chunked files.
///
/// `on_damage` selects the verification-damage policy: the single-object
/// GET keeps the historical [`OnDamage::Remove`] (a corrupt slot is unlinked
/// so the next use is a miss and refetches it); the SCB1 `batch-get` path
/// passes [`OnDamage::Keep`], because a read-only batch query must never
/// unlink a corrupt object from disk (matching `cas_present_verified`).
/// With `Keep`, a hash mismatch is mapped to `Ok(None)` so the batch emits
/// status `0` — indistinguishable from a missing digest and without
/// deleting the damaged evidence.
///
/// Returns `Ok(Some(bytes))` when either read succeeds, `Ok(None)` when both
/// report not-found (the caller maps that to a 404 for the single GET or to
/// a `not_found` batch record), and `Err(Answer)` for a storage failure
/// (`503 busy`). Batch handlers map a per-entry `Err`/`None` to status `0`
/// so an unauthorized, missing or corrupt digest is indistinguishable.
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
        // A Keep-read of a corrupt object leaves the file on disk; answer as
        // absent (batch status 0 / no presence oracle). The Remove path has
        // already unlinked the damage and keeps the historical Unavailable
        // mapping below.
        Err(err) if on_damage == OnDamage::Keep && err.is_mismatch() => Ok(None),
        Err(_) => Err(Refusal::Unavailable.into()),
    }
}

/// Maximum number of directory EDGES walked while verifying a checkpoint
/// closure or expanding an authorization root (PR#399 R3 F4, Go parity).
///
/// The snapshot's root tree is at edge depth `0`; every nested `Dir` entry
/// adds one edge. A chain of exactly 128 directory edges (129 tree objects
/// including the root) is accepted; 129 edges (130 trees) is rejected. The
/// walker additionally memoizes each tree's subtree height and re-checks
/// `depth + cached_height` on diamond revisits so a shared subtree reached
/// through a deeper merge cannot bypass the cap via the visited set.
pub(crate) const MAX_TREE_DEPTH: u32 = 128;

/// Verifies one tree-referenced blob and returns its verified size.
/// `verified_sizes` memoizes digest -> verified size across one closure
/// walk: a repeated digest is verified once, and the same digest appearing
/// with two different declared sizes is rejected.
fn verify_blob_present_cas(
    cas: &Store,
    digest: &Digest,
    expected_size: Option<u64>,
    verified_sizes: &mut HashMap<Digest, u64>,
) -> Result<u64, spawn_cas::CasError> {
    if let Some(cached) = verified_sizes.get(digest) {
        if let Some(want_size) = expected_size
            && *cached != want_size
        {
            return Err(spawn_cas::CasError::CorruptIndex {
                want: digest.clone(),
                reason: "tree entry declared size disagrees with the memoized verified size",
            });
        }
        return Ok(*cached);
    }
    let size = cas_present_verified(cas, digest)?;
    if let Some(want_size) = expected_size
        && size != want_size
    {
        return Err(spawn_cas::CasError::CorruptIndex {
            want: digest.clone(),
            reason: "tree entry declared size disagrees with the on-disk verified blob size",
        });
    }
    verified_sizes.insert(digest.clone(), size);
    Ok(size)
}

/// The fully verified closure of one checkpoint root: every digest the
/// provenance gate must authorize and the budget must retire.
#[derive(Debug)]
pub(crate) struct ClosureGraph {
    /// Every digest proven present and consistent while walking: the
    /// starting snapshot, its root tree, parent snapshot/commit lineages
    /// and their trees, all nested trees, file blobs, chunk indexes and
    /// chunks. Callers merge the optional bundle/tail expansions in.
    pub digests: HashSet<Digest>,
    /// The checkpoint snapshot's root tree digest (the response
    /// `tree_digest` field).
    pub root_tree: Digest,
    /// The checkpoint snapshot envelope's exact parent digest list, in
    /// envelope order (PR#399 R6 P1-3). Sent to the checkpoint SQL as
    /// `snapshot_parents` so the canonical `spawn_snapshots.parents` row and
    /// the ref journal preserve the full multi-parent lineage instead of the
    /// single `parent_snapshot_digest` column fallback.
    pub parents: Vec<Digest>,
}

/// Recursive edge-depth tree walker shared by checkpoint verification and
/// authorization-root expansion (PR#399 R3 F4).
///
/// * `depth` is the number of directory edges from the walk's seed root
///   tree (seed = 0); the entry guard rejects `depth > MAX_TREE_DEPTH`.
/// * `heights` memoizes a fully walked tree's longest dir-edge chain below
///   it (leaf/file-only tree = 0, dir tree = 1 + max child height). On a
///   memoized diamond revisit the cap is re-checked as
///   `depth + cached_height <= MAX_TREE_DEPTH`.
/// * `active` is the current DFS path; a tree already on it is a cycle and
///   fails closed.
fn visit_tree_edges(
    cas: &Store,
    tree_digest: &Digest,
    depth: u32,
    graph: &mut HashSet<Digest>,
    sizes: &mut HashMap<Digest, u64>,
    heights: &mut HashMap<Digest, u32>,
    active: &mut HashSet<Digest>,
) -> Result<u32, spawn_cas::CasError> {
    if depth > MAX_TREE_DEPTH {
        return Err(spawn_cas::CasError::BadFormat(
            "tree closure exceeds 128 directory edges",
        ));
    }
    if let Some(&cached_height) = heights.get(tree_digest) {
        // Diamond revisit through a different (possibly deeper) path: the
        // cached height describes this tree's own subtree, so the combined
        // path must still fit the edge cap.
        if depth.saturating_add(cached_height) > MAX_TREE_DEPTH {
            return Err(spawn_cas::CasError::BadFormat(
                "tree closure exceeds 128 directory edges on a diamond revisit",
            ));
        }
        return Ok(cached_height);
    }
    if !active.insert(tree_digest.clone()) {
        return Err(spawn_cas::CasError::BadFormat("cycle detected in tree DAG"));
    }
    graph.insert(tree_digest.clone());
    let tree = cas.read_tree(tree_digest)?;
    let mut height = 0u32;
    for entry in &tree.entries {
        let id = Digest::from_raw_sha256(entry.id);
        match entry.kind {
            TreeEntryKind::Dir => {
                let child_height =
                    visit_tree_edges(cas, &id, depth + 1, graph, sizes, heights, active)?;
                height = height.max(child_height.saturating_add(1));
            }
            TreeEntryKind::File | TreeEntryKind::Executable | TreeEntryKind::Symlink => {
                verify_blob_present_cas(cas, &id, Some(entry.size), sizes)?;
                // Expand the blob's chunk index and chunks into the graph so
                // the provenance gate and budget retirement cover them.
                collect_authorized_blob(cas, &id, graph)?;
            }
            TreeEntryKind::Gitlink => {}
        }
    }
    active.remove(tree_digest);
    heights.insert(tree_digest.clone(), height);
    Ok(height)
}

/// Walks the entire Merkle DAG under `snapshot_digest` and returns its
/// verified [`ClosureGraph`]. The root tree is walked at edge depth 0;
/// parent snapshots/commits are collected and their trees walked as
/// independent depth-0 roots. Every referenced tree/blob/chunk-index/chunk
/// is verified; nested directories beyond [`MAX_TREE_DEPTH`], diamond
/// bypasses, cycles and any missing/corrupt object fail the checkpoint with
/// `400 bad_request`.
pub(crate) fn verify_snapshot_closure(
    cas: &Store,
    snapshot_digest: &Digest,
) -> Result<ClosureGraph, Answer> {
    let snapshot = cas.read_merkle_snapshot(snapshot_digest).map_err(|_| BAD)?;
    let mut graph = ClosureGraph {
        digests: HashSet::new(),
        root_tree: snapshot.tree.clone(),
        parents: snapshot.parents.clone(),
    };
    graph.digests.insert(snapshot_digest.clone());
    graph.digests.insert(snapshot.tree.clone());
    let mut sizes: HashMap<Digest, u64> = HashMap::new();
    let mut heights: HashMap<Digest, u32> = HashMap::new();
    let mut active: HashSet<Digest> = HashSet::new();
    visit_tree_edges(
        cas,
        &snapshot.tree,
        0,
        &mut graph.digests,
        &mut sizes,
        &mut heights,
        &mut active,
    )
    .map_err(|_| BAD)?;

    // Parent lineage: each parent is a `spawn-snapshot-v1` or a commit
    // envelope. Its tree is an independent closure root at edge depth 0;
    // its own parents are recorded for the gate/retire set.
    for parent in &snapshot.parents {
        graph.digests.insert(parent.clone());
        if let Ok(parent_snapshot) = cas.read_merkle_snapshot(parent) {
            graph.digests.insert(parent_snapshot.tree.clone());
            visit_tree_edges(
                cas,
                &parent_snapshot.tree,
                0,
                &mut graph.digests,
                &mut sizes,
                &mut heights,
                &mut active,
            )
            .map_err(|_| BAD)?;
            for grandparent in &parent_snapshot.parents {
                graph.digests.insert(grandparent.clone());
            }
        } else {
            let commit = cas.get_commit_object(parent).map_err(|_| BAD)?;
            let tree = commit.tree().clone();
            graph.digests.insert(tree.clone());
            visit_tree_edges(
                cas,
                &tree,
                0,
                &mut graph.digests,
                &mut sizes,
                &mut heights,
                &mut active,
            )
            .map_err(|_| BAD)?;
            for grandparent in commit.parents() {
                graph.digests.insert(grandparent.clone());
            }
        }
    }
    Ok(graph)
}

/// Adds a file blob digest and, for a chunked logical file, its chunk index
/// and every chunk digest to `out`. This is the authorization-side twin of
/// `spawn_cas::gc_fence::collect_blob_root` (same index detection and
/// expansion), so GC roots and read grants cover exactly the same graph.
fn collect_authorized_blob(
    cas: &Store,
    blob: &Digest,
    out: &mut HashSet<Digest>,
) -> Result<(), spawn_cas::CasError> {
    out.insert(blob.clone());
    if cas.chunk_index_path(blob).is_file() {
        let index = cas.read_chunk_index(blob)?;
        for chunk in &index.chunks {
            out.insert(chunk.id.clone());
        }
    }
    Ok(())
}

/// Maximum number of DISTINCT snapshot/commit lineage objects expanded from
/// one authorization root (PR#399 R4 Fix 1). [`MAX_TREE_DEPTH`] bounds the
/// directory-EDGE depth of each root tree; this cap bounds the ancestor
/// CHAIN length (snapshot -> parent snapshot/commit -> ...) so a thousands-
/// deep lineage cannot drive unbounded traversal/CPU. A chain reaching the
/// cap fails closed with [`spawn_cas::CasError::BadFormat`]; the checkpoint
/// gate maps that to a signed 400 and the grant-view cache treats the root
/// as unprovable (no closures granted).
pub(crate) const MAX_LINEAGE_SNAPSHOTS: usize = 1_024;

/// Expands one ledger-declared authorization root into every digest
/// reachable through its Merkle closure: the root itself, commit/snapshot
/// trees (and parent lineage), nested trees walked with the same edge-depth,
/// height-memo and cycle rules as checkpoint verification, file blobs,
/// chunk indexes and chunks. A root that is neither a tree nor a
/// snapshot/commit envelope is treated as a standalone plain/chunked blob
/// (PR#399 R3 F5b: bundle/tail roots expand their index and chunks).
/// Returns an error (fail-closed) when any object is unreadable,
/// undecodable or the depth/lineage cap is exceeded.
fn expand_root_closure(cas: &Store, root: &Digest) -> Result<HashSet<Digest>, spawn_cas::CasError> {
    let mut out = HashSet::new();
    out.insert(root.clone());
    let mut sizes: HashMap<Digest, u64> = HashMap::new();
    let mut heights: HashMap<Digest, u32> = HashMap::new();
    let mut active: HashSet<Digest> = HashSet::new();
    let mut seed_trees: Vec<Digest> = Vec::new();
    let mut lineage: Vec<Digest> = Vec::new();

    if cas.read_tree(root).is_ok() {
        // The root is itself a `spawn-tree-v1`.
        seed_trees.push(root.clone());
    } else if let Ok(snapshot) = cas.read_merkle_snapshot(root) {
        // The root is a `spawn-snapshot-v1` checkpoint root.
        out.insert(snapshot.tree.clone());
        seed_trees.push(snapshot.tree);
        lineage.extend(snapshot.parents);
    } else if let Ok(commit) = cas.get_commit_object(root) {
        // A `spawn-snapshot-v1` Git envelope or `spawn-commit-v2`.
        out.insert(commit.tree().clone());
        seed_trees.push(commit.tree().clone());
        lineage.extend(commit.parents().iter().cloned());
    } else {
        // Standalone blob or chunked logical file (context bundle /
        // transcript tail / raw chunk): expand itself plus its chunk index
        // and every chunk digest.
        //
        // PR#399 R5 P1-5: a ledger-listed root whose object (or chunk index)
        // has not arrived yet must FAIL here rather than cache the singleton
        // `{root}` closure. `closure_arc` only caches `Ok` expansions, so the
        // later out-of-band/observed publish re-expands the full graph; the
        // poisoned singleton would otherwise authorize the root GET while
        // denying every chunk GET for the whole cache lifetime.
        if !cas.has_blob(root) {
            return Err(spawn_cas::CasError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("CAS root {root} has neither object nor chunk index"),
            )));
        }
        collect_authorized_blob(cas, root, &mut out)?;
        return Ok(out);
    }

    // Parent lineage is a graph, not a chain: dedupe while expanding and
    // walk each parent's tree at edge depth 0. A distinct-lineage counter
    // enforces [`MAX_LINEAGE_SNAPSHOTS`] so a pathological ancestor chain
    // fails closed instead of traversing unbounded depth.
    let mut seen_lineage: HashSet<Digest> = HashSet::new();
    let mut lineage_visited = 0usize;
    while let Some(parent) = lineage.pop() {
        if !seen_lineage.insert(parent.clone()) {
            continue;
        }
        lineage_visited = lineage_visited.saturating_add(1);
        if lineage_visited > MAX_LINEAGE_SNAPSHOTS {
            return Err(spawn_cas::CasError::BadFormat(
                "snapshot ancestor lineage exceeds the 1024-object cap",
            ));
        }
        out.insert(parent.clone());
        if let Ok(parent_snapshot) = cas.read_merkle_snapshot(&parent) {
            out.insert(parent_snapshot.tree.clone());
            seed_trees.push(parent_snapshot.tree);
            lineage.extend(parent_snapshot.parents);
        } else if let Ok(parent_commit) = cas.get_commit_object(&parent) {
            out.insert(parent_commit.tree().clone());
            seed_trees.push(parent_commit.tree().clone());
            lineage.extend(parent_commit.parents().iter().cloned());
        } else {
            // PR#399 R6 P1-6: a lineage ancestor that decodes as neither a
            // snapshot nor a commit and has no blob/chunk-index object is a
            // broken or not-yet-arrived graph. Fail closed with NotFound
            // BEFORE collecting: `closure_arc` caches only Ok expansions, so
            // the absent ancestor yields no closure (the root is denied) and
            // a later out-of-band/observed publish re-expands the full graph.
            if !cas.has_blob(&parent) {
                return Err(spawn_cas::CasError::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("CAS ancestor {parent} has neither object nor chunk index"),
                )));
            }
            collect_authorized_blob(cas, &parent, &mut out)?;
        }
    }

    for tree in seed_trees {
        visit_tree_edges(
            cas,
            &tree,
            0,
            &mut out,
            &mut sizes,
            &mut heights,
            &mut active,
        )?;
    }
    Ok(out)
}

/// Idle TTL for process-local job grants: a grant untouched for this long
/// is evicted on the next access; the ledger remains the authority and the
/// next authenticated call re-derives the roots.
pub(crate) const JOB_GRANT_TTL_MS: u64 = 600_000;
/// Maximum number of tracked `(job, lease_epoch)` grants; past it the
/// least-recently-touched grant is evicted.
pub(crate) const MAX_TRACKED_JOBS: usize = 1_024;
/// Maximum number of cached root closures. At the cap the single
/// least-recently-used root is evicted incrementally (issue #468) instead of
/// clearing the whole cache; Arc-shared sets held by in-flight views stay alive
/// until those views drop. A structural write/checkpoint still clears the
/// cache wholesale because structural envelopes change how roots are
/// interpreted (see [`JobGrants::invalidate_closure`]).
pub(crate) const MAX_CACHED_ROOTS: usize = 2_048;
/// A closure larger than this many digests is expanded for the current view
/// but never cached.
pub(crate) const MAX_CACHED_CLOSURE_DIGESTS: usize = 262_144;
/// Hard budget on the SUM of digests held across every cached root closure.
///
/// [`MAX_CACHED_ROOTS`] and [`MAX_CACHED_CLOSURE_DIGESTS`] alone admit
/// `2_048 * 262_144` (~537M) cached digests; each owned [`Digest`] plus its
/// hash-set slot costs on the order of 100 bytes, i.e. tens of GiB in the
/// worst case. This budget bounds the whole cache to the size of ONE maximal
/// closure (a few tens of MiB): inserts evict least-recently-used roots until
/// the new closure fits. Arc-shared sets held by in-flight views stay alive
/// until those views drop, exactly as with root-count eviction.
pub(crate) const MAX_TOTAL_CACHED_DIGESTS: usize = 262_144;
/// Per-job cap on process-observed upload digests retained in the grant's
/// `uploaded` set (PR#399 R5 P1-6: raised from 65_536 to 262_144 to match the
/// 3-hop/9-object-per-turn and large lineage sync shapes the R5 DR tests
/// exercise). The set is NEVER wiped on overflow: every recorded digest stays
/// authorized for the life of the grant, because a wipe would silently revoke
/// read authorization for earlier turns' objects inside the same gateway
/// process even though the ledger roots persistently cover the checkpoint
/// graph. Instead [`JobGrants::can_record_upload`] gates the FIRST observation
/// of a NEW digest before any PUT mutation: once the set holds `CAP` distinct
/// digests, further new digests are refused with HTTP 413 (the node must
/// checkpoint so the ledger roots/closures take over), while re-uploads of
/// already-tracked digests always succeed.
pub(crate) const MAX_UPLOADED_DIGESTS_PER_JOB: usize = 262_144;

/// One job's process-local CAS read grant, derived from the ledger's
/// `authorized_roots` answer plus the digests this gateway has observed the
/// job upload.
#[derive(Debug, Clone)]
struct JobGrant {
    /// Authenticated node that owns the `(job_id, lease_epoch)` lease.
    node_id: String,
    /// Root digests the ledger proves this job may read (spec-embedded
    /// snapshots, the job's base-commit snapshot, all five checkpoint columns,
    /// and the same categories for a `recovered_from_job_id` parent job).
    roots: Arc<HashSet<Digest>>,
    /// Digests this node has successfully PUT (or dedup-confirmed) through
    /// this gateway process; authorizes freshly uploaded objects before any
    /// checkpoint commits.
    uploaded: Arc<HashSet<Digest>>,
    /// Digests with an in-flight [`UploadSlot`] reservation (PR#399 R6
    /// P1-7), mapped to the number of outstanding slots for that digest.
    /// The cap counts distinct pending digests not yet in `uploaded`, so
    /// concurrent PUTs of brand-new digests are bounded against the same
    /// [`MAX_UPLOADED_DIGESTS_PER_JOB`] ceiling instead of each racing the
    /// pre-write gate and overshooting it. A slot's `commit` moves the
    /// digest into `uploaded`; its `Drop` rolls the reservation back.
    pending_uploads: HashMap<Digest, usize>,
    /// Clock millis of the last authenticated CAS call.
    last_touch_ms: u64,
}

/// An immutable, Arc-shared authorization snapshot for ONE request batch
/// (a have batch, a GET, or a checkpoint closure gate). Every digest check
/// goes through [`JobGrantView::allows`], so a request naming hundreds of
/// digests never clones the job's root/closure sets per digest.
#[derive(Debug, Clone)]
pub(crate) struct JobGrantView {
    /// Ledger roots for the grant, shared by reference without cloning.
    roots: Arc<HashSet<Digest>>,
    /// Process-observed uploads for the grant, shared by reference without cloning.
    uploaded: Arc<HashSet<Digest>>,
    /// Arc-shared expanded root closures; each `Arc` is shared with the
    /// [`JobGrants`] closure cache.
    closures: Vec<Arc<HashSet<Digest>>>,
}

impl JobGrantView {
    /// True iff `digest` is directly rooted/uploaded for the grant or
    /// reachable through one of its cached root closures.
    pub(crate) fn allows(&self, digest: &Digest) -> bool {
        if self.roots.contains(digest) || self.uploaded.contains(digest) {
            return true;
        }
        self.closures.iter().any(|set| set.contains(digest))
    }
}

/// The bounded root-closure cache with incremental LRU eviction (issue #468).
///
/// `entries` maps a root digest to its Arc-shared expanded closure; `order`
/// lists roots most-recently-used LAST (its front is the LRU victim). A cache
/// hit touches the root to the MRU end; an insertion evicts front entries one
/// at a time only until the new closure fits under BOTH the root-count cap
/// ([`MAX_CACHED_ROOTS`]) and the total-digest budget
/// ([`MAX_TOTAL_CACHED_DIGESTS`]), rather than clearing every cached
/// expansion, so a high-concurrency fleet no longer pays a full re-expansion
/// storm at the cap. `total_digests` is the exact sum of `entries` set sizes
/// and is maintained by every mutation. Targeted invalidation
/// (`retain_containing`) and the structural `clear` keep the correctness
/// rules of [`JobGrants`].
#[derive(Debug)]
struct ClosureCache {
    entries: HashMap<Digest, Arc<HashSet<Digest>>>,
    order: VecDeque<Digest>,
    /// Sum of `set.len()` over every value in `entries`.
    total_digests: usize,
    /// Root-count cap ([`MAX_CACHED_ROOTS`] in production).
    max_roots: usize,
    /// Total-digest budget ([`MAX_TOTAL_CACHED_DIGESTS`] in production).
    max_total_digests: usize,
}

impl Default for ClosureCache {
    fn default() -> Self {
        Self::with_limits(MAX_CACHED_ROOTS, MAX_TOTAL_CACHED_DIGESTS)
    }
}

impl ClosureCache {
    /// An empty cache with explicit caps (production uses
    /// [`ClosureCache::default`]; tests inject small caps).
    fn with_limits(max_roots: usize, max_total_digests: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            total_digests: 0,
            max_roots,
            max_total_digests,
        }
    }

    /// Return the cached closure for `root` and mark it most-recently-used.
    fn get(&mut self, root: &Digest) -> Option<Arc<HashSet<Digest>>> {
        let arc = self.entries.get(root).cloned()?;
        self.touch(root);
        Some(arc)
    }

    /// Insert `root`'s expanded closure at the MRU end, evicting LRU entries
    /// one at a time until it fits under both the root-count cap and the
    /// total-digest budget. An existing entry for `root` is replaced (its
    /// old size is released first). A closure larger than the whole budget
    /// is not cached at all, matching [`MAX_CACHED_CLOSURE_DIGESTS`]; any
    /// stale entry for the same root is still dropped.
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

    /// Remove `root` (entry, recency slot and digest accounting); no-op when
    /// absent.
    fn remove(&mut self, root: &Digest) {
        if let Some(old) = self.entries.remove(root) {
            self.total_digests -= old.len();
            if let Some(position) = self.order.iter().position(|existing| existing == root) {
                self.order.remove(position);
            }
        }
    }

    /// Move `root` to the MRU end of the recency order (no-op when absent).
    fn touch(&mut self, root: &Digest) {
        if let Some(position) = self.order.iter().position(|existing| existing == root) {
            self.order.remove(position);
        }
        self.order.push_back(root.clone());
    }

    /// Targeted invalidation for a non-structural write: drop entries keyed by
    /// `digest` itself or whose expanded set contains `digest` (the new object
    /// may complete another root's graph), then drop any recency entries whose
    /// map entry was removed.
    fn retain_containing(&mut self, digest: &Digest) {
        let mut released = 0usize;
        self.entries.retain(|root, set| {
            let keep = root != digest && !set.contains(digest);
            if !keep {
                released += set.len();
            }
            keep
        });
        self.total_digests -= released;
        self.order.retain(|root| self.entries.contains_key(root));
    }

    /// Drop every cached closure and its recency order (structural write or a
    /// committed checkpoint whose fresh lineage must re-expand from disk).
    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.total_digests = 0;
    }

    /// Sum of digests across every cached closure (test assertions).
    #[cfg(test)]
    fn total_digests(&self) -> usize {
        self.total_digests
    }

    /// Recomputes the digest sum from scratch and checks the recency order
    /// mirrors the map exactly (test invariant).
    #[cfg(test)]
    fn assert_consistent(&self) {
        let recomputed: usize = self.entries.values().map(|set| set.len()).sum();
        assert_eq!(self.total_digests, recomputed, "total_digests drifted");
        assert_eq!(self.order.len(), self.entries.len(), "order/entries size");
        for root in &self.order {
            assert!(self.entries.contains_key(root), "order holds a dead root");
        }
        assert!(self.entries.len() <= self.max_roots);
        assert!(self.total_digests <= self.max_total_digests);
    }

    /// Number of cached roots (test/observability assertions).
    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg(test)]
    fn contains_key(&self, root: &Digest) -> bool {
        self.entries.contains_key(root)
    }
}

/// Process-local job-scoped CAS authorization state for the gateway.
///
/// The ledger is the authority for *roots* (`spawn_node_gw_cas_auth` returns
/// `authorized_roots`); this type adds process-local upload observations and
/// a cached Arc-shared expansion of each root's Merkle closure. Expansion is
/// fail-closed: a root whose closure cannot be fully proven contributes no
/// grants rather than an open-ended read. Job grants are TTL- and count-
/// bounded; the closure cache has root-count and digest-count caps.
#[derive(Debug, Default)]
pub(crate) struct JobGrants {
    /// `(job_id, lease_epoch)` -> grant.
    jobs: Mutex<HashMap<(String, u64), JobGrant>>,
    /// Root digest -> fully expanded reachable digest set (Arc-shared with
    /// the views built from it), bounded by incremental LRU eviction.
    closures: Mutex<ClosureCache>,
}

impl JobGrants {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn lock_jobs(&self) -> std::sync::MutexGuard<'_, HashMap<(String, u64), JobGrant>> {
        self.jobs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_closures(&self) -> std::sync::MutexGuard<'_, ClosureCache> {
        self.closures.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Evicts TTL-expired grants and enforces [`MAX_TRACKED_JOBS`] by
    /// dropping least-recently-touched entries. Called on every access.
    ///
    /// PR#399 R6b polish: a grant holding an uncommitted [`UploadSlot`]
    /// (`pending_uploads` non-empty) is pinned against BOTH reaping arms.
    /// The slot's `commit`/`Drop` resolves its grant by `(job, epoch)` and
    /// mutates that grant's pending map, so evicting the grant mid-PUT would
    /// silently orphan the reservation accounting (and the slot's release
    /// would become a no-op). Pinned grants are skipped until every slot
    /// commits or drops; the LRU loop then breaks cleanly when no evictable
    /// grant remains, so it can never spin.
    fn evict_jobs(jobs: &mut HashMap<(String, u64), JobGrant>, now_ms: u64) {
        let expired: Vec<(String, u64)> = jobs
            .iter()
            .filter_map(|(key, grant)| {
                (grant.pending_uploads.is_empty()
                    && now_ms.saturating_sub(grant.last_touch_ms) >= JOB_GRANT_TTL_MS)
                    .then_some(key.clone())
            })
            .collect();
        for key in expired {
            jobs.remove(&key);
        }
        while jobs.len() > MAX_TRACKED_JOBS {
            let Some(key) = jobs
                .iter()
                .filter(|(_, grant)| grant.pending_uploads.is_empty())
                .min_by_key(|(_, grant)| grant.last_touch_ms)
                .map(|(key, _)| key.clone())
            else {
                // Every over-cap grant has an in-flight upload slot; keep
                // them all rather than removing a grant a live slot references.
                break;
            };
            jobs.remove(&key);
        }
    }

    /// Records or refreshes the ledger-proven roots for an authenticated CAS
    /// call. The caller has already verified the ledger answer's signature.
    /// A note for a newer lease epoch drops the same job's older epoch
    /// grants (the epoch is the incarnation boundary).
    pub(crate) fn note_auth(
        &self,
        node_id: &str,
        job_id: &str,
        lease_epoch: u64,
        roots: HashSet<Digest>,
        now_ms: u64,
    ) {
        let mut jobs = self.lock_jobs();
        Self::evict_jobs(&mut jobs, now_ms);
        let key = (job_id.to_owned(), lease_epoch);
        let fresh_grant = JobGrant {
            node_id: node_id.to_owned(),
            roots: Arc::new(roots),
            uploaded: Arc::new(HashSet::new()),
            pending_uploads: HashMap::new(),
            last_touch_ms: now_ms,
        };
        match jobs.entry(key.clone()) {
            Entry::Occupied(mut occupied) => {
                let grant = occupied.get_mut();
                if grant.node_id == node_id {
                    // Ledger roots are authoritative and grow as checkpoints
                    // commit; keep process-local upload observations.
                    grant.roots = fresh_grant.roots;
                    grant.last_touch_ms = now_ms;
                } else {
                    // A different owner for the same key can only arise after
                    // a lease regrant at a new epoch (the key includes the
                    // epoch), so replacing the grant is the correct incarnation
                    // boundary.
                    *occupied.into_mut() = fresh_grant;
                }
            }
            Entry::Vacant(vacant) => {
                vacant.insert(fresh_grant);
            }
        }
        let older: Vec<(String, u64)> = jobs
            .keys()
            .filter(|(job, epoch)| job == job_id && *epoch < lease_epoch)
            .cloned()
            .collect();
        for old_key in older {
            jobs.remove(&old_key);
        }
    }

    /// Records a digest the job has just uploaded (or dedup-confirmed)
    /// through this gateway. Idempotent and PRESERVING (PR#399 R5 P1-6):
    /// the set grows to [`MAX_UPLOADED_DIGESTS_PER_JOB`] and is never wiped.
    /// The production PUT path now reserves an [`UploadSlot`] and commits it
    /// (PR#399 R6 P1-7); this direct recorder remains for the in-crate unit
    /// tests that seed/assert the preserved-set and cap behavior.
    #[cfg(test)]
    pub(crate) fn note_uploaded(
        &self,
        job_id: &str,
        lease_epoch: u64,
        digest: Digest,
        now_ms: u64,
    ) {
        let mut jobs = self.lock_jobs();
        Self::evict_jobs(&mut jobs, now_ms);
        let key = (job_id.to_owned(), lease_epoch);
        match jobs.entry(key) {
            Entry::Occupied(mut occupied) => {
                let grant = occupied.get_mut();
                if !grant.uploaded.contains(&digest) {
                    Arc::make_mut(&mut grant.uploaded).insert(digest);
                }
                grant.last_touch_ms = now_ms;
            }
            Entry::Vacant(vacant) => {
                // Defensive: every authenticated PUT calls note_auth first,
                // so the grant normally exists. Create the minimal grant so
                // the just-uploaded digest is readable within this request
                // family.
                vacant.insert(JobGrant {
                    node_id: String::new(),
                    roots: Arc::new(HashSet::new()),
                    uploaded: Arc::new(HashSet::from([digest])),
                    pending_uploads: HashMap::new(),
                    last_touch_ms: now_ms,
                });
            }
        }
    }

    /// Pre-write cap gate for a PUT's digest (PR#399 R5 P1-6). Returns
    /// `true` when the digest is already tracked (a re-upload/dedup, always
    /// allowed even at the cap), when the grant is missing (defensive:
    /// [`JobGrants::note_uploaded`] creates it), or when recording this NEW
    /// digest would keep the set at or below
    /// [`MAX_UPLOADED_DIGESTS_PER_JOB`]. Returns `false` only for a new
    /// digest when the set already holds the cap number of distinct digests;
    /// the handler maps that to HTTP 413 with no mutation.
    ///
    /// The production handler uses the race-safe RAII
    /// [`JobGrants::reserve_upload_slot`] (PR#399 R6 P1-7); this boolean
    /// gate stays for the in-crate cap unit test.
    #[cfg(test)]
    pub(crate) fn can_record_upload(
        &self,
        job_id: &str,
        lease_epoch: u64,
        digest: &Digest,
        now_ms: u64,
    ) -> bool {
        let mut jobs = self.lock_jobs();
        Self::evict_jobs(&mut jobs, now_ms);
        let Some(grant) = jobs.get(&(job_id.to_owned(), lease_epoch)) else {
            return true;
        };
        grant.uploaded.contains(digest) || grant.uploaded.len() < MAX_UPLOADED_DIGESTS_PER_JOB
    }

    /// Number of distinct digests currently in the grant's committed
    /// `uploaded` set (PR#399 R6 P1-7 observability hook for the gateway
    /// integration tests and the R6-5 dedup-retire acceptance).
    pub(crate) fn uploaded_len(&self, job_id: &str, lease_epoch: u64) -> usize {
        let jobs = self.lock_jobs();
        jobs.get(&(job_id.to_owned(), lease_epoch))
            .map_or(0, |grant| grant.uploaded.len())
    }

    /// Reserves one PUT slot for `digest` against the per-job upload cap
    /// (PR#399 R6 P1-7). The reservation is inserted into
    /// `pending_uploads` BEFORE any payload decode/capacity/CAS work, so
    /// concurrent PUTs of distinct new digests count against the same
    /// [`MAX_UPLOADED_DIGESTS_PER_JOB`] ceiling atomically: the cap check
    /// and the pending insertion happen under one jobs mutex hold.
    ///
    /// Cap arithmetic (zero mutation on refusal):
    /// `already_tracked = uploaded.contains(d) || pending.contains_key(d)`;
    /// for a genuinely new digest, `distinct_new_pending` is the number of
    /// pending keys not yet in `uploaded`; the reservation is refused when
    /// `uploaded.len() + distinct_new_pending >= CAP`. An absent grant is
    /// created minimal (the authenticated PUT path normally has a
    /// `note_auth` grant first). A returned [`UploadSlot`] must be
    /// [`UploadSlot::commit`]ed on success; dropping it uncommitted rolls
    /// the pending refcount back.
    pub(crate) fn reserve_upload_slot(
        &self,
        job_id: &str,
        lease_epoch: u64,
        digest: &Digest,
        now_ms: u64,
    ) -> Option<UploadSlot<'_>> {
        let mut jobs = self.lock_jobs();
        Self::evict_jobs(&mut jobs, now_ms);
        let key = (job_id.to_owned(), lease_epoch);
        if !jobs.contains_key(&key) {
            jobs.insert(
                key.clone(),
                JobGrant {
                    node_id: String::new(),
                    roots: Arc::new(HashSet::new()),
                    uploaded: Arc::new(HashSet::new()),
                    pending_uploads: HashMap::new(),
                    last_touch_ms: now_ms,
                },
            );
        }
        let grant = jobs.get_mut(&key).expect("grant was just inserted");
        grant.last_touch_ms = now_ms;
        let already_tracked =
            grant.uploaded.contains(digest) || grant.pending_uploads.contains_key(digest);
        if already_tracked {
            // Another outstanding slot for the same digest (a concurrent
            // duplicate PUT, or a re-upload of a committed digest): hold one
            // more pending reference; commit/rollback each release it.
            *grant.pending_uploads.entry(digest.clone()).or_insert(0) += 1;
        } else {
            let distinct_new_pending = grant
                .pending_uploads
                .keys()
                .filter(|pending| !grant.uploaded.contains(*pending))
                .count();
            if grant.uploaded.len().saturating_add(distinct_new_pending)
                >= MAX_UPLOADED_DIGESTS_PER_JOB
            {
                return None;
            }
            grant.pending_uploads.insert(digest.clone(), 1);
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

    /// Commits a slot: the digest becomes a preserved upload observation and
    /// the slot's pending reference is released (removing the key when the
    /// last outstanding slot for that digest finishes).
    fn complete_upload_slot(&self, job_id: &str, lease_epoch: u64, digest: &Digest, now_ms: u64) {
        let mut jobs = self.lock_jobs();
        let Some(grant) = jobs.get_mut(&(job_id.to_owned(), lease_epoch)) else {
            return;
        };
        grant.last_touch_ms = now_ms;
        if !grant.uploaded.contains(digest) {
            Arc::make_mut(&mut grant.uploaded).insert(digest.clone());
        }
        release_pending_ref(&mut grant.pending_uploads, digest);
    }

    /// Rolls an uncommitted slot back: releases its pending reference
    /// without recording the digest as uploaded.
    fn rollback_upload_slot(&self, job_id: &str, lease_epoch: u64, digest: &Digest) {
        let mut jobs = self.lock_jobs();
        let Some(grant) = jobs.get_mut(&(job_id.to_owned(), lease_epoch)) else {
            return;
        };
        release_pending_ref(&mut grant.pending_uploads, digest);
    }

    /// Removes the digests a committed checkpoint has just retired from the
    /// grant's process-local `uploaded` set (PR#399 R5 P1-4). The checkpoint
    /// SQL now persistently exposes the whole pinned graph as
    /// `authorized_roots`, so read authorization no longer depends on these
    /// observations; dropping them keeps the set bounded to live,
    /// not-yet-checkpointed uploads.
    pub(crate) fn retire_uploaded(
        &self,
        job_id: &str,
        lease_epoch: u64,
        digests: &HashSet<Digest>,
    ) {
        let mut jobs = self.lock_jobs();
        let Some(grant) = jobs.get_mut(&(job_id.to_owned(), lease_epoch)) else {
            return;
        };
        if !grant.uploaded.is_empty() && !digests.is_empty() {
            let uploaded = Arc::make_mut(&mut grant.uploaded);
            for digest in digests {
                uploaded.remove(digest);
            }
        }
    }

    /// Drops cached root closures that may predate a newly stored object
    /// (PR#399 R5 P1-5).
    ///
    /// With `structural == false` (a chunk index or plain blob PUT), evict
    /// only cache entries keyed by `digest` itself or whose expanded set
    /// contains `digest` (the new object may complete another root's graph).
    /// With `structural == true` (a Tree/Snapshot/Commit PUT or a committed
    /// checkpoint that pins a fresh lineage), clear the whole closure cache:
    /// structural envelopes change how roots are interpreted and the
    /// checkpoint's new ledger roots must re-expand from disk. Arc-shared
    /// sets already held by in-flight views stay alive until those views
    /// drop.
    pub(crate) fn invalidate_closure(&self, digest: &Digest, structural: bool) {
        let mut closures = self.lock_closures();
        if structural {
            closures.clear();
            return;
        }
        closures.retain_containing(digest);
    }

    /// Drops the exact `(job_id, lease_epoch)` grant, but only when the grant
    /// is owned by `node_id`. Used by the terminal refusal path
    /// (`lease_fenced`, `unknown_node`, `revoked`) alongside the exact-epoch
    /// staging clear.
    ///
    /// PR#399 R7 P1-2: the grants map is keyed by `(job_id, lease_epoch)`
    /// alone while each [`JobGrant`] carries its owning `node_id`. A verified
    /// refusal from a DIFFERENT node that names the same `(job, epoch)` (the
    /// cross-node fence probe) must not remove the lease owner's grant; the
    /// adjacent staging clear (`clear_job_owner_epoch`) is already
    /// node-exact, and this removal now matches it. Grants created by the
    /// defensive slot/recorder paths without an authenticated `note_auth`
    /// carry an empty owner and are only removed by an empty-node caller
    /// (the in-crate unit call sites).
    pub(crate) fn forget_job(&self, node_id: &str, job_id: &str, lease_epoch: u64) {
        let mut jobs = self.lock_jobs();
        let key = (job_id.to_owned(), lease_epoch);
        if jobs.get(&key).is_some_and(|grant| grant.node_id == node_id) {
            jobs.remove(&key);
        }
    }

    /// Returns the Arc-shared cached closure expansion of `root`, expanding
    /// and caching on miss. `None` means the closure could not be fully
    /// proven; callers deny the unprovable subtree. Oversized closures are
    /// returned but not cached; the root cache enforces its entry cap with
    /// incremental LRU eviction (issue #468).
    fn closure_arc(&self, cas: &Store, root: &Digest) -> Option<Arc<HashSet<Digest>>> {
        {
            let mut closures = self.lock_closures();
            if let Some(cached) = closures.get(root) {
                return Some(cached);
            }
        }
        let expanded = expand_root_closure(cas, root).ok()?;
        let arc = Arc::new(expanded);
        if arc.len() > MAX_CACHED_CLOSURE_DIGESTS {
            return Some(arc);
        }
        let mut closures = self.lock_closures();
        closures.insert(root.clone(), Arc::clone(&arc));
        Some(arc)
    }

    /// Builds the single authorization view for one request batch. An
    /// unknown/expired grant yields an empty view that denies everything
    /// (fail-closed). Access slides the grant's TTL touch.
    pub(crate) fn view(
        &self,
        cas: &Store,
        job_id: &str,
        lease_epoch: u64,
        now_ms: u64,
    ) -> JobGrantView {
        let (roots, uploaded) = {
            let mut jobs = self.lock_jobs();
            Self::evict_jobs(&mut jobs, now_ms);
            let Some(grant) = jobs.get_mut(&(job_id.to_owned(), lease_epoch)) else {
                let empty = Arc::new(HashSet::new());
                return JobGrantView {
                    roots: Arc::clone(&empty),
                    uploaded: empty,
                    closures: Vec::new(),
                };
            };
            grant.last_touch_ms = now_ms;
            (Arc::clone(&grant.roots), Arc::clone(&grant.uploaded))
        };
        let mut closures = Vec::with_capacity(roots.len());
        for root in roots.iter() {
            if let Some(arc) = self.closure_arc(cas, root) {
                closures.push(arc);
            }
        }
        JobGrantView {
            roots,
            uploaded,
            closures,
        }
    }
}

/// Releases one outstanding slot reference for `digest` in a grant's
/// pending map, removing the key at zero.
fn release_pending_ref(pending: &mut HashMap<Digest, usize>, digest: &Digest) {
    if let Some(count) = pending.get_mut(digest) {
        *count = count.saturating_sub(1);
        if *count == 0 {
            pending.remove(digest);
        }
    }
}

/// RAII per-PUT upload-cap reservation (PR#399 R6 P1-7). The slot is
/// created by [`JobGrants::reserve_upload_slot`] before the PUT body is
/// decoded and the CAS write begins. On a successful PUT the handler calls
/// [`UploadSlot::commit`], which moves the digest into the grant's preserved
/// `uploaded` set. On any early return/error the slot drops uncommitted and
/// its pending reference is rolled back, so a failed or rejected PUT never
/// consumes cap capacity.
pub(crate) struct UploadSlot<'a> {
    grants: &'a JobGrants,
    job_id: String,
    lease_epoch: u64,
    digest: Digest,
    committed: bool,
}

impl UploadSlot<'_> {
    /// Marks the PUT as durably observed: records the digest in the grant's
    /// `uploaded` set and releases the pending reservation. Consumes the
    /// slot so the `Drop` rollback cannot run afterwards.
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

impl Gateway {
    fn cas_store(&self) -> Result<&Store, Answer> {
        self.cas
            .as_deref()
            .ok_or(Answer::Refuse(Refusal::Unavailable))
    }

    /// Observability hook for integration tests: the bytes currently charged
    /// to one job's staging budget (pending + committed-staged), or 0 when
    /// no live entry exists. After a checkpoint retires the FULL pinned
    /// lineage the entry empties and is removed, so this returns 0.
    pub fn staging_charged_bytes(&self, job_id: &str) -> u64 {
        self.cas_staging.charged_bytes_for_job(job_id)
    }

    /// Observability hook for integration tests: the number of distinct
    /// digests currently in the job grant's committed process-local
    /// `uploaded` set (PR#399 R6 P1-7). After a checkpoint retires the full
    /// pinned lineage this returns 0 for the checkpoint's `(job, epoch)`.
    pub fn cas_uploaded_len(&self, job_id: &str, lease_epoch: u64) -> usize {
        self.cas_grants.uploaded_len(job_id, lease_epoch)
    }

    /// Maps a ledger CAS/checkpoint answer through the shared refusal logic
    /// and, for a *verified* refusal that means the calling lease or node
    /// identity is dead (`lease_fenced`, `unknown_node`, `revoked`), drops
    /// exactly this caller's `(job, node, epoch)` staging entry and grant.
    /// The clear is owner- and epoch-exact, so a stranger or a non-owner
    /// node's refused call can never remove the lease owner's live budget,
    /// and a valid concurrent newer lease survives.
    ///
    /// An *unverified* terminal-looking answer (e.g. the ledger's
    /// `unknown_node` body carries no public key to verify) is intentionally
    /// NOT cleared here: without a verified key the caller's identity is not
    /// proven, and the budget/grant TTLs (10 min) reclaim the stale entry.
    fn cleanup_refused_cas_lease(
        &self,
        verified: bool,
        err: Answer,
        node_id: &str,
        job_id: &str,
        lease_epoch: u64,
    ) {
        if verified
            && matches!(
                err,
                Answer::Refuse(Refusal::LeaseFenced | Refusal::UnknownNode | Refusal::Revoked)
            )
        {
            self.cas_staging
                .clear_job_owner_epoch(job_id, node_id, lease_epoch);
            self.cas_grants.forget_job(node_id, job_id, lease_epoch);
        }
    }

    /// Verifies the request signature (cache or ledger key), asks the ledger
    /// to authorize the `(node, boot, job, epoch)` CAS operation, maps the
    /// answer through [`Gateway::refused`], pins the verified key and records
    /// the ledger-declared `authorized_roots` in [`JobGrants`].
    ///
    /// This is the FIRST side-effecting step of every CAS handler (and of
    /// checkpoint, before any CAS walk): an unauthorized caller never
    /// reaches the CAS store or the checkpoint ledger.
    ///
    /// Returns the ledger's authoritative `known_snapshot_oids` map
    /// (snapshot digest -> canonical Git OID for existing
    /// `spawn_snapshots` rows among the authorized roots); the checkpoint
    /// resolver consults it before recursive projection so a host-landed
    /// or prior-checkpoint OID is never re-derived differently.
    fn authorize_cas_lease(
        &self,
        checked: &Checked<'_>,
        job_id: &str,
        lease_epoch: u64,
        write: bool,
        now: u64,
    ) -> Result<HashMap<Digest, GitOid>, Answer> {
        self.verify_cached(checked)?;
        let epoch_i64 = i64::try_from(lease_epoch).map_err(|_| BAD)?;
        let envelope = &checked.envelope;
        let mut verified = None;
        let auth_result = {
            let _auth = self.lock_node_auth(&envelope.node_id);
            let called = self.ledger(|ledger| {
                ledger.node_gw_cas_auth(
                    &envelope.node_id,
                    &envelope.boot_id,
                    job_id,
                    epoch_i64,
                    write,
                    |answer| {
                        let Some(key) =
                            ledger_key(answer).filter(|key| checked.verify(key).is_ok())
                        else {
                            return false;
                        };
                        verified = Some(key);
                        answer["ok"] == true
                    },
                )
            })?;
            match self.refused(&called.answer, verified.is_some(), &envelope.node_id) {
                Ok(()) => match (verified, called.committed) {
                    (Some(key), true) => {
                        self.keys.insert(&envelope.node_id, key, &envelope.boot_id);
                        Ok(called)
                    }
                    _ => Err(Answer::Refuse(Refusal::Unavailable)),
                },
                Err(err) => Err(err),
            }
        };
        let called = match auth_result {
            Ok(called) => called,
            Err(err) => {
                self.cleanup_refused_cas_lease(
                    verified.is_some(),
                    err,
                    &envelope.node_id,
                    job_id,
                    lease_epoch,
                );
                return Err(err);
            }
        };

        // Parse the ledger's job-scoped root grant. Every entry is expected
        // to be canonical `sha256:<64hex>`; anything unparseable is dropped
        // (the SQL already regex-filters the spec-path branches).
        let roots = called.answer["authorized_roots"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|value| value.as_str())
                    .filter_map(|raw| Digest::parse(raw).ok())
                    .collect::<HashSet<_>>()
            })
            .unwrap_or_default();
        // PR#399 R5 P1-3: authoritative snapshot-id -> Git-OID rows. The SQL
        // only emits canonical 40-hex OIDs keyed by canonical snapshot ids;
        // drop anything unexpected defensively.
        let known_oids = called.answer["known_snapshot_oids"]
            .as_object()
            .map(|map| {
                map.iter()
                    .filter_map(|(raw_id, value)| {
                        let digest = Digest::parse(raw_id).ok()?;
                        let oid = GitOid::parse_hex(value.as_str()?).ok()?;
                        Some((digest, oid))
                    })
                    .collect::<HashMap<_, _>>()
            })
            .unwrap_or_default();
        self.cas_grants
            .note_auth(&envelope.node_id, job_id, lease_epoch, roots, now);
        Ok(known_oids)
    }

    pub(crate) fn handle_cas_have(&self, checked: &Checked<'_>, now: u64, rid: &Rid) -> Flow {
        let req = CasHaveRequest::parse(checked.signed_body)
            .map_err(|error| Answer::Refuse(error.refusal()))?;
        let _known_oids =
            self.authorize_cas_lease(checked, &req.job_id, req.lease_epoch, false, now)?;
        let cas = self.cas_store()?;
        // ONE Arc-shared view for the whole batch: the grant's roots and
        // uploaded sets plus cached closures are resolved once.
        let view = self.cas_grants.view(cas, &req.job_id, req.lease_epoch, now);
        let mut have = Vec::new();
        let mut missing = Vec::new();
        for raw in req.digests {
            let digest = Digest::parse(&raw).map_err(|_| BAD)?;
            // Authorization first: an unauthorized digest is always reported
            // missing and never probed on disk (no presence oracle across
            // jobs/nodes). An authorized digest counts as present only when
            // it fully verifies (plain object hash, or chunk index + all
            // chunks + whole-file digest), so a corrupt index is re-fetched.
            let present = view.allows(&digest) && cas_present_verified(cas, &digest).is_ok();
            if present {
                have.push(raw);
            } else {
                missing.push(raw);
            }
        }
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
        let _known_oids =
            self.authorize_cas_lease(checked, &query.job_id, query.lease_epoch, false, now)?;
        let cas = self.cas_store()?;
        // Job-scoped authorization via one view BEFORE any disk read: a
        // digest outside this job's grant (uploaded set, ledger roots or
        // root closure) is a signed 404, indistinguishable from a genuinely
        // absent object.
        let view = self
            .cas_grants
            .view(cas, &query.job_id, query.lease_epoch, now);
        if !view.allows(digest) {
            return Err(Answer::NotFound);
        }
        // Strict GET query parity with the frozen Go client: no `kind` is
        // carried, so serve a verified whole object when present and fall
        // back to the raw `spawn-chunks-v1` index bytes for chunked files.
        // The single GET keeps the historical damage policy (Remove).
        let Some(bytes) = read_cas_get_bytes(cas, digest, OnDamage::Remove)? else {
            return Err(Answer::NotFound);
        };
        Ok(Response::bytes(200, bytes).header("Content-Type", "application/octet-stream"))
    }

    /// Shared post-authorization write pipeline for one structurally validated
    /// CAS PUT entry, used by both the single-object route and the SCB1
    /// `batch-put` route so the two paths cannot diverge in upload slots,
    /// staging accounting, ChunkIndex verification, verification-aware
    /// dedup/repair writes or closure-cache invalidation.
    ///
    /// `maybe_chunk_idx` is the decoded index from [`decode_cas_put_payload`]
    /// (`Some` only for `ChunkIndex`). Returns `Ok(true)` when a new
    /// object/index was installed and `Ok(false)` for a verified duplicate.
    /// Every failure path releases its staging slice; the RAII upload slot
    /// rolls back on drop unless [`UploadSlot::commit`] ran.
    #[allow(clippy::too_many_lines)]
    #[allow(clippy::too_many_arguments)]
    fn commit_cas_put_entry(
        &self,
        cas: &Store,
        node_id: &str,
        job_id: &str,
        lease_epoch: u64,
        digest: &Digest,
        kind: CasObjectKind,
        body: &[u8],
        maybe_chunk_idx: Option<ChunkIndex>,
        now: u64,
    ) -> Result<bool, Answer> {
        let len_u64 = u64::try_from(body.len()).map_err(|_| Answer::Refuse(Refusal::TooLarge))?;
        // PR#399 R6 P1-7: reserve the per-job observed-upload cap slot
        // BEFORE any ChunkIndex branch, staging reservation or CAS write.
        // The reservation counts concurrent in-flight distinct digests
        // atomically (the old boolean gate raced between check and record);
        // a refused new digest past MAX_UPLOADED_DIGESTS_PER_JOB is a signed
        // 413 with zero mutation. The slot commits at every successful
        // observation path below and rolls back on every early error return.
        let Some(upload_slot) =
            self.cas_grants
                .reserve_upload_slot(job_id, lease_epoch, digest, now)
        else {
            return Err(Refusal::TooLarge.into());
        };

        if kind == CasObjectKind::ChunkIndex {
            // F1b: reserve the index slice BEFORE the full candidate
            // verification against stored chunks; an unverifiable index
            // releases the slice and returns 400 with no write. In a batch,
            // earlier Chunk entries uploaded in the same request are already
            // on disk, so an intra-batch index verifies naturally.
            let Some(reservation) =
                self.cas_staging
                    .reserve(job_id, node_id, lease_epoch, len_u64, now)
            else {
                return Err(Refusal::TooLarge.into());
            };
            let idx = maybe_chunk_idx.expect("chunk index decoded");
            if cas.verify_chunk_index(digest, &idx).is_err() {
                self.cas_staging.release(&reservation);
                return Err(BAD);
            }
            // Verification-aware dedup: a stored index that decodes and
            // fully verifies is a true duplicate (`stored:false`) and its
            // slice is returned; a missing/corrupt index installs via the
            // lock-protected atomic rename (F1a), repairing even a mode-0444
            // bad inode and reporting `stored:true`.
            if cas.verify_stored_chunk_index(digest).is_ok() {
                self.cas_staging.release(&reservation);
                upload_slot.commit(now);
                return Ok(false);
            }
            if cas.put_chunk_index(NS_BLOB, &idx).is_err() {
                self.cas_staging.release(&reservation);
                return Err(Refusal::Unavailable.into());
            }
            self.cas_staging
                .commit_reservation(&reservation, digest.clone());
            upload_slot.commit(now);
            // R5 P1-5: the chunk index now exists at the logical root; any
            // cached closure for this root (or containing this digest) must
            // re-expand to include every chunk.
            self.cas_grants.invalidate_closure(digest, false);
            return Ok(true);
        }

        // Plain kinds (Blob/Chunk/Tree/Snapshot/Commit): a verification-aware
        // dedup probe BEFORE reserving preserves the "duplicate PUT costs no
        // budget slice" contract (the TTL-resume choreography relies on dedup
        // re-PUTs not refreshing or consuming the evicted entry). A corrupt
        // target fails the Keep-read probe and falls through to the
        // repair-write path. The probe is length-bounded at the incoming
        // body length (`len_u64 <= CAS_MAX_OBJECT_BYTES`): a content-addressed
        // duplicate has exactly this length, and an oversized corrupt file on
        // disk is rejected by the fstat/read cap instead of being read
        // unbounded into memory (PR#399 R4 Fix 2).
        let already_verified = cas.has(digest)
            && cas
                .read_with_bounded(digest, OnDamage::Keep, len_u64)
                .is_ok();
        if already_verified {
            upload_slot.commit(now);
            return Ok(false);
        }

        let Some(reservation) =
            self.cas_staging
                .reserve(job_id, node_id, lease_epoch, len_u64, now)
        else {
            return Err(Refusal::TooLarge.into());
        };
        // F1d: verification-aware repair write. `put_or_repair_bytes`
        // re-probes under the GC shared lock; a target that verifies is a
        // dedup `(digest, false)` (possible concurrent race), a missing or
        // corrupt target is staged, fsynced, chmod 0444 and rename-installed
        // with parent fsync as `(digest, true)`.
        let namespace = if matches!(
            kind,
            CasObjectKind::Tree | CasObjectKind::Snapshot | CasObjectKind::Commit
        ) {
            NS_TREE
        } else {
            NS_BLOB
        };
        let Ok((_, stored)) = cas.put_or_repair_hashed_bytes_with_barrier(
            namespace,
            body,
            digest,
            WriteBarrier::Immediate,
        ) else {
            self.cas_staging.release(&reservation);
            return Err(Refusal::Unavailable.into());
        };
        if stored {
            // The slice moved from pending to committed-staged; the bytes stay
            // charged until the checkpoint closure retires this digest.
            self.cas_staging
                .commit_reservation(&reservation, digest.clone());
        } else {
            // A concurrent writer installed a verifiable object first: this
            // request wrote nothing, so return the slice.
            self.cas_staging.release(&reservation);
        }
        upload_slot.commit(now);
        if stored {
            // R5 P1-5: a newly installed structural envelope (tree /
            // snapshot / commit) changes closure interpretation for every
            // root that references it, so clear the whole closure cache; a
            // plain blob/chunk only evicts entries keyed by or containing
            // its digest.
            let structural = matches!(
                kind,
                CasObjectKind::Tree | CasObjectKind::Snapshot | CasObjectKind::Commit
            );
            self.cas_grants.invalidate_closure(digest, structural);
        }
        Ok(stored)
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) fn handle_cas_object_put(
        &self,
        checked: &Checked<'_>,
        digest: &Digest,
        query: &CasObjectQuery,
        now: u64,
        rid: &Rid,
    ) -> Flow {
        let kind = query.kind.ok_or(BAD)?;
        let _known_oids =
            self.authorize_cas_lease(checked, &query.job_id, query.lease_epoch, true, now)?;
        let cas = self.cas_store()?;
        let body = checked.signed_body;
        // Hard single-object ceiling, identical to the Go client's
        // `MaxCASObjectBytes` (4 MiB). Reject BEFORE any payload decode,
        // budget reserve or CAS write so an oversized PUT leaves no disk trace.
        if body.len() > CAS_MAX_OBJECT_BYTES {
            return Err(Refusal::TooLarge.into());
        }
        let len_u64 = u64::try_from(body.len()).map_err(|_| Answer::Refuse(Refusal::TooLarge))?;
        // Structural validation (size/self-hash/wire-decode/file_id) first.
        let maybe_chunk_idx = decode_cas_put_payload(kind, digest, body)?;
        let stored = self.commit_cas_put_entry(
            cas,
            &checked.envelope.node_id,
            &query.job_id,
            query.lease_epoch,
            digest,
            kind,
            body,
            maybe_chunk_idx,
            now,
        )?;
        let resp = CasObjectPutResponse {
            v: VERSION,
            digest: digest.to_string(),
            stored,
            bytes: len_u64,
            server_time_ms: now,
        };
        Ok(self.signed(200, rid, now, json::to_vec(&resp)))
    }

    /// `POST /node/v1/cas/batch-get` (`spawn-cas-batch-v1`): the signed JSON
    /// request authorizes the lease ONCE and builds ONE grant view; the
    /// unsigned SCB1 binary answer carries one record per request digest in
    /// strict order. Unauthorized, missing or corrupt digests are status `0`
    /// (preserving PR#399's no-presence-oracle); the 16 MiB total payload
    /// cap turns the first found object that would not fit and every later
    /// digest into `2 = truncated_retry` with empty payload so the client
    /// resumes from that position.
    pub(crate) fn handle_cas_batch_get(&self, checked: &Checked<'_>, now: u64, _rid: &Rid) -> Flow {
        // The binary answer is unsigned (matching the single-object GET), so
        // `_rid` only keeps the handler shape uniform with the signed verbs.
        let req = CasBatchGetRequest::parse(checked.signed_body)
            .map_err(|error| Answer::Refuse(error.refusal()))?;
        let _known_oids =
            self.authorize_cas_lease(checked, &req.job_id, req.lease_epoch, false, now)?;
        let cas = self.cas_store()?;
        // ONE Arc-shared view for the whole batch (roots/uploaded/closures).
        let view = self.cas_grants.view(cas, &req.job_id, req.lease_epoch, now);
        // Single-buffer encoding: each found object is appended to the SCB1
        // frame and its read buffer dropped immediately, so the peak is one
        // response body (<= 16 MiB payload) plus one in-flight object
        // (<= 4 MiB) instead of every payload held twice.
        let raw_digests = req.raw_digests();
        let mut encoder = BatchGetEncoder::new(raw_digests.len());
        let mut payload_total = 0u64;
        let mut truncated = false;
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
            // batch-get is read-only: corrupt slots are reported status 0
            // but NEVER unlinked (OnDamage::Keep), unlike the single GET.
            match read_cas_get_bytes(cas, &digest, OnDamage::Keep) {
                Ok(Some(bytes)) => {
                    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
                    if payload_total.saturating_add(len) > CAS_BATCH_MAX_PAYLOAD_BYTES as u64 {
                        // Every protocol object is <= 4 MiB, so the first
                        // found object always fits and at least one `found`
                        // record is encoded when any object is present.
                        truncated = true;
                        encoder.push_truncated_retry(raw);
                    } else {
                        payload_total += len;
                        encoder.push_found(raw, &bytes);
                    }
                }
                // Missing, corrupt or an individual storage read failure:
                // status 0, indistinguishable from an unauthorized digest.
                Ok(None) | Err(_) => encoder.push_not_found(raw),
            }
        }
        let body = encoder.finish();
        Ok(Response::bytes(200, body).header("Content-Type", "application/octet-stream"))
    }

    /// `PUT /node/v1/cas/batch-put?job_id=…&lease_epoch=…`
    /// (`spawn-cas-batch-v1`): full binary framing validation and a
    /// structural `decode_cas_put_payload` pass over EVERY entry run before
    /// the single lease authorization and before any upload/staging
    /// reservation or disk mutation (`400 bad_request` on any mismatch).
    /// Entries then process strictly in order through the shared
    /// [`Gateway::commit_cas_put_entry`] pipeline; the signed JSON answer
    /// counts stored/deduped entries and summed payload bytes.
    pub(crate) fn handle_cas_batch_put(
        &self,
        checked: &Checked<'_>,
        query: &CasObjectQuery,
        now: u64,
        rid: &Rid,
    ) -> Flow {
        // 1. Full batch framing (magic, 1..=256, tags, lengths, sum, EOF).
        let batch = decode_batch_put(checked.signed_body).map_err(|_| BAD)?;
        // 2. Structural validation of every entry BEFORE any side effect.
        let mut decoded: Vec<Option<ChunkIndex>> = Vec::with_capacity(batch.entries.len());
        for entry in &batch.entries {
            let digest = Digest::from_raw_sha256(entry.digest);
            let maybe_chunk_idx = decode_cas_put_payload(entry.kind, &digest, &entry.payload)?;
            decoded.push(maybe_chunk_idx);
        }
        // 3. Authorize the lease exactly once.
        let _known_oids =
            self.authorize_cas_lease(checked, &query.job_id, query.lease_epoch, true, now)?;
        let cas = self.cas_store()?;
        let node_id = checked.envelope.node_id.clone();
        let mut stored = 0u64;
        let mut deduped = 0u64;
        let mut bytes = 0u64;
        for (entry, maybe_chunk_idx) in batch.entries.iter().zip(decoded) {
            let digest = Digest::from_raw_sha256(entry.digest);
            bytes = bytes.saturating_add(u64::try_from(entry.payload.len()).unwrap_or(u64::MAX));
            let was_stored = self.commit_cas_put_entry(
                cas,
                &node_id,
                &query.job_id,
                query.lease_epoch,
                &digest,
                entry.kind,
                &entry.payload,
                maybe_chunk_idx,
                now,
            )?;
            if was_stored {
                stored += 1;
            } else {
                deduped += 1;
            }
        }
        let resp = CasBatchPutResponse {
            v: VERSION,
            stored,
            deduped,
            bytes,
            server_time_ms: now,
        };
        Ok(self.signed(200, rid, now, json::to_vec(&resp)))
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) fn handle_checkpoint(
        &self,
        checked: &Checked<'_>,
        job_id: &str,
        now: u64,
        rid: &Rid,
    ) -> Flow {
        let req = CheckpointRequest::parse_for_job(checked.signed_body, job_id)
            .map_err(|error| Answer::Refuse(error.refusal()))?;
        // P1#4: authorize the lease FIRST — before touching the CAS store,
        // walking the closure or calling the checkpoint ledger. A stranger
        // or fenced caller gets its 401/409 even when the named snapshot does
        // not exist, and no closure walk can be used as an oracle or DoS.
        // R5 P1-3: the answer also carries the ledger's authoritative
        // snapshot->git_oid rows for the canonical projection below.
        let known_oids = self.authorize_cas_lease(checked, job_id, req.lease_epoch, true, now)?;
        let cas = self.cas_store()?;
        // F2b: hold the unified refs-journal outer lock across the closure
        // walk, blob verification, store sync, the PostgreSQL checkpoint
        // commit and the matching refs.journal append. Persistent GC takes
        // the same lock before collecting roots, so a checkpoint graph is
        // either fully journaled before a GC sweep or not yet visible to it.
        let _journal_lock = cas
            .lock_refs_journal()
            .map_err(|_| Answer::Refuse(Refusal::Unavailable))?;
        let snapshot_digest = Digest::parse(&req.snapshot).map_err(|_| BAD)?;
        let mut graph = verify_snapshot_closure(cas, &snapshot_digest)?;

        // PR#399 R4 Fix 1 — exact checkpoint <-> root-closure provenance
        // symmetry. The SQL checkpoint persists every digest below as a
        // `spawn_remote_checkpoints` column, and the ledger CAS auth later
        // exposes all five columns as `authorized_roots`; the grant view
        // expands each root with [`expand_root_closure`], i.e. the FULL
        // recursive snapshot/commit lineage plus every ancestor tree, blob,
        // chunk index and chunk. The checkpoint-time gate must walk that
        // identical closure for every persisted root BEFORE `sync_store`
        // and the SQL commit. The older `verify_snapshot_closure` walk only
        // expanded the snapshot's direct parents' trees and recorded
        // grandparents as bare digests, so a job that uploaded its own
        // chain `B3 -> B2 -> B1 -> A(victim)` could pass the gate (every B
        // digest was upload-observed), commit B3, and then inherit A's whole
        // closure through the post-commit root expansion.
        let mut provenance_digests: HashSet<Digest> = HashSet::new();
        // Column `snapshot_digest`: the root itself, `graph.root_tree` and
        // the complete recursive lineage/closure are all returned here.
        provenance_digests.extend(expand_root_closure(cas, &snapshot_digest).map_err(|_| BAD)?);

        // Columns `context_bundle_digest` / `transcript_tail_digest`:
        // recovery blobs are OPAQUE payloads (plain or chunked) and must
        // NEVER be a Merkle tree, snapshot or commit envelope. A digest
        // that decodes as any of those is a provenance spoof (e.g. a
        // `spawn-snapshot-v1` pointing at another job's tree) and fails
        // closed with BAD before any commit. Genuine opaque blobs are
        // size/presence verified and their chunk index + child chunks join
        // both the graph and the provenance set.
        let mut extra_sizes: HashMap<Digest, u64> = HashMap::new();
        for raw in [
            req.context_bundle_digest.as_deref(),
            req.transcript_tail_digest.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            let digest = Digest::parse(raw).map_err(|_| BAD)?;
            if cas.read_tree(&digest).is_ok()
                || cas.read_merkle_snapshot(&digest).is_ok()
                || cas.get_commit_object(&digest).is_ok()
            {
                return Err(BAD);
            }
            verify_blob_present_cas(cas, &digest, None, &mut extra_sizes).map_err(|_| BAD)?;
            collect_authorized_blob(cas, &digest, &mut graph.digests).map_err(|_| BAD)?;
            graph.digests.insert(digest.clone());
            provenance_digests.insert(digest.clone());
            collect_authorized_blob(cas, &digest, &mut provenance_digests).map_err(|_| BAD)?;
        }

        // Column `parent_snapshot_digest`: the request's explicit parent is
        // persisted even when the snapshot envelope's embedded parents
        // differ. The digest itself always joins the gate set; when the
        // object is present in the shared CAS (plain object or chunk index),
        // expand its FULL closure with the same recursive lineage rules. If
        // it is absent, the direct `view.allows` check below still applies
        // and any later read fails closed.
        if let Some(parent) = req.parent_snapshot.as_deref() {
            let parent_digest = Digest::parse(parent).map_err(|_| BAD)?;
            graph.digests.insert(parent_digest.clone());
            provenance_digests.insert(parent_digest.clone());
            if cas.has_blob(&parent_digest) {
                provenance_digests
                    .extend(expand_root_closure(cas, &parent_digest).map_err(|_| BAD)?);
            }
        }

        // F5a: ONE authorization view for the whole checkpoint batch.
        // Every digest in the verified graph UNION the full provenance
        // expansion of every persisted root — snapshot, recursive parent
        // lineage, trees, files, chunk indexes, chunks and recovery blobs —
        // must be ledger-rooted or observed as uploaded by THIS job/epoch.
        // Failure is a signed 400 with ZERO SQL commit (and no
        // `sync_store`), so a job cannot checkpoint another job's graph even
        // when the shared CAS dir holds every object.
        let view = self.cas_grants.view(cas, job_id, req.lease_epoch, now);
        for digest in graph.digests.iter().chain(provenance_digests.iter()) {
            if !view.allows(digest) {
                return Err(BAD);
            }
        }

        cas.sync_store()
            .map_err(|_| Answer::Refuse(Refusal::Unavailable))?;

        // PR#399 R5 P1-3: resolve the canonical Git OID for this checkpoint
        // snapshot with the exact same projection as
        // `CasMerkleStore::project_commit_object_oid` /
        // `ensure_snapshot_recorded_in_ledger`: authoritative ledger rows from
        // the auth answer win, otherwise recurse the parent lineage in order
        // (bounded by MAX_LINEAGE_SNAPSHOTS) and project V1 snapshots verbatim
        // or V2 commits through the host's compat-body synthesis. The value
        // goes into the SQL checkpoint payload; the SQL stores/returns it and
        // `checkpoint_journal_entry` mirrors it into refs.journal, so PG and
        // the journal replay agree exactly (no OidMismatch in DR reconcile).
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
            // R6 P1-3: the verified envelope's exact parent list; the SQL
            // canonicalizes it into spawn_snapshots.parents and the ref
            // journal's canonical snapshot id.
            "snapshot_parents": graph
                .parents
                .iter()
                .map(Digest::to_string)
                .collect::<Vec<_>>(),
        });
        let envelope = &checked.envelope;
        // Capture the budget incarnation immediately before the durable
        // checkpoint call; post-commit retirement only touches this exact
        // generation (a concurrent TTL replacement/rollover survives).
        let pre_commit_generation =
            self.cas_staging
                .generation_for_owner(job_id, &envelope.node_id, req.lease_epoch);
        let mut verified = None;
        let auth_result = {
            let _auth = self.lock_node_auth(&envelope.node_id);
            let called = self.ledger(|ledger| {
                ledger.node_gw_checkpoint(
                    &envelope.node_id,
                    &envelope.boot_id,
                    job_id,
                    epoch_i64,
                    &payload,
                    |answer| {
                        let Some(key) =
                            ledger_key(answer).filter(|key| checked.verify(key).is_ok())
                        else {
                            return false;
                        };
                        verified = Some(key);
                        answer["ok"] == true
                    },
                )
            })?;
            match self.refused(&called.answer, verified.is_some(), &envelope.node_id) {
                Ok(()) => match (verified, called.committed) {
                    (Some(key), true) => {
                        self.keys.insert(&envelope.node_id, key, &envelope.boot_id);
                        Ok(called)
                    }
                    _ => Err(Answer::Refuse(Refusal::Unavailable)),
                },
                Err(err) => Err(err),
            }
        };
        let called = match auth_result {
            Ok(called) => called,
            Err(err) => {
                self.cleanup_refused_cas_lease(
                    verified.is_some(),
                    err,
                    &envelope.node_id,
                    job_id,
                    req.lease_epoch,
                );
                return Err(err);
            }
        };

        let recorded_at_ms = called.answer["recorded_at_ms"].as_u64().unwrap_or(now);
        let dedup = called.answer["dedup"].as_bool().unwrap_or(false);
        if !dedup {
            // F2b: append the matching CAS journal entry from the SQL
            // answer's exact ref-log fields while still holding the outer
            // lock. PG is the durable truth; a journal append failure is
            // logged but does not fail the committed 200 — the node's
            // idempotent retry receives `dedup:true` and must not append
            // again, and the GC fence only requires pg_seq >= journal_seq,
            // so a lagging journal is safe and reconcile-able.
            match checkpoint_journal_entry(&called.answer, &snapshot_digest, now) {
                Ok(entry) => {
                    if let Err(error) = cas.append_ref_journal(&entry) {
                        eprintln!(
                            "spawn-node-gateway: refs.journal append failed after checkpoint \
                             commit job={job_id} seq={}: {error}",
                            entry.seq
                        );
                    }
                }
                Err(reason) => {
                    eprintln!(
                        "spawn-node-gateway: cannot build refs.journal entry for checkpoint \
                         job={job_id}: {reason}"
                    );
                }
            }
            // A committed checkpoint pins a fresh structural lineage: clear
            // the closure cache so subsequent views re-expand the new ledger
            // roots (including this snapshot's persisted row) from disk.
            // Only the first commit invalidates: a dedup replay names the
            // same already-pinned graph and the cache stays valid.
            self.cas_grants.invalidate_closure(&snapshot_digest, true);
        }

        // PR#399 R6 P1-5: retire the UNION of the verified graph and the
        // full provenance expansion on BOTH the first commit and a dedup
        // replay. `graph.digests` records multi-hop lineage ancestors only
        // as bare grandparent digests (the `verify_snapshot_closure` walk
        // does not insert the oldest hop's tree/file blobs), whereas
        // `provenance_digests` is the exact recursive closure the checkpoint
        // gate authorized. Retiring only `graph.digests` left the oldest
        // hop's tree and blobs charged after a same-lease 3-hop chain
        // C->B->A; the union frees every pinned object (all 9 in the R5
        // chain test).
        //
        // The retirement MUST also run on the dedup path: the identical
        // checkpoint may have been committed owner-direct (or by another
        // gateway path) before this process's POST, so the SQL answers
        // `dedup:true` while THIS process still holds the PUT staging
        // charges and upload observations. Skipping retirement on dedup
        // pinned the budget and grant set forever. The operations are
        // idempotent for the ordinary gateway retry (the first commit
        // already retired the same set).
        let retire_set: HashSet<Digest> =
            graph.digests.union(&provenance_digests).cloned().collect();
        // Drop the retired digests from the process-local upload set: the
        // committed checkpoint columns expose the whole pinned graph as
        // ledger `authorized_roots` on every later auth.
        self.cas_grants
            .retire_uploaded(job_id, req.lease_epoch, &retire_set);
        // F3: retire exactly the closure digests this checkpoint pins; only
        // the bytes recorded as committed-staged are freed.
        self.cas_staging.retire_digests(
            job_id,
            &envelope.node_id,
            req.lease_epoch,
            pre_commit_generation,
            &retire_set,
        );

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

/// Builds the [`JournalEntry`] that mirrors a newly committed checkpoint's
/// `spawn_ref_log` row from the gateway checkpoint answer (PR#399 R3 F2b).
/// The `kind` is the SQL-literal `"wip"` and the ref name/project come
/// straight from the answer so PG and the CAS journal describe the same
/// transition. `at_ms` uses the gateway request clock.
///
/// PR#399 R6 P1-3: the journal's `new_snapshot` MUST be the canonical
/// `ref_snapshot` the SQL ref row names (it may differ from the wire
/// `snapshot_digest` when the same Git content was first recorded under a
/// host V2 commit digest). The `new_snapshot` parameter is the wire
/// snapshot and is only the fallback for older/partial answers that omit
/// `ref_snapshot`.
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
    let project = answer["ref_project"]
        .as_str()
        .ok_or_else(|| "answer missing ref_project".to_owned())?
        .to_owned();
    let name = answer["ref_name"]
        .as_str()
        .ok_or_else(|| "answer missing ref_name".to_owned())?
        .to_owned();
    let old_snapshot = match answer["old_snapshot"].as_str() {
        Some(raw) if !raw.is_empty() => {
            Some(Digest::parse(raw).map_err(|error| format!("old_snapshot parse: {error}"))?)
        }
        _ => None,
    };
    let git_oid_raw = answer["git_oid"]
        .as_str()
        .ok_or_else(|| "answer missing git_oid".to_owned())?;
    let git_oid =
        GitOid::parse_hex(git_oid_raw).map_err(|error| format!("git_oid parse: {error}"))?;
    let canonical_snapshot = match answer["ref_snapshot"].as_str() {
        Some(raw) if !raw.is_empty() => {
            Digest::parse(raw).map_err(|error| format!("ref_snapshot parse: {error}"))?
        }
        _ => new_snapshot.clone(),
    };
    let at_ms = i64::try_from(now_ms).unwrap_or(i64::MAX);
    Ok(JournalEntry {
        seq,
        project,
        name,
        kind: "wip".to_owned(),
        old_snapshot,
        new_snapshot: canonical_snapshot,
        git_oid,
        at_ms,
    })
}

/// Resolves the canonical Git OID of a checkpoint snapshot root with the
/// same precedence and projection as the host ledger's
/// `ensure_snapshot_recorded_in_ledger` /
/// `CasMerkleStore::project_commit_object_oid` (PR#399 R5 P1-3):
///
/// 1. An authoritative `spawn_snapshots.git_oid` row supplied by the
///    `spawn_node_gw_cas_auth` answer (`known`) wins — the ledger is the
///    durable truth and a host-landed commit must not be re-projected
///    differently.
/// 2. A memoized projection already computed in this checkpoint call wins.
/// 3. Otherwise load the commit/snapshot envelope, recursively resolve its
///    parents in envelope order (first-parent order for ordinary commits),
///    bounded by [`MAX_LINEAGE_SNAPSHOTS`], and project:
///    - [`CommitObject::V1`] uses the snapshot's `commit_body` verbatim;
///    - [`CommitObject::V2`] is projected to a synthesized
///      [`Snapshot`] whose body is `spawn_host::cas_merkle::project_commit_git_body`
///      (the stored compat body or the deterministic ident synthesis).
///
/// The fresh `GitOidCache` is domain-separated for trees/blobs and shared
/// across the whole lineage so subtree OIDs are memoized exactly as in the
/// host projection.
fn resolve_checkpoint_git_oid(
    cas: &Store,
    root: &Digest,
    known: &HashMap<Digest, GitOid>,
    oid_cache: &mut GitOidCache,
    memo: &mut HashMap<Digest, GitOid>,
    lineage_visited: &mut usize,
) -> Result<GitOid, spawn_cas::CasError> {
    if let Some(oid) = known.get(root) {
        memo.insert(root.clone(), *oid);
        return Ok(*oid);
    }
    if let Some(oid) = memo.get(root) {
        return Ok(*oid);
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
mod staging_budget_tests {
    use super::*;
    use spawn_cas::TreeEntry;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    const NODE_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const NODE_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn budget() -> StagingBudget {
        StagingBudget::with_limits(100, 250, 10_000)
    }

    fn unit_temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "gw-cas-r2-unit-{tag}-{}-{}",
            std::process::id(),
            std::thread::current()
                .name()
                .unwrap_or("main")
                .replace(':', "-")
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp cas dir");
        dir
    }

    #[test]
    fn reserve_accumulates_and_rejects_over_cap_without_touch() {
        let b = budget();
        let t1 = b.reserve("j1", NODE_A, 1, 40, 0).expect("first reserve");
        assert_eq!(
            t1,
            StagingReservation {
                job_id: "j1".into(),
                generation: 1,
                bytes: 40,
                seq: 1,
            }
        );
        let t2 = b
            .reserve("j1", NODE_A, 1, 60, 1_000)
            .expect("second reserve");
        // Accumulations into the live entry share its generation; each
        // reservation gets its own monotonic sequence.
        assert_eq!(t2.generation, 1);
        assert_eq!(t2.bytes, 60);
        assert_eq!(t2.seq, 2);
        assert_eq!(
            b.job_bytes("j1").unwrap(),
            (NODE_A.to_string(), 1, 100, 1_000)
        );
        assert_eq!(b.total_bytes(), 100);

        // Over the per-job cap: rejected and the touch time stays at 1_000.
        assert!(b.reserve("j1", NODE_A, 1, 1, 9_000).is_none());
        assert_eq!(
            b.job_bytes("j1").unwrap(),
            (NODE_A.to_string(), 1, 100, 1_000)
        );
        assert_eq!(b.total_bytes(), 100);

        // Repeated 413-style retries never extend the TTL touch.
        assert!(b.reserve("j1", NODE_A, 1, 5, 9_999).is_none());
        assert_eq!(
            b.job_bytes("j1").unwrap(),
            (NODE_A.to_string(), 1, 100, 1_000)
        );
    }

    #[test]
    fn global_cap_is_enforced_across_jobs() {
        let b = StagingBudget::with_limits(100, 150, 10_000);
        assert!(b.reserve("j1", NODE_A, 1, 100, 0).is_some());
        assert!(b.reserve("j2", NODE_B, 1, 50, 0).is_some()); // global exactly 150
        assert!(b.reserve("j3", NODE_A, 1, 1, 0).is_none()); // global would be 151
        assert!(b.job_bytes("j3").is_none());
        assert_eq!(b.total_bytes(), 150);
    }

    #[test]
    fn ttl_eviction_frees_per_job_and_global_before_check() {
        let b = budget();
        assert!(b.reserve("j1", NODE_A, 1, 100, 0).is_some());
        assert!(b.reserve("j2", NODE_B, 1, 50, 0).is_some()); // global cap is 250: 150 used
        // At age exactly ttl the entry is expired (>=).
        assert!(b.reserve("j3", NODE_A, 1, 100, 10_000).is_some());
        // j1 (touch 0, age 10_000) evicted: its 100 freed. j2 touched at 0
        // too and is also evicted. j3 now holds 100 as a fresh generation.
        assert!(b.job_bytes("j1").is_none());
        assert!(b.job_bytes("j2").is_none());
        assert_eq!(b.job_bytes("j3").unwrap().2, 100);
        assert_eq!(b.total_bytes(), 100);

        // A reserve just inside the TTL does not evict the idle entry:
        // j1 (touch 0, age 9_999 < 10_000) still holds its full 100 bytes,
        // and a second job whose per-job cap would be exceeded is rejected.
        let b2 = budget();
        assert!(b2.reserve("j1", NODE_A, 1, 100, 0).is_some());
        assert!(b2.reserve("j2", NODE_B, 1, 101, 9_999).is_none()); // per-job cap is 100
        assert_eq!(b2.job_bytes("j1").unwrap(), (NODE_A.to_string(), 1, 100, 0));
        assert!(b2.job_bytes("j2").is_none());
        assert_eq!(b2.total_bytes(), 100);
    }

    #[test]
    fn epoch_rollover_drops_stale_bytes_and_mints_generation() {
        let b = budget();
        let old = b.reserve("j1", NODE_A, 1, 100, 0).expect("old lease");
        assert_eq!(old.generation, 1);
        // A newer epoch reserves: the stale 100 is dropped first and the
        // new entry mints generation 2 with the full cap available.
        let fresh = b.reserve("j1", NODE_A, 2, 100, 5_000).expect("new epoch");
        assert_eq!(fresh.generation, 2);
        assert_eq!(
            b.job_bytes("j1").unwrap(),
            (NODE_A.to_string(), 2, 100, 5_000)
        );
        assert_eq!(b.total_bytes(), 100);
        assert_eq!(b.generation_for_owner("j1", NODE_A, 1), 0);
        assert_eq!(b.generation_for_owner("j1", NODE_A, 2), 2);

        // An older epoch is rejected outright and cannot roll the entry
        // backwards or extend its touch time.
        assert!(b.reserve("j1", NODE_A, 1, 1, 6_000).is_none());
        assert_eq!(
            b.job_bytes("j1").unwrap(),
            (NODE_A.to_string(), 2, 100, 5_000)
        );
        assert_eq!(b.total_bytes(), 100);
    }

    #[test]
    fn same_epoch_wrong_node_rejected_without_mutation() {
        let b = budget();
        let owner = b.reserve("j1", NODE_A, 1, 60, 0).expect("owner reserve");
        assert_eq!(owner.generation, 1);

        // A different authenticated node claiming the same job+epoch is
        // rejected and must not touch the owner's bytes or touch time.
        assert!(b.reserve("j1", NODE_B, 1, 40, 1_000).is_none());
        assert_eq!(b.job_bytes("j1").unwrap(), (NODE_A.to_string(), 1, 60, 0));
        assert_eq!(b.total_bytes(), 60);

        // The owner can still accumulate up to the cap (60 + 40 = 100),
        // and its successful reserve advances the touch.
        assert!(b.reserve("j1", NODE_A, 1, 40, 2_000).is_some());
        assert_eq!(
            b.job_bytes("j1").unwrap(),
            (NODE_A.to_string(), 1, 100, 2_000)
        );
        // A rejected over-cap retry from the owner does not extend touch.
        assert!(b.reserve("j1", NODE_A, 1, 1, 9_000).is_none());
        assert_eq!(
            b.job_bytes("j1").unwrap(),
            (NODE_A.to_string(), 1, 100, 2_000)
        );
    }

    #[test]
    fn release_is_seq_and_generation_guarded_and_removes_at_zero() {
        let b = budget();
        let t1 = b.reserve("j1", NODE_A, 1, 60, 0).expect("r1");
        assert_eq!(t1.seq, 1);
        // Releasing the whole seq-keyed slice subtracts exactly its bytes
        // and removes the entry at zero.
        b.release(&t1);
        assert!(b.job_bytes("j1").is_none());
        assert_eq!(b.total_bytes(), 0);
        // Releasing the same token again is harmless (pending slice gone).
        b.release(&t1);

        // TTL expiry replaces the entry with a fresh generation G2.
        let t2 = b
            .reserve("j1", NODE_A, 1, 40, 10_000)
            .expect("post-ttl reserve");
        // The remaining 60 of G1 was evicted at age >= ttl; the new reserve
        // starts a fresh entry of 40 under generation 2 / seq 2.
        assert_eq!(t2.generation, 2);
        assert_eq!(t2.seq, 2);
        assert_eq!(b.job_bytes("j1").unwrap().2, 40);

        // A release token from the old G1 incarnation is a no-op against G2.
        b.release(&t1);
        assert_eq!(b.job_bytes("j1").unwrap().2, 40);
        assert_eq!(b.total_bytes(), 40);

        // The matching G2 token releases the whole slice and removes entry.
        b.release(&t2);
        assert!(b.job_bytes("j1").is_none());
        assert_eq!(b.total_bytes(), 0);
        // Releasing an unknown job/token is harmless.
        b.release(&StagingReservation {
            job_id: "nope".into(),
            generation: 1,
            bytes: 10,
            seq: 99,
        });
    }

    #[test]
    fn commit_moves_pending_into_committed_and_retire_frees_named_digests() {
        let b = budget();
        let r_a = b.reserve("j1", NODE_A, 1, 10, 0).expect("ra");
        let digest_a = sha256_of(b"object-a");
        b.commit_reservation(&r_a, digest_a.clone());
        // Commit does not change the charged total.
        assert_eq!(b.job_bytes("j1").unwrap().2, 10);
        assert_eq!(b.total_bytes(), 10);

        let r_b = b.reserve("j1", NODE_A, 1, 20, 1).expect("rb");
        let digest_b = sha256_of(b"object-b");
        b.commit_reservation(&r_b, digest_b.clone());
        assert_eq!(b.job_bytes("j1").unwrap().2, 30);
        assert_eq!(b.total_bytes(), 30);

        // Retiring only A frees exactly A's charged slice; B stays charged.
        b.retire_digests("j1", NODE_A, 1, 1, &HashSet::from([digest_a.clone()]));
        assert_eq!(b.job_bytes("j1").unwrap().2, 20);
        assert_eq!(b.total_bytes(), 20);
        // Retiring A again (already removed from the committed map) is a no-op.
        b.retire_digests("j1", NODE_A, 1, 1, &HashSet::from([digest_a]));
        assert_eq!(b.job_bytes("j1").unwrap().2, 20);
        assert_eq!(b.total_bytes(), 20);
        // Retiring B removes the now-empty entry.
        b.retire_digests("j1", NODE_A, 1, 1, &HashSet::from([digest_b]));
        assert!(b.job_bytes("j1").is_none());
        assert_eq!(b.total_bytes(), 0);
    }

    #[test]
    fn commit_repair_same_digest_supersedes_previous_charge_r7() {
        // PR#399 R7 P1-3: a repair PUT of a corrupted on-disk object reserves
        // a fresh slice for the same byte count and commits it under the same
        // digest key. The superseded committed charge must be refunded from
        // the per-job and global totals; the later checkpoint retirement then
        // empties the entry instead of leaking the stale previous charge.
        let b = StagingBudget::with_limits(1_000, 1 << 30, 10_000);
        let body = b"r7-repair-same-digest-object";
        let size = body.len() as u64;
        let digest = sha256_of(body);

        let first = b
            .reserve("j-r7-repair", NODE_A, 1, size, 0)
            .expect("first reserve");
        b.commit_reservation(&first, digest.clone());
        assert_eq!(b.job_bytes("j-r7-repair").unwrap().2, size);
        assert_eq!(b.total_bytes(), size);

        // Corrupt the object on disk and repair it with identical bytes: the
        // repair path reserves a second slice for the same size (2x charged
        // at reserve time, as the cap arithmetic records).
        let repair = b
            .reserve("j-r7-repair", NODE_A, 1, size, 1)
            .expect("repair reserve");
        assert_eq!(b.job_bytes("j-r7-repair").unwrap().2, size * 2);
        assert_eq!(b.total_bytes(), size * 2);

        b.commit_reservation(&repair, digest.clone());
        // The repeated committed key supersedes the old charge: exactly one
        // object size stays charged in both the job entry and the global total
        // (pre-R7 the entry and total stayed at 2x).
        assert_eq!(b.job_bytes("j-r7-repair").unwrap().2, size);
        assert_eq!(b.total_bytes(), size);

        // Checkpoint retirement frees the single charge and removes the entry;
        // the superseded `prev` must not leak into the global total.
        b.retire_digests("j-r7-repair", NODE_A, 1, 1, &HashSet::from([digest]));
        assert!(b.job_bytes("j-r7-repair").is_none());
        assert_eq!(b.total_bytes(), 0);
    }

    #[test]
    fn commit_repair_same_digest_refund_is_global_across_jobs_r7() {
        // The R7-3 refund must hit the GLOBAL total even when another job's
        // charge sits alongside the repaired job's: the superseded prev is
        // subtracted after the entry borrow ends.
        let b = StagingBudget::with_limits(1_000, 1 << 30, 10_000);
        let body = b"r7-repair-global-object";
        let size = body.len() as u64;
        let digest = sha256_of(body);
        let other = b.reserve("j-other", NODE_B, 1, 7, 0).expect("other job");
        b.commit_reservation(&other, sha256_of(b"r7-other-object"));

        let first = b.reserve("j-r7", NODE_A, 1, size, 0).expect("first");
        b.commit_reservation(&first, digest.clone());
        assert_eq!(b.total_bytes(), 7 + size);

        let repair = b.reserve("j-r7", NODE_A, 1, size, 1).expect("repair");
        b.commit_reservation(&repair, digest);
        assert_eq!(b.job_bytes("j-r7").unwrap().2, size);
        assert_eq!(
            b.total_bytes(),
            7 + size,
            "only the superseded duplicate is refunded"
        );
    }

    #[test]
    fn retire_digests_respects_generation_owner_and_epoch() {
        // Phase 1: a capture taken before any incarnation (generation 0)
        // must not retire the live G1; the captured current generation does.
        let b = budget();
        let r1 = b.reserve("j1", NODE_A, 1, 40, 0).expect("reserve");
        let d1 = sha256_of(b"g1-object");
        b.commit_reservation(&r1, d1.clone());
        b.retire_digests("j1", NODE_A, 1, 0, &HashSet::from([d1.clone()]));
        assert!(b.job_bytes("j1").is_some());
        b.retire_digests("j1", NODE_A, 1, 1, &HashSet::from([d1]));
        assert!(b.job_bytes("j1").is_none());
        assert_eq!(b.total_bytes(), 0);

        // Phase 2: a TTL replacement mints G2. A commit that captured the
        // pre-eviction G1 must not retire the newer G2 incarnation; the exact
        // current generation retires it.
        let b2 = budget();
        let g1 = b2.reserve("j1", NODE_A, 1, 70, 0).expect("g1");
        let d_old = sha256_of(b"g1-only");
        b2.commit_reservation(&g1, d_old);
        let g2 = b2
            .reserve("j1", NODE_A, 1, 70, 10_000)
            .expect("g2 after eviction");
        assert_eq!(b2.generation_for_owner("j1", NODE_A, 1), 2);
        let d_new = sha256_of(b"g2-object");
        b2.commit_reservation(&g2, d_new.clone());
        b2.retire_digests("j1", NODE_A, 1, 1, &HashSet::from([d_new.clone()]));
        assert_eq!(b2.job_bytes("j1").unwrap().2, 70);
        b2.retire_digests("j1", NODE_A, 1, 2, &HashSet::from([d_new]));
        assert!(b2.job_bytes("j1").is_none());
        assert_eq!(b2.total_bytes(), 0);

        // Phase 3: owner and epoch guards are exact even with a maximal
        // captured generation.
        let b3 = budget();
        let r3 = b3.reserve("j1", NODE_A, 1, 30, 0).expect("again");
        let d3 = sha256_of(b"owner-object");
        b3.commit_reservation(&r3, d3.clone());
        b3.retire_digests("j1", NODE_B, 1, u64::MAX, &HashSet::from([d3.clone()])); // wrong node
        assert!(b3.job_bytes("j1").is_some());
        b3.retire_digests("j1", NODE_A, 2, u64::MAX, &HashSet::from([d3.clone()])); // wrong epoch
        assert!(b3.job_bytes("j1").is_some());
        b3.retire_digests("j1", NODE_A, 1, u64::MAX, &HashSet::from([d3])); // exact
        assert!(b3.job_bytes("j1").is_none());
    }

    #[test]
    fn clear_job_owner_epoch_is_exact() {
        let b = budget();
        b.reserve("j1", NODE_A, 1, 40, 0).expect("reserve");
        b.clear_job_owner_epoch("j1", NODE_B, 1); // non-owner
        assert_eq!(b.job_bytes("j1").unwrap().2, 40);
        b.clear_job_owner_epoch("j1", NODE_A, 2); // stale/newer epoch
        assert_eq!(b.job_bytes("j1").unwrap().2, 40);
        b.clear_job_owner_epoch("j1", NODE_A, 1); // exact
        assert!(b.job_bytes("j1").is_none());
        assert_eq!(b.total_bytes(), 0);
        // Idempotent on an absent entry.
        b.clear_job_owner_epoch("j1", NODE_A, 1);
    }

    /// Builds a chain of `edges` directory edges above one leaf file tree.
    /// The leaf tree holds `leaf.txt`; each wrapper adds one Dir entry
    /// pointing at the previous root, so there are `edges + 1` tree objects
    /// and the leaf sits at edge depth `edges` from the snapshot root tree
    /// (which is the outermost wrapper at depth 0). Returns the store, the
    /// snapshot digest and the leaf blob digest.
    fn depth_chain_edges(dir: &Path, edges: u32) -> (Store, Digest, Digest) {
        let cas = Store::open(dir.to_path_buf()).expect("open unit cas");
        let leaf = cas.put_bytes(NS_BLOB, b"deep-leaf-payload").expect("leaf");
        let leaf_tree = Tree::from_entries(vec![TreeEntry::file(
            b"leaf.txt".to_vec(),
            &leaf,
            b"deep-leaf-payload".len() as u64,
        )])
        .expect("leaf tree");
        let mut root_tree: Digest = cas.put_tree(&leaf_tree).expect("put leaf tree");
        for level in 0..edges {
            let tree = Tree::from_entries(vec![TreeEntry::dir(
                format!("d{level:03}").into_bytes(),
                &root_tree,
            )])
            .expect("dir tree");
            root_tree = cas.put_tree(&tree).expect("put dir tree");
        }
        let snap = Snapshot {
            tree: root_tree,
            parents: Vec::new(),
            commit_body: b"unit depth chain\n".to_vec(),
        };
        let snap_digest = cas.put_merkle_snapshot(&snap).expect("put snapshot");
        (cas, snap_digest, leaf)
    }

    #[test]
    fn closure_accepts_128_edges_and_rejects_129_edges() {
        let dir_ok = unit_temp_dir("depth-edges-128");
        let (cas_ok, snap_ok, leaf_ok) = depth_chain_edges(&dir_ok, MAX_TREE_DEPTH);
        let graph = verify_snapshot_closure(&cas_ok, &snap_ok)
            .expect("a chain of exactly 128 directory edges must verify");
        assert!(graph.digests.contains(&snap_ok));
        assert!(graph.digests.contains(&leaf_ok));
        drop(cas_ok);
        let _ = std::fs::remove_dir_all(&dir_ok);

        let dir_bad = unit_temp_dir("depth-edges-129");
        let (cas_bad, snap_bad, _leaf_bad) = depth_chain_edges(&dir_bad, MAX_TREE_DEPTH + 1);
        assert!(
            verify_snapshot_closure(&cas_bad, &snap_bad).is_err(),
            "a chain of 129 directory edges must be rejected by the edge cap"
        );
        drop(cas_bad);
        let _ = std::fs::remove_dir_all(&dir_bad);
    }

    /// Builds a shared subtree `T` that is a chain of `height` directory
    /// edges above a leaf tree (so T's memoized height is `height`), then a
    /// root with two branches: a SHALLOW direct edge to T (T first walked at
    /// depth 1) and a DEEP chain of `deep_wrappers` edges reaching T at
    /// depth `1 + deep_wrappers`. Entry order puts the shallow branch first
    /// so T is memoized before the deep revisit.
    fn diamond_chain(dir: &Path, height: u32, deep_wrappers: u32) -> (Store, Digest) {
        let cas = Store::open(dir.to_path_buf()).expect("open unit cas");
        let leaf = cas.put_bytes(NS_BLOB, b"diamond-leaf").expect("leaf");
        let leaf_tree = Tree::from_entries(vec![TreeEntry::file(
            b"leaf.txt".to_vec(),
            &leaf,
            b"diamond-leaf".len() as u64,
        )])
        .expect("leaf tree");
        let mut shared: Digest = cas.put_tree(&leaf_tree).expect("put leaf tree");
        for level in 0..height {
            let tree = Tree::from_entries(vec![TreeEntry::dir(
                format!("h{level:03}").into_bytes(),
                &shared,
            )])
            .expect("shared dir");
            shared = cas.put_tree(&tree).expect("put shared dir");
        }
        // Deep branch: `deep_wrappers` nested dir trees, innermost -> shared.
        let mut deep_root: Digest = shared.clone();
        for level in 0..deep_wrappers {
            let tree = Tree::from_entries(vec![TreeEntry::dir(
                format!("k{level:03}").into_bytes(),
                &deep_root,
            )])
            .expect("deep dir");
            deep_root = cas.put_tree(&tree).expect("put deep dir");
        }
        // Root: shallow direct branch first (DFS walks it and memoizes T),
        // then the deep merge branch.
        let root = Tree::from_entries(vec![
            TreeEntry::dir(b"shallow".to_vec(), &shared),
            TreeEntry::dir(b"deep".to_vec(), &deep_root),
        ])
        .expect("diamond root");
        let root_digest = cas.put_tree(&root).expect("put diamond root");
        let snap = Snapshot {
            tree: root_digest,
            parents: Vec::new(),
            commit_body: b"diamond\n".to_vec(),
        };
        let snap_digest = cas.put_merkle_snapshot(&snap).expect("put snapshot");
        (cas, snap_digest)
    }

    #[test]
    fn closure_diamond_revisit_checks_depth_plus_cached_height() {
        // Shallow first walk: T at depth 1 with height 100 -> deepest 101,
        // accepted and memoized. Deep revisit reaches T at depth 31;
        // 31 + 100 = 131 > 128 -> the memo revisit arm rejects, which the
        // old visited-set skip would have missed.
        let dir = unit_temp_dir("diamond-bypass");
        let (cas, snap) = diamond_chain(&dir, 100, 30);
        assert!(
            verify_snapshot_closure(&cas, &snap).is_err(),
            "a diamond whose deeper merge exceeds depth+height must fail"
        );
        drop(cas);
        let _ = std::fs::remove_dir_all(&dir);

        // A small diamond within the cap is accepted and the shared subtree
        // is collected once into the graph set.
        let dir_ok = unit_temp_dir("diamond-ok");
        let (cas_ok, snap_ok) = diamond_chain(&dir_ok, 1, 1);
        let graph =
            verify_snapshot_closure(&cas_ok, &snap_ok).expect("a small diamond must verify");
        let leaf = sha256_of(b"diamond-leaf");
        assert!(graph.digests.contains(&leaf));
        drop(cas_ok);
        let _ = std::fs::remove_dir_all(&dir_ok);
    }

    #[test]
    fn closure_rejects_damaged_tree_object() {
        // A content-addressed verifying store cannot contain a true hash
        // cycle (each object's path is sha256 of its bytes), so the
        // active-path cycle guard is defense-in-depth for foreign stores.
        // The observable fail-closed contract is: any unreadable/undecodable
        // tree in the closure rejects the whole checkpoint graph.
        let dir = unit_temp_dir("tree-damaged");
        let cas = Store::open(dir.clone()).expect("open cas");
        let blob = cas.put_bytes(NS_BLOB, b"damage-me").expect("blob");
        let tree = Tree::from_entries(vec![TreeEntry::file(
            b"f.txt".to_vec(),
            &blob,
            b"damage-me".len() as u64,
        )])
        .expect("tree");
        let tree_digest = cas.put_tree(&tree).expect("put tree");
        let snap = Snapshot {
            tree: tree_digest.clone(),
            parents: Vec::new(),
            commit_body: b"damaged\n".to_vec(),
        };
        let snap_digest = cas.put_merkle_snapshot(&snap).expect("snap");
        assert!(verify_snapshot_closure(&cas, &snap_digest).is_ok());

        // Corrupt the tree object in place (the shard dir is writable; the
        // object itself is 0444, so chmod first).
        let tree_path = cas.object_path(&tree_digest);
        let mut perms = std::fs::metadata(&tree_path).expect("meta").permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(&tree_path, perms).expect("chmod");
        let mut bad = std::fs::read(&tree_path).expect("read tree");
        bad[0] ^= 0xFF;
        std::fs::write(&tree_path, bad).expect("corrupt tree");
        let mut perms = std::fs::metadata(&tree_path).expect("meta").permissions();
        perms.set_mode(0o444);
        std::fs::set_permissions(&tree_path, perms).expect("restore 0444");

        assert!(
            verify_snapshot_closure(&cas, &snap_digest).is_err(),
            "a damaged tree must fail the closure gate"
        );
        drop(cas);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn closure_memoizes_duplicate_blob_and_rejects_size_mismatch() {
        let dir = unit_temp_dir("memo");
        let cas = Store::open(dir.clone()).expect("open cas");
        let blob = cas.put_bytes(NS_BLOB, b"same-bytes").expect("blob");
        // Two File entries naming the same digest with the same size: the
        // blob verifies once via the memo and the closure succeeds.
        let tree = Tree::from_entries(vec![
            TreeEntry::file(b"a.txt".to_vec(), &blob, 10),
            TreeEntry::file(b"b.txt".to_vec(), &blob, 10),
        ])
        .expect("tree");
        let tree_digest = cas.put_tree(&tree).expect("put tree");
        let snap = Snapshot {
            tree: tree_digest,
            parents: Vec::new(),
            commit_body: b"memo ok\n".to_vec(),
        };
        let snap_digest = cas.put_merkle_snapshot(&snap).expect("snap");
        assert!(verify_snapshot_closure(&cas, &snap_digest).is_ok());

        // The same digest declared with a conflicting size is rejected even
        // though the digest itself was already verified.
        let tree_bad = Tree::from_entries(vec![
            TreeEntry::file(b"a.txt".to_vec(), &blob, 10),
            TreeEntry::file(b"b.txt".to_vec(), &blob, 11),
        ])
        .expect("tree bad");
        let tree_bad_digest = cas.put_tree(&tree_bad).expect("put bad tree");
        let snap_bad = Snapshot {
            tree: tree_bad_digest,
            parents: Vec::new(),
            commit_body: b"memo mismatch\n".to_vec(),
        };
        let snap_bad_digest = cas.put_merkle_snapshot(&snap_bad).expect("snap bad");
        assert!(verify_snapshot_closure(&cas, &snap_bad_digest).is_err());
        drop(cas);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn job_grants_authorize_uploaded_roots_and_expanded_closures() {
        let dir = unit_temp_dir("grants");
        let cas = Store::open(dir.clone()).expect("open cas");
        let secret = cas.put_bytes(NS_BLOB, b"grant-secret").expect("secret");
        let tree = Tree::from_entries(vec![TreeEntry::file(
            b"s.txt".to_vec(),
            &secret,
            b"grant-secret".len() as u64,
        )])
        .expect("tree");
        let tree_digest = cas.put_tree(&tree).expect("put tree");

        let grants = JobGrants::new();
        grants.note_auth(NODE_A, "j1", 1, HashSet::from([tree_digest.clone()]), 100);
        // One Arc-shared view for the whole batch; the root itself is direct.
        let view = grants.view(&cas, "j1", 1, 100);
        assert!(view.allows(&tree_digest));
        // The referenced file is reachable through the cached closure.
        assert!(view.allows(&secret));
        // An unrelated digest is denied.
        let other = sha256_of(b"not-in-closure");
        assert!(!view.allows(&other));
        // Unknown job/epoch grants yield an empty fail-closed view.
        let view_j2 = grants.view(&cas, "j2", 1, 100);
        assert!(!view_j2.allows(&secret));
        let view_epoch2 = grants.view(&cas, "j1", 2, 100);
        assert!(!view_epoch2.allows(&secret));
        // A process-local upload is authorized even with no root closure.
        let fresh = sha256_of(b"fresh-upload");
        grants.note_uploaded("j1", 1, fresh.clone(), 101);
        let view_after_upload = grants.view(&cas, "j1", 1, 101);
        assert!(view_after_upload.allows(&fresh));
        // The closure Arc is cached and shared: a second view reuses it.
        let view_again = grants.view(&cas, "j1", 1, 102);
        assert!(view_again.allows(&secret));
        drop(cas);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn job_grants_ttl_evicts_idle_and_forget_removes_exact_grant() {
        let dir = unit_temp_dir("grants-ttl");
        let cas = Store::open(dir.clone()).expect("open cas");
        let d0 = sha256_of(b"ttl-upload");
        let grants = JobGrants::new();
        grants.note_uploaded("j-ttl", 1, d0.clone(), 0);
        // At exactly the TTL boundary the idle grant is evicted on view.
        let expired = grants.view(&cas, "j-ttl", 1, JOB_GRANT_TTL_MS);
        assert!(
            !expired.allows(&d0),
            "idle grant at TTL age must be evicted"
        );
        // A fresh observation re-creates the grant.
        grants.note_uploaded("j-ttl", 1, d0.clone(), JOB_GRANT_TTL_MS);
        let live = grants.view(&cas, "j-ttl", 1, JOB_GRANT_TTL_MS);
        assert!(live.allows(&d0));
        // Touching inside the TTL keeps it alive past the original age.
        let touched = grants.view(&cas, "j-ttl", 1, JOB_GRANT_TTL_MS + 100);
        assert!(touched.allows(&d0));
        // Terminal refusal path forgets the exact (job, epoch) grant.
        grants.forget_job("", "j-ttl", 1);
        let forgotten = grants.view(&cas, "j-ttl", 1, JOB_GRANT_TTL_MS + 101);
        assert!(!forgotten.allows(&d0));
        // A different epoch key is untouched by the exact forget.
        grants.note_uploaded("j-ttl", 2, d0.clone(), 0);
        grants.forget_job("", "j-ttl", 1);
        let epoch2 = grants.view(&cas, "j-ttl", 2, 0);
        assert!(epoch2.allows(&d0));
        drop(cas);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn job_grants_tracks_max_jobs_with_lru_eviction() {
        let dir = unit_temp_dir("grants-lru");
        let cas = Store::open(dir.clone()).expect("open cas");
        let old_digest = sha256_of(b"old-job-upload");
        let grants = JobGrants::new();
        grants.note_uploaded("j-old", 1, old_digest.clone(), 0);
        // Fill to MAX_TRACKED_JOBS additional grants; the cap evicts the
        // least-recently-touched entry (j-old at touch 0) during the flood.
        for i in 0..MAX_TRACKED_JOBS {
            grants.note_auth(NODE_A, &format!("j{i}"), 1, HashSet::new(), 10 + i as u64);
        }
        let old_view = grants.view(&cas, "j-old", 1, 10_000);
        assert!(
            !old_view.allows(&old_digest),
            "the oldest grant must be LRU-evicted past MAX_TRACKED_JOBS"
        );
        // A flooded job remains functional and accepts new uploads.
        let flood_digest = sha256_of(b"flooded-job-upload");
        grants.note_uploaded("j1023", 1, flood_digest.clone(), 10_000);
        let flood_view = grants.view(&cas, "j1023", 1, 10_000);
        assert!(flood_view.allows(&flood_digest));
        drop(cas);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn job_grants_uploaded_set_preserves_all_and_cap_gate_rejects_new() {
        let dir = unit_temp_dir("grants-cap-r5");
        let cas = Store::open(dir.clone()).expect("open cas");
        let grants = JobGrants::new();
        grants.note_auth(NODE_A, "j-cap", 1, HashSet::new(), 0);
        // R5 P1-6: the cap is 262_144 and observations are PRESERVED (no
        // wipe arm). Fill the set to exactly CAP distinct digests.
        assert_eq!(MAX_UPLOADED_DIGESTS_PER_JOB, 262_144);
        let mut digests = Vec::with_capacity(MAX_UPLOADED_DIGESTS_PER_JOB);
        for i in 0..MAX_UPLOADED_DIGESTS_PER_JOB {
            let d = sha256_of(format!("upload-r5-{i}").as_bytes());
            digests.push(d.clone());
            grants.note_uploaded("j-cap", 1, d, i as u64);
        }
        let now = MAX_UPLOADED_DIGESTS_PER_JOB as u64 + 1;
        // Every tracked digest is still authorized through a fresh view...
        let view = grants.view(&cas, "j-cap", 1, now);
        for d in &digests {
            assert!(view.allows(d), "preserved upload digest must stay allowed");
        }
        // ...and the cap helper admits every already-tracked digest.
        for d in &digests {
            assert!(
                grants.can_record_upload("j-cap", 1, d, now),
                "re-upload of a tracked digest must pass at the cap"
            );
        }
        // A brand-new (CAP+1-th distinct) digest is refused by the pre-write
        // gate: the handler maps this to HTTP 413 with no mutation.
        let overflow = sha256_of(b"upload-r5-overflow-new-digest");
        assert!(!grants.can_record_upload("j-cap", 1, &overflow, now));
        // The refused digest was not recorded; a duplicate of the newest
        // tracked digest still passes (idempotent re-PUT at cap).
        assert!(grants.can_record_upload("j-cap", 1, digests.last().unwrap(), now));
        assert!(!view.allows(&overflow));
        // A missing grant is defensively allowed (note_uploaded creates it).
        let unknown = sha256_of(b"defensive-missing-grant");
        assert!(grants.can_record_upload("j-never-seen", 7, &unknown, now));
        drop(cas);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn job_grants_retire_uploaded_and_invalidate_closure() {
        let dir = unit_temp_dir("grants-retire-r5");
        let cas = Store::open(dir.clone()).expect("open cas");
        let blob = cas.put_bytes(NS_BLOB, b"r5-retire-secret").expect("blob");
        let tree = Tree::from_entries(vec![TreeEntry::file(
            b"f.txt".to_vec(),
            &blob,
            b"r5-retire-secret".len() as u64,
        )])
        .expect("tree");
        let tree_digest = cas.put_tree(&tree).expect("put tree");
        // A second, independent standalone blob root whose singleton closure
        // is cached and must survive invalidation aimed at the tree's blob.
        let other_root = cas
            .put_bytes(NS_BLOB, b"other-root-payload")
            .expect("other blob");
        let grants = JobGrants::new();
        grants.note_auth(
            NODE_A,
            "j-ret",
            1,
            HashSet::from([tree_digest.clone(), other_root.clone()]),
            100,
        );
        // Populate the closure cache for both roots.
        let view = grants.view(&cas, "j-ret", 1, 100);
        assert!(view.allows(&blob));
        assert!(grants.closure_arc(&cas, &tree_digest).is_some());
        let other_arc = grants
            .closure_arc(&cas, &other_root)
            .expect("standalone blob closure cached");
        assert_eq!(other_arc.len(), 1);
        assert!(other_arc.contains(&other_root));
        // retire_uploaded removes exactly the named observations.
        let uploaded_a = sha256_of(b"uploaded-a");
        let uploaded_b = sha256_of(b"uploaded-b");
        grants.note_uploaded("j-ret", 1, uploaded_a.clone(), 101);
        grants.note_uploaded("j-ret", 1, uploaded_b.clone(), 102);
        grants.retire_uploaded("j-ret", 1, &HashSet::from([uploaded_a.clone()]));
        let view2 = grants.view(&cas, "j-ret", 1, 103);
        assert!(!view2.allows(&uploaded_a));
        assert!(view2.allows(&uploaded_b));
        // Non-structural invalidation by a digest contained in the tree
        // closure (the blob) evicts the tree-root cache entry; the unrelated
        // root entry is untouched.
        grants.invalidate_closure(&blob, false);
        {
            let closures = grants.lock_closures();
            assert!(!closures.contains_key(&tree_digest));
            assert!(closures.contains_key(&other_root));
        }
        // Structural invalidation clears the whole cache.
        grants.invalidate_closure(&tree_digest, true);
        assert!(grants.lock_closures().is_empty());
        drop(cas);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Issue #468: the root-closure cache enforces [`MAX_CACHED_ROOTS`] with
    /// incremental LRU eviction — at the cap each new root evicts exactly the
    /// least-recently-used entry, never a wholesale `clear()`. A cache hit
    /// refreshes recency so a hot root survives overflow; targeted
    /// invalidation and structural clear keep their semantics.
    #[test]
    fn closure_cache_evicts_lru_incrementally_instead_of_clearing() {
        let mut cache = ClosureCache::default();
        let root = |i: usize| sha256_of(format!("closure-lru-root-{i}").as_bytes());
        let singleton = |d: &Digest| Arc::new(HashSet::from([d.clone()]));

        // Fill exactly to the cap.
        for i in 0..MAX_CACHED_ROOTS {
            cache.insert(root(i), singleton(&root(i)));
        }
        assert_eq!(cache.len(), MAX_CACHED_ROOTS);

        // Touch the oldest root (index 0): it becomes MRU and must survive.
        assert!(cache.get(&root(0)).is_some());
        // A hit returns the same Arc-shared set.
        let hit = cache.get(&root(0)).expect("cached root");
        assert!(hit.contains(&root(0)));

        // Two new roots: each insertion evicts one LRU victim (index 1 then 2,
        // since index 0 was just touched). The cache stays bounded at the cap
        // rather than being emptied and refilled.
        cache.insert(root(MAX_CACHED_ROOTS), singleton(&root(MAX_CACHED_ROOTS)));
        cache.insert(
            root(MAX_CACHED_ROOTS + 1),
            singleton(&root(MAX_CACHED_ROOTS + 1)),
        );
        assert_eq!(cache.len(), MAX_CACHED_ROOTS);
        assert!(
            !cache.contains_key(&root(1)),
            "the first LRU victim is root 1"
        );
        assert!(
            !cache.contains_key(&root(2)),
            "the next LRU victim is root 2"
        );
        assert!(
            cache.contains_key(&root(0)),
            "the touched root is protected"
        );
        assert!(cache.contains_key(&root(100)), "a middle root survives");
        assert!(cache.contains_key(&root(MAX_CACHED_ROOTS)));
        assert!(cache.contains_key(&root(MAX_CACHED_ROOTS + 1)));

        // Replacing an existing root refreshes it and keeps the count bounded.
        cache.insert(root(100), singleton(&root(100)));
        assert_eq!(cache.len(), MAX_CACHED_ROOTS);
        assert!(cache.contains_key(&root(100)));

        // Targeted non-structural invalidation removes exactly the entries
        // keyed by the named digest or containing it.
        let contained = sha256_of(b"closure-lru-contained-blob");
        let mut big = HashSet::new();
        big.insert(contained.clone());
        big.insert(root(7));
        cache.insert(root(777), Arc::new(big));
        cache.retain_containing(&contained);
        assert!(
            !cache.contains_key(&root(777)),
            "the containing root is evicted"
        );
        assert!(
            cache.contains_key(&root(0)),
            "unrelated roots survive targeted invalidation"
        );

        // Structural clear empties both the map and the recency order.
        cache.clear();
        assert!(cache.is_empty());
        assert!(!cache.contains_key(&root(0)));
    }

    /// Builds a closure set of `len` distinct digests tagged by `tag`.
    fn closure_of(tag: &str, len: usize) -> Arc<HashSet<Digest>> {
        Arc::new(
            (0..len)
                .map(|i| sha256_of(format!("closure-budget-{tag}-{i}").as_bytes()))
                .collect(),
        )
    }

    /// The production budget bounds the whole cache to one maximal closure,
    /// not `MAX_CACHED_ROOTS * MAX_CACHED_CLOSURE_DIGESTS`.
    #[test]
    fn closure_cache_total_digest_budget_constants_are_bounded() {
        assert_eq!(MAX_TOTAL_CACHED_DIGESTS, 262_144);
        const { assert!(MAX_TOTAL_CACHED_DIGESTS >= MAX_CACHED_CLOSURE_DIGESTS) };
        const { assert!(MAX_TOTAL_CACHED_DIGESTS < MAX_CACHED_ROOTS * MAX_CACHED_CLOSURE_DIGESTS) };
        let cache = ClosureCache::default();
        assert_eq!(cache.max_roots, MAX_CACHED_ROOTS);
        assert_eq!(cache.max_total_digests, MAX_TOTAL_CACHED_DIGESTS);
        assert_eq!(cache.total_digests(), 0);
    }

    /// Inserts evict LRU roots until the new closure fits the total-digest
    /// budget (even when the root-count cap has room), a hit protects a root,
    /// and a closure larger than the entire budget is never cached.
    #[test]
    fn closure_cache_enforces_total_digest_budget_with_lru_eviction() {
        let mut cache = ClosureCache::with_limits(100, 10);
        let root = |i: usize| sha256_of(format!("closure-budget-root-{i}").as_bytes());

        cache.insert(root(0), closure_of("a", 4));
        cache.insert(root(1), closure_of("b", 3));
        cache.insert(root(2), closure_of("c", 3));
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.total_digests(), 10);
        cache.assert_consistent();

        // Touch root 0 so root 1 becomes the LRU victim.
        assert!(cache.get(&root(0)).is_some());
        // A 3-digest closure needs 3 free: evicting root 1 (3) is enough.
        cache.insert(root(3), closure_of("d", 3));
        assert!(!cache.contains_key(&root(1)), "LRU root evicted for budget");
        assert!(cache.contains_key(&root(0)), "touched root survives");
        assert!(cache.contains_key(&root(2)));
        assert!(cache.contains_key(&root(3)));
        assert_eq!(cache.total_digests(), 10);
        cache.assert_consistent();

        // A 7-digest closure evicts root 2 (3) then root 0 (4).
        cache.insert(root(4), closure_of("e", 7));
        assert!(!cache.contains_key(&root(2)));
        assert!(!cache.contains_key(&root(0)));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_digests(), 10);
        cache.assert_consistent();

        // Exactly the whole budget fits by evicting everything else.
        cache.insert(root(5), closure_of("f", 10));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.total_digests(), 10);
        cache.assert_consistent();

        // Larger than the whole budget: not cached, nothing else evicted.
        cache.insert(root(6), closure_of("g", 11));
        assert!(!cache.contains_key(&root(6)));
        assert!(cache.contains_key(&root(5)));
        assert_eq!(cache.total_digests(), 10);
        cache.assert_consistent();

        // The root-count cap still applies independently of the budget.
        let mut by_count = ClosureCache::with_limits(2, 1_000);
        for i in 0..5 {
            by_count.insert(root(100 + i), closure_of(&format!("n{i}"), 1));
            by_count.assert_consistent();
        }
        assert_eq!(by_count.len(), 2);
        assert_eq!(by_count.total_digests(), 2);
        assert!(by_count.contains_key(&root(103)));
        assert!(by_count.contains_key(&root(104)));
    }

    /// Overwriting a cached root releases its old size before admitting the
    /// new one; shrinking never evicts, growing evicts only what is needed,
    /// and an oversized overwrite drops the stale entry.
    #[test]
    fn closure_cache_overwrite_keeps_total_digest_accounting_exact() {
        let mut cache = ClosureCache::with_limits(100, 10);
        let root = |i: usize| sha256_of(format!("closure-overwrite-root-{i}").as_bytes());
        cache.insert(root(0), closure_of("a", 5));
        cache.insert(root(1), closure_of("b", 5));
        assert_eq!(cache.total_digests(), 10);

        // Shrink root 0 in place: 5 -> 2, nobody evicted, root 0 is now MRU.
        cache.insert(root(0), closure_of("a2", 2));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_digests(), 7);
        cache.assert_consistent();

        // Repeated identical overwrites never inflate the count.
        for _ in 0..10 {
            cache.insert(root(0), closure_of("a2", 2));
        }
        assert_eq!(cache.total_digests(), 7);
        cache.assert_consistent();

        // Grow root 0 to 6: 6 + 5 > 10, so LRU root 1 is evicted.
        cache.insert(root(0), closure_of("a3", 6));
        assert!(!cache.contains_key(&root(1)));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.total_digests(), 6);
        cache.assert_consistent();

        // Oversized overwrite: the stale closure must not linger.
        cache.insert(root(0), closure_of("a4", 11));
        assert!(cache.is_empty());
        assert_eq!(cache.total_digests(), 0);
        cache.assert_consistent();
    }

    /// Targeted invalidation and structural clear release exactly the digests
    /// of the entries they drop.
    #[test]
    fn closure_cache_invalidation_releases_total_digest_accounting() {
        let mut cache = ClosureCache::with_limits(100, 100);
        let root = |i: usize| sha256_of(format!("closure-invalidate-root-{i}").as_bytes());
        let shared = sha256_of(b"closure-invalidate-shared-blob");
        let with_shared = |tag: &str, len: usize| {
            let mut set: HashSet<Digest> = (*closure_of(tag, len)).clone();
            set.insert(shared.clone());
            Arc::new(set)
        };

        cache.insert(root(0), with_shared("a", 9)); // 10
        cache.insert(root(1), closure_of("b", 20)); // 20
        cache.insert(root(2), with_shared("c", 29)); // 30
        cache.insert(root(3), closure_of("d", 5)); // 5
        assert_eq!(cache.total_digests(), 65);

        // Drops roots 0 and 2 (contain `shared`): 65 - 10 - 30 = 25.
        cache.retain_containing(&shared);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_digests(), 25);
        cache.assert_consistent();

        // Drops the entry keyed by the digest itself: 25 - 5 = 20.
        cache.retain_containing(&root(3));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.total_digests(), 20);
        cache.assert_consistent();

        // A digest nobody holds releases nothing.
        cache.retain_containing(&sha256_of(b"closure-invalidate-absent"));
        assert_eq!(cache.total_digests(), 20);

        // The freed budget is reusable: 20 + 80 = 100 fits without eviction.
        cache.insert(root(4), closure_of("e", 80));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_digests(), 100);
        cache.assert_consistent();

        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.total_digests(), 0);
        cache.assert_consistent();
    }

    /// PR#399 R6 P1-6: a lineage ancestor that has neither a snapshot/commit
    /// envelope nor a blob/chunk-index object must make `expand_root_closure`
    /// fail closed with NotFound. The grant closure cache must not poison a
    /// singleton/partial closure, the absent parent stays denied, and once
    /// the ancestor object arrives out-of-band a fresh expansion + view
    /// authorizes the entire graph.
    #[test]
    fn expand_root_closure_absent_lineage_ancestor_fails_closed_then_recovers() {
        let dir = unit_temp_dir("r6-6-absent-ancestor");
        let cas = Store::open(dir.clone()).expect("open cas");
        let root_blob = cas
            .put_bytes(NS_BLOB, b"r6-6-root-file-payload")
            .expect("root file blob");
        let root_tree = Tree::from_entries(vec![TreeEntry::file(
            b"f.txt".to_vec(),
            &root_blob,
            b"r6-6-root-file-payload".len() as u64,
        )])
        .expect("root tree");
        let root_tree_digest = cas.put_tree(&root_tree).expect("put root tree");
        // The root snapshot names an ancestor that exists nowhere in the CAS.
        let absent_parent = sha256_of(b"r6-6-absent-lineage-ancestor");
        let root_snapshot = Snapshot {
            tree: root_tree_digest.clone(),
            parents: vec![absent_parent.clone()],
            commit_body: Vec::new(),
        };
        let root = cas
            .put_merkle_snapshot(&root_snapshot)
            .expect("put root snapshot");

        let error = expand_root_closure(&cas, &root)
            .expect_err("an absent lineage ancestor must fail the expansion");
        match error {
            spawn_cas::CasError::Io(io) => {
                assert_eq!(io.kind(), std::io::ErrorKind::NotFound);
                assert!(
                    io.to_string().contains(&absent_parent.to_string()),
                    "error must name the missing ancestor: {io}"
                );
            }
            other => panic!("expected CasError::Io(NotFound), got {other:?}"),
        }

        let grants = JobGrants::new();
        grants.note_auth(NODE_A, "j-r6-6", 1, HashSet::from([root.clone()]), 100);
        // No Ok expansion is cached (no poisoned singleton closure).
        assert!(
            grants.closure_arc(&cas, &root).is_none(),
            "unprovable root must yield no cached closure"
        );
        assert!(
            grants.lock_closures().is_empty(),
            "failed expansion must not cache"
        );
        let view = grants.view(&cas, "j-r6-6", 1, 100);
        assert!(
            !view.allows(&absent_parent),
            "the absent ancestor must be denied with no closure"
        );
        assert!(
            !view.allows(&root_blob),
            "the root file blob is not reachable through a failed expansion"
        );

        // Out-of-band arrival of the ancestor object (a concurrent PUT or a
        // host land) completes the graph; a fresh expansion caches and the
        // view authorizes every digest, including the formerly absent parent.
        let arrived = cas
            .put_bytes(NS_BLOB, b"r6-6-absent-lineage-ancestor")
            .expect("out-of-band ancestor arrives");
        assert_eq!(arrived, absent_parent);
        let arc = grants
            .closure_arc(&cas, &root)
            .expect("recovery expansion must succeed once the ancestor exists");
        for digest in [&root, &root_tree_digest, &root_blob, &absent_parent] {
            assert!(
                arc.contains(digest),
                "recovered closure must contain {digest}"
            );
        }
        let recovered = grants.view(&cas, "j-r6-6", 1, 101);
        assert!(recovered.allows(&absent_parent));
        assert!(recovered.allows(&root_tree_digest));
        assert!(recovered.allows(&root_blob));
        drop(cas);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// PR#399 R6 P1-7: the upload-cap slot reservation is atomic under
    /// concurrent unique-digest PUTs. With CAP-1 digests already committed,
    /// N threads racing for distinct new digests get exactly ONE slot (the
    /// last cap position); every loser is refused with zero mutation and
    /// the committed set never exceeds CAP. An uncommitted slot rolls its
    /// pending reference back to zero and the digest can be re-reserved.
    #[test]
    fn upload_slot_cap_is_atomic_under_concurrent_digests_and_abort_rolls_back() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let grants = Arc::new(JobGrants::new());

        // --- Aborted slot rolls the pending reservation back ---------------
        let abort_job = "j-r6-7-abort";
        let abort_digest = sha256_of(b"r6-7-aborted-slot-digest");
        {
            let slot = grants
                .reserve_upload_slot(abort_job, 1, &abort_digest, 0)
                .expect("first reservation on a fresh grant");
            // Drop without commit -> rollback.
            drop(slot);
        }
        {
            let jobs = grants.lock_jobs();
            let grant = jobs
                .get(&(abort_job.to_owned(), 1u64))
                .expect("reservation created the minimal grant");
            assert!(
                grant.pending_uploads.is_empty(),
                "an aborted slot must release its pending reference"
            );
            assert!(
                !grant.uploaded.contains(&abort_digest),
                "an aborted slot must not record the digest as uploaded"
            );
        }
        // The rolled-back digest is reservable again and commits cleanly.
        let slot = grants
            .reserve_upload_slot(abort_job, 1, &abort_digest, 1)
            .expect("re-reservation after rollback");
        slot.commit(1);
        assert_eq!(grants.uploaded_len(abort_job, 1), 1);
        {
            let jobs = grants.lock_jobs();
            let grant = jobs.get(&(abort_job.to_owned(), 1u64)).unwrap();
            assert!(grant.pending_uploads.is_empty());
            assert!(grant.uploaded.contains(&abort_digest));
        }

        // --- Concurrent barrier race for the final cap slot ----------------
        let job = "j-r6-7-barrier";
        let epoch = 1u64;
        for i in 0..MAX_UPLOADED_DIGESTS_PER_JOB - 1 {
            let seed = sha256_of(format!("r6-7-cap-seed-{i}").as_bytes());
            grants.note_uploaded(job, epoch, seed, i as u64);
        }
        assert_eq!(
            grants.uploaded_len(job, epoch),
            MAX_UPLOADED_DIGESTS_PER_JOB - 1
        );

        let threads = 32usize;
        let barrier = Arc::new(std::sync::Barrier::new(threads));
        let winners = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::with_capacity(threads);
        for thread in 0..threads {
            let grants = Arc::clone(&grants);
            let barrier = Arc::clone(&barrier);
            let winners = Arc::clone(&winners);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                let digest = sha256_of(format!("r6-7-race-unique-{thread}").as_bytes());
                if let Some(slot) = grants.reserve_upload_slot(job, epoch, &digest, 10_000) {
                    winners.fetch_add(1, Ordering::SeqCst);
                    slot.commit(10_000);
                }
            }));
        }
        for handle in handles {
            handle.join().expect("barrier thread must not panic");
        }

        assert_eq!(
            winners.load(Ordering::SeqCst),
            1,
            "exactly one of {threads} concurrent unique digests may take the last cap slot"
        );
        assert_eq!(
            grants.uploaded_len(job, epoch),
            MAX_UPLOADED_DIGESTS_PER_JOB,
            "the committed set must reach but never exceed the cap"
        );
        {
            let jobs = grants.lock_jobs();
            let grant = jobs.get(&(job.to_owned(), epoch)).expect("barrier grant");
            assert!(
                grant.pending_uploads.is_empty(),
                "all winning slots committed; no pending references remain"
            );
        }

        // A further brand-new digest is refused at the cap with no mutation.
        let overflow = sha256_of(b"r6-7-one-too-many");
        assert!(
            grants
                .reserve_upload_slot(job, epoch, &overflow, 10_001)
                .is_none()
        );
        assert_eq!(
            grants.uploaded_len(job, epoch),
            MAX_UPLOADED_DIGESTS_PER_JOB
        );
        {
            let jobs = grants.lock_jobs();
            let grant = jobs.get(&(job.to_owned(), epoch)).unwrap();
            assert!(!grant.uploaded.contains(&overflow));
            assert!(grant.pending_uploads.is_empty());
        }
    }

    /// PR#399 R6b polish: a grant holding an uncommitted [`UploadSlot`]
    /// (`pending_uploads` non-empty) is pinned against BOTH eviction arms —
    /// TTL expiry and the [`MAX_TRACKED_JOBS`] LRU sweep — until the slot
    /// commits or drops. When every over-cap grant is pinned the LRU
    /// selection yields `None` and the sweep breaks instead of spinning.
    /// The terminal `forget_job` fence removes the grant immediately even
    /// while a slot is outstanding; the slot's later commit is a no-op.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn job_grants_pending_upload_slot_pins_against_ttl_and_lru() {
        // ---- TTL arm, commit path: the outstanding slot pins the grant ----
        let grants = JobGrants::new();
        let ttl_job = "j-r6b-pin-ttl";
        let ttl_digest = sha256_of(b"r6b-pin-ttl-upload");
        let ttl_slot = grants
            .reserve_upload_slot(ttl_job, 1, &ttl_digest, 0)
            .expect("ttl slot reservation");
        {
            let mut jobs = grants.lock_jobs();
            JobGrants::evict_jobs(&mut jobs, JOB_GRANT_TTL_MS + 1);
            let grant = jobs
                .get(&(ttl_job.to_owned(), 1u64))
                .expect("pending grant must survive TTL eviction");
            assert!(grant.pending_uploads.contains_key(&ttl_digest));
            assert_eq!(grant.last_touch_ms, 0);
        }
        // The slot commits against the surviving grant and records the digest.
        ttl_slot.commit(JOB_GRANT_TTL_MS + 2);
        assert_eq!(grants.uploaded_len(ttl_job, 1), 1);
        {
            let mut jobs = grants.lock_jobs();
            JobGrants::evict_jobs(&mut jobs, JOB_GRANT_TTL_MS + 2 + JOB_GRANT_TTL_MS + 1);
            assert!(
                jobs.get(&(ttl_job.to_owned(), 1u64)).is_none(),
                "after commit the idle grant must be TTL-evicted again"
            );
        }

        // ---- TTL arm, drop path: aborting the slot releases the pin -------
        let drop_job = "j-r6b-pin-drop";
        let drop_digest = sha256_of(b"r6b-pin-drop-upload");
        {
            let slot = grants
                .reserve_upload_slot(drop_job, 1, &drop_digest, 0)
                .expect("drop-path slot");
            {
                let mut jobs = grants.lock_jobs();
                JobGrants::evict_jobs(&mut jobs, JOB_GRANT_TTL_MS + 1);
                assert!(
                    jobs.contains_key(&(drop_job.to_owned(), 1u64)),
                    "a live slot must pin the grant past the TTL"
                );
            }
            drop(slot); // uncommitted -> pending reference rolled back
        }
        {
            let mut jobs = grants.lock_jobs();
            JobGrants::evict_jobs(&mut jobs, JOB_GRANT_TTL_MS + 1);
            assert!(
                jobs.get(&(drop_job.to_owned(), 1u64)).is_none(),
                "after the slot drops the grant is TTL-evictable again"
            );
        }

        // ---- LRU arm: the oldest grant is pinned, an evictable one goes ---
        let lru = JobGrants::new();
        let pin_job = "j-r6b-pin-lru";
        let pin_digest = sha256_of(b"r6b-pin-lru-upload");
        let pin_slot = lru
            .reserve_upload_slot(pin_job, 1, &pin_digest, 0)
            .expect("lru pinned slot");
        // Flood MAX_TRACKED_JOBS ordinary grants with later touch times.
        for i in 0..MAX_TRACKED_JOBS {
            lru.note_auth(
                NODE_A,
                &format!("j-r6b-lru-{i}"),
                1,
                HashSet::new(),
                10 + i as u64,
            );
        }
        // A further access runs the cap sweep with MAX + 1 tracked grants.
        lru.note_auth(NODE_A, "j-r6b-lru-trigger", 1, HashSet::new(), 50_000);
        {
            let jobs = lru.lock_jobs();
            assert!(
                jobs.contains_key(&(pin_job.to_owned(), 1u64)),
                "the pending oldest grant must be skipped by LRU eviction"
            );
            assert!(
                !jobs.contains_key(&("j-r6b-lru-0".to_owned(), 1u64)),
                "LRU must reap the oldest grant that has no pending slot"
            );
            assert!(jobs.contains_key(&("j-r6b-lru-1023".to_owned(), 1u64)));
        }
        pin_slot.commit(50_001);
        assert_eq!(lru.uploaded_len(pin_job, 1), 1);

        // ---- All-over-cap pinned storm: the None arm breaks, no spin -----
        let storm = JobGrants::new();
        let mut storm_slots = Vec::with_capacity(MAX_TRACKED_JOBS + 8);
        for i in 0..MAX_TRACKED_JOBS + 8 {
            let job = format!("j-r6b-storm-{i}");
            let digest = sha256_of(format!("r6b-storm-{i}").as_bytes());
            let slot = storm
                .reserve_upload_slot(&job, 1, &digest, 0)
                .expect("storm slot reservation");
            storm_slots.push(slot);
        }
        {
            let mut jobs = storm.lock_jobs();
            // Over cap by eight with every grant pinned: the sweep must break
            // immediately and retain every grant (pre-fix this loop could not
            // select a victim and the old shape had no filtered None arm).
            JobGrants::evict_jobs(&mut jobs, 1_000);
            assert_eq!(jobs.len(), MAX_TRACKED_JOBS + 8);
        }
        // Releasing every slot makes the grants evictable; a sub-TTL sweep
        // then trims the map back to the cap without touching TTL expiry.
        drop(storm_slots);
        {
            let mut jobs = storm.lock_jobs();
            JobGrants::evict_jobs(&mut jobs, 1_000);
            assert_eq!(jobs.len(), MAX_TRACKED_JOBS);
        }

        // ---- forget_job fences immediately, pending slot notwithstanding --
        let fence = JobGrants::new();
        let fence_digest = sha256_of(b"r6b-forget-fenced");
        let fence_slot = fence
            .reserve_upload_slot("j-r6b-fence", 1, &fence_digest, 0)
            .expect("fence slot reservation");
        fence.forget_job("", "j-r6b-fence", 1);
        assert!(fence.lock_jobs().is_empty(), "forget_job removes the grant");
        // The outstanding slot's commit resolves a missing grant as a no-op
        // and must not resurrect it.
        fence_slot.commit(1);
        assert!(
            fence.lock_jobs().is_empty(),
            "a late slot commit must not recreate a forgotten grant"
        );
    }

    /// PR#399 R7 P1-2: `forget_job` is owner-scoped. A verified fence
    /// refusal from node B naming node A's exact `(job, epoch)` key must not
    /// remove A's grant (its uploaded set and in-flight pending slot survive);
    /// only A's own terminal refusal removes the grant, and an outstanding
    /// slot's late commit must not resurrect it.
    #[test]
    fn forget_job_only_removes_grant_owned_by_caller_r7() {
        let grants = JobGrants::new();
        let job = "j-r7-forget";
        let epoch = 1u64;
        let uploaded = sha256_of(b"r7-forget-owner-upload");
        let pending_digest = sha256_of(b"r7-forget-pending-upload");
        grants.note_auth(NODE_A, job, epoch, HashSet::new(), 0);
        grants.note_uploaded(job, epoch, uploaded.clone(), 1);
        let slot = grants
            .reserve_upload_slot(job, epoch, &pending_digest, 2)
            .expect("A's in-flight slot");
        assert_eq!(grants.uploaded_len(job, epoch), 1);

        // Node B's verified refusal for the same (job, epoch) is a no-op.
        grants.forget_job(NODE_B, job, epoch);
        assert_eq!(
            grants.uploaded_len(job, epoch),
            1,
            "A's uploaded set survives a cross-node forget"
        );
        {
            let jobs = grants.lock_jobs();
            let grant = jobs
                .get(&(job.to_owned(), epoch))
                .expect("A's grant must be preserved");
            assert_eq!(grant.node_id, NODE_A);
            assert!(
                grant.pending_uploads.contains_key(&pending_digest),
                "A's in-flight pending slot reference survives B's forget"
            );
            assert!(grant.uploaded.contains(&uploaded));
        }

        // A's own terminal refusal removes the grant immediately.
        grants.forget_job(NODE_A, job, epoch);
        assert!(
            grants.lock_jobs().is_empty(),
            "the owner-scoped forget removes A's grant"
        );
        assert_eq!(grants.uploaded_len(job, epoch), 0);

        // The outstanding slot's late commit resolves a missing grant as a
        // no-op and must not resurrect it.
        slot.commit(3);
        assert!(
            grants.lock_jobs().is_empty(),
            "a late slot commit must not recreate a forgotten grant"
        );
    }
}
