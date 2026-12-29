//! Visual deliverables & screenshot ledger (`spawn_deliverable_media`).

use postgres::Row;
use serde::Serialize;
use spawn_core::port::StoreError;

use crate::PostgresStore;

/// Maximum visual deliverable payload in bytes (4 MiB).
pub const MAX_DELIVERABLE_MEDIA_BYTES: usize = 4 * 1024 * 1024;

/// Metadata for a stored visual deliverable (screenshot, image, diagram, or poster).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeliverableMediaMeta {
    /// Content-addressed lowercase SHA-256 hex digest.
    pub sha256: String,
    /// Owning mission id.
    pub mission_id: i64,
    /// Optional task id that produced this artifact.
    pub task_id: Option<i64>,
    /// Visual kind (`screenshot`, `image`, `diagram`, `video_poster`, `report_card`).
    pub kind: String,
    /// Display title.
    pub title: String,
    /// Optional caption.
    pub caption: String,
    /// Relative repository or capture path.
    pub rel_path: String,
    /// Verified image MIME type.
    pub mime: String,
    /// Payload size in bytes.
    pub size_bytes: i64,
    /// Creation timestamp in Unix milliseconds.
    pub created_at_ms: i64,
}

/// Binary payload returned for `/api/deliverables/media/<sha256>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliverableMediaBlob {
    /// Verified image MIME type.
    pub mime: String,
    /// Raw image bytes.
    pub bytes: Vec<u8>,
}

/// Input parameters for recording a visual deliverable into PostgreSQL.
#[derive(Debug, Clone)]
pub struct DeliverableMediaInput<'a> {
    /// Owning mission id.
    pub mission_id: i64,
    /// Optional task id.
    pub task_id: Option<i64>,
    /// Visual kind (`screenshot`, `image`, `diagram`, `video_poster`, `report_card`).
    pub kind: &'a str,
    /// Display title.
    pub title: &'a str,
    /// Optional caption.
    pub caption: &'a str,
    /// Relative path.
    pub rel_path: &'a str,
    /// Verified MIME type.
    pub mime: &'a str,
    /// Raw image bytes (`1..=MAX_DELIVERABLE_MEDIA_BYTES`).
    pub bytes: &'a [u8],
}

fn meta_from_row(r: &Row) -> DeliverableMediaMeta {
    DeliverableMediaMeta {
        sha256: r.get(0),
        mission_id: r.get(1),
        task_id: r.get(2),
        kind: r.get(3),
        title: r.get(4),
        caption: r.get(5),
        rel_path: r.get(6),
        mime: r.get(7),
        size_bytes: r.get(8),
        created_at_ms: r.get(9),
    }
}

impl PostgresStore {
    /// List stored visual deliverables, optionally filtered by mission and/or task.
    pub fn list_deliverable_media(
        &self,
        mission_id: Option<i64>,
        task_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<DeliverableMediaMeta>, StoreError> {
        let clamped = limit.clamp(1, 200);
        let rows = self.query(
            "select sha256, mission_id, task_id, kind, title, caption, rel_path, mime, \
             octet_length(bytes)::bigint, created_at_ms from spawn_deliverable_media \
             where ($1::bigint is null or mission_id = $1) \
               and ($2::bigint is null or task_id = $2) \
             order by created_at_ms desc, sha256 asc limit $3",
            &[&mission_id, &task_id, &clamped],
        )?;
        Ok(rows.iter().map(meta_from_row).collect())
    }

    /// Fetch raw bytes and MIME type for a stored visual deliverable by SHA-256 hex digest.
    pub fn deliverable_media_blob(
        &self,
        sha256: &str,
    ) -> Result<Option<DeliverableMediaBlob>, StoreError> {
        if sha256.len() != 64
            || !sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Ok(None);
        }
        let rows = self.query(
            "select mime, bytes from spawn_deliverable_media where sha256 = $1",
            &[&sha256],
        )?;
        Ok(rows.into_iter().next().map(|r| DeliverableMediaBlob {
            mime: r.get(0),
            bytes: r.get(1),
        }))
    }

    /// Insert or update metadata for a content-addressed visual deliverable (owner role).
    pub fn put_deliverable_media(
        &self,
        in_m: &DeliverableMediaInput<'_>,
    ) -> Result<DeliverableMediaMeta, StoreError> {
        if in_m.bytes.is_empty() || in_m.bytes.len() > MAX_DELIVERABLE_MEDIA_BYTES {
            return Err(StoreError::Rejected(format!(
                "deliverable media size {} out of range 1..={MAX_DELIVERABLE_MEDIA_BYTES}",
                in_m.bytes.len()
            )));
        }
        self.in_migrated_tx(|tx| {
            let row = tx
                .query_one(
                    "insert into spawn_deliverable_media \
                     (sha256, mission_id, task_id, kind, title, caption, rel_path, mime, bytes, created_at_ms) \
                     values (encode(sha256($8), 'hex'), $1, $2, $3, $4, $5, $6, $7, $8, spawn_now_ms()) \
                     on conflict (sha256) do update set \
                       task_id = coalesce(excluded.task_id, spawn_deliverable_media.task_id), \
                       title = excluded.title, caption = excluded.caption, rel_path = excluded.rel_path \
                     returning sha256, mission_id, task_id, kind, title, caption, rel_path, mime, \
                       octet_length(bytes)::bigint, created_at_ms",
                    &[
                        &in_m.mission_id,
                        &in_m.task_id,
                        &in_m.kind,
                        &in_m.title,
                        &in_m.caption,
                        &in_m.rel_path,
                        &in_m.mime,
                        &in_m.bytes,
                    ],
                )
                .map_err(|e| crate::backend(&e))?;
            Ok(meta_from_row(&row))
        })
    }
}
