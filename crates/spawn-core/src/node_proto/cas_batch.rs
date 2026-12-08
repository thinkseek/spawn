//! `spawn-cas-batch-v1` (wire magic `SCB1`) binary batch framing shared by
//! the spawn-node client (Track 2A) and the spawn-node gateway (Track 2B),
//! byte-for-byte.
//!
//! Both routes share the 8-byte magic [`CAS_BATCH_MAGIC`]
//! (`"SCB1\x00\x00\x00\x01"`) followed by a big-endian `u32` entry count:
//!
//! * `POST /node/v1/cas/batch-get` carries a signed strict-JSON
//!   [`CasBatchGetRequest`] (cap [`CAS_BATCH_GET_MAX_BODY`]) and answers with
//!   the binary [`CasBatchGetRecord`] stream encoded incrementally by
//!   [`BatchGetEncoder`] (or, equivalently, [`encode_batch_get_response`]);
//! * `PUT /node/v1/cas/batch-put?job_id=…&lease_epoch=…` carries the binary
//!   [`CasBatchPutEntry`] stream decoded by [`decode_batch_put`] (body cap
//!   [`CAS_BATCH_MAX_BODY`]) and answers signed JSON.
//!
//! This module is pure data and framing (no IO, no signing, no disk): the
//! gateway's handlers own authorization, CAS verification, staging and
//! accounting. The constants and tag numbers are the cross-repo contract;
//! do not renumber them without the spawn-node Track 2A side.

use serde::{Deserialize, Serialize};

use super::cas_sync::{CAS_MAX_OBJECT_BYTES, CasObjectKind, check_sha256_digest};
use super::codec::{MAX_SAFE, unhex};
use super::json;
use super::target::is_job_id;
use super::{Error, Limit, VERSION};

/// The 8-byte SCB1 magic: ASCII `SCB1` followed by the protocol bytes
/// `00 00 00 01` (major version 1 in the last four bytes).
pub const CAS_BATCH_MAGIC: &[u8; 8] = b"SCB1\x00\x00\x00\x01";

/// Maximum entries in one batch, for both routes (`1..=256`).
pub const CAS_BATCH_MAX_OBJECTS: usize = 256;

/// Maximum sum of entry payload bytes in one batch response/request (16 MiB).
pub const CAS_BATCH_MAX_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;

/// Maximum total `batch-put` body: the 16 MiB payload cap plus 64 KiB of
/// framing headroom (magic/count and the 37-byte per-entry headers total
/// under 10 KiB at 256 entries). This is [`Limit::CasBatch`].
pub const CAS_BATCH_MAX_BODY: usize = CAS_BATCH_MAX_PAYLOAD_BYTES + 64 * 1024;

/// Maximum `batch-get` JSON request body (256 KiB). This is
/// [`Limit::CasBatchGet`].
pub const CAS_BATCH_GET_MAX_BODY: usize = 256 * 1024;

/// `batch-get` record status `0`: the digest is outside the lease grant,
/// missing, or corrupt on disk. Encoded with `payload_len = 0`; the gateway
/// deliberately cannot distinguish this from a genuinely absent object
/// (PR#399 no-presence-oracle).
pub const CAS_BATCH_STATUS_NOT_FOUND: u8 = 0;
/// `batch-get` record status `1`: the verified whole object (or the raw
/// chunk-index bytes fallback) follows.
pub const CAS_BATCH_STATUS_FOUND: u8 = 1;
/// `batch-get` record status `2`: the 16 MiB total response payload cap was
/// reached at this record; it and every later digest are encoded empty and
/// the client resumes the batch from this position.
pub const CAS_BATCH_STATUS_TRUNCATED_RETRY: u8 = 2;

/// `batch-put` kind tag `1`: [`CasObjectKind::Blob`].
pub const CAS_BATCH_KIND_BLOB: u8 = 1;
/// `batch-put` kind tag `2`: [`CasObjectKind::Chunk`].
pub const CAS_BATCH_KIND_CHUNK: u8 = 2;
/// `batch-put` kind tag `3`: [`CasObjectKind::ChunkIndex`] (tag order is
/// the SCB1 contract, not the snake-case query-kind order).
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
/// for any other byte (a framing `400 bad_request`).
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

/// Encodes a length for an SCB1 `u32 BE` field. Every length the encoders
/// write is contract-bounded (counts `1..=256`, payloads at most 16 MiB), so
/// the conversion cannot truncate.
fn len_be_u32(value: usize) -> [u8; 4] {
    u32::try_from(value)
        .expect("SCB1 counts and payload lengths are bounded below u32::MAX")
        .to_be_bytes()
}

/// The signed strict-JSON request body of `POST /node/v1/cas/batch-get`.
///
/// `v` is REQUIRED and must equal [`VERSION`] (`1`). This is byte-for-byte
/// parity with the spawn-node Track 2A Go request
/// (`proto/cas_batch.go` `CASBatchGetRequest.V uint64`, no `omitempty`,
/// `Validate()` rejecting every value other than the contract version): an
/// omitted `"v"` is a strict-JSON rejection, never a default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CasBatchGetRequest {
    /// Protocol version; required and must equal [`VERSION`] (`1`).
    pub v: u64,
    /// Job identifier holding the lease.
    pub job_id: String,
    /// Monotonic lease epoch (`>= 1`).
    pub lease_epoch: u64,
    /// Canonical `sha256:<64 lowercase hex>` digests, `1..=`
    /// [`CAS_BATCH_MAX_OBJECTS`], in request order; the binary response
    /// preserves this order and count.
    pub digests: Vec<String>,
}

impl CasBatchGetRequest {
    /// Parses strict JSON within [`Limit::CasBatchGet`] and validates every
    /// semantic invariant.
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() > Limit::CasBatchGet.bytes() {
            return Err(Error::TooLarge {
                limit: Limit::CasBatchGet,
                size: bytes.len(),
            });
        }
        let parsed: Self = json::parse(bytes)?;
        parsed.validate()?;
        Ok(parsed)
    }

    /// Validates the required version, job id, lease epoch and the digest
    /// list (count and canonical `sha256:` grammar).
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

/// Decodes and fully validates an SCB1 `batch-put` body.
///
/// Every framing rule is checked before the caller takes any reservation or
/// mutates disk: the 8-byte magic, count `1..=256`, valid kind tags
/// `1..=6`, per-entry `payload_len <= CAS_MAX_OBJECT_BYTES`, the payload sum
/// `<= CAS_BATCH_MAX_PAYLOAD_BYTES`, and exact consumption with no trailing
/// bytes. Payload self-hash and wire-decode validation
/// (`decode_cas_put_payload` on the gateway) is a separate per-entry pass
/// the handler runs for every entry before processing any of them.
///
/// Malformed framing is [`Error::Target`] or [`Error::Body`]; the gateway
/// maps both to a signed `400 bad_request`.
pub fn decode_batch_put(body: &[u8]) -> Result<CasBatchPutRequest, Error> {
    if body.len() < CAS_BATCH_MAGIC.len() + 4
        || &body[..CAS_BATCH_MAGIC.len()] != CAS_BATCH_MAGIC.as_slice()
    {
        return Err(Error::Target);
    }
    let count = u32::from_be_bytes(body[8..12].try_into().map_err(|_| Error::Target)?) as usize;
    if !(1..=CAS_BATCH_MAX_OBJECTS).contains(&count) {
        return Err(Error::Body("cas_batch_put count must be 1..=256"));
    }
    let mut cursor = 12usize;
    let mut entries = Vec::with_capacity(count);
    let mut payload_sum = 0usize;
    for _ in 0..count {
        // Fixed head: 32 raw digest bytes + 1 kind tag + 4 length bytes.
        if cursor + 37 > body.len() {
            return Err(Error::Target);
        }
        let mut digest = [0u8; 32];
        digest.copy_from_slice(&body[cursor..cursor + 32]);
        cursor += 32;
        let tag = body[cursor];
        cursor += 1;
        let kind = cas_batch_kind_from_tag(tag).ok_or(Error::Target)?;
        let len = u32::from_be_bytes(
            body[cursor..cursor + 4]
                .try_into()
                .map_err(|_| Error::Target)?,
        ) as usize;
        cursor += 4;
        if len > CAS_MAX_OBJECT_BYTES {
            return Err(Error::Body("cas_batch_put entry payload over 4 MiB"));
        }
        payload_sum = payload_sum
            .checked_add(len)
            .ok_or(Error::Body("cas_batch_put payload length overflow"))?;
        if payload_sum > CAS_BATCH_MAX_PAYLOAD_BYTES {
            return Err(Error::Body("cas_batch_put payload sum over 16 MiB"));
        }
        if cursor + len > body.len() {
            return Err(Error::Target);
        }
        let payload = body[cursor..cursor + len].to_vec();
        cursor += len;
        entries.push(CasBatchPutEntry {
            digest,
            kind,
            payload,
        });
    }
    if cursor != body.len() {
        return Err(Error::Target);
    }
    Ok(CasBatchPutRequest { entries })
}

/// Encodes a `batch-put` body from validated entries (tests and Rust
/// clients use this; the gateway only decodes).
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
    /// [`CAS_BATCH_STATUS_FOUND`], [`CAS_BATCH_STATUS_TRUNCATED_RETRY`].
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
    /// client resumes from this digest position.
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
///
/// The gateway streams each record straight into ONE output buffer as it
/// reads the object from disk, so a full 16 MiB response costs one copy of
/// the payload bytes instead of the previous two (an owned
/// `Vec<CasBatchGetRecord>` holding every payload, then a second
/// concatenated body). [`BatchGetEncoder::new`] writes the 8-byte
/// [`CAS_BATCH_MAGIC`] and the big-endian `u32` record count up front; each
/// `push_*` appends exactly one `digest(32) | status(1) | len(u32 BE) |
/// payload` record; [`BatchGetEncoder::finish`] returns the frame.
///
/// The output is byte-for-byte identical to [`encode_batch_get_response`]
/// (which is implemented on top of this encoder). The caller owns the
/// [`CAS_BATCH_MAX_PAYLOAD_BYTES`] cap and the status choice; the encoder
/// enforces that exactly `count` records are pushed, because a short or
/// long frame would desynchronise the client decoder.
#[derive(Debug)]
pub struct BatchGetEncoder {
    out: Vec<u8>,
    declared: usize,
    written: usize,
}

impl BatchGetEncoder {
    /// Encoded size of one record head: 32 digest bytes, 1 status byte and
    /// the 4-byte `u32 BE` payload length.
    const RECORD_HEAD: usize = 32 + 1 + 4;

    /// Starts a response that will carry exactly `count` records (the
    /// request digest count, `1..=`[`CAS_BATCH_MAX_OBJECTS`] on the wire).
    /// Pre-sizes the buffer for the header plus every record head; found
    /// payloads grow it as they are appended.
    pub fn new(count: usize) -> Self {
        Self::with_payload_capacity(count, 0)
    }

    /// Like [`BatchGetEncoder::new`] but additionally reserves
    /// `payload_bytes` for record payloads (used when the total is already
    /// known, as in [`encode_batch_get_response`]).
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

    /// Appends one record with an arbitrary status. Private so every public
    /// path goes through a named status constructor.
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
    /// verified object or raw chunk-index bytes), copied once into the frame.
    pub fn push_found(&mut self, digest: &[u8; 32], payload: &[u8]) {
        self.push(digest, CAS_BATCH_STATUS_FOUND, payload);
    }

    /// Appends an empty [`CAS_BATCH_STATUS_NOT_FOUND`] record (unauthorized,
    /// missing or corrupt: deliberately indistinguishable).
    pub fn push_not_found(&mut self, digest: &[u8; 32]) {
        self.push(digest, CAS_BATCH_STATUS_NOT_FOUND, &[]);
    }

    /// Appends an empty [`CAS_BATCH_STATUS_TRUNCATED_RETRY`] record (the
    /// response payload cap was reached at or before this position).
    pub fn push_truncated_retry(&mut self, digest: &[u8; 32]) {
        self.push(digest, CAS_BATCH_STATUS_TRUNCATED_RETRY, &[]);
    }

    /// Appends an already-built record verbatim.
    pub fn push_record(&mut self, record: &CasBatchGetRecord) {
        self.push(&record.digest, record.status, &record.payload);
    }

    /// Records pushed so far.
    pub fn records_written(&self) -> usize {
        self.written
    }

    /// Bytes encoded so far, header included.
    pub fn encoded_len(&self) -> usize {
        self.out.len()
    }

    /// Returns the complete SCB1 frame.
    ///
    /// # Panics
    ///
    /// Panics if fewer records were pushed than the count declared in
    /// [`BatchGetEncoder::new`]; emitting such a frame would violate the
    /// wire contract.
    pub fn finish(self) -> Vec<u8> {
        assert_eq!(
            self.written, self.declared,
            "BatchGetEncoder: pushed record count must equal the declared count"
        );
        self.out
    }
}

/// Encodes the `batch-get` response: magic + `u32 BE count` + one record
/// per request digest in strict request order. Implemented through
/// [`BatchGetEncoder`] so both paths share one framing implementation.
pub fn encode_batch_get_response(records: &[CasBatchGetRecord]) -> Vec<u8> {
    let payload_bytes = records.iter().map(|record| record.payload.len()).sum();
    let mut encoder = BatchGetEncoder::with_payload_capacity(records.len(), payload_bytes);
    for record in records {
        encoder.push_record(record);
    }
    encoder.finish()
}

/// Decodes a `batch-get` response (client parity and tests), validating the
/// magic, count and exact framing.
pub fn decode_batch_get_response(body: &[u8]) -> Result<Vec<CasBatchGetRecord>, Error> {
    if body.len() < 12 || &body[..8] != CAS_BATCH_MAGIC.as_slice() {
        return Err(Error::Target);
    }
    let count = u32::from_be_bytes(body[8..12].try_into().map_err(|_| Error::Target)?) as usize;
    if count > CAS_BATCH_MAX_OBJECTS {
        return Err(Error::Target);
    }
    let mut cursor = 12usize;
    let mut records = Vec::with_capacity(count);
    for _ in 0..count {
        if cursor + 37 > body.len() {
            return Err(Error::Target);
        }
        let mut digest = [0u8; 32];
        digest.copy_from_slice(&body[cursor..cursor + 32]);
        cursor += 32;
        let status = body[cursor];
        cursor += 1;
        let len = u32::from_be_bytes(
            body[cursor..cursor + 4]
                .try_into()
                .map_err(|_| Error::Target)?,
        ) as usize;
        cursor += 4;
        if cursor + len > body.len() {
            return Err(Error::Target);
        }
        let payload = body[cursor..cursor + len].to_vec();
        cursor += len;
        if !matches!(
            status,
            CAS_BATCH_STATUS_NOT_FOUND | CAS_BATCH_STATUS_FOUND | CAS_BATCH_STATUS_TRUNCATED_RETRY
        ) {
            return Err(Error::Target);
        }
        if status != CAS_BATCH_STATUS_FOUND && !payload.is_empty() {
            return Err(Error::Target);
        }
        records.push(CasBatchGetRecord {
            digest,
            status,
            payload,
        });
    }
    if cursor != body.len() {
        return Err(Error::Target);
    }
    Ok(records)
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
mod tests {
    use super::*;

    fn raw(byte: u8) -> [u8; 32] {
        [byte; 32]
    }

    fn entry(byte: u8, kind: CasObjectKind, payload: Vec<u8>) -> CasBatchPutEntry {
        CasBatchPutEntry {
            digest: raw(byte),
            kind,
            payload,
        }
    }

    #[test]
    fn magic_and_constants_match_the_cross_repo_contract() {
        assert_eq!(CAS_BATCH_MAGIC, b"SCB1\x00\x00\x00\x01");
        assert_eq!(CAS_BATCH_MAX_OBJECTS, 256);
        assert_eq!(CAS_BATCH_MAX_PAYLOAD_BYTES, 16 * 1024 * 1024);
        assert_eq!(CAS_BATCH_MAX_BODY, 16 * 1024 * 1024 + 64 * 1024);
        assert_eq!(CAS_BATCH_GET_MAX_BODY, 256 * 1024);
        assert_eq!(Limit::CasBatch.bytes(), CAS_BATCH_MAX_BODY);
        assert_eq!(Limit::CasBatchGet.bytes(), CAS_BATCH_GET_MAX_BODY);
        // Kind tags are the frozen Track 2A numbering.
        assert_eq!(
            [
                cas_batch_kind_tag(CasObjectKind::Blob),
                cas_batch_kind_tag(CasObjectKind::Chunk),
                cas_batch_kind_tag(CasObjectKind::ChunkIndex),
                cas_batch_kind_tag(CasObjectKind::Tree),
                cas_batch_kind_tag(CasObjectKind::Snapshot),
                cas_batch_kind_tag(CasObjectKind::Commit),
            ],
            [1, 2, 3, 4, 5, 6]
        );
        for tag in 1..=6u8 {
            assert_eq!(
                cas_batch_kind_from_tag(tag).map(cas_batch_kind_tag),
                Some(tag)
            );
        }
        assert_eq!(cas_batch_kind_from_tag(0), None);
        assert_eq!(cas_batch_kind_from_tag(7), None);
        assert_eq!(cas_batch_kind_from_tag(255), None);
    }

    #[test]
    fn batch_put_framing_round_trips_all_six_kinds_in_order() {
        let entries = vec![
            entry(0x11, CasObjectKind::Blob, b"blob-bytes".to_vec()),
            entry(0x22, CasObjectKind::Chunk, vec![0xAB; 100]),
            entry(0x33, CasObjectKind::ChunkIndex, vec![0xCD; 200]),
            entry(0x44, CasObjectKind::Tree, vec![0x01; 300]),
            entry(0x55, CasObjectKind::Snapshot, vec![0x02; 400]),
            entry(0x66, CasObjectKind::Commit, vec![0x03; 500]),
        ];
        let body = encode_batch_put(&entries);
        assert_eq!(&body[..8], CAS_BATCH_MAGIC);
        assert_eq!(u32::from_be_bytes(body[8..12].try_into().unwrap()), 6);
        let decoded = decode_batch_put(&body).expect("decode");
        assert_eq!(decoded.entries, entries);
        // The wire order of tags is exactly 1..=6.
        let mut cursor = 12;
        for (i, expected_tag) in (1..=6u8).enumerate() {
            assert_eq!(body[cursor + 32], expected_tag, "entry {i} tag");
            cursor += 37 + entries[i].payload.len();
        }
        assert_eq!(cursor, body.len());
    }

    #[test]
    fn batch_put_accepts_256_entries_and_rejects_count_zero_and_257() {
        let entries: Vec<_> = (0..CAS_BATCH_MAX_OBJECTS)
            .map(|i| {
                let byte = u8::try_from(i).unwrap();
                entry(byte, CasObjectKind::Blob, vec![byte])
            })
            .collect();
        let body = encode_batch_put(&entries);
        assert!(decode_batch_put(&body).is_ok());

        let mut zero = CAS_BATCH_MAGIC.to_vec();
        zero.extend_from_slice(&0u32.to_be_bytes());
        assert!(decode_batch_put(&zero).is_err());

        let mut too_many = CAS_BATCH_MAGIC.to_vec();
        too_many.extend_from_slice(
            &u32::try_from(CAS_BATCH_MAX_OBJECTS + 1)
                .unwrap()
                .to_be_bytes(),
        );
        assert!(decode_batch_put(&too_many).is_err());
    }

    #[test]
    fn batch_put_framing_rejects_bad_magic_truncation_trailing_and_bad_tag() {
        let good = encode_batch_put(&[entry(1, CasObjectKind::Blob, b"x".to_vec())]);
        // Bad magic.
        let mut bad_magic = good.clone();
        bad_magic[0] = b'X';
        assert!(decode_batch_put(&bad_magic).is_err());
        // Truncated head/payload.
        assert!(decode_batch_put(&good[..good.len() - 1]).is_err());
        assert!(decode_batch_put(&good[..12 + 32]).is_err());
        // Trailing byte.
        let mut trailing = good.clone();
        trailing.push(0);
        assert!(decode_batch_put(&trailing).is_err());
        // Unknown kind tag.
        let mut bad_tag = good.clone();
        bad_tag[12 + 32] = 99;
        assert!(decode_batch_put(&bad_tag).is_err());
        // Length declares more than the body holds.
        let mut bad_len = good.clone();
        bad_len[12 + 33..12 + 37].copy_from_slice(&10_000u32.to_be_bytes());
        assert!(decode_batch_put(&bad_len).is_err());
    }

    #[test]
    fn batch_put_rejects_entry_over_4mib_and_payload_sum_over_16mib() {
        let big = entry(1, CasObjectKind::Blob, vec![0u8; CAS_MAX_OBJECT_BYTES + 1]);
        let body = encode_batch_put(&[big]);
        assert!(decode_batch_put(&body).is_err());

        // Two entries each 8 MiB: per-entry legal (== 4 MiB? no: 8 MiB > 4 MiB).
        // Use four 4 MiB entries (sum 16 MiB, legal) then a fifth would exceed
        // count? Build two entries of 8 MiB is rejected per-entry; instead
        // exercise the sum cap with five entries of ~3.3 MiB.
        let mut entries = Vec::new();
        for i in 0..5u8 {
            entries.push(entry(
                0x80 + i,
                CasObjectKind::Chunk,
                vec![0u8; 3 * 1024 * 1024 + 512 * 1024],
            ));
        }
        let body = encode_batch_put(&entries);
        // 5 * 3.5 MiB = 17.5 MiB > 16 MiB.
        assert!(decode_batch_put(&body).is_err());

        // Exactly 16 MiB across four 4 MiB entries is accepted by framing.
        let exact: Vec<_> = (0..4u8)
            .map(|i| {
                entry(
                    0x90 + i,
                    CasObjectKind::Blob,
                    vec![0u8; CAS_MAX_OBJECT_BYTES],
                )
            })
            .collect();
        let body = encode_batch_put(&exact);
        assert!(decode_batch_put(&body).is_ok());
    }

    #[test]
    fn batch_get_request_strict_validation() {
        let good = CasBatchGetRequest {
            v: VERSION,
            job_id: "gate-0123456789ab-k3x9q2ma".into(),
            lease_epoch: 1,
            digests: vec![format!("sha256:{}", "ab".repeat(32))],
        };
        let bytes = json::to_vec(&good);
        assert_eq!(CasBatchGetRequest::parse(&bytes).unwrap(), good);
        // `v` is REQUIRED by the cross-repo Go contract: an omitted version
        // is a strict-JSON rejection (missing field), not an accepted default.
        let missing_v = serde_json::json!({
            "job_id": "job-1",
            "lease_epoch": 1,
            "digests": [format!("sha256:{}", "cd".repeat(32))],
        });
        assert!(
            CasBatchGetRequest::parse(&json::to_vec(&missing_v)).is_err(),
            "omitted v must be rejected"
        );
        // An explicit v:1 parses and preserves the digests.
        let with_v = CasBatchGetRequest {
            v: VERSION,
            job_id: "job-1".into(),
            lease_epoch: 1,
            digests: vec![format!("sha256:{}", "cd".repeat(32))],
        };
        let parsed = CasBatchGetRequest::parse(&json::to_vec(&with_v)).unwrap();
        assert_eq!(parsed.v, VERSION);
        assert_eq!(parsed.raw_digests()[0], [0xcd; 32]);

        for bad in [
            serde_json::json!({"v": 2, "job_id": "j", "lease_epoch": 1, "digests": [format!("sha256:{}", "a".repeat(32))]}),
            serde_json::json!({"v": 1, "job_id": "bad job", "lease_epoch": 1, "digests": [format!("sha256:{}", "a".repeat(32))]}),
            serde_json::json!({"v": 1, "job_id": "j", "lease_epoch": 0, "digests": [format!("sha256:{}", "a".repeat(32))]}),
            serde_json::json!({"v": 1, "job_id": "j", "lease_epoch": 1, "digests": []}),
            serde_json::json!({"v": 1, "job_id": "j", "lease_epoch": 1, "digests": [format!("sha256:{}", "A".repeat(64))]}),
            serde_json::json!({"v": 1, "job_id": "j", "lease_epoch": 1, "digests": ["sha256:short"]}),
            // Required field absent alongside otherwise-valid fields.
            serde_json::json!({"job_id": "j", "lease_epoch": 1, "digests": [format!("sha256:{}", "a".repeat(32))]}),
        ] {
            assert!(
                CasBatchGetRequest::parse(&json::to_vec(&bad)).is_err(),
                "bad request accepted: {bad}"
            );
        }
        // 257 digests rejected.
        let too_many = CasBatchGetRequest {
            v: VERSION,
            job_id: "j".into(),
            lease_epoch: 1,
            digests: (0..=CAS_BATCH_MAX_OBJECTS)
                .map(|_| format!("sha256:{}", "a".repeat(32)))
                .collect(),
        };
        assert!(too_many.validate().is_err());
        // Over the 256 KiB body cap.
        let huge = vec![b' '; Limit::CasBatchGet.bytes() + 1];
        assert!(CasBatchGetRequest::parse(&huge).is_err());
    }

    #[test]
    fn batch_get_response_round_trips_records_in_order() {
        let records = vec![
            CasBatchGetRecord::not_found(raw(0x01)),
            CasBatchGetRecord::found(raw(0x02), b"object-bytes".to_vec()),
            CasBatchGetRecord::truncated_retry(raw(0x03)),
            CasBatchGetRecord::found(raw(0x04), vec![0u8; 10_000]),
        ];
        let body = encode_batch_get_response(&records);
        assert_eq!(&body[..8], CAS_BATCH_MAGIC);
        assert_eq!(u32::from_be_bytes(body[8..12].try_into().unwrap()), 4);
        let decoded = decode_batch_get_response(&body).expect("decode");
        assert_eq!(decoded, records);
        // Every record's encoded length accounts for its payload.
        let total = 12
            + records
                .iter()
                .map(CasBatchGetRecord::encoded_len)
                .sum::<usize>();
        assert_eq!(total, body.len());
    }

    #[test]
    fn batch_get_response_decoder_rejects_unknown_status_and_payload_on_empty_status() {
        let mut body = encode_batch_get_response(&[CasBatchGetRecord::not_found(raw(1))]);
        // Status byte at offset 12 + 32 = 44.
        body[44] = 9;
        assert!(decode_batch_get_response(&body).is_err());

        // A not_found record carrying a payload is invalid on the wire.
        let mut bad = CAS_BATCH_MAGIC.to_vec();
        bad.extend_from_slice(&1u32.to_be_bytes());
        bad.extend_from_slice(&raw(2));
        bad.push(CAS_BATCH_STATUS_NOT_FOUND);
        bad.extend_from_slice(&3u32.to_be_bytes());
        bad.extend_from_slice(b"abc");
        assert!(decode_batch_get_response(&bad).is_err());
    }

    /// Pushes one record of `kind` (0/1/2) through the incremental encoder.
    fn push_kind(encoder: &mut BatchGetEncoder, record: &CasBatchGetRecord) {
        match record.status {
            CAS_BATCH_STATUS_NOT_FOUND => encoder.push_not_found(&record.digest),
            CAS_BATCH_STATUS_FOUND => encoder.push_found(&record.digest, &record.payload),
            CAS_BATCH_STATUS_TRUNCATED_RETRY => encoder.push_truncated_retry(&record.digest),
            other => panic!("unexpected status {other}"),
        }
    }

    fn encode_incrementally(records: &[CasBatchGetRecord]) -> Vec<u8> {
        let mut encoder = BatchGetEncoder::new(records.len());
        for (i, record) in records.iter().enumerate() {
            assert_eq!(encoder.records_written(), i);
            push_kind(&mut encoder, record);
        }
        let expected_len = 12
            + records
                .iter()
                .map(CasBatchGetRecord::encoded_len)
                .sum::<usize>();
        assert_eq!(encoder.encoded_len(), expected_len);
        encoder.finish()
    }

    #[test]
    fn batch_get_encoder_matches_encode_batch_get_response_byte_for_byte() {
        // Hand-picked mixed sequences, including the gateway's typical shape
        // (found..., truncated_retry tail) and empty/large payloads.
        let fixtures: Vec<Vec<CasBatchGetRecord>> = vec![
            vec![CasBatchGetRecord::not_found(raw(0x01))],
            vec![CasBatchGetRecord::found(raw(0x02), Vec::new())],
            vec![CasBatchGetRecord::truncated_retry(raw(0x03))],
            vec![
                CasBatchGetRecord::not_found(raw(0x01)),
                CasBatchGetRecord::found(raw(0x02), b"object-bytes".to_vec()),
                CasBatchGetRecord::truncated_retry(raw(0x03)),
                CasBatchGetRecord::found(raw(0x04), vec![0x5a; 10_000]),
                CasBatchGetRecord::not_found(raw(0x05)),
            ],
            vec![
                CasBatchGetRecord::found(raw(0x10), vec![1; CAS_MAX_OBJECT_BYTES]),
                CasBatchGetRecord::found(raw(0x11), vec![2; 7]),
                CasBatchGetRecord::not_found(raw(0x12)),
                CasBatchGetRecord::truncated_retry(raw(0x13)),
                CasBatchGetRecord::truncated_retry(raw(0x14)),
            ],
        ];
        for records in &fixtures {
            let reference = encode_batch_get_response(records);
            let incremental = encode_incrementally(records);
            assert_eq!(incremental, reference);
            assert_eq!(decode_batch_get_response(&incremental).unwrap(), *records);
        }

        // Deterministic pseudo-random sweep over every status mix up to the
        // 256-record contract maximum.
        let mut seed = 0x9e37_79b9u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for round in 0..64 {
            let count = 1 + (next() as usize % CAS_BATCH_MAX_OBJECTS);
            let records: Vec<_> = (0..count)
                .map(|i| {
                    let mut digest = [0u8; 32];
                    for byte in &mut digest {
                        *byte = (next() & 0xff) as u8;
                    }
                    digest[0] = u8::try_from(i % 256).unwrap();
                    match next() % 3 {
                        0 => CasBatchGetRecord::not_found(digest),
                        1 => {
                            let len = next() as usize % 2048;
                            let fill = (next() & 0xff) as u8;
                            CasBatchGetRecord::found(digest, vec![fill; len])
                        }
                        _ => CasBatchGetRecord::truncated_retry(digest),
                    }
                })
                .collect();
            assert_eq!(
                encode_incrementally(&records),
                encode_batch_get_response(&records),
                "round {round} count {count}"
            );
        }
    }

    #[test]
    fn batch_get_encoder_header_is_written_up_front() {
        let encoder = BatchGetEncoder::new(3);
        assert_eq!(encoder.encoded_len(), 12);
        assert_eq!(encoder.records_written(), 0);
        let mut expected = CAS_BATCH_MAGIC.to_vec();
        expected.extend_from_slice(&3u32.to_be_bytes());
        assert_eq!(&encoder.out[..], &expected[..]);
    }

    #[test]
    #[should_panic(expected = "pushed record count must equal the declared count")]
    fn batch_get_encoder_rejects_short_frames() {
        let mut encoder = BatchGetEncoder::new(2);
        encoder.push_not_found(&raw(1));
        let _ = encoder.finish();
    }

    #[test]
    #[should_panic(expected = "more records pushed than the declared count")]
    fn batch_get_encoder_rejects_long_frames() {
        let mut encoder = BatchGetEncoder::new(1);
        encoder.push_not_found(&raw(1));
        encoder.push_truncated_retry(&raw(2));
    }

    /// Fuzz-edge sweep: arbitrary short bodies must never panic and only
    /// return `Ok` for a frame the encoder itself produced.
    #[test]
    fn batch_framing_is_total_over_garbage() {
        let mut seed = 0x1234_5678u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for len in 0..400usize {
            let mut body = vec![0u8; len];
            for byte in &mut body {
                *byte = (next() & 0xff) as u8;
            }
            // Must not panic; Ok only for structurally exact frames.
            let _ = decode_batch_put(&body);
            let _ = decode_batch_get_response(&body);
        }
        // Magic-prefixed garbage with plausible counts.
        for count in [0u32, 1, 256, 257, u32::MAX] {
            let mut body = CAS_BATCH_MAGIC.to_vec();
            body.extend_from_slice(&count.to_be_bytes());
            for _ in 0..64 {
                body.push((next() & 0xff) as u8);
            }
            let _ = decode_batch_put(&body);
            let _ = decode_batch_get_response(&body);
        }
    }
}
