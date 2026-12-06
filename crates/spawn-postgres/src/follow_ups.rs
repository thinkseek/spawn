//! Persistence for the follow-up ledger (issue #417, epic #426): the
//! `spawn_follow_ups` table and its three security-definer writers, decoded
//! into the canonical ADT from [`spawn_core::follow_up`].
//!
//! Writes through [`PostgresStore::follow_up_set`] accept only a
//! [`ValidatedRequest`], the type only `Request::validate` can construct, so
//! an unvalidated or unredacted note cannot reach SQL through the owner
//! store. The restricted `spawn_supervisor` login also holds EXECUTE on the
//! set function directly and can therefore insert a raw note that passes the
//! SQL byte/blank/control CHECKs but bypasses the Rust redactor (for example
//! a 1013-byte bomb whose credential values expand under redaction past
//! [`spawn_core::follow_up::MAX_NOTE_BYTES`]). Every read therefore decodes stored notes through
//! the shared [`spawn_core::follow_up::decode_stored_note`]: the validated
//! newtype fast path for normal rows, and a bounded fixed-point redaction
//! plus UTF-8 truncation recovery for a row that only fails the
//! post-redaction length check. The same recovery backs the strict
//! `FollowUpSetRecord` control-log decode (issue #435), so the table and
//! control faces never duplicate the rule. A note violating the table
//! invariants, or any other recovery failure, is reported as
//! [`StoreError::Corrupt`] rather than silently reshaped.
//!
//! The three mutations are thin calls to the schema's definer functions,
//! which own the lock order, the caller-role checks, the idempotency and the
//! control-log append; this module adds no second business rule.

use std::collections::BTreeMap;

use postgres::Row;
use spawn_core::follow_up::{
    FollowUpId, FollowUpKey, FollowUpNote, OpenFollowUp, Resolution, ValidatedRequest,
    decode_stored_note,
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

/// Tags filed by succeeded `spawn-dispatch` digest commands for one session,
/// each with the earliest command id that filed it — the phase-two binding
/// `follow_up_told` needs. Mirrors the all-time tag aggregate in
/// [`crate::fleet::DISPATCH_FACTS`] and the CASE-wrapped SRF in
/// [`crate::fleet::TOLD_AT`], narrowed to the matched tags. The `CASE`
/// inside `jsonb_array_elements_text` coerces non-array `tags` (scalar,
/// object, missing) to an empty array instead of raising "cannot extract
/// elements from a scalar"; the `tag = any($2)` predicate then simply never
/// matches those rows.
const DELIVERED_DISPATCH_COMMANDS_SQL: &str = "select tag, min(c.id) as cmd_id \
                                               from spawn_commands c, \
                                                    jsonb_array_elements_text( \
                                                        case jsonb_typeof(c.action -> 'tags') \
                                                            when 'array' then c.action -> 'tags' \
                                                            else '[]'::jsonb end) tag \
                                              where c.session_id = $1 \
                                                and c.principal = 'spawn-dispatch' \
                                                and c.succeeded \
                                                and tag = any($2) \
                                              group by tag";

/// Columns of [`LIST_ROWS_SQL`], in [`decode_follow_up_row`]'s order.
const LIST_ROWS_SQL: &str = "select id, session_id, key, due_ms, note, set_by, set_at_ms, \
                             status, closed_at_ms, told_command_id \
                        from spawn_follow_ups \
                       where $1::text is null or session_id = $1 \
                       order by id";

/// Single-RTT read of `spawn_now_ms()` and all open rows for
/// [`PostgresStore::open_follow_ups`], in the dispatcher's canonical
/// `(due_ms, id)` order (the partial index supports exactly it). The `key`
/// column rides along verbatim (decoded as an opaque `String` on
/// [`OpenFollowUp`], never re-validated at read) so the CLI and collector
/// exact-replay validation can match the full idempotency identity without a
/// second read (issue #440; R2 P1-2).
const OPEN_FOLLOW_UPS_SQL: &str = "select spawn_now_ms() as now_ms, \
                                          coalesce( \
                                              (select jsonb_agg( \
                                                          jsonb_build_object( \
                                                              'id', id, \
                                                              'session_id', session_id, \
                                                              'key', key, \
                                                              'due_ms', due_ms, \
                                                              'note', note \
                                                          ) order by due_ms, id) \
                                                 from spawn_follow_ups \
                                                where status = 'open'), \
                                              '[]'::jsonb \
                                          ) as rows";

/// Wire projection of one open row inside [`OPEN_FOLLOW_UPS_SQL`].
#[derive(serde::Deserialize)]
struct OpenFollowUpPayload {
    id: i64,
    session_id: String,
    key: String,
    due_ms: i64,
    note: String,
}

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
            // The table CHECK pins told_command_id to a positive bigint;
            // decode strictly rather than mapping an impossible negative via
            // unsigned_abs (which would fabricate a command id).
            let command_id = u64::try_from(command)
                .ok()
                .filter(|&value| value > 0)
                .map(CommandId)
                .ok_or_else(|| {
                    corrupt("told follow-up row carries non-positive told_command_id")
                })?;
            Ok(Resolution::Told {
                at: Timestamp(at),
                command_id,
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
    // Notes written by the owner store are already redacted and pass the
    // newtype fast path; direct restricted-SQL writes go through the shared
    // redaction/bounding recovery in `spawn_core::follow_up::decode_stored_note`.
    let note_raw: String = row.try_get("note").map_err(corrupt)?;
    let note = decode_stored_note(&note_raw).map_err(|error| corrupt(error.0))?;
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
    /// `(due_at, id)` — the order the dispatcher's due sweep consumes — in a
    /// single SQL round trip (`OPEN_FOLLOW_UPS_SQL`), so callers classify
    /// `due_at <= now` against the database's own time without an extra query.
    pub fn open_follow_ups(&self) -> Result<(Timestamp, Vec<OpenFollowUp>), StoreError> {
        let row = self.query_one(OPEN_FOLLOW_UPS_SQL, &[])?;
        let now: i64 = row.try_get("now_ms").map_err(corrupt)?;
        let raw_rows: serde_json::Value = row.try_get("rows").map_err(corrupt)?;
        let payloads: Vec<OpenFollowUpPayload> =
            serde_json::from_value(raw_rows).map_err(corrupt)?;
        let mut open = Vec::with_capacity(payloads.len());
        for payload in payloads {
            let id = FollowUpId::new(payload.id).map_err(corrupt)?;
            let session_id = SessionId::new(payload.session_id).map_err(corrupt)?;
            // Read face: preserve the key column verbatim as an opaque String
            // instead of wrapping FollowUpKey. The SQL `[[:cntrl:]]` CHECK is
            // locale dependent and admits C1 controls such as U+0080 in a
            // C-locale database; strict Rust validation here would let one
            // such row abort this whole scan for every session (R2 P1-2).
            // Write inputs are still validated by Request::validate.
            let note = decode_stored_note(&payload.note).map_err(|error| corrupt(error.0))?;
            open.push(OpenFollowUp::new(
                id,
                session_id,
                payload.key,
                Timestamp(payload.due_ms),
                note,
            ));
        }
        Ok((Timestamp(now), open))
    }

    /// Read only the database clock (`spawn_now_ms()`). The resident
    /// follow-up collector samples a fresh clock immediately before each
    /// file's validation so a pass that processes many files (or waits on
    /// the set function's advisory lock) does not validate later requests
    /// against a stale pass-start instant; the SQL lead window is sampled
    /// under the same lock a moment later.
    pub fn follow_up_now_ms(&self) -> Result<Timestamp, StoreError> {
        let now: i64 = self
            .lock()
            .query_one(NOW_SQL, &[])
            .map_err(|error| crate::backend(&error))?
            .get(0);
        Ok(Timestamp(now))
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

    /// The earliest succeeded dispatcher command that filed each of `tags`
    /// on its digest action, for the supervisor session `session_id`. This
    /// is the same all-time tag aggregate [`crate::fleet::DISPATCH_FACTS`]
    /// reads into the supervisor's `told` set (and [`crate::fleet::TOLD_AT`]
    /// dates), narrowed to the tags the follow-up reconciliation matched:
    /// the min command id is the command [`PostgresStore::follow_up_told`]
    /// binds the ledger row to. Read-only; an empty `tags` list costs no
    /// query.
    pub fn delivered_dispatch_commands(
        &self,
        session_id: &str,
        tags: &[String],
    ) -> Result<BTreeMap<String, CommandId>, StoreError> {
        if tags.is_empty() {
            return Ok(BTreeMap::new());
        }
        let mut client = self.lock();
        let rows = client
            .query(DELIVERED_DISPATCH_COMMANDS_SQL, &[&session_id, &tags])
            .map_err(|error| crate::backend(&error))?;
        let mut map = BTreeMap::new();
        for row in &rows {
            let tag: String = row.try_get("tag").map_err(corrupt)?;
            let raw: i64 = row.try_get("cmd_id").map_err(corrupt)?;
            let command_id = u64::try_from(raw)
                .ok()
                .filter(|&value| value > 0)
                .map(CommandId)
                .ok_or_else(|| corrupt("delivered dispatch command id is not a positive bigint"))?;
            map.insert(tag, command_id);
        }
        Ok(map)
    }
}

#[cfg(test)]
mod tests {
    /// Independent QA #438 / #418: the phase-two binding query
    /// (`DELIVERED_DISPATCH_COMMANDS_SQL`) must return the earliest succeeded
    /// `spawn-dispatch` command per tag, exclude failed rows, other
    /// principals, other sessions and NULL `succeeded`, and survive `tags`
    /// values that are not JSON arrays. The SRF wraps a `CASE
    /// jsonb_typeof(...) WHEN 'array' THEN tags ELSE '[]' END` exactly like
    /// [`crate::fleet::TOLD_AT`], so a scalar/object/missing `tags` row
    /// expands to no elements instead of raising "cannot extract elements
    /// from a scalar". An empty tag slice returns an empty map with no query.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn qa438_delivered_dispatch_commands_matrix_min_id_filters_and_malformed_tags() {
        use postgres::{Client, NoTls};

        let schema = crate::testing::TestSchema::new("qa438_delivered");
        let url = schema.url().to_string();
        let store = crate::PostgresStore::connect_in_schema_with_options(
            &url,
            schema.name(),
            &crate::testing::test_connect_options(),
        )
        .expect("connect and migrate the QA438 matrix schema");

        let mut admin = Client::connect(&url, NoTls).expect("admin connection");
        admin
            .batch_execute(&format!("set search_path to {schema}"))
            .expect("select the matrix schema");

        // Fixed explicit ids make the min-id assertion exact. Every row has a
        // unique (principal, idempotency_key) pair per the table unique.
        admin
            .batch_execute(
                r#"
                insert into spawn_commands
                    (id, principal, idempotency_key, agent_id, session_id, action,
                     state, succeeded, created_at_ms)
                values
                    (5001, 'spawn-dispatch', 'qa438-matrix-5001', 'agent_supervisor',
                     'session_qa_a',
                     '{"type":"input","tags":["session_qa_a follow-up-101"]}'::jsonb,
                     'finished', true, 1700000000001),
                    (5002, 'spawn-dispatch', 'qa438-matrix-5002', 'agent_supervisor',
                     'session_qa_a',
                     '{"type":"input","tags":["session_qa_a follow-up-101","session_qa_a follow-up-102"]}'::jsonb,
                     'finished', true, 1700000000002),
                    (5003, 'spawn-dispatch', 'qa438-matrix-5003', 'agent_supervisor',
                     'session_qa_a',
                     '{"type":"input","tags":["session_qa_a follow-up-101"]}'::jsonb,
                     'failed', false, 1700000000003),
                    (5004, 'spawn-dispatch', 'qa438-matrix-5004', 'agent_supervisor',
                     'session_qa_other',
                     '{"type":"input","tags":["session_qa_a follow-up-101"]}'::jsonb,
                     'finished', true, 1700000000004),
                    (5005, 'spawn-other', 'qa438-matrix-5005', 'agent_x',
                     'session_qa_a',
                     '{"type":"input","tags":["session_qa_a follow-up-101"]}'::jsonb,
                     'finished', true, 1700000000005),
                    (5006, 'spawn-dispatch', 'qa438-matrix-5006', 'agent_supervisor',
                     'session_qa_a',
                     '{"type":"input","tags":["session_qa_a follow-up-101"]}'::jsonb,
                     'finished', null, 1700000000006),
                    (5007, 'spawn-dispatch', 'qa438-matrix-5007', 'agent_supervisor',
                     'session_qa_a',
                     '{"type":"input","tags":"session_qa_a follow-up-101"}'::jsonb,
                     'finished', true, 1700000000007),
                    (5008, 'spawn-dispatch', 'qa438-matrix-5008', 'agent_supervisor',
                     'session_qa_a',
                     '{"type":"input","tags":{"nested":true}}'::jsonb,
                     'finished', true, 1700000000008),
                    (5009, 'spawn-dispatch', 'qa438-matrix-5009', 'agent_supervisor',
                     'session_qa_a',
                     '{"type":"input"}'::jsonb,
                     'finished', true, 1700000000009),
                    (5010, 'spawn-dispatch', 'qa438-matrix-5010', 'agent_supervisor',
                     'session_qa_a',
                     '{"type":"input","tags":["session_qa_a follow-up-103"]}'::jsonb,
                     'finished', true, 1700000000010);
                select setval(pg_get_serial_sequence('spawn_commands', 'id'),
                              (select max(id) from spawn_commands));
                "#,
            )
            .expect("insert the QA438 delivered-command matrix");

        let tag_first = "session_qa_a follow-up-101".to_string();
        let tag_second = "session_qa_a follow-up-102".to_string();
        let tag_third = "session_qa_a follow-up-103".to_string();

        // An empty slice returns immediately with no SQL round trip.
        assert!(
            store
                .delivered_dispatch_commands("session_qa_a", &[])
                .expect("empty tag slice yields an empty map")
                .is_empty()
        );

        let matrix = store
            .delivered_dispatch_commands(
                "session_qa_a",
                &[tag_first.clone(), tag_second.clone(), tag_third.clone()],
            )
            .expect("delivered map for the full matrix");

        assert_eq!(
            matrix.len(),
            3,
            "only the three well-formed array tags qualify: {matrix:?}"
        );
        assert_eq!(
            matrix[&tag_first].0, 5001,
            "the min succeeded id (5001) beats the multi-tag row 5002 and the \
             failed/NULL rows 5003/5006"
        );
        assert_eq!(matrix[&tag_second].0, 5002);
        assert_eq!(matrix[&tag_third].0, 5010);

        // Narrowing the requested slice to one tag returns exactly that binding.
        let single = store
            .delivered_dispatch_commands("session_qa_a", std::slice::from_ref(&tag_first))
            .expect("single-tag map");
        assert_eq!(single.len(), 1);
        assert_eq!(single[&tag_first].0, 5001);

        // Row 5004 files the same tag text but under session_qa_other, so the
        // session predicate scopes the min binding to that session.
        let other_session = store
            .delivered_dispatch_commands("session_qa_other", std::slice::from_ref(&tag_first))
            .expect("other-session map");
        assert_eq!(other_session.len(), 1);
        assert_eq!(other_session[&tag_first].0, 5004);

        let unknown_session = store
            .delivered_dispatch_commands("session_qa_none", std::slice::from_ref(&tag_first))
            .expect("unknown-session map");
        assert!(unknown_session.is_empty());

        // The scalar/object/missing-tag fixture rows are still present and the
        // guarded query completed instead of raising "cannot extract elements
        // from a scalar".
        let malformed_rows: i64 = admin
            .query_one(
                "select count(*) from spawn_commands where id between 5007 and 5009",
                &[],
            )
            .expect("count malformed fixture rows")
            .get(0);
        assert_eq!(malformed_rows, 3);
    }

    fn supervisor_store(schema: &crate::testing::TestSchema) -> super::PostgresStore {
        let base_url = schema.url();
        let sep = if base_url.contains('?') { '&' } else { '?' };
        let schema_url = format!("{base_url}{sep}options=-csearch_path%3D{}", schema.name());
        let sup_url = crate::role_url_with_passfile(
            &schema_url,
            "spawn_supervisor",
            crate::testing::TestSchema::passfile().as_deref(),
        )
        .expect("supervisor role url");
        super::PostgresStore::connect_with_options(
            &sup_url,
            &crate::testing::test_connect_options(),
        )
        .expect("connect as supervisor")
    }

    #[test]
    fn open_follow_ups_single_rtt_empty_populated_order_and_supervisor_access() {
        use super::{CommandId, SessionId, Timestamp};
        use spawn_core::follow_up::{Request, When};

        let schema = crate::testing::TestSchema::new("open_follow_ups_rtt");
        let store = schema.store();

        let (empty_now, empty_rows) = store.open_follow_ups().expect("empty open_follow_ups");
        assert!(empty_now.0 > 0, "expected positive db clock: {empty_now:?}");
        assert!(empty_rows.is_empty());

        let session_alpha = SessionId::new("session_fu_rtt_a").expect("session");
        let session_beta = SessionId::new("session_fu_rtt_b").expect("session");
        let now = empty_now.0;
        let set = |session: &SessionId, key: &str, due_at: i64, note: &str| {
            let req = Request {
                when: When::At(Timestamp(due_at)),
                note: note.to_owned(),
                key: key.to_owned(),
            }
            .validate(Timestamp(now), 0)
            .expect("validate request");
            store.follow_up_set(session, &req).expect("set follow-up")
        };

        // Insert out of `(due_ms, id)` order, including a tied `due_ms`, plus
        // one cancelled and one told row that must be excluded.
        let id_late = set(&session_alpha, "late", now + 300_000, "late note");
        let id_tie_first = set(&session_beta, "tie-1", now + 120_000, "tie one");
        let id_cancel = set(&session_alpha, "cancelled", now + 90_000, "cancel me");
        let id_told = set(&session_beta, "told", now + 100_000, "tell me");
        let id_tie_second = set(&session_alpha, "tie-2", now + 120_000, "tie two");
        store.follow_up_cancel(id_cancel).expect("cancel");
        store
            .follow_up_told(id_told, CommandId(77))
            .expect("mark told");

        let (pop_now, open) = store.open_follow_ups().expect("populated open_follow_ups");
        assert!(pop_now.0 >= empty_now.0);
        let summary: Vec<(i64, &str, &str, i64, &str)> = open
            .iter()
            .map(|r| {
                (
                    r.id().as_i64(),
                    r.session_id().as_str(),
                    r.key(),
                    r.due_at().0,
                    r.note().as_str(),
                )
            })
            .collect();
        let expected = vec![
            (
                id_tie_first.as_i64(),
                "session_fu_rtt_b",
                "tie-1",
                now + 120_000,
                "tie one",
            ),
            (
                id_tie_second.as_i64(),
                "session_fu_rtt_a",
                "tie-2",
                now + 120_000,
                "tie two",
            ),
            (
                id_late.as_i64(),
                "session_fu_rtt_a",
                "late",
                now + 300_000,
                "late note",
            ),
        ];
        assert_eq!(summary, expected);

        // Restricted `spawn_supervisor` login must read the exact same open rows.
        let supervisor = supervisor_store(&schema);
        let (sup_now, sup_open) = supervisor
            .open_follow_ups()
            .expect("supervisor open_follow_ups");
        assert!(sup_now.0 >= pop_now.0);
        assert_eq!(sup_open, open);
    }
}
