//! `spawn-cas-batch-v1` (wire magic `SCB1`) binary batch framing shared by

use serde::{Deserialize, Serialize};

use super::cas_sync::{CAS_MAX_OBJECT_BYTES, CasObjectKind, check_sha256_digest, parse_limited};
use super::codec::{MAX_SAFE, unhex};
use super::target::is_job_id;
use super::{Error, Limit, VERSION};

/// The 8-byte SCB1 magic: ASCII `SCB1` followed by the protocol bytes
pub const CAS_BATCH_MAGIC: &[u8; 8] = b"SCB1\x00\x00\x00\x01";

/// Maximum entries in one batch, for both routes (`1..=256`).
pub const CAS_BATCH_MAX_OBJECTS: usize = 256;

/// Maximum sum of entry payload bytes in one batch response/request (16 MiB).
pub const CAS_BATCH_MAX_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;

/// Maximum total `batch-put` body: the 16 MiB payload cap plus 64 KiB of
pub const CAS_BATCH_MAX_BODY: usize = CAS_BATCH_MAX_PAYLOAD_BYTES + 64 * 1024;

/// Maximum `batch-get` JSON request body (256 KiB). This is
pub const CAS_BATCH_GET_MAX_BODY: usize = 256 * 1024;

/// `batch-get` record status `0`: the digest is outside the lease grant,
pub const CAS_BATCH_STATUS_NOT_FOUND: u8 = 0;
/// `batch-get` record status `1`: the verified whole object (or the raw
pub const CAS_BATCH_STATUS_FOUND: u8 = 1;
/// `batch-get` record status `2`: the 16 MiB total response payload cap was
pub const CAS_BATCH_STATUS_TRUNCATED_RETRY: u8 = 2;

/// `batch-put` kind tag `1`: [`CasObjectKind::Blob`].
pub const CAS_BATCH_KIND_BLOB: u8 = 1;
/// `batch-put` kind tag `2`: [`CasObjectKind::Chunk`].
pub const CAS_BATCH_KIND_CHUNK: u8 = 2;
/// `batch-put` kind tag `3`: [`CasObjectKind::ChunkIndex`] (tag order is
pub const CAS_BATCH_KIND_CHUNK_INDEX: u8 = 3;
/// `batch-put` kind tag `4`: [`CasObjectKind::Tree`].
pub const CAS_BATCH_KIND_TREE: u8 = 4;
/// `batch-put` kind tag `5`: [`CasObjectKind::Snapshot`].
pub const CAS_BATCH_KIND_SNAPSHOT: u8 = 5;
/// `batch-put` kind tag `6`: [`CasObjectKind::Commit`].
pub const CAS_BATCH_KIND_COMMIT: u8 = 6;

/// Maps a logical CAS kind to its SCB1 `batch-put` tag.
pub const fn cas_batch_kind_tag(kind: CasObjectKind) -> u8 {
    match kind {
        CasObjectKind::Blob => CAS_BATCH_KIND_BLOB,
        CasObjectKind::Chunk => CAS_BATCH_KIND_CHUNK,
        CasObjectKind::ChunkIndex => CAS_BATCH_KIND_CHUNK_INDEX,
        CasObjectKind::Tree => CAS_BATCH_KIND_TREE,
        CasObjectKind::Snapshot => CAS_BATCH_KIND_SNAPSHOT,
        CasObjectKind::Commit => CAS_BATCH_KIND_COMMIT,
    }
}

/// Maps an SCB1 `batch-put` kind tag (`1..=6`) to the logical kind; `None`
pub const fn cas_batch_kind_from_tag(tag: u8) -> Option<CasObjectKind> {
    match tag {
        CAS_BATCH_KIND_BLOB => Some(CasObjectKind::Blob),
        CAS_BATCH_KIND_CHUNK => Some(CasObjectKind::Chunk),
        CAS_BATCH_KIND_CHUNK_INDEX => Some(CasObjectKind::ChunkIndex),
        CAS_BATCH_KIND_TREE => Some(CasObjectKind::Tree),
        CAS_BATCH_KIND_SNAPSHOT => Some(CasObjectKind::Snapshot),
        CAS_BATCH_KIND_COMMIT => Some(CasObjectKind::Commit),
        _ => None,
    }
}

fn len_be_u32(value: usize) -> [u8; 4] {
    u32::try_from(value)
        .expect("SCB1 counts and payload lengths are bounded below u32::MAX")
        .to_be_bytes()
}

/// The signed strict-JSON request body of `POST /node/v1/cas/batch-get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CasBatchGetRequest {
    /// Protocol version; required and must equal [`VERSION`] (`1`).
    pub v: u64,
    /// Job identifier holding the lease.
    pub job_id: String,
    /// Monotonic lease epoch (`>= 1`).
    pub lease_epoch: u64,
    /// Canonical `sha256:<64 lowercase hex>` digests, `1..=`
    pub digests: Vec<String>,
}

impl CasBatchGetRequest {
    /// Parses strict JSON within [`Limit::CasBatchGet`] and validates every
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let parsed: Self = parse_limited(bytes, Limit::CasBatchGet)?;
        parsed.validate()?;
        Ok(parsed)
    }

    /// Validates the required version, job id, lease epoch and the digest
    pub fn validate(&self) -> Result<(), Error> {
        if self.v != VERSION {
            return Err(Error::Body("cas_batch_get version mismatch"));
        }
        if !is_job_id(&self.job_id) {
            return Err(Error::Body("cas_batch_get invalid job_id"));
        }
        if self.lease_epoch == 0 || self.lease_epoch >= MAX_SAFE {
            return Err(Error::Body("cas_batch_get invalid lease_epoch"));
        }
        if self.digests.is_empty() || self.digests.len() > CAS_BATCH_MAX_OBJECTS {
            return Err(Error::Body("cas_batch_get digests must be 1..=256"));
        }
        for digest in &self.digests {
            check_sha256_digest(digest)?;
        }
        Ok(())
    }

    /// The validated request digests as raw 32-byte SHA-256 values in order.
    pub fn raw_digests(&self) -> Vec<[u8; 32]> {
        self.digests
            .iter()
            .map(|digest| {
                let hex = digest
                    .strip_prefix("sha256:")
                    .expect("CasBatchGetRequest validated the sha256: prefix");
                let raw = unhex(hex, 64).expect("CasBatchGetRequest validated 64 hex digits");
                let mut out = [0u8; 32];
                out.copy_from_slice(&raw);
                out
            })
            .collect()
    }
}

/// One decoded `batch-put` entry: raw digest, SCB1 kind and exact payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasBatchPutEntry {
    /// The entry's content digest as raw SHA-256 bytes.
    pub digest: [u8; 32],
    /// The logical payload kind decoded from the `1..=6` tag.
    pub kind: CasObjectKind,
    /// The entry's exact payload bytes (at most [`CAS_MAX_OBJECT_BYTES`]).
    pub payload: Vec<u8>,
}

/// A fully frame-validated `batch-put` request, entries in wire order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasBatchPutRequest {
    /// The batch's entries.
    pub entries: Vec<CasBatchPutEntry>,
}

fn decode_scb1<T>(
    body: &[u8],
    check_count: impl FnOnce(usize) -> Result<(), Error>,
    mut on_entry: impl FnMut([u8; 32], u8, &[u8]) -> Result<T, Error>,
) -> Result<Vec<T>, Error> {
    if body.len() < 12 || &body[..8] != CAS_BATCH_MAGIC.as_slice() {
        return Err(Error::Target);
    }
    let count = u32::from_be_bytes(body[8..12].try_into().map_err(|_| Error::Target)?) as usize;
    check_count(count)?;
    let mut cursor = 12usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        if cursor + 37 > body.len() {
            return Err(Error::Target);
        }
        let mut digest = [0u8; 32];
        digest.copy_from_slice(&body[cursor..cursor + 32]);
        let byte = body[cursor + 32];
        let len = u32::from_be_bytes(
            body[cursor + 33..cursor + 37]
                .try_into()
                .map_err(|_| Error::Target)?,
        ) as usize;
        cursor += 37;
        if cursor + len > body.len() {
            return Err(Error::Target);
        }
        let entry = on_entry(digest, byte, &body[cursor..cursor + len])?;
        cursor += len;
        out.push(entry);
    }
    (cursor == body.len()).then_some(out).ok_or(Error::Target)
}

/// Decodes and fully validates an SCB1 `batch-put` body.
pub fn decode_batch_put(body: &[u8]) -> Result<CasBatchPutRequest, Error> {
    let mut payload_sum = 0usize;
    let entries = decode_scb1(
        body,
        |count| {
            (1..=CAS_BATCH_MAX_OBJECTS)
                .contains(&count)
                .then_some(())
                .ok_or(Error::Body("cas_batch_put count must be 1..=256"))
        },
        |digest, tag, payload| {
            let kind = cas_batch_kind_from_tag(tag).ok_or(Error::Target)?;
            if payload.len() > CAS_MAX_OBJECT_BYTES {
                return Err(Error::Body("cas_batch_put entry payload over 4 MiB"));
            }
            payload_sum = payload_sum
                .checked_add(payload.len())
                .ok_or(Error::Body("cas_batch_put payload length overflow"))?;
            if payload_sum > CAS_BATCH_MAX_PAYLOAD_BYTES {
                return Err(Error::Body("cas_batch_put payload sum over 16 MiB"));
            }
            Ok(CasBatchPutEntry {
                digest,
                kind,
                payload: payload.to_vec(),
            })
        },
    )?;
    Ok(CasBatchPutRequest { entries })
}

/// Encodes a `batch-put` body from validated entries (tests and Rust
pub fn encode_batch_put(entries: &[CasBatchPutEntry]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + entries.len() * 37);
    out.extend_from_slice(CAS_BATCH_MAGIC);
    out.extend_from_slice(&len_be_u32(entries.len()));
    for entry in entries {
        out.extend_from_slice(&entry.digest);
        out.push(cas_batch_kind_tag(entry.kind));
        out.extend_from_slice(&len_be_u32(entry.payload.len()));
        out.extend_from_slice(&entry.payload);
    }
    out
}

/// One encoded `batch-get` response record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasBatchGetRecord {
    /// The record's raw digest, echoing the request digest at this position.
    pub digest: [u8; 32],
    /// Status byte: one of [`CAS_BATCH_STATUS_NOT_FOUND`],
    pub status: u8,
    /// The payload for a [`CAS_BATCH_STATUS_FOUND`] record; empty otherwise.
    pub payload: Vec<u8>,
}

impl CasBatchGetRecord {
    /// A `not_found` record (unauthorized, missing or corrupt): empty.
    pub fn not_found(digest: [u8; 32]) -> Self {
        Self {
            digest,
            status: CAS_BATCH_STATUS_NOT_FOUND,
            payload: Vec::new(),
        }
    }

    /// A `found` record carrying the verified object/chunk-index bytes.
    pub fn found(digest: [u8; 32], payload: Vec<u8>) -> Self {
        Self {
            digest,
            status: CAS_BATCH_STATUS_FOUND,
            payload,
        }
    }

    /// A `truncated_retry` record: the response cap was reached here; the
    pub fn truncated_retry(digest: [u8; 32]) -> Self {
        Self {
            digest,
            status: CAS_BATCH_STATUS_TRUNCATED_RETRY,
            payload: Vec::new(),
        }
    }

    /// The exact encoded size of this record (`32 + 1 + 4 + payload`).
    pub fn encoded_len(&self) -> usize {
        32 + 1 + 4 + self.payload.len()
    }
}

/// Incremental single-buffer `batch-get` response encoder.
#[derive(Debug)]
pub struct BatchGetEncoder {
    out: Vec<u8>,
    declared: usize,
    written: usize,
}

impl BatchGetEncoder {
    const RECORD_HEAD: usize = 32 + 1 + 4;

    /// Starts a response that will carry exactly `count` records (the
    pub fn new(count: usize) -> Self {
        Self::with_payload_capacity(count, 0)
    }

    /// Like [`BatchGetEncoder::new`] but additionally reserves
    pub fn with_payload_capacity(count: usize, payload_bytes: usize) -> Self {
        let mut out = Vec::with_capacity(
            CAS_BATCH_MAGIC.len() + 4 + count * Self::RECORD_HEAD + payload_bytes,
        );
        out.extend_from_slice(CAS_BATCH_MAGIC);
        out.extend_from_slice(&len_be_u32(count));
        Self {
            out,
            declared: count,
            written: 0,
        }
    }

    fn push(&mut self, digest: &[u8; 32], status: u8, payload: &[u8]) {
        assert!(
            self.written < self.declared,
            "BatchGetEncoder: more records pushed than the declared count {}",
            self.declared
        );
        self.out.reserve(Self::RECORD_HEAD + payload.len());
        self.out.extend_from_slice(digest);
        self.out.push(status);
        self.out.extend_from_slice(&len_be_u32(payload.len()));
        self.out.extend_from_slice(payload);
        self.written += 1;
    }

    /// Appends a [`CAS_BATCH_STATUS_FOUND`] record carrying `payload` (the
    pub fn push_found(&mut self, digest: &[u8; 32], payload: &[u8]) {
        self.push(digest, CAS_BATCH_STATUS_FOUND, payload);
    }

    /// Appends an empty [`CAS_BATCH_STATUS_NOT_FOUND`] record (unauthorized,
    pub fn push_not_found(&mut self, digest: &[u8; 32]) {
        self.push(digest, CAS_BATCH_STATUS_NOT_FOUND, &[]);
    }

    /// Appends an empty [`CAS_BATCH_STATUS_TRUNCATED_RETRY`] record (the
    pub fn push_truncated_retry(&mut self, digest: &[u8; 32]) {
        self.push(digest, CAS_BATCH_STATUS_TRUNCATED_RETRY, &[]);
    }

    /// Appends an already-built record verbatim.
    pub fn push_record(&mut self, record: &CasBatchGetRecord) {
        self.push(&record.digest, record.status, &record.payload);
    }

    /// Bytes encoded so far, header included.
    pub fn encoded_len(&self) -> usize {
        self.out.len()
    }

    /// Returns the complete SCB1 frame.
    pub fn finish(self) -> Vec<u8> {
        assert_eq!(
            self.written, self.declared,
            "BatchGetEncoder: pushed record count must equal the declared count"
        );
        self.out
    }
}

/// Decodes a `batch-get` response (client parity and tests), validating the
pub fn decode_batch_get_response(body: &[u8]) -> Result<Vec<CasBatchGetRecord>, Error> {
    let mut payload_sum = 0usize;
    decode_scb1(
        body,
        |count| {
            (count <= CAS_BATCH_MAX_OBJECTS)
                .then_some(())
                .ok_or(Error::Target)
        },
        |digest, status, payload| {
            if !matches!(
                status,
                CAS_BATCH_STATUS_NOT_FOUND
                    | CAS_BATCH_STATUS_FOUND
                    | CAS_BATCH_STATUS_TRUNCATED_RETRY
            ) || (status != CAS_BATCH_STATUS_FOUND && !payload.is_empty())
            {
                return Err(Error::Target);
            }
            if payload.len() > CAS_MAX_OBJECT_BYTES {
                return Err(Error::Body("cas_batch_get entry payload over 4 MiB"));
            }
            payload_sum = payload_sum
                .checked_add(payload.len())
                .ok_or(Error::Body("cas_batch_get payload length overflow"))?;
            if payload_sum > CAS_BATCH_MAX_PAYLOAD_BYTES {
                return Err(Error::Body("cas_batch_get payload sum over 16 MiB"));
            }
            Ok(CasBatchGetRecord {
                digest,
                status,
                payload: payload.to_vec(),
            })
        },
    )
}

/// The signed JSON success body of `PUT /node/v1/cas/batch-put`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CasBatchPutResponse {
    /// Protocol version ([`VERSION`]).
    pub v: u64,
    /// Entries newly stored on this request.
    pub stored: u64,
    /// Entries that were already present and verified (deduplicated).
    pub deduped: u64,
    /// Sum of `payload_len` across every entry, stored or deduped.
    pub bytes: u64,
    /// Gateway Unix millisecond response timestamp.
    pub server_time_ms: u64,
}

#[cfg(test)]
#[path = "cas_batch_tests.rs"]
mod tests;
