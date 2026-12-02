//! Persistence for the follow-up ledger (issue #417, epic #426): the
//! `spawn_follow_ups` table and its three security-definer writers, decoded
//! into the canonical ADT from [`spawn_core::follow_up`].
//!
//! Creation accepts only a [`ValidatedRequest`], the type only
//! `Request::validate` can construct, so an unvalidated or unredacted note
//! cannot reach SQL. Every row is decoded through the validated newtypes; a
//! status or marker combination the table's `CHECK` constraints make
//! impossible is reported as [`StoreError::Corrupt`] rather than silently
//! reshaped.
//!
//! The three mutations are thin calls to the schema's definer functions,
//! which own the lock order, the caller-role checks, the idempotency and the
//! control-log append; this module adds no second business rule.

use postgres::Row;
use spawn_core::follow_up::{
    FollowUpId, FollowUpKey, FollowUpNote, OpenFollowUp, Resolution, ValidatedRequest,
};
use spawn_core::id::{CommandId, SessionId};
use spawn_core::port::StoreError;
use spawn_core::time::Timestamp;

use crate::PostgresStore;
use crate::row::{corrupt, session_id};

/// One `spawn_follow_ups` row decoded into the canonical ADT.
///
/// The field order mirrors the table columns; [`Self::resolution`] is the
/// closed `open` / `told` / `cancelled` sum isomorphic to the table's
/// `status` plus its two nullable marker columns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FollowUpRow {
    /// The store-assigned positive id (also the control record's `id`).
    pub id: FollowUpId,
    /// The session the follow-up names.
    pub session_id: SessionId,
    /// The caller-chosen idempotency key, unique within the session.
    pub key: FollowUpKey,
    /// The absolute due instant in epoch milliseconds.
    pub due_at: Timestamp,
    /// The validated, credential-redacted single-line note.
    pub note: FollowUpNote,
    /// Who created the follow-up (`human` or `spawn_supervisor`).
    pub set_by: String,
    /// When the row was created, in database epoch milliseconds.
    pub set_at: Timestamp,
    /// The terminal-or-open resolution with its marker instants.
    pub resolution: Resolution,
}

const SET_SQL: &str = "select spawn_follow_up_set($1, $2, $3, $4)";
const CANCEL_SQL: &str = "select spawn_follow_up_cancel($1)";
const TOLD_SQL: &str = "select spawn_follow_up_told($1, $2)";
const NOW_SQL: &str = "select spawn_now_ms()";

/// Columns of [`LIST_ROWS_SQL`], in [`decode_follow_up_row`]'s order.
const LIST_ROWS_SQL: &str = "select id, session_id, key, due_ms, note, set_by, set_at_ms, \
                             status, closed_at_ms, told_command_id \
                        from spawn_follow_ups \
                       where $1::text is null or session_id = $1 \
                       order by id";

/// The open rows for [`PostgresStore::open_follow_ups`], in the dispatcher's
/// canonical `(due_ms, id)` order (the partial index supports exactly it).
const OPEN_ROWS_SQL: &str = "select id, session_id, due_ms, note \
                             from spawn_follow_ups \
                            where status = 'open' \
                            order by due_ms, id";

/// Decode the `status` text plus the two nullable marker columns into the
/// closed [`Resolution`] sum. A missing marker for a terminal status, a
/// present marker for `open`, or an unknown status is corrupt stored data.
fn decode_resolution(row: &Row) -> Result<Resolution, StoreError> {
    let status: String = row.try_get("status").map_err(corrupt)?;
    match status.as_str() {
        "open" => {
            let closed_at: Option<i64> = row.try_get("closed_at_ms").map_err(corrupt)?;
            let told_command: Option<i64> = row.try_get("told_command_id").map_err(corrupt)?;
            if closed_at.is_some() || told_command.is_some() {
                return Err(corrupt(
                    "open follow-up row carries a terminal marker (closed_at_ms or told_command_id)",
                ));
            }
            Ok(Resolution::Open {})
        }
        "told" => {
            let at = row
                .try_get::<_, Option<i64>>("closed_at_ms")
                .map_err(corrupt)?
                .ok_or_else(|| corrupt("told follow-up row lacks closed_at_ms"))?;
            let command = row
                .try_get::<_, Option<i64>>("told_command_id")
                .map_err(corrupt)?
                .ok_or_else(|| corrupt("told follow-up row lacks told_command_id"))?;
            Ok(Resolution::Told {
                at: Timestamp(at),
                command_id: CommandId(command.unsigned_abs()),
            })
        }
        "cancelled" => {
            let at = row
                .try_get::<_, Option<i64>>("closed_at_ms")
                .map_err(corrupt)?
                .ok_or_else(|| corrupt("cancelled follow-up row lacks closed_at_ms"))?;
            let told_command: Option<i64> = row.try_get("told_command_id").map_err(corrupt)?;
            if told_command.is_some() {
                return Err(corrupt("cancelled follow-up row carries told_command_id"));
            }
            Ok(Resolution::Cancelled { at: Timestamp(at) })
        }
        other => Err(corrupt(format!("unknown follow-up status {other:?}"))),
    }
}

/// Decode one full `spawn_follow_ups` row (the [`LIST_ROWS_SQL`] column set).
fn decode_follow_up_row(row: &Row) -> Result<FollowUpRow, StoreError> {
    let id = FollowUpId::new(row.try_get::<_, i64>("id").map_err(corrupt)?).map_err(corrupt)?;
    let session_id = session_id(row, "session_id")?;
    let key =
        FollowUpKey::new(row.try_get::<_, String>("key").map_err(corrupt)?).map_err(corrupt)?;
    // The stored note is already redacted; the newtype constructor re-runs
    // the same validation and redaction idempotently on the way out.
    let note =
        FollowUpNote::new(row.try_get::<_, String>("note").map_err(corrupt)?).map_err(corrupt)?;
    let due_at = Timestamp(row.try_get::<_, i64>("due_ms").map_err(corrupt)?);
    let set_at = Timestamp(row.try_get::<_, i64>("set_at_ms").map_err(corrupt)?);
    let set_by: String = row.try_get("set_by").map_err(corrupt)?;
    let resolution = decode_resolution(row)?;
    Ok(FollowUpRow {
        id,
        session_id,
        key,
        due_at,
        note,
        set_by,
        set_at,
        resolution,
    })
}

impl PostgresStore {
    /// Create a follow-up from a validated request, or return the existing
    /// id when the same `(session, key)` is repeated with identical
    /// `(due_at, note)` (the SQL function's idempotency arm). A repeated key
    /// with different fields is a backend `23505` refusal; the per-session
    /// open cap and every shape/time bound are enforced by the definer
    /// function exactly as in the pure ADT contract.
    ///
    /// The caller is the store's owner connection, so the function records
    /// `set_by = 'human'`; the supervisor login reaches the same function
    /// through its own restricted store/connection for `session_supervisor`.
    pub fn follow_up_set(
        &self,
        session: &SessionId,
        req: &ValidatedRequest,
    ) -> Result<FollowUpId, StoreError> {
        let key = req.key().as_str();
        let due_at = req.due_at().0;
        let note = req.note().as_str();
        let raw: i64 = self
            .lock()
            .query_one(SET_SQL, &[&session.as_str(), &key, &due_at, &note])
            .map_err(|error| crate::backend(&error))?
            .get(0);
        FollowUpId::new(raw).map_err(corrupt)
    }

    /// Cancel an open follow-up. Missing ids raise SQLSTATE `P0002`; an
    /// already-cancelled row is an idempotent no-op; a told row is refused
    /// with `23514`. The control log appends `follow_up.cancelled` only on
    /// the open -> cancelled transition.
    pub fn follow_up_cancel(&self, id: FollowUpId) -> Result<(), StoreError> {
        let id = id.as_i64();
        self.lock()
            .query_one(CANCEL_SQL, &[&id])
            .map_err(|error| crate::backend(&error))?;
        Ok(())
    }

    /// Mark a follow-up told, bound to the positive command id that delivered
    /// the reminder. Only the owner role may call the SQL function. An
    /// already-told row with the same command is an idempotent no-op; the
    /// same id with a different command, or a cancelled row, is refused. The
    /// control log appends `follow_up.told` only on the open -> told
    /// transition.
    pub fn follow_up_told(&self, id: FollowUpId, command_id: CommandId) -> Result<(), StoreError> {
        // The SQL column is `bigint` and every system command id originates
        // from one; a `u64` above `i64::MAX` cannot be bound to it.
        let command = i64::try_from(command_id.0).map_err(|_| {
            StoreError::Rejected(format!(
                "follow-up command id {} does not fit a bigint column",
                command_id.0
            ))
        })?;
        let id = id.as_i64();
        self.lock()
            .query_one(TOLD_SQL, &[&id, &command])
            .map_err(|error| crate::backend(&error))?;
        Ok(())
    }

    /// Read the database clock and every still-open follow-up, ordered by
    /// `(due_at, id)` — the order the dispatcher's due sweep consumes. The
    /// clock is read on the same session lock before the rows, so callers
    /// classify `due_at <= now` against the database's own time without an
    /// extra round trip.
    pub fn open_follow_ups(&self) -> Result<(Timestamp, Vec<OpenFollowUp>), StoreError> {
        let mut client = self.lock();
        let now: i64 = client
            .query_one(NOW_SQL, &[])
            .map_err(|error| crate::backend(&error))?
            .get(0);
        let rows = client
            .query(OPEN_ROWS_SQL, &[])
            .map_err(|error| crate::backend(&error))?;
        let mut open = Vec::with_capacity(rows.len());
        for row in &rows {
            let id = FollowUpId::new(row.get::<_, i64>("id")).map_err(corrupt)?;
            let session_id = session_id(row, "session_id")?;
            let due_at = Timestamp(row.get::<_, i64>("due_ms"));
            let note = FollowUpNote::new(row.get::<_, String>("note")).map_err(corrupt)?;
            open.push(OpenFollowUp::new(id, session_id, due_at, note));
        }
        Ok((Timestamp(now), open))
    }

    /// List every follow-up row (all resolutions), or only those of
    /// `session` when given, ordered by `id`, together with the database
    /// clock. Used by ledger views and tests; the restricted reader login
    /// has table SELECT through its own connection.
    pub fn list_follow_ups(
        &self,
        session: Option<&SessionId>,
    ) -> Result<(Timestamp, Vec<FollowUpRow>), StoreError> {
        let session_key: Option<&str> = session.map(SessionId::as_str);
        let mut client = self.lock();
        let now: i64 = client
            .query_one(NOW_SQL, &[])
            .map_err(|error| crate::backend(&error))?
            .get(0);
        let rows = client
            .query(LIST_ROWS_SQL, &[&session_key])
            .map_err(|error| crate::backend(&error))?;
        let mut listed = Vec::with_capacity(rows.len());
        for row in &rows {
            listed.push(decode_follow_up_row(row)?);
        }
        Ok((Timestamp(now), listed))
    }
}
