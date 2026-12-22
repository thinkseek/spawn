//! Read queries over the immutable `spawn_raw_session_segments` index for Owner export & verification.

use crate::PostgresStore;
use spawn_core::port::StoreError;

/// One indexed `SRW1`-encrypted raw session segment row.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RawSessionSegmentRow {
    /// Ledger sequence ID.
    pub id: i64,
    /// Node identity digest (64-hex).
    pub node_id: String,
    /// Human-readable node name (`n252`, `n199`, `desktop`, `mac24`, ...).
    pub node_name: String,
    /// Cell identifier.
    pub cell_id: String,
    /// Session origin (`spawn_remote_job`, `t3_code`, `guardian`, `pa_wal`, ...).
    pub source_kind: String,
    /// Engine name (`claude`, `codex`, `agy`, `gemini`, `pa`, ...).
    pub engine: String,
    /// Artifact payload kind (`native_transcript`, `wire_log`, `prompt_brief`, ...).
    pub artifact_kind: String,
    /// Deterministic stream key on the node.
    pub session_key: String,
    /// Sanitized relative logical path.
    pub logical_path: String,
    /// Optional Spawn remote job ID.
    pub job_id: Option<String>,
    /// Optional Spawn remote job lease epoch.
    pub lease_epoch: Option<i64>,
    /// Optional Spawn session ID.
    pub spawn_session_id: Option<String>,
    /// Optional engine native session/thread ID.
    pub native_session_id: Option<String>,
    /// Incarnation generation (`>= 0`).
    pub generation: i64,
    /// Starting byte offset in the uncompressed original file.
    pub byte_offset: i64,
    /// Plaintext byte length of this segment.
    pub plain_bytes: i64,
    /// Plaintext SHA-256 (64-hex).
    pub plain_sha256: String,
    /// `SRW1` ciphertext byte length.
    pub ciphertext_bytes: i64,
    /// `SRW1` ciphertext SHA-256 (64-hex).
    pub ciphertext_sha256: String,
    /// Recipient public key ID (16-hex).
    pub recipient_key_id: String,
    /// Storage backend (`s3` or `local`).
    pub storage_backend: String,
    /// Immutable content-addressed object key or relative path.
    pub storage_key: String,
    /// Capture timestamp (Unix ms).
    pub captured_at_ms: i64,
    /// Gateway ingest timestamp (Unix ms).
    pub ingested_at_ms: i64,
}

/// Filter criteria for [`PostgresStore::list_raw_session_segments`].
#[derive(Debug, Default, Clone)]
pub struct RawSessionFilter<'a> {
    /// Filter by node name.
    pub node_name: Option<&'a str>,
    /// Filter by source kind.
    pub source_kind: Option<&'a str>,
    /// Filter by exact session key.
    pub session_key: Option<&'a str>,
    /// Filter by Spawn remote job ID.
    pub job_id: Option<&'a str>,
    /// Filter by Spawn session ID.
    pub spawn_session_id: Option<&'a str>,
    /// Filter by engine native session ID.
    pub native_session_id: Option<&'a str>,
    /// Maximum rows returned (`1..=100_000`, default `200`).
    pub limit: i64,
}

impl PostgresStore {
    /// Lists indexed `SRW1` raw session segments matching `filter`, ordered deterministically
    /// by `(node_name, session_key, generation, byte_offset, id)` for lossless reassembly.
    pub fn list_raw_session_segments(
        &self,
        filter: &RawSessionFilter<'_>,
    ) -> Result<Vec<RawSessionSegmentRow>, StoreError> {
        let limit = filter.limit.clamp(1, 100_000);
        let rows = self
            .lock()
            .query(
                "select id, node_id, node_name, cell_id, source_kind, engine, artifact_kind, \
                        session_key, logical_path, job_id, lease_epoch, spawn_session_id, \
                        native_session_id, generation, byte_offset, plain_bytes, plain_sha256, \
                        ciphertext_bytes, ciphertext_sha256, recipient_key_id, storage_backend, \
                        storage_key, captured_at_ms, ingested_at_ms \
                   from spawn_raw_session_segments \
                  where ($1::text is null or node_name = $1) \
                    and ($2::text is null or source_kind = $2) \
                    and ($3::text is null or session_key = $3) \
                    and ($4::text is null or job_id = $4) \
                    and ($5::text is null or spawn_session_id = $5) \
                    and ($6::text is null or native_session_id = $6) \
                  order by node_name asc, session_key asc, generation asc, byte_offset asc, id asc \
                  limit $7",
                &[
                    &filter.node_name as &(dyn postgres::types::ToSql + Sync),
                    &filter.source_kind,
                    &filter.session_key,
                    &filter.job_id,
                    &filter.spawn_session_id,
                    &filter.native_session_id,
                    &limit,
                ],
            )
            .map_err(|e| StoreError::Backend(format!("list_raw_session_segments: {e}")))?;
        Ok(rows
            .into_iter()
            .map(|r| RawSessionSegmentRow {
                id: r.get(0),
                node_id: r.get(1),
                node_name: r.get(2),
                cell_id: r.get(3),
                source_kind: r.get(4),
                engine: r.get(5),
                artifact_kind: r.get(6),
                session_key: r.get(7),
                logical_path: r.get(8),
                job_id: r.get(9),
                lease_epoch: r.get(10),
                spawn_session_id: r.get(11),
                native_session_id: r.get(12),
                generation: r.get(13),
                byte_offset: r.get(14),
                plain_bytes: r.get(15),
                plain_sha256: r.get(16),
                ciphertext_bytes: r.get(17),
                ciphertext_sha256: r.get(18),
                recipient_key_id: r.get(19),
                storage_backend: r.get(20),
                storage_key: r.get(21),
                captured_at_ms: r.get(22),
                ingested_at_ms: r.get(23),
            })
            .collect())
    }
}
