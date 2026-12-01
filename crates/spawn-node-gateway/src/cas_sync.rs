//! Cross-host D6 CAS incremental sync & durable checkpoint endpoints
//! (`POST /node/v1/cas/have`, `GET|PUT /node/v1/cas/objects/<digest>`,
//! `POST /node/v1/jobs/<job_id>/checkpoint`).

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};

use spawn_cas::{
    CHUNK_MAX, ChunkIndex, CommitV2, Digest, NS_BLOB, NS_TREE, Snapshot, Store, Tree,
    TreeEntryKind, sha256_of,
};
use spawn_node_proto::cas_sync::{
    CAS_GLOBAL_MAX_STAGED_BYTES, CAS_JOB_MAX_STAGED_BYTES, CasHaveRequest, CasHaveResponse,
    CasObjectKind, CasObjectPutResponse, CasObjectQuery, CheckpointReason, CheckpointRequest,
    CheckpointResponse,
};
use spawn_node_proto::{Checked, Refusal, VERSION, json};
use spawn_postgres::PostgresStore;

use crate::gateway::{Answer, BAD, Flow, Gateway, Rid, ledger_key};
use crate::http::Response;

#[derive(Debug, Default)]
struct StagingState {
    per_job: HashMap<String, u64>,
    total: u64,
}

/// Tracks staged upload bytes per active leased job (`256 MiB`) and globally (`4 GiB`)
/// prior to durable checkpoint commit.
#[derive(Debug, Default)]
pub struct StagingBudget {
    state: Mutex<StagingState>,
}

impl StagingBudget {
    /// Reserves `bytes` against both per-job and global staging budgets.
    pub fn reserve(&self, job_id: &str, bytes: u64) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let current_job = guard.per_job.get(job_id).copied().unwrap_or(0);
        let Some(next_job) = current_job.checked_add(bytes) else {
            return false;
        };
        let Some(next_total) = guard.total.checked_add(bytes) else {
            return false;
        };
        if next_job > CAS_JOB_MAX_STAGED_BYTES || next_total > CAS_GLOBAL_MAX_STAGED_BYTES {
            return false;
        }
        guard.per_job.insert(job_id.to_string(), next_job);
        guard.total = next_total;
        true
    }

    /// Releases a previously reserved slice (e.g., if writing to CAS fails).
    pub fn release(&self, job_id: &str, bytes: u64) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.total = guard.total.saturating_sub(bytes);
        if let Some(used) = guard.per_job.get_mut(job_id) {
            *used = used.saturating_sub(bytes);
            if *used == 0 {
                guard.per_job.remove(job_id);
            }
        }
    }

    /// Clears staged upload accounting once a job's checkpoint commits durably.
    pub fn clear_job(&self, job_id: &str) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(used) = guard.per_job.remove(job_id) {
            guard.total = guard.total.saturating_sub(used);
        }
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
    if body.len() > CHUNK_MAX {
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
        self.refused(&called.answer, verified.is_some(), &envelope.node_id)?;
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

        if !self.cas_staging.reserve(&query.job_id, len_u64) {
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
            self.cas_staging.release(&query.job_id, len_u64);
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
        self.refused(&called.answer, verified.is_some(), &envelope.node_id)?;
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
