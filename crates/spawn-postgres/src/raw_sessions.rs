//! Read queries over the immutable `spawn_raw_session_segments` index for Owner export & UI.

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

/// Aggregated counts for one node or source bucket.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RawSessionBucketCount {
    /// Bucket key (`node_name` or `source_kind`).
    pub key: String,
    /// Distinct archived sessions.
    pub sessions: i64,
    /// Total archived segments.
    pub segments: i64,
    /// Total plaintext bytes.
    pub plain_bytes: i64,
}

/// Fleet-wide totals over `spawn_raw_session_segments`.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RawSessionTotals {
    /// Distinct archived sessions across all nodes.
    pub sessions: i64,
    /// Total archived `SRW1` segments.
    pub segments: i64,
    /// Total plaintext bytes.
    pub plain_bytes: i64,
    /// Total `SRW1` ciphertext bytes.
    pub ciphertext_bytes: i64,
    /// Breakdown by `node_name`.
    pub by_node: Vec<RawSessionBucketCount>,
    /// Breakdown by `source_kind`.
    pub by_source: Vec<RawSessionBucketCount>,
    /// Distinct recipient public key IDs (`16-hex`).
    pub recipient_key_ids: Vec<String>,
}

/// Grouped summary of one archived session stream `(node_name, session_key, generation)`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RawSessionSummaryRow {
    /// Human-readable node name.
    pub node_name: String,
    /// Session origin (`claude_cli`, `codex_cli`, `t3_code`, `spawn_remote_job`, ...).
    pub source_kind: String,
    /// Engine name (`claude`, `codex`, `agy`, `gemini`, `pa`, ...).
    pub engine: String,
    /// Artifact payload kind (`native_transcript`, `wire_log`, ...).
    pub artifact_kind: String,
    /// Deterministic stream key on the node.
    pub session_key: String,
    /// Sanitized relative logical path.
    pub logical_path: String,
    /// Incarnation generation (`>= 0`).
    pub generation: i64,
    /// Optional Spawn remote job ID.
    pub job_id: Option<String>,
    /// Optional Spawn session ID.
    pub spawn_session_id: Option<String>,
    /// Optional engine native session/thread ID.
    pub native_session_id: Option<String>,
    /// Recipient public key ID (`16-hex`).
    pub recipient_key_id: String,
    /// Number of archived segments for this stream.
    pub segment_count: i64,
    /// Total plaintext bytes across all segments.
    pub plain_bytes: i64,
    /// Total `SRW1` ciphertext bytes across all segments.
    pub ciphertext_bytes: i64,
    /// Earliest capture timestamp (Unix ms).
    pub first_captured_at_ms: i64,
    /// Latest capture timestamp (Unix ms).
    pub last_captured_at_ms: i64,
    /// Latest gateway ingest timestamp (Unix ms).
    pub last_ingested_at_ms: i64,
}

/// Filter criteria for [`PostgresStore::list_raw_session_summaries`].
#[derive(Debug, Default, Clone)]
pub struct RawSessionSummaryFilter<'a> {
    /// Filter by node name.
    pub node_name: Option<&'a str>,
    /// Filter by source kind.
    pub source_kind: Option<&'a str>,
    /// Filter by engine name.
    pub engine: Option<&'a str>,
    /// Case-insensitive substring query across path, keys, and linked IDs.
    pub query: Option<&'a str>,
    /// Maximum grouped sessions returned (`1..=500`).
    pub limit: i64,
}

const SEGMENT_COLS: &str = "id, node_id, node_name, cell_id, source_kind, engine, artifact_kind, \
    session_key, logical_path, job_id, lease_epoch, spawn_session_id, native_session_id, \
    generation, byte_offset, plain_bytes, plain_sha256, ciphertext_bytes, ciphertext_sha256, \
    recipient_key_id, storage_backend, storage_key, captured_at_ms, ingested_at_ms";

fn row_to_segment(r: &postgres::Row) -> RawSessionSegmentRow {
    RawSessionSegmentRow {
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
    }
}

fn bucket_rows(rows: Vec<postgres::Row>) -> Vec<RawSessionBucketCount> {
    rows.into_iter()
        .map(|r| RawSessionBucketCount {
            key: r.get(0),
            sessions: r.get(1),
            segments: r.get(2),
            plain_bytes: r.get(3),
        })
        .collect()
}

impl PostgresStore {
    /// Lists indexed `SRW1` raw session segments matching `filter`, ordered deterministically
    /// by `(node_name, session_key, generation, byte_offset, id)` for lossless reassembly.
    pub fn list_raw_session_segments(
        &self,
        filter: &RawSessionFilter<'_>,
    ) -> Result<Vec<RawSessionSegmentRow>, StoreError> {
        let limit = filter.limit.clamp(1, 100_000);
        let sql = format!(
            "select {SEGMENT_COLS} from spawn_raw_session_segments \
             where ($1::text is null or node_name = $1) \
               and ($2::text is null or source_kind = $2) \
               and ($3::text is null or session_key = $3) \
               and ($4::text is null or job_id = $4) \
               and ($5::text is null or spawn_session_id = $5) \
               and ($6::text is null or native_session_id = $6) \
             order by node_name asc, session_key asc, generation asc, byte_offset asc, id asc \
             limit $7"
        );
        let rows = self
            .lock()
            .query(
                &sql,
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
        Ok(rows.iter().map(row_to_segment).collect())
    }

    /// Fetches one indexed `SRW1` raw session segment row by ledger `id`.
    pub fn get_raw_session_segment(
        &self,
        id: i64,
    ) -> Result<Option<RawSessionSegmentRow>, StoreError> {
        let sql = format!("select {SEGMENT_COLS} from spawn_raw_session_segments where id = $1");
        let row = self
            .lock()
            .query_opt(&sql, &[&id])
            .map_err(|e| StoreError::Backend(format!("get_raw_session_segment: {e}")))?;
        Ok(row.as_ref().map(row_to_segment))
    }

    /// Recent captures by device and source. A capture is not proof of a live turn.
    pub fn recent_raw_sources(&self, now_ms: i64) -> Result<Vec<serde_json::Value>, StoreError> {
        self.lock()
            .query(
                "select jsonb_build_object('node', node_name, 'source', source_kind, \
                        'streams', count(distinct (session_key, generation)), \
                        'latest_ms', max(captured_at_ms)) \
                   from spawn_raw_session_segments \
                  where captured_at_ms between $1 and $2 \
                  group by node_name, source_kind order by max(captured_at_ms) desc, 1",
                &[&now_ms.saturating_sub(600_000), &now_ms],
            )
            .map(|rows| rows.iter().map(|r| r.get(0)).collect())
            .map_err(|e| StoreError::Backend(format!("recent_raw_sources: {e}")))
    }

    /// Returns fleet-wide totals and node/source breakdowns over `spawn_raw_session_segments`.
    pub fn raw_session_totals(&self) -> Result<RawSessionTotals, StoreError> {
        let mut client = self.lock();
        let top = client
            .query_one(
                "select count(distinct (node_name, session_key, generation)), count(*), \
                        coalesce(sum(plain_bytes), 0)::bigint, \
                        coalesce(sum(ciphertext_bytes), 0)::bigint, \
                        coalesce(array_agg(distinct recipient_key_id order by recipient_key_id), '{}') \
                   from spawn_raw_session_segments",
                &[],
            )
            .map_err(|e| StoreError::Backend(format!("raw_session_totals: {e}")))?;
        let by_node = client
            .query(
                "select node_name, count(distinct (node_name, session_key, generation)), \
                        count(*), coalesce(sum(plain_bytes), 0)::bigint \
                   from spawn_raw_session_segments group by node_name order by 4 desc, 1 asc",
                &[],
            )
            .map_err(|e| StoreError::Backend(format!("raw_session_totals by_node: {e}")))?;
        let by_source = client
            .query(
                "select source_kind, count(distinct (node_name, session_key, generation)), \
                        count(*), coalesce(sum(plain_bytes), 0)::bigint \
                   from spawn_raw_session_segments group by source_kind order by 4 desc, 1 asc",
                &[],
            )
            .map_err(|e| StoreError::Backend(format!("raw_session_totals by_source: {e}")))?;
        Ok(RawSessionTotals {
            sessions: top.get(0),
            segments: top.get(1),
            plain_bytes: top.get(2),
            ciphertext_bytes: top.get(3),
            by_node: bucket_rows(by_node),
            by_source: bucket_rows(by_source),
            recipient_key_ids: top.get(4),
        })
    }

    /// Lists grouped archived session streams ordered by latest capture timestamp descending.
    pub fn list_raw_session_summaries(
        &self,
        filter: &RawSessionSummaryFilter<'_>,
    ) -> Result<Vec<RawSessionSummaryRow>, StoreError> {
        let limit = filter.limit.clamp(1, 500);
        let q = filter.query.map(str::trim).filter(|s| !s.is_empty());
        let rows = self
            .lock()
            .query(
                "select node_name, min(source_kind), min(engine), min(artifact_kind), \
                        session_key, max(logical_path), generation, max(job_id), \
                        max(spawn_session_id), max(native_session_id), max(recipient_key_id), \
                        count(*), sum(plain_bytes)::bigint, sum(ciphertext_bytes)::bigint, \
                        min(captured_at_ms), max(captured_at_ms), max(ingested_at_ms) \
                   from spawn_raw_session_segments \
                  where ($1::text is null or node_name = $1) \
                    and ($2::text is null or source_kind = $2) \
                    and ($3::text is null or engine = $3) \
                    and ($4::text is null or strpos(lower(concat_ws(' ', node_name, source_kind, \
                          engine, logical_path, session_key, job_id, spawn_session_id, \
                          native_session_id)), lower($4)) > 0) \
                  group by node_name, session_key, generation \
                  order by max(captured_at_ms) desc, node_name asc, session_key asc limit $5",
                &[
                    &filter.node_name as &(dyn postgres::types::ToSql + Sync),
                    &filter.source_kind,
                    &filter.engine,
                    &q,
                    &limit,
                ],
            )
            .map_err(|e| StoreError::Backend(format!("list_raw_session_summaries: {e}")))?;
        Ok(rows
            .into_iter()
            .map(|r| RawSessionSummaryRow {
                node_name: r.get(0),
                source_kind: r.get(1),
                engine: r.get(2),
                artifact_kind: r.get(3),
                session_key: r.get(4),
                logical_path: r.get(5),
                generation: r.get(6),
                job_id: r.get(7),
                spawn_session_id: r.get(8),
                native_session_id: r.get(9),
                recipient_key_id: r.get(10),
                segment_count: r.get(11),
                plain_bytes: r.get(12),
                ciphertext_bytes: r.get(13),
                first_captured_at_ms: r.get(14),
                last_captured_at_ms: r.get(15),
                last_ingested_at_ms: r.get(16),
            })
            .collect())
    }
}
