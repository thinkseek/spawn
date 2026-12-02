//! Cross-host D6 CAS incremental sync & durable checkpoint endpoints
//! (`POST /node/v1/cas/have`, `GET|PUT /node/v1/cas/objects/<digest>`,
//! `POST /node/v1/jobs/<job_id>/checkpoint`).

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};

use spawn_cas::{
    ChunkIndex, CommitV2, Digest, NS_BLOB, NS_TREE, Snapshot, Store, Tree, TreeEntryKind, sha256_of,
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

/// One job's live staging accounting, bound to the lease epoch that owns it.
#[derive(Debug, Clone)]
struct JobStaging {
    /// Lease epoch the reservations belong to; a newer epoch invalidates it.
    lease_epoch: u64,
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
}

/// Tracks staged upload bytes per active leased job against both a per-job
/// cap (`CAS_JOB_MAX_STAGED_BYTES`, 256 MiB) and a global cap
/// (`CAS_GLOBAL_MAX_STAGED_BYTES`, 4 GiB).
///
/// The accounting is clock-driven and lease-epoch-aware:
/// * idle entries past `ttl_ms` are evicted before every budget check;
/// * a reserve carrying a newer `lease_epoch` drops the stale epoch's bytes;
/// * releases and terminal clears are epoch-guarded so a valid concurrent
///   newer lease can never have its budget subtracted by an old lease.
///
/// Without these rules a sync that died mid-checkpoint (failed commit,
/// fencing, crashed node) left its bytes counted forever and the job's next
/// lease hit a permanent 413 self-lock.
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

    /// Reserves `bytes` for `job_id` under `lease_epoch` at `now_ms`.
    ///
    /// Returns `false` (without mutating any accounting or touch time) when
    /// the addition would exceed the per-job or global cap, overflow, or the
    /// carried epoch is older than the entry's current epoch (a stale lease
    /// must never roll a newer lease's accounting backwards). A newer epoch
    /// drops the stale entry's bytes first.
    pub fn reserve(&self, job_id: &str, lease_epoch: u64, bytes: u64, now_ms: u64) -> bool {
        let mut state = self.lock();
        Self::evict_expired(&mut state, self.limits.ttl_ms, now_ms);

        let current_epoch = state.jobs.get(job_id).map(|entry| entry.lease_epoch);
        if current_epoch.is_some_and(|current| lease_epoch < current) {
            // Stale epoch against a live newer lease: no mutation at all.
            return false;
        }
        // A newer lease epoch means the previous lease's staging is stale:
        // drop its bytes immediately before counting the new reservation.
        let rollover = current_epoch.is_some_and(|current| lease_epoch > current);
        if rollover && let Some(stale) = state.jobs.remove(job_id) {
            state.total = state.total.saturating_sub(stale.bytes);
        }

        let used = state.jobs.get(job_id).map_or(0, |entry| entry.bytes);
        let Some(next_job) = used.checked_add(bytes) else {
            return false;
        };
        let Some(next_total) = state.total.checked_add(bytes) else {
            return false;
        };
        if next_job > self.limits.per_job_max || next_total > self.limits.global_max {
            // Rejected: no insert, no byte change, no last_touch update.
            return false;
        }
        state.total = next_total;
        state.jobs.insert(
            job_id.to_owned(),
            JobStaging {
                lease_epoch,
                bytes: next_job,
                last_touch_ms: now_ms,
            },
        );
        true
    }

    /// Releases a previously reserved slice after a CAS write failure.
    /// Epoch-guarded: a release from a stale epoch never touches a newer
    /// lease's accounting.
    pub fn release(&self, job_id: &str, lease_epoch: u64, bytes: u64) {
        let mut state = self.lock();
        // Scope the `jobs` borrow: `state` is a MutexGuard, so a held entry
        // reference would otherwise conflict with the `total` field update.
        let remaining = {
            let Some(entry) = state.jobs.get_mut(job_id) else {
                return;
            };
            if entry.lease_epoch != lease_epoch {
                return;
            }
            entry.bytes = entry.bytes.saturating_sub(bytes);
            entry.bytes
        };
        state.total = state.total.saturating_sub(bytes);
        if remaining == 0 {
            state.jobs.remove(job_id);
        }
    }

    /// Clears all staging accounting for a job once its checkpoint commits
    /// durably (the current lease owns the entry).
    pub fn clear_job(&self, job_id: &str) {
        let mut state = self.lock();
        if let Some(entry) = state.jobs.remove(job_id) {
            state.total = state.total.saturating_sub(entry.bytes);
        }
    }

    /// Clears a job's staging only when its recorded epoch is no newer than
    /// `lease_epoch`. Used when the ledger refuses a CAS/checkpoint call with
    /// a fencing/terminal status: the refusing epoch is dead, but a valid
    /// concurrent newer lease (epoch greater) must survive.
    pub fn clear_job_epoch(&self, job_id: &str, lease_epoch: u64) {
        let mut state = self.lock();
        if let Some(entry) = state.jobs.get(job_id)
            && entry.lease_epoch > lease_epoch
        {
            return;
        }
        if let Some(entry) = state.jobs.remove(job_id) {
            state.total = state.total.saturating_sub(entry.bytes);
        }
    }

    #[cfg(test)]
    fn job_bytes(&self, job_id: &str) -> Option<(u64, u64, u64)> {
        let state = self.lock();
        state
            .jobs
            .get(job_id)
            .map(|entry| (entry.lease_epoch, entry.bytes, entry.last_touch_ms))
    }

    #[cfg(test)]
    fn total_bytes(&self) -> u64 {
        self.lock().total
    }
}

fn cas_has_any(cas: &Store, digest: &Digest) -> bool {
    cas.has(digest) || cas.chunk_index_path(digest).is_file()
}

fn validate_cas_put_payload(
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

/// Verifies a content blob (either unchunked object or `spawn-chunks-v1` index + all chunks).
fn verify_blob_present(
    cas: &Store,
    digest: &Digest,
    expected_size: Option<u64>,
) -> Result<(), Answer> {
    if cas.has(digest) {
        let bytes = cas.read(digest).map_err(|_| BAD)?;
        if let Some(want_size) = expected_size
            && u64::try_from(bytes.len()).ok() != Some(want_size)
        {
            return Err(BAD);
        }
        return Ok(());
    }
    let idx = cas.read_chunk_index(digest).map_err(|_| BAD)?;
    if &idx.file_id != digest {
        return Err(BAD);
    }
    if let Some(want_size) = expected_size
        && idx.file_size != want_size
    {
        return Err(BAD);
    }
    for chunk in &idx.chunks {
        if !cas.has(&chunk.id) {
            return Err(BAD);
        }
    }
    Ok(())
}

/// Walks the entire Merkle DAG under `snapshot_digest` and returns its verified root `tree` digest.
pub(crate) fn verify_snapshot_closure(
    cas: &Store,
    snapshot_digest: &Digest,
) -> Result<Digest, Answer> {
    let snapshot = cas.read_merkle_snapshot(snapshot_digest).map_err(|_| BAD)?;
    let mut visited = HashSet::new();
    let mut stack = vec![snapshot.tree.clone()];
    while let Some(tree_digest) = stack.pop() {
        if !visited.insert(tree_digest.clone()) {
            continue;
        }
        let tree = cas.read_tree(&tree_digest).map_err(|_| BAD)?;
        for entry in &tree.entries {
            match entry.kind {
                TreeEntryKind::Dir => {
                    stack.push(Digest::from_raw_sha256(entry.id));
                }
                TreeEntryKind::File | TreeEntryKind::Executable | TreeEntryKind::Symlink => {
                    verify_blob_present(cas, &Digest::from_raw_sha256(entry.id), Some(entry.size))?;
                }
                TreeEntryKind::Gitlink => {}
            }
        }
    }
    Ok(snapshot.tree)
}

impl Gateway {
    fn cas_store(&self) -> Result<&Store, Answer> {
        self.cas
            .as_deref()
            .ok_or(Answer::Refuse(Refusal::Unavailable))
    }

    /// Maps a ledger CAS/checkpoint answer through the shared refusal logic
    /// and, for refusals that mean the calling lease or node identity is
    /// dead (`lease_fenced`, `unknown_node`, `revoked`), immediately drops
    /// this job's staging accounting for the refused epoch. The budget clear
    /// is epoch-guarded, so a valid concurrent newer lease survives.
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
                if matches!(
                    refusal,
                    Refusal::LeaseFenced | Refusal::UnknownNode | Refusal::Revoked
                ) {
                    self.cas_staging.clear_job_epoch(job_id, lease_epoch);
                }
                Err(Answer::Refuse(refusal))
            }
            Err(other) => Err(other),
        }
    }

    fn authorize_cas_lease(
        &self,
        store: &mut Option<PostgresStore>,
        checked: &Checked<'_>,
        job_id: &str,
        lease_epoch: u64,
        write: bool,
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
        self.authorize_cas_lease(store, checked, &req.job_id, req.lease_epoch, false)?;
        let cas = self.cas_store()?;
        let mut have = Vec::new();
        let mut missing = Vec::new();
        for raw in req.digests {
            let digest = Digest::parse(&raw).map_err(|_| BAD)?;
            if cas_has_any(cas, &digest) {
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
    ) -> Flow {
        self.authorize_cas_lease(store, checked, &query.job_id, query.lease_epoch, false)?;
        let cas = self.cas_store()?;
        let read = match query.kind {
            Some(CasObjectKind::ChunkIndex) => cas.read_chunk_index_bytes(digest),
            Some(_) => cas.read(digest),
            None => match cas.read(digest) {
                Ok(bytes) => Ok(bytes),
                Err(err) if err.is_not_found() => cas.read_chunk_index_bytes(digest),
                Err(err) => Err(err),
            },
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
        self.authorize_cas_lease(store, checked, &query.job_id, query.lease_epoch, true)?;
        let cas = self.cas_store()?;
        let body = checked.signed_body;
        // Hard single-object ceiling, identical to the Go client's
        // `MaxCASObjectBytes` (4 MiB). Reject BEFORE any payload decode,
        // budget reserve or CAS write so an oversized PUT leaves no disk trace.
        if body.len() > CAS_MAX_OBJECT_BYTES {
            return Err(Refusal::TooLarge.into());
        }
        let maybe_chunk_idx = validate_cas_put_payload(kind, digest, body)?;
        let len_u64 = u64::try_from(body.len()).map_err(|_| Answer::Refuse(Refusal::TooLarge))?;

        let already = match kind {
            CasObjectKind::ChunkIndex => cas.chunk_index_path(digest).is_file(),
            _ => cas.has(digest),
        };
        if already {
            let resp = CasObjectPutResponse {
                v: VERSION,
                digest: digest.to_string(),
                stored: false,
                bytes: len_u64,
                server_time_ms: now,
            };
            return Ok(self.signed(200, rid, now, json::to_vec(&resp)));
        }

        if !self
            .cas_staging
            .reserve(&query.job_id, query.lease_epoch, len_u64, now)
        {
            return Err(Refusal::TooLarge.into());
        }
        let store_res = match (kind, maybe_chunk_idx.as_ref()) {
            (CasObjectKind::ChunkIndex, Some(idx)) => cas.put_chunk_index(NS_BLOB, idx),
            (CasObjectKind::Tree | CasObjectKind::Snapshot | CasObjectKind::Commit, _) => {
                cas.put_bytes(NS_TREE, body).map(drop)
            }
            _ => cas.put_bytes(NS_BLOB, body).map(drop),
        };
        if store_res.is_err() {
            // The write failed transiently: give the reserved slice back at
            // once (epoch-guarded) so an immediate retry fits the cap.
            self.cas_staging
                .release(&query.job_id, query.lease_epoch, len_u64);
            return Err(Refusal::Unavailable.into());
        }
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
        self.verify_cached(checked)?;
        let cas = self.cas_store()?;
        let snapshot_digest = Digest::parse(&req.snapshot).map_err(|_| BAD)?;
        let tree_digest = verify_snapshot_closure(cas, &snapshot_digest)?;
        if let Some(bundle) = req.context_bundle_digest.as_deref() {
            let digest = Digest::parse(bundle).map_err(|_| BAD)?;
            verify_blob_present(cas, &digest, None)?;
        }
        if let Some(tail) = req.transcript_tail_digest.as_deref() {
            let digest = Digest::parse(tail).map_err(|_| BAD)?;
            verify_blob_present(cas, &digest, None)?;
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
        self.cas_staging.clear_job(job_id);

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

    fn budget() -> StagingBudget {
        StagingBudget::with_limits(100, 250, 10_000)
    }

    #[test]
    fn reserve_accumulates_and_rejects_over_cap_without_touch() {
        let b = budget();
        assert!(b.reserve("j1", 1, 40, 0));
        assert!(b.reserve("j1", 1, 60, 1_000)); // exactly the per-job cap
        let (epoch, bytes, touch) = b.job_bytes("j1").unwrap();
        assert_eq!((epoch, bytes, touch), (1, 100, 1_000));
        assert_eq!(b.total_bytes(), 100);

        // Over the per-job cap: rejected and the touch time stays at 1_000.
        assert!(!b.reserve("j1", 1, 1, 9_000));
        assert_eq!(b.job_bytes("j1").unwrap(), (1, 100, 1_000));
        assert_eq!(b.total_bytes(), 100);

        // Repeated 413-style retries never extend the TTL touch.
        assert!(!b.reserve("j1", 1, 5, 9_999));
        assert_eq!(b.job_bytes("j1").unwrap(), (1, 100, 1_000));
    }

    #[test]
    fn global_cap_is_enforced_across_jobs() {
        let b = StagingBudget::with_limits(100, 150, 10_000);
        assert!(b.reserve("j1", 1, 100, 0));
        assert!(b.reserve("j2", 1, 50, 0)); // global exactly 150
        assert!(!b.reserve("j3", 1, 1, 0)); // global would be 151
        assert!(b.job_bytes("j3").is_none());
        assert_eq!(b.total_bytes(), 150);
    }

    #[test]
    fn ttl_eviction_frees_per_job_and_global_before_check() {
        let b = budget();
        assert!(b.reserve("j1", 1, 100, 0));
        assert!(b.reserve("j2", 1, 50, 0)); // global cap is 250: 150 used
        // At age exactly ttl the entry is expired (>=).
        assert!(b.reserve("j3", 1, 100, 10_000));
        // j1 (touch 0, age 10_000) evicted: its 100 freed. j2 touched at 0
        // too and is also evicted. j3 now holds 100.
        assert!(b.job_bytes("j1").is_none());
        assert!(b.job_bytes("j2").is_none());
        assert_eq!(b.job_bytes("j3").unwrap().1, 100);
        assert_eq!(b.total_bytes(), 100);

        // A reserve just inside the TTL does not evict the idle entry:
        // j1 (touch 0, age 9_999 < 10_000) still holds its full 100 bytes,
        // and a second job whose per-job cap would be exceeded is rejected.
        let b2 = budget();
        assert!(b2.reserve("j1", 1, 100, 0));
        assert!(!b2.reserve("j2", 1, 101, 9_999)); // per-job cap is 100
        assert_eq!(b2.job_bytes("j1").unwrap(), (1, 100, 0));
        assert!(b2.job_bytes("j2").is_none());
        assert_eq!(b2.total_bytes(), 100);
    }

    #[test]
    fn epoch_rollover_drops_stale_bytes_in_reserve() {
        let b = budget();
        assert!(b.reserve("j1", 1, 100, 0)); // old lease fills the cap
        // A newer epoch reserves: the stale 100 is dropped first, so the
        // full cap is available to the new lease.
        assert!(b.reserve("j1", 2, 100, 5_000));
        assert_eq!(b.job_bytes("j1").unwrap(), (2, 100, 5_000));
        assert_eq!(b.total_bytes(), 100);

        // An older epoch is rejected outright and cannot roll the entry
        // backwards or extend its touch time.
        assert!(!b.reserve("j1", 1, 1, 6_000));
        assert_eq!(b.job_bytes("j1").unwrap(), (2, 100, 5_000));
        assert_eq!(b.total_bytes(), 100);
    }

    #[test]
    fn release_is_epoch_guarded_and_removes_at_zero() {
        let b = budget();
        assert!(b.reserve("j1", 1, 60, 0));
        // Stale-epoch release is a no-op.
        b.release("j1", 2, 60);
        assert_eq!(b.job_bytes("j1").unwrap().1, 60);
        assert_eq!(b.total_bytes(), 60);
        // Correct epoch releases exactly the slice.
        b.release("j1", 1, 20);
        assert_eq!(b.job_bytes("j1").unwrap().1, 40);
        assert_eq!(b.total_bytes(), 40);
        b.release("j1", 1, 40);
        assert!(b.job_bytes("j1").is_none());
        assert_eq!(b.total_bytes(), 0);
        // Releasing an unknown job is harmless.
        b.release("nope", 1, 10);
    }

    #[test]
    fn clear_job_epoch_protects_a_newer_concurrent_lease() {
        let b = budget();
        assert!(b.reserve("j1", 1, 40, 0));
        // A terminal refusal for the dead epoch 1 clears it.
        b.clear_job_epoch("j1", 1);
        assert!(b.job_bytes("j1").is_none());
        assert_eq!(b.total_bytes(), 0);

        // A valid newer lease (epoch 3) is alive when an old epoch-1 refusal
        // arrives: the guarded clear must not remove it.
        assert!(b.reserve("j1", 3, 70, 1_000));
        b.clear_job_epoch("j1", 1);
        assert_eq!(b.job_bytes("j1").unwrap(), (3, 70, 1_000));
        assert_eq!(b.total_bytes(), 70);
        // A clear at the current epoch removes it.
        b.clear_job_epoch("j1", 3);
        assert!(b.job_bytes("j1").is_none());
        assert_eq!(b.total_bytes(), 0);
    }

    #[test]
    fn clear_job_unconditionally_drops_the_entry() {
        let b = budget();
        assert!(b.reserve("j1", 1, 30, 0));
        assert!(b.reserve("j2", 1, 20, 0));
        b.clear_job("j1");
        assert!(b.job_bytes("j1").is_none());
        assert_eq!(b.job_bytes("j2").unwrap().1, 20);
        assert_eq!(b.total_bytes(), 20);
        b.clear_job("j1"); // idempotent
    }
}
