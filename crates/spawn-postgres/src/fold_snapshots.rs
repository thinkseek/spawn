//! Persistence for per-session cold-start fold snapshots.

use spawn_core::port::{FoldSnapshotRow, SessionFoldSnapshotStore, StoreError};

use crate::PostgresStore;

const UPSERT_SNAPSHOT: &str = "
insert into spawn_session_fold_snapshots (session_id, fold_version, last_event_id, payload, updated_at_ms)
values ($1, $2, $3, $4, spawn_now_ms())
on conflict (session_id) do update set
    fold_version  = excluded.fold_version,
    last_event_id = excluded.last_event_id,
    payload       = excluded.payload,
    updated_at_ms = excluded.updated_at_ms
where excluded.last_event_id > spawn_session_fold_snapshots.last_event_id
   or (excluded.last_event_id = spawn_session_fold_snapshots.last_event_id
       and excluded.fold_version <> spawn_session_fold_snapshots.fold_version)";

impl SessionFoldSnapshotStore for PostgresStore {
    fn load_fold_snapshots(&self) -> Result<Vec<FoldSnapshotRow>, StoreError> {
        self.query_map(
            "select session_id, fold_version, last_event_id, payload from spawn_session_fold_snapshots",
            &[],
            |row| FoldSnapshotRow {
                session_id: row.get("session_id"),
                fold_version: u32::try_from(row.get::<_, i32>("fold_version")).unwrap_or(0),
                last_event_id: u64::try_from(row.get::<_, i64>("last_event_id")).unwrap_or(0),
                payload: row.get("payload"),
            },
        )
    }

    fn discard_corrupt_fold_snapshot(&self, row: &FoldSnapshotRow) -> Result<(), StoreError> {
        self.exec_void_migrated(
            "delete from spawn_session_fold_snapshots \
             where session_id = $1 and fold_version = $2 and last_event_id = $3 and payload = $4",
            &[
                &row.session_id,
                &i32::try_from(row.fold_version).unwrap_or(i32::MAX),
                &i64::try_from(row.last_event_id).unwrap_or(i64::MAX),
                &row.payload,
            ],
        )
    }

    fn upsert_fold_snapshot(&self, row: &FoldSnapshotRow) -> Result<(), StoreError> {
        self.exec_void_migrated(
            UPSERT_SNAPSHOT,
            &[
                &row.session_id,
                &i32::try_from(row.fold_version).unwrap_or(i32::MAX),
                &i64::try_from(row.last_event_id).unwrap_or(i64::MAX),
                &row.payload,
            ],
        )
    }
}
