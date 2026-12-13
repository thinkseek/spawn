//! PostgreSQL persistence for per-session cold-start fold snapshots
//! (issue `thinkseek/spawn#379` Goal 3).
//!
//! The table is a cache: the Bridge's fold codec owns the envelope format
//! and versioning; this module only stores the opaque bytes with the
//! queryable watermark/version columns and keeps `last_event_id` monotonic
//! under concurrent and idempotent upserts via a compare-and-set
//! `ON CONFLICT ... WHERE`.

use spawn_core::port::{FoldSnapshotRow, SessionFoldSnapshotStore, StoreError};

use crate::PostgresStore;

/// Every stored snapshot row, one per session.
const LOAD_SNAPSHOTS: &str = "
select session_id, fold_version, last_event_id, payload
  from spawn_session_fold_snapshots";

/// Only a format change may replace an equal watermark.
const UPSERT_SNAPSHOT: &str = "
insert into spawn_session_fold_snapshots
    (session_id, fold_version, last_event_id, payload, updated_at_ms)
values ($1, $2, $3, $4, spawn_now_ms())
on conflict (session_id) do update set
    fold_version   = excluded.fold_version,
    last_event_id  = excluded.last_event_id,
    payload        = excluded.payload,
    updated_at_ms  = excluded.updated_at_ms
where excluded.last_event_id > spawn_session_fold_snapshots.last_event_id
   or (excluded.last_event_id = spawn_session_fold_snapshots.last_event_id
       and excluded.fold_version <> spawn_session_fold_snapshots.fold_version)";

impl SessionFoldSnapshotStore for PostgresStore {
    /// Loads every cached fold snapshot in a single read-only statement snapshot
    /// with no advisory lock; connectivity errors map to [`StoreError::Unreachable`].
    fn load_fold_snapshots(&self) -> Result<Vec<FoldSnapshotRow>, StoreError> {
        let rows = self.query(LOAD_SNAPSHOTS, &[])?;
        let mut snapshots = Vec::with_capacity(rows.len());
        for row in &rows {
            // The columns carry CHECK (fold_version > 0, last_event_id >= 0)
            // and only this adapter writes them; a non-positive value maps
            // to 0, which the Bridge's version/watermark checks refuse as a
            // stale or damaged cache and re-fold from event 0.
            let fold_version = u32::try_from(row.get::<_, i32>("fold_version")).unwrap_or(0);
            let last_event_id = u64::try_from(row.get::<_, i64>("last_event_id")).unwrap_or(0);
            snapshots.push(FoldSnapshotRow {
                session_id: row.get::<_, String>("session_id"),
                fold_version,
                last_event_id,
                payload: row.get::<_, Vec<u8>>("payload"),
            });
        }
        Ok(snapshots)
    }

    /// Compare-and-delete of one corrupt snapshot row in a single statement
    /// transaction, matching `(session_id, fold_version, last_event_id, payload)`
    /// so a concurrent newer repair is never removed.
    fn discard_corrupt_fold_snapshot(&self, row: &FoldSnapshotRow) -> Result<(), StoreError> {
        // A concurrent repair must survive.
        self.execute(
            "delete from spawn_session_fold_snapshots
              where session_id = $1 and fold_version = $2 and last_event_id = $3 and payload = $4",
            &[
                &row.session_id,
                &i32::try_from(row.fold_version).unwrap_or(i32::MAX),
                &i64::try_from(row.last_event_id).unwrap_or(i64::MAX),
                &row.payload,
            ],
        )?;
        Ok(())
    }

    /// Monotonic compare-and-set upsert (`ON CONFLICT (session_id) DO UPDATE WHERE`)
    /// in a single statement transaction: advances `last_event_id` (or replaces an
    /// equal watermark on a `fold_version` upgrade) and silently ignores stale writes.
    fn upsert_fold_snapshot(&self, row: &FoldSnapshotRow) -> Result<(), StoreError> {
        // The values are a format version (1) and a primary-key event id, far
        // inside the signed column ranges; the fallbacks only satisfy the
        // types for an impossible out-of-range input.
        let fold_version = i32::try_from(row.fold_version).unwrap_or(i32::MAX);
        let last_event_id = i64::try_from(row.last_event_id).unwrap_or(i64::MAX);
        self.execute(
            UPSERT_SNAPSHOT,
            &[&row.session_id, &fold_version, &last_event_id, &row.payload],
        )?;
        Ok(())
    }
}
