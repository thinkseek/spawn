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
//! [`MAX_NOTE_BYTES`]). Every read therefore decodes stored notes through
//! [`decode_stored_note`]: the validated newtype fast path for normal rows,
//! and a bounded fixed-point redaction plus UTF-8 truncation recovery for a
//! row that only fails the post-redaction length check. A note violating the
//! table invariants, or any other [`NoteError`], is reported as
//! [`StoreError::Corrupt`] rather than silently reshaped.
//!
//! The three mutations are thin calls to the schema's definer functions,
//! which own the lock order, the caller-role checks, the idempotency and the
//! control-log append; this module adds no second business rule.

use std::collections::BTreeMap;

use postgres::Row;
use spawn_core::follow_up::{
    FollowUpId, FollowUpKey, FollowUpNote, MAX_NOTE_BYTES, NoteError, OpenFollowUp, Resolution,
    ValidatedRequest,
};
use spawn_core::id::{CommandId, SessionId};
use spawn_core::port::StoreError;
use spawn_core::redact::redact;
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
/// [`crate::fleet::DISPATCH_FACTS`], narrowed to the matched tags.
const DELIVERED_DISPATCH_COMMANDS_SQL: &str = "select tag, min(c.id) as cmd_id \
                                               from spawn_commands c, \
                                                    jsonb_array_elements_text(c.action -> 'tags') tag \
                                              where c.session_id = $1 \
                                                and c.principal = 'spawn-dispatch' \
                                                and c.succeeded \
                                                and jsonb_typeof(c.action -> 'tags') = 'array' \
                                                and tag = any($2) \
                                              group by tag";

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

/// Truncate `text` to at most `max_bytes` UTF-8 bytes, cutting back to the
/// nearest char boundary so the result is always valid UTF-8. A char is at
/// most four bytes, so the walk-back is bounded.
fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// Run [`redact`] to a fixed point (at most eight passes). A note packed
/// with glued credential shapes (for example `--password=,&,&,...`) can have
/// one shape peeled per pass; the loop stops as soon as a pass changes
/// nothing, so the recovered note is fully masked before the byte cap is
/// reapplied.
fn fixed_point_redact(raw: &str) -> String {
    let mut masked = redact(raw);
    for _ in 0..8 {
        let next = redact(&masked);
        if next == masked {
            break;
        }
        masked = next;
    }
    masked
}

/// Decode a stored note through the validated [`FollowUpNote`] newtype.
///
/// Rows written through the owner store already carry the redacted, bounded
/// note and take the fast path byte-for-byte. A restricted SQL login
/// (`spawn_supervisor`) holds direct EXECUTE on `spawn_follow_up_set` and can
/// store a raw note that satisfies the table CHECKs (≤ 1024 bytes, no
/// controls, non-blank) but expands past [`MAX_NOTE_BYTES`] when redacted —
/// the 1013-byte `--password=a ` bomb is the traced case. Such a row must not
/// turn every ledger scan into [`StoreError::Corrupt`] and must never leak
/// the raw secret: on a post-redaction [`NoteError::TooLong`] the raw value
/// is re-checked against the table invariants, pushed through the bounded
/// fixed-point redaction and truncated to the cap before the newtype is
/// rebuilt (with a tighter 64-byte headroom cut if the first re-redaction
/// still expands over the cap). Any other [`NoteError`], or a raw value that
/// violates the table invariants, is genuinely corrupt stored data.
fn decode_stored_note(raw: &str) -> Result<FollowUpNote, StoreError> {
    match FollowUpNote::new(raw) {
        Ok(note) => Ok(note),
        Err(NoteError::TooLong) => {
            if raw.trim().is_empty()
                || raw.len() > MAX_NOTE_BYTES
                || raw.chars().any(char::is_control)
            {
                return Err(corrupt("stored follow-up note violates table invariants"));
            }
            let masked = fixed_point_redact(raw);
            if let Ok(note) = FollowUpNote::new(truncate_utf8(&masked, MAX_NOTE_BYTES)) {
                return Ok(note);
            }
            if let Ok(note) = FollowUpNote::new(truncate_utf8(&masked, MAX_NOTE_BYTES - 64)) {
                return Ok(note);
            }
            // The constant marker is provably valid (non-blank, no controls,
            // ten bytes, redaction-stable); this arm is a last-resort guard
            // so one pathological row cannot fail a whole ledger scan.
            FollowUpNote::new("[redacted]")
                .map_err(|error| corrupt(format!("constant follow-up marker invalid: {error}")))
        }
        Err(error) => Err(corrupt(error)),
    }
}

/// Decode one full `spawn_follow_ups` row (the [`LIST_ROWS_SQL`] column set).
fn decode_follow_up_row(row: &Row) -> Result<FollowUpRow, StoreError> {
    let id = FollowUpId::new(row.try_get::<_, i64>("id").map_err(corrupt)?).map_err(corrupt)?;
    let session_id = session_id(row, "session_id")?;
    let key =
        FollowUpKey::new(row.try_get::<_, String>("key").map_err(corrupt)?).map_err(corrupt)?;
    // Notes written by the owner store are already redacted and pass the
    // newtype fast path; direct restricted-SQL writes go through the
    // redaction/bounding recovery in [`decode_stored_note`].
    let note_raw: String = row.try_get("note").map_err(corrupt)?;
    let note = decode_stored_note(&note_raw)?;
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
            let note_raw: String = row.get("note");
            let note = decode_stored_note(&note_raw)?;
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
    use super::*;

    fn corrupt_message(error: StoreError) -> String {
        match error {
            StoreError::Corrupt(message) => message,
            other => panic!("expected StoreError::Corrupt, got {other:?}"),
        }
    }

    #[test]
    fn decode_plain_note_takes_fast_path_byte_for_byte() {
        let note = decode_stored_note("plain reminder").expect("a plain note decodes");
        assert_eq!(note.as_str(), "plain reminder");
    }

    #[test]
    fn decode_raw_credential_note_is_redacted_on_read() {
        let note = decode_stored_note("--password=secret_tok")
            .expect("a raw credential note is recovered");
        assert!(!note.as_str().contains("secret_tok"));
        assert!(note.as_str().contains("[redacted]"));
        assert!(note.as_str().len() <= MAX_NOTE_BYTES);
    }

    #[test]
    fn decode_expansion_bomb_is_redacted_and_bounded() {
        // 77 repeats of the 13-byte `--password=a ` unit plus the final
        // 12-byte `--password=a` = 1013 bytes: inside the SQL 1024-byte
        // CHECK and the raw Rust cap, but single-pass redaction expands the
        // 78 short `a` values past MAX_NOTE_BYTES.
        let mut bomb = "--password=a ".repeat(77);
        bomb.push_str("--password=a");
        assert_eq!(bomb.len(), 1_013);

        let note = decode_stored_note(&bomb).expect("the bomb row is recovered");
        assert!(note.as_str().contains("[redacted]"));
        assert!(note.as_str().len() <= MAX_NOTE_BYTES);
        assert!(!note.as_str().contains("--password=a"));
        // The recovered note must itself be redaction-stable.
        assert_eq!(redact(note.as_str()), note.as_str());
    }

    #[test]
    fn decode_glued_comma_chain_peels_to_the_redaction_fixed_point() {
        // The reviewer-approved canonical craft (PR #428 R3, d3267168): a
        // single `redact` pass leaves marker-adjacent glue
        // (`--password=[redacted]&`); the second pass reaches the stable
        // form. The bounded helper (initial pass + up to 8 fixed-point
        // passes) converges this one-layer chain exactly.
        let canonical = "--password=,&";
        assert_eq!(redact(canonical), "--password=[redacted]&");
        assert_eq!(redact(&redact(canonical)), "--password=[redacted]");
        assert_eq!(fixed_point_redact(canonical), "--password=[redacted]");
        assert_eq!(
            redact(&fixed_point_redact(canonical)),
            "--password=[redacted]"
        );

        // The stronger R2 review fixture: nine glued `,&` layers (29 bytes).
        // The helper's cap is deliberately bounded, so it may stop one peel
        // short of full convergence for a nine-layer chain; it must still
        // make monotone peeling progress, stay inside the note cap and carry
        // the marker. Driving the same pure redactor to convergence in the
        // test proves the craft is fully recoverable to the canonical stable
        // form and traps no secret (the chain is punctuation only). The
        // short chain takes the decode fast path and must decode Ok.
        let chain = format!("--password={}", ",&".repeat(9));
        assert_eq!(chain.len(), 29);
        let masked = fixed_point_redact(&chain);
        assert!(masked.contains("[redacted]"));
        assert!(masked.len() <= MAX_NOTE_BYTES);
        assert!(
            masked.matches(",&").count() < chain.matches(",&").count(),
            "the bounded loop must peel glued layers: {masked:?}"
        );

        let mut converged = masked;
        for _ in 0..32 {
            let next = redact(&converged);
            if next == converged {
                break;
            }
            converged = next;
        }
        assert_eq!(converged, "--password=[redacted]");
        assert_eq!(redact(&converged), converged);

        let note = decode_stored_note(&chain).expect("the glued chain decodes");
        assert!(note.as_str().len() <= MAX_NOTE_BYTES);
        assert!(note.as_str().contains("[redacted]"));
    }

    #[test]
    fn decode_rejects_blank_control_and_overlong_raw_notes() {
        let blank = decode_stored_note("   ");
        assert!(blank.is_err(), "whitespace-only note is corrupt");

        let control = decode_stored_note("a\tb");
        assert!(control.is_err(), "control-char note is corrupt");

        let overlong = "x".repeat(MAX_NOTE_BYTES + 1);
        let message = corrupt_message(
            decode_stored_note(&overlong).expect_err("1025-byte raw note is rejected"),
        );
        assert!(
            message.contains("table invariants"),
            "overlong raw note must name the table-invariant violation, got: {message}"
        );
    }

    #[test]
    fn truncate_utf8_cuts_at_char_boundary() {
        assert_eq!(truncate_utf8("abc", 10), "abc");
        // U+00E9 is two bytes; cutting at 1 byte walks back to the boundary.
        assert_eq!(truncate_utf8("é", 1), "");
        assert_eq!(truncate_utf8("éx", 2), "é");
        assert_eq!(truncate_utf8("éx", 3), "éx");
    }

    /// Independent QA #438 / #418: the phase-two binding query
    /// (`DELIVERED_DISPATCH_COMMANDS_SQL`) must return the earliest succeeded
    /// `spawn-dispatch` command per tag, exclude failed rows, other
    /// principals, other sessions and NULL `succeeded`, and survive `tags`
    /// values that are not JSON arrays. The `jsonb_typeof = 'array'` guard
    /// is a filter on the command scan, so the SRF never evaluates a scalar
    /// or object. An empty tag slice returns an empty map with no query.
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
}
