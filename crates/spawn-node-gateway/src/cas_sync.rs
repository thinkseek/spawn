//! Cross-host D6 CAS incremental sync & durable checkpoint endpoints
//! (`POST /node/v1/cas/have`, `GET|PUT /node/v1/cas/objects/<digest>`,
//! `POST /node/v1/jobs/<job_id>/checkpoint`).

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};

use spawn_cas::{
    ChunkIndex, CommitV2, Digest, NS_BLOB, NS_TREE, OnDamage, Snapshot, Store, Tree, TreeEntryKind,
    sha256_of,
};
use spawn_node_proto::cas_sync::{
    CAS_GLOBAL_MAX_STAGED_BYTES, CAS_JOB_MAX_STAGED_BYTES, CAS_MAX_OBJECT_BYTES,
    CAS_STAGING_TTL_MS, CasHaveRequest, CasHaveResponse, CasObjectKind, CasObjectPutResponse,
    CasObjectQuery, CheckpointReason, CheckpointRequest, CheckpointResponse,
};
use spawn_node_proto::{Checked, Refusal, VERSION, json};
use spawn_postgres::PostgresStore;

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
    /// Bytes currently reserved (and not yet released/committed).
    bytes: u64,
    /// Clock millis of the last *successful* reserve; rejected reserves and
    /// releases never touch it, so repeated 413 retries cannot extend TTL.
    last_touch_ms: u64,
}

#[derive(Debug, Default)]
struct StagingState {
    jobs: HashMap<String, JobStaging>,
    total: u64,
    /// Monotonic generator for entry incarnations; starts at 0 so the first
    /// generation is 1 and generations are never reused.
    next_generation: u64,
}

/// A successful reservation token: the reserved slice and the exact entry
/// generation it was minted against. A later release only applies while the
/// live entry still carries this generation, so a TTL replacement or epoch
/// rollover can never have its accounting subtracted by a stale slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagingReservation {
    /// Job identifier.
    pub job_id: String,
    /// Entry generation the slice was reserved under.
    pub generation: u64,
    /// Reserved byte count.
    pub bytes: u64,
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
/// * releases present a generation token and only subtract from the matching
///   incarnation;
/// * checkpoint commit clears via a generation captured before the ledger
///   call; terminal refusal clears only the exact `(job, node, epoch)` entry.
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
        state.jobs.insert(
            job_id.to_owned(),
            JobStaging {
                node_id: node_id.to_owned(),
                lease_epoch,
                generation,
                bytes: next_job,
                last_touch_ms: now_ms,
            },
        );
        Some(StagingReservation {
            job_id: job_id.to_owned(),
            generation,
            bytes,
        })
    }

    /// Releases a previously reserved slice after a CAS write failure. The
    /// slice is subtracted only if the live entry is still the exact
    /// generation incarnation the token was minted for; a replacement entry
    /// (TTL eviction, epoch rollover) is untouched.
    pub fn release(&self, reservation: &StagingReservation) {
        let mut state = self.lock();
        // Scope the `jobs` borrow: `state` is a MutexGuard, so a held entry
        // reference would otherwise conflict with the `total` field update.
        let remaining = {
            let Some(entry) = state.jobs.get_mut(&reservation.job_id) else {
                return;
            };
            if entry.generation != reservation.generation {
                return;
            }
            entry.bytes = entry.bytes.saturating_sub(reservation.bytes);
            entry.bytes
        };
        state.total = state.total.saturating_sub(reservation.bytes);
        if remaining == 0 {
            state.jobs.remove(&reservation.job_id);
        }
    }

    /// Clears a job's entry once its checkpoint commits durably.
    ///
    /// `pre_commit_generation` is the generation captured immediately before
    /// the ledger checkpoint call. The entry is removed only when it is still
    /// the exact owner `(node_id, lease_epoch)` incarnation and its generation
    /// is no newer than the captured one: a TTL replacement or epoch rollover
    /// that raced the checkpoint mints a newer generation and must survive.
    pub fn clear_job_committed(
        &self,
        job_id: &str,
        node_id: &str,
        lease_epoch: u64,
        pre_commit_generation: u64,
    ) {
        let mut state = self.lock();
        if let Some(entry) = state.jobs.get(job_id)
            && entry.node_id == node_id
            && entry.lease_epoch == lease_epoch
            && entry.generation <= pre_commit_generation
        {
            let entry = state.jobs.remove(job_id).expect("entry present");
            state.total = state.total.saturating_sub(entry.bytes);
        }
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

/// Validates a PUT payload against its declared kind. For `chunk_index` the
/// candidate index is additionally fully verified against the chunks already
/// stored in this CAS — BEFORE any budget reserve or write — so an
/// unverifiable index is rejected with 400 and leaves no disk trace.
fn validate_cas_put_payload(
    kind: CasObjectKind,
    digest: &Digest,
    body: &[u8],
    cas: &Store,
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
            cas.verify_chunk_index(digest, &idx).map_err(|_| BAD)?;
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

/// Maximum tree depth walked while verifying a checkpoint closure or
/// expanding an authorization root. The snapshot's root tree is depth 1; a
/// chain of 128 nested directory entries is accepted, depth 129 rejected —
/// the bound that turns a deeply nested malicious tree into a bounded walk.
pub(crate) const MAX_TREE_DEPTH: u32 = 128;

/// Verifies one tree-referenced blob and returns its verified size.
/// `verified_sizes` memoizes digest -> verified size across one closure
/// walk: a repeated digest is verified once, and the same digest appearing
/// with two different declared sizes is rejected.
fn verify_blob_present(
    cas: &Store,
    digest: &Digest,
    expected_size: Option<u64>,
    verified_sizes: &mut HashMap<Digest, u64>,
) -> Result<u64, Answer> {
    if let Some(cached) = verified_sizes.get(digest) {
        if let Some(want_size) = expected_size
            && *cached != want_size
        {
            return Err(BAD);
        }
        return Ok(*cached);
    }
    let size = cas_present_verified(cas, digest).map_err(|_| BAD)?;
    if let Some(want_size) = expected_size
        && size != want_size
    {
        return Err(BAD);
    }
    verified_sizes.insert(digest.clone(), size);
    Ok(size)
}

/// Walks the entire Merkle DAG under `snapshot_digest` and returns its
/// verified root `tree` digest. Every referenced tree/blob/chunk-index is
/// verified exactly once; nested directories beyond [`MAX_TREE_DEPTH`] and
/// any missing/corrupt object fail the checkpoint with `400 bad_request`.
pub(crate) fn verify_snapshot_closure(
    cas: &Store,
    snapshot_digest: &Digest,
) -> Result<Digest, Answer> {
    let snapshot = cas.read_merkle_snapshot(snapshot_digest).map_err(|_| BAD)?;
    let mut visited_trees: HashSet<Digest> = HashSet::new();
    let mut verified_blobs: HashMap<Digest, u64> = HashMap::new();
    // `(tree digest, depth)`; the snapshot root tree is depth 1.
    let mut stack: Vec<(Digest, u32)> = vec![(snapshot.tree.clone(), 1)];
    while let Some((tree_digest, depth)) = stack.pop() {
        if depth > MAX_TREE_DEPTH {
            return Err(BAD);
        }
        if !visited_trees.insert(tree_digest.clone()) {
            continue;
        }
        let tree = cas.read_tree(&tree_digest).map_err(|_| BAD)?;
        for entry in &tree.entries {
            let id = Digest::from_raw_sha256(entry.id);
            match entry.kind {
                TreeEntryKind::Dir => {
                    stack.push((id, depth + 1));
                }
                TreeEntryKind::File | TreeEntryKind::Executable | TreeEntryKind::Symlink => {
                    verify_blob_present(cas, &id, Some(entry.size), &mut verified_blobs)?;
                }
                TreeEntryKind::Gitlink => {}
            }
        }
    }
    Ok(snapshot.tree)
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

/// Expands one ledger-declared authorization root into every digest
/// reachable through its Merkle closure: the root itself, commit/snapshot
/// trees (and parent commits), nested trees, file blobs, chunk indexes and
/// chunks. Returns an error (fail-closed) when any object is unreadable,
/// undecodable or the depth cap is exceeded.
fn expand_root_closure(cas: &Store, root: &Digest) -> Result<HashSet<Digest>, spawn_cas::CasError> {
    let mut out = HashSet::new();
    out.insert(root.clone());
    let mut seed_trees: Vec<Digest> = Vec::new();
    if cas.read_tree(root).is_ok() {
        // The root is itself a `spawn-tree-v1`.
        seed_trees.push(root.clone());
    } else if let Ok(snapshot) = cas.read_merkle_snapshot(root) {
        // The root is a `spawn-snapshot-v1` checkpoint root.
        seed_trees.push(snapshot.tree);
    } else {
        // A `spawn-snapshot-v1` Git envelope or `spawn-commit-v2`.
        let commit = cas.get_commit_object(root)?;
        seed_trees.push(commit.tree().clone());
        for parent in commit.parents() {
            out.insert(parent.clone());
            if let Ok(parent_commit) = cas.get_commit_object(parent) {
                seed_trees.push(parent_commit.tree().clone());
            }
        }
    }

    let mut visited_trees: HashSet<Digest> = HashSet::new();
    let mut stack: Vec<(Digest, u32)> = seed_trees.into_iter().map(|tree| (tree, 1)).collect();
    while let Some((tree_digest, depth)) = stack.pop() {
        if depth > MAX_TREE_DEPTH {
            return Err(spawn_cas::CasError::BadFormat("tree depth exceeds cap"));
        }
        if !visited_trees.insert(tree_digest.clone()) {
            continue;
        }
        let tree = cas.read_tree(&tree_digest)?;
        for entry in &tree.entries {
            let id = Digest::from_raw_sha256(entry.id);
            match entry.kind {
                TreeEntryKind::Dir => stack.push((id, depth + 1)),
                TreeEntryKind::File | TreeEntryKind::Executable | TreeEntryKind::Symlink => {
                    collect_authorized_blob(cas, &id, &mut out)?;
                }
                TreeEntryKind::Gitlink => {}
            }
        }
    }
    Ok(out)
}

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
    roots: HashSet<Digest>,
    /// Digests this node has successfully PUT (or dedup-confirmed) through
    /// this gateway process; authorizes freshly uploaded objects before any
    /// checkpoint commits.
    uploaded: HashSet<Digest>,
    /// Clock millis of the last authenticated CAS call.
    last_touch_ms: u64,
}

/// Process-local job-scoped CAS authorization state for the gateway.
///
/// The ledger is the authority for *roots* (`spawn_node_gw_cas_auth` returns
/// `authorized_roots`); this type adds process-local upload observations and
/// a cached expansion of each root's Merkle closure. Expansion is fail-closed:
/// a root whose closure cannot be fully proven contributes no grants rather
/// than an open-ended read. The closure cache has a soft cap and is cleared
/// wholesale past it.
#[derive(Debug, Default)]
pub(crate) struct JobGrants {
    /// `(job_id, lease_epoch)` -> grant.
    jobs: Mutex<HashMap<(String, u64), JobGrant>>,
    /// Root digest -> fully expanded reachable digest set.
    closures: Mutex<HashMap<Digest, HashSet<Digest>>>,
}

impl JobGrants {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Records or refreshes the ledger-proven roots for an authenticated CAS
    /// call. The caller has already verified the ledger answer's signature.
    pub(crate) fn note_auth(
        &self,
        node_id: &str,
        job_id: &str,
        lease_epoch: u64,
        roots: HashSet<Digest>,
        now_ms: u64,
    ) {
        let mut jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        let key = (job_id.to_owned(), lease_epoch);
        let fresh_grant = JobGrant {
            node_id: node_id.to_owned(),
            roots,
            uploaded: HashSet::new(),
            last_touch_ms: now_ms,
        };
        match jobs.entry(key) {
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
    }

    /// Records a digest the job has just uploaded (or dedup-confirmed)
    /// through this gateway. Idempotent.
    pub(crate) fn note_uploaded(
        &self,
        job_id: &str,
        lease_epoch: u64,
        digest: Digest,
        now_ms: u64,
    ) {
        let mut jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        let key = (job_id.to_owned(), lease_epoch);
        match jobs.entry(key) {
            Entry::Occupied(mut occupied) => {
                let grant = occupied.get_mut();
                grant.uploaded.insert(digest);
                grant.last_touch_ms = now_ms;
            }
            Entry::Vacant(vacant) => {
                // Defensive: every authenticated PUT calls note_auth first,
                // so the grant normally exists. Create the minimal grant so
                // the just-uploaded digest is readable within this request
                // family.
                vacant.insert(JobGrant {
                    node_id: String::new(),
                    roots: HashSet::new(),
                    uploaded: HashSet::from([digest]),
                    last_touch_ms: now_ms,
                });
            }
        }
    }

    /// Returns the cached closure expansion of `root`, expanding and caching
    /// on miss. `None` means the closure could not be fully proven; callers
    /// deny the unprovable subtree.
    fn closure(&self, cas: &Store, root: &Digest) -> Option<HashSet<Digest>> {
        {
            let closures = self.closures.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(cached) = closures.get(root) {
                return Some(cached.clone());
            }
        }
        let expanded = expand_root_closure(cas, root).ok()?;
        let mut closures = self.closures.lock().unwrap_or_else(PoisonError::into_inner);
        if closures.len() >= 2_048 {
            closures.clear();
        }
        closures.insert(root.clone(), expanded.clone());
        Some(expanded)
    }

    /// Returns true iff `digest` is directly uploaded/root-listed for the
    /// `(job_id, lease_epoch)` grant or reachable through one of its root
    /// closures. Unknown grants and unprovable closures deny (fail-closed).
    pub(crate) fn is_authorized(
        &self,
        cas: &Store,
        job_id: &str,
        lease_epoch: u64,
        digest: &Digest,
    ) -> bool {
        let grant = {
            let jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
            jobs.get(&(job_id.to_owned(), lease_epoch)).cloned()
        };
        let Some(grant) = grant else {
            return false;
        };
        if grant.uploaded.contains(digest) || grant.roots.contains(digest) {
            return true;
        }
        for root in &grant.roots {
            let Some(closure) = self.closure(cas, root) else {
                continue;
            };
            if closure.contains(digest) {
                return true;
            }
        }
        false
    }
}

impl Gateway {
    fn cas_store(&self) -> Result<&Store, Answer> {
        self.cas
            .as_deref()
            .ok_or(Answer::Refuse(Refusal::Unavailable))
    }

    /// Maps a ledger CAS/checkpoint answer through the shared refusal logic
    /// and, for a *verified* refusal that means the calling lease or node
    /// identity is dead (`lease_fenced`, `unknown_node`, `revoked`), drops
    /// exactly this caller's `(job, node, epoch)` staging entry. The clear is
    /// owner- and epoch-exact, so a stranger or a non-owner node's refused
    /// call can never remove the lease owner's live budget, and a valid
    /// concurrent newer lease survives.
    fn refuse_cas_lease(
        &self,
        answer: &serde_json::Value,
        verified: bool,
        node_id: &str,
        job_id: &str,
        lease_epoch: u64,
    ) -> Result<(), Answer> {
        match self.refused(answer, verified, node_id) {
            Ok(()) => Ok(()),
            Err(Answer::Refuse(refusal)) => {
                if verified
                    && matches!(
                        refusal,
                        Refusal::LeaseFenced | Refusal::UnknownNode | Refusal::Revoked
                    )
                {
                    self.cas_staging
                        .clear_job_owner_epoch(job_id, node_id, lease_epoch);
                }
                Err(Answer::Refuse(refusal))
            }
            Err(other) => Err(other),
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
    fn authorize_cas_lease(
        &self,
        store: &mut Option<PostgresStore>,
        checked: &Checked<'_>,
        job_id: &str,
        lease_epoch: u64,
        write: bool,
        now: u64,
    ) -> Result<(), Answer> {
        self.verify_cached(checked)?;
        let epoch_i64 = i64::try_from(lease_epoch).map_err(|_| BAD)?;
        let envelope = &checked.envelope;
        let mut verified = None;
        let called = self.ledger(store, |ledger| {
            ledger.node_gw_cas_auth(
                &envelope.node_id,
                &envelope.boot_id,
                job_id,
                epoch_i64,
                write,
                |answer| {
                    let Some(key) = ledger_key(answer).filter(|key| checked.verify(key).is_ok())
                    else {
                        return false;
                    };
                    verified = Some(key);
                    answer["ok"] == true
                },
            )
        })?;
        self.refuse_cas_lease(
            &called.answer,
            verified.is_some(),
            &envelope.node_id,
            job_id,
            lease_epoch,
        )?;
        let (Some(key), true) = (verified, called.committed) else {
            return Err(Refusal::Unavailable.into());
        };
        self.keys.insert(&envelope.node_id, key, &envelope.boot_id);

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
        self.cas_grants
            .note_auth(&envelope.node_id, job_id, lease_epoch, roots, now);
        Ok(())
    }

    pub(crate) fn handle_cas_have(
        &self,
        store: &mut Option<PostgresStore>,
        checked: &Checked<'_>,
        now: u64,
        rid: &Rid,
    ) -> Flow {
        let req = CasHaveRequest::parse(checked.signed_body)
            .map_err(|error| Answer::Refuse(error.refusal()))?;
        self.authorize_cas_lease(store, checked, &req.job_id, req.lease_epoch, false, now)?;
        let cas = self.cas_store()?;
        let mut have = Vec::new();
        let mut missing = Vec::new();
        for raw in req.digests {
            let digest = Digest::parse(&raw).map_err(|_| BAD)?;
            // Authorization first: an unauthorized digest is always reported
            // missing and never probed on disk (no presence oracle across
            // jobs/nodes). An authorized digest counts as present only when
            // it fully verifies (plain object hash, or chunk index + all
            // chunks + whole-file digest), so a corrupt index is re-fetched.
            let present = self
                .cas_grants
                .is_authorized(cas, &req.job_id, req.lease_epoch, &digest)
                && cas_present_verified(cas, &digest).is_ok();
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
        store: &mut Option<PostgresStore>,
        checked: &Checked<'_>,
        digest: &Digest,
        query: &CasObjectQuery,
        now: u64,
    ) -> Flow {
        self.authorize_cas_lease(store, checked, &query.job_id, query.lease_epoch, false, now)?;
        let cas = self.cas_store()?;
        // Job-scoped authorization BEFORE any disk read: a digest outside
        // this job's grant (uploaded set, ledger roots or root closure) is a
        // signed 404, indistinguishable from a genuinely absent object.
        if !self
            .cas_grants
            .is_authorized(cas, &query.job_id, query.lease_epoch, digest)
        {
            return Err(Answer::NotFound);
        }
        // Strict GET query parity with the frozen Go client: no `kind` is
        // carried, so serve a verified whole object when present and fall
        // back to the raw `spawn-chunks-v1` index bytes for chunked files.
        let read = match cas.read(digest) {
            Ok(bytes) => Ok(bytes),
            Err(err) if err.is_not_found() => cas.read_chunk_index_bytes(digest),
            Err(err) => Err(err),
        };
        let bytes = match read {
            Ok(bytes) => bytes,
            Err(err) if err.is_not_found() => return Err(Answer::NotFound),
            Err(_) => return Err(Refusal::Unavailable.into()),
        };
        Ok(Response::bytes(200, bytes).header("Content-Type", "application/octet-stream"))
    }

    pub(crate) fn handle_cas_object_put(
        &self,
        store: &mut Option<PostgresStore>,
        checked: &Checked<'_>,
        digest: &Digest,
        query: &CasObjectQuery,
        now: u64,
        rid: &Rid,
    ) -> Flow {
        let kind = query.kind.ok_or(BAD)?;
        self.authorize_cas_lease(store, checked, &query.job_id, query.lease_epoch, true, now)?;
        let cas = self.cas_store()?;
        let body = checked.signed_body;
        // Hard single-object ceiling, identical to the Go client's
        // `MaxCASObjectBytes` (4 MiB). Reject BEFORE any payload decode,
        // budget reserve or CAS write so an oversized PUT leaves no disk trace.
        if body.len() > CAS_MAX_OBJECT_BYTES {
            return Err(Refusal::TooLarge.into());
        }
        // Payload validation (including full chunk-index verification for
        // `kind=chunk_index`) happens before the budget reserve or any write.
        let maybe_chunk_idx = validate_cas_put_payload(kind, digest, body, cas)?;
        let len_u64 = u64::try_from(body.len()).map_err(|_| Answer::Refuse(Refusal::TooLarge))?;

        // Dedup is verification-aware for chunk indexes: a stored index that
        // decodes and fully verifies is a true duplicate (`stored:false`); a
        // missing or corrupt index falls through to reserve + atomic
        // `put_chunk_index` rename, which repairs the bad inode (even mode
        // 0444) and reports `stored:true`.
        let already = match kind {
            CasObjectKind::ChunkIndex => cas.verify_stored_chunk_index(digest).is_ok(),
            _ => cas.has(digest),
        };
        if already {
            self.cas_grants
                .note_uploaded(&query.job_id, query.lease_epoch, digest.clone(), now);
            let resp = CasObjectPutResponse {
                v: VERSION,
                digest: digest.to_string(),
                stored: false,
                bytes: len_u64,
                server_time_ms: now,
            };
            return Ok(self.signed(200, rid, now, json::to_vec(&resp)));
        }

        let Some(reservation) = self.cas_staging.reserve(
            &query.job_id,
            &checked.envelope.node_id,
            query.lease_epoch,
            len_u64,
            now,
        ) else {
            return Err(Refusal::TooLarge.into());
        };
        let store_res = match (kind, maybe_chunk_idx.as_ref()) {
            (CasObjectKind::ChunkIndex, Some(idx)) => cas.put_chunk_index(NS_BLOB, idx),
            (CasObjectKind::Tree | CasObjectKind::Snapshot | CasObjectKind::Commit, _) => {
                cas.put_bytes(NS_TREE, body).map(drop)
            }
            _ => cas.put_bytes(NS_BLOB, body).map(drop),
        };
        if store_res.is_err() {
            // The write failed transiently: give the reserved slice back at
            // once (generation-guarded) so an immediate retry fits the cap.
            self.cas_staging.release(&reservation);
            return Err(Refusal::Unavailable.into());
        }
        self.cas_grants
            .note_uploaded(&query.job_id, query.lease_epoch, digest.clone(), now);
        let resp = CasObjectPutResponse {
            v: VERSION,
            digest: digest.to_string(),
            stored: true,
            bytes: len_u64,
            server_time_ms: now,
        };
        Ok(self.signed(200, rid, now, json::to_vec(&resp)))
    }

    pub(crate) fn handle_checkpoint(
        &self,
        store: &mut Option<PostgresStore>,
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
        self.authorize_cas_lease(store, checked, job_id, req.lease_epoch, true, now)?;
        let cas = self.cas_store()?;
        let snapshot_digest = Digest::parse(&req.snapshot).map_err(|_| BAD)?;
        let tree_digest = verify_snapshot_closure(cas, &snapshot_digest)?;
        // The optional recovery blobs share a size-memo map with each other
        // (the closure walk has its own internal memo).
        let mut extra_verified: HashMap<Digest, u64> = HashMap::new();
        if let Some(bundle) = req.context_bundle_digest.as_deref() {
            let digest = Digest::parse(bundle).map_err(|_| BAD)?;
            verify_blob_present(cas, &digest, None, &mut extra_verified)?;
        }
        if let Some(tail) = req.transcript_tail_digest.as_deref() {
            let digest = Digest::parse(tail).map_err(|_| BAD)?;
            verify_blob_present(cas, &digest, None, &mut extra_verified)?;
        }
        cas.sync_store()
            .map_err(|_| Answer::Refuse(Refusal::Unavailable))?;

        let epoch_i64 = i64::try_from(req.lease_epoch).map_err(|_| BAD)?;
        let payload = serde_json::json!({
            "turn_seq": req.turn_seq,
            "snapshot_digest": req.snapshot,
            "tree_digest": tree_digest.to_string(),
            "parent_snapshot_digest": req.parent_snapshot,
            "context_bundle_digest": req.context_bundle_digest,
            "transcript_tail_digest": req.transcript_tail_digest,
            "native_session_id": req.native_session_id,
            "source_event_id": req.source_event_id,
            "idempotency_key": req.idempotency_key,
            "reason": req.reason.unwrap_or(CheckpointReason::TurnEnd).as_str(),
            "summary": req.summary,
            "delta_bytes": req.delta_bytes,
        });
        let envelope = &checked.envelope;
        // Capture the budget incarnation immediately before the durable
        // checkpoint call; the post-commit clear only removes this exact
        // generation (a concurrent TTL replacement/rollover survives).
        let pre_commit_generation =
            self.cas_staging
                .generation_for_owner(job_id, &envelope.node_id, req.lease_epoch);
        let mut verified = None;
        let called = self.ledger(store, |ledger| {
            ledger.node_gw_checkpoint(
                &envelope.node_id,
                &envelope.boot_id,
                job_id,
                epoch_i64,
                &payload,
                |answer| {
                    let Some(key) = ledger_key(answer).filter(|key| checked.verify(key).is_ok())
                    else {
                        return false;
                    };
                    verified = Some(key);
                    answer["ok"] == true
                },
            )
        })?;
        self.refuse_cas_lease(
            &called.answer,
            verified.is_some(),
            &envelope.node_id,
            job_id,
            req.lease_epoch,
        )?;
        let (Some(key), true) = (verified, called.committed) else {
            return Err(Refusal::Unavailable.into());
        };
        self.keys.insert(&envelope.node_id, key, &envelope.boot_id);
        self.cas_staging.clear_job_committed(
            job_id,
            &envelope.node_id,
            req.lease_epoch,
            pre_commit_generation,
        );

        let recorded_at_ms = called.answer["recorded_at_ms"].as_u64().unwrap_or(now);
        let dedup = called.answer["dedup"].as_bool().unwrap_or(false);
        let resp = CheckpointResponse {
            v: VERSION,
            job_id: job_id.to_string(),
            lease_epoch: req.lease_epoch,
            turn_seq: req.turn_seq,
            snapshot: req.snapshot,
            tree_digest: tree_digest.to_string(),
            recorded_at_ms,
            dedup,
            server_time_ms: now,
        };
        Ok(self.signed(200, rid, now, json::to_vec(&resp)))
    }
}

#[cfg(test)]
mod staging_budget_tests {
    use super::*;
    use spawn_cas::TreeEntry;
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
            }
        );
        let t2 = b
            .reserve("j1", NODE_A, 1, 60, 1_000)
            .expect("second reserve");
        // Accumulations into the live entry share its generation.
        assert_eq!(t2.generation, 1);
        assert_eq!(t2.bytes, 60);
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
    fn release_is_generation_guarded_and_removes_at_zero() {
        let b = budget();
        let t1 = b.reserve("j1", NODE_A, 1, 60, 0).expect("r1");
        // A matching-generation partial release subtracts the slice.
        let partial = StagingReservation {
            job_id: "j1".into(),
            generation: t1.generation,
            bytes: 20,
        };
        b.release(&partial);
        assert_eq!(b.job_bytes("j1").unwrap().2, 40);
        assert_eq!(b.total_bytes(), 40);

        // TTL expiry replaces the entry with a fresh generation G2.
        let t2 = b
            .reserve("j1", NODE_A, 1, 40, 10_000)
            .expect("post-ttl reserve");
        // The remaining 40 of G1 was evicted at age >= ttl; the new reserve
        // starts a fresh entry of 40 under generation 2.
        assert_eq!(t2.generation, 2);
        assert_eq!(b.job_bytes("j1").unwrap().2, 40);

        // A release token from the old G1 incarnation is a no-op against G2.
        let stale = StagingReservation {
            job_id: "j1".into(),
            generation: t1.generation,
            bytes: 40,
        };
        b.release(&stale);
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
        });
    }

    #[test]
    fn clear_job_committed_respects_generation_owner_and_epoch() {
        // Phase 1: a capture taken before any incarnation (generation 0)
        // must not clear the live G1; the captured current generation does.
        let b = budget();
        b.reserve("j1", NODE_A, 1, 40, 0).expect("reserve");
        b.clear_job_committed("j1", NODE_A, 1, 0);
        assert!(b.job_bytes("j1").is_some());
        b.clear_job_committed("j1", NODE_A, 1, 1);
        assert!(b.job_bytes("j1").is_none());
        assert_eq!(b.total_bytes(), 0);

        // Phase 2: a TTL replacement mints G2. A commit that captured the
        // pre-eviction G1 must not clear the newer G2 incarnation; the exact
        // current generation clears it.
        let b2 = budget();
        b2.reserve("j1", NODE_A, 1, 70, 0).expect("g1");
        b2.reserve("j1", NODE_A, 1, 70, 10_000)
            .expect("g2 after eviction");
        assert_eq!(b2.generation_for_owner("j1", NODE_A, 1), 2);
        b2.clear_job_committed("j1", NODE_A, 1, 1);
        assert_eq!(b2.job_bytes("j1").unwrap().2, 70);
        b2.clear_job_committed("j1", NODE_A, 1, 2);
        assert!(b2.job_bytes("j1").is_none());
        assert_eq!(b2.total_bytes(), 0);

        // Phase 3: owner and epoch guards are exact even with a maximal
        // captured generation.
        let b3 = budget();
        b3.reserve("j1", NODE_A, 1, 30, 0).expect("again");
        b3.clear_job_committed("j1", NODE_B, 1, u64::MAX); // wrong node
        assert!(b3.job_bytes("j1").is_some());
        b3.clear_job_committed("j1", NODE_A, 2, u64::MAX); // wrong epoch
        assert!(b3.job_bytes("j1").is_some());
        b3.clear_job_committed("j1", NODE_A, 1, u64::MAX); // exact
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

    /// Builds a chain of `trees` nested directory trees ending in one file
    /// tree that references a real leaf blob; returns the store and the
    /// root snapshot digest (the snapshot's tree is the outermost tree).
    fn depth_chain(dir: &Path, trees: usize) -> (Store, Digest) {
        let cas = Store::open(dir.to_path_buf()).expect("open unit cas");
        let leaf = cas.put_bytes(NS_BLOB, b"deep-leaf-payload").expect("leaf");
        let mut root_tree = {
            let tree = Tree::from_entries(vec![TreeEntry::file(
                b"leaf.txt".to_vec(),
                &leaf,
                b"deep-leaf-payload".len() as u64,
            )])
            .expect("leaf tree");
            cas.put_tree(&tree).expect("put leaf tree")
        };
        for level in 1..trees {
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
        (cas, snap_digest)
    }

    #[test]
    fn closure_accepts_depth_128_and_rejects_depth_129() {
        let dir_ok = unit_temp_dir("depth128");
        let (cas_ok, snap_ok) = depth_chain(&dir_ok, MAX_TREE_DEPTH as usize);
        assert!(
            verify_snapshot_closure(&cas_ok, &snap_ok).is_ok(),
            "a 128-tree chain (deepest at depth 128) must verify"
        );
        drop(cas_ok);
        let _ = std::fs::remove_dir_all(&dir_ok);

        let dir_bad = unit_temp_dir("depth129");
        let (cas_bad, snap_bad) = depth_chain(&dir_bad, MAX_TREE_DEPTH as usize + 1);
        assert!(
            verify_snapshot_closure(&cas_bad, &snap_bad).is_err(),
            "a 129-tree chain must be rejected by the depth cap"
        );
        drop(cas_bad);
        let _ = std::fs::remove_dir_all(&dir_bad);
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
        // The root itself is directly authorized.
        assert!(grants.is_authorized(&cas, "j1", 1, &tree_digest));
        // The referenced file is reachable through the cached closure.
        assert!(grants.is_authorized(&cas, "j1", 1, &secret));
        // An unrelated digest is denied.
        let other = sha256_of(b"not-in-closure");
        assert!(!grants.is_authorized(&cas, "j1", 1, &other));
        // Unknown job/epoch grants deny.
        assert!(!grants.is_authorized(&cas, "j2", 1, &secret));
        assert!(!grants.is_authorized(&cas, "j1", 2, &secret));
        // A process-local upload is authorized even with no root closure.
        let fresh = sha256_of(b"fresh-upload");
        grants.note_uploaded("j1", 1, fresh.clone(), 101);
        assert!(grants.is_authorized(&cas, "j1", 1, &fresh));
        drop(cas);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
