//! Real PostgreSQL 16 contract tests for the follow-up ledger (issue #417,
//! epic #426): the three `follow_up.*` control records fold 1:1 into
//! `spawn_follow_ups`, the store decodes every row through the canonical ADT,
//! and the SQL functions own idempotency, the 32-open cap, the monotone
//! resolutions and the least-privilege role matrix — including convergence
//! on a second full schema apply.
//!
//! A real server is required (`SPAWN_TEST_DATABASE_URL`); every case runs in
//! a schema of its own via [`common::store`].

use std::fmt::Write as _;
use std::time::Duration;

use postgres::Client;
use postgres::error::SqlState;
use serde_json::Value;
use spawn_core::control::ControlRecord;
use spawn_core::follow_up::{
    MAX_NOTE_BYTES, Request, Resolution, ValidatedRequest, When, due, next_due,
};
use spawn_core::id::{CommandId, SessionId};
use spawn_core::port::StoreError;
use spawn_core::time::Timestamp;
use spawn_postgres::{ConnectOptions, PostgresStore, role_url_with_passfile};

mod common;
use common::{admin, all_migrate_warnings, as_login, schema_url, store};

const SESSION_A: &str = "session_fu417_a";
const SESSION_B: &str = "session_fu417_b";
const SESSION_CAP: &str = "session_fu417_cap";
const SESSION_CHECK: &str = "session_check";
const SESSION_REFOLD: &str = "session_fu417_refold";
const SESSION_WORKER: &str = "session_worker_fu417";
const SESSION_SUPERVISOR: &str = "session_supervisor";
// R2 review-fix fixtures (distinct schemas per test, but fixed session ids
// keep the SQL probes readable and match the `session_<body>` shape).
const SESSION_R2_UNI: &str = "session_fu417_r2uni";
const SESSION_R2_LEDGER: &str = "session_fu417_r2ledger";
const SESSION_R2_WINDOW: &str = "session_fu417_r2window";
const SESSION_R2_REPEAT: &str = "session_fu417_r2repeat";

/// The exact 25 Unicode White_Space code points Rust's `char::is_whitespace`
/// reports, pinned as integer codepoints so the schema escape parity test
/// cannot drift through editor encoding.
const WHITESPACE_CPS: [u32; 25] = [
    0x0020, 0x0009, 0x000A, 0x000B, 0x000C, 0x000D, 0x0085, 0x00A0, 0x1680, 0x2000, 0x2001, 0x2002,
    0x2003, 0x2004, 0x2005, 0x2006, 0x2007, 0x2008, 0x2009, 0x200A, 0x2028, 0x2029, 0x202F, 0x205F,
    0x3000,
];

/// Wrap a fixture session id through the validated newtype.
fn session(raw: &str) -> SessionId {
    SessionId::new(raw).expect("a valid session id")
}

/// Read the database clock through the same function the writers use.
fn db_now(client: &mut Client) -> i64 {
    client
        .query_one("select spawn_now_ms()", &[])
        .expect("the database clock")
        .get(0)
}

/// Build a request validated against `now` with an absolute due `lead_ms`
/// ahead. The pure ADT accepts leads of `60_000..=7_776_000_000` ms; the SQL
/// writer additionally allows a 5 s validation-to-commit transit grace on
/// the lower bound (`55_000` ms), so an exact `When::In(60_000)` validated
/// against the database clock still passes the function after the round trip.
fn validated(key: &str, note: &str, now: i64, lead_ms: i64) -> ValidatedRequest {
    Request {
        when: When::At(Timestamp(now + lead_ms)),
        note: note.to_owned(),
        key: key.to_owned(),
    }
    .validate(Timestamp(now), 0)
    .expect("the fixture request validates")
}

/// A [`PostgresStore`] connected as one of the database's restricted logins,
/// through the same derived-password URL an install uses.
fn login_store(schema: &str, base: &str) -> PostgresStore {
    let url = role_url_with_passfile(&schema_url(schema), base, None).expect("the login URL");
    PostgresStore::connect_with_options(&url, &ConnectOptions::default()).expect("connect as login")
}

/// Extract the SQLSTATE of a failed driver call, or `None` on success.
fn sql_state<T>(result: Result<T, postgres::Error>) -> Option<SqlState> {
    result.err().and_then(|error| error.code().cloned())
}

fn set_state(
    client: &mut Client,
    session_id: &str,
    key: &str,
    due_ms: i64,
    note: &str,
) -> Option<SqlState> {
    sql_state(client.query_one(
        "select spawn_follow_up_set($1, $2, $3, $4)",
        &[&session_id, &key, &due_ms, &note],
    ))
}

fn cancel_state(client: &mut Client, id: i64) -> Option<SqlState> {
    sql_state(client.query_one("select spawn_follow_up_cancel($1)", &[&id]))
}

fn told_state(client: &mut Client, id: i64, command_id: i64) -> Option<SqlState> {
    sql_state(client.query_one("select spawn_follow_up_told($1, $2)", &[&id, &command_id]))
}

fn query_state(client: &mut Client, sql: &str) -> Option<SqlState> {
    sql_state(client.query(sql, &[]))
}

fn exec_state(client: &mut Client, sql: &str) -> Option<SqlState> {
    sql_state(client.batch_execute(sql))
}

/// A parameterized raw insert of one open row, used for privilege probes.
fn insert_state(
    client: &mut Client,
    id: i64,
    session_id: &str,
    key: &str,
    due_ms: i64,
    now_ms: i64,
) -> Option<SqlState> {
    sql_state(client.query(
        "insert into spawn_follow_ups \
         (id, session_id, key, due_ms, note, set_by, set_at_ms, status) \
         values ($1, $2, $3, $4, 'probe note', 'probe', $5, 'open')",
        &[&id, &session_id, &key, &due_ms, &now_ms],
    ))
}

/// A raw insert with caller-chosen key AND note, used to probe the table
/// CHECKs (Unicode trim set and the `[[:cntrl:]]` control-character ban)
/// directly, bypassing the writer function's own validation.
fn insert_kv_state(
    client: &mut Client,
    id: i64,
    session_id: &str,
    key: &str,
    note: &str,
    due_ms: i64,
    now_ms: i64,
) -> Option<SqlState> {
    sql_state(client.query(
        "insert into spawn_follow_ups \
         (id, session_id, key, due_ms, note, set_by, set_at_ms, status) \
         values ($1, $2, $3, $4, $5, 'probe', $6, 'open')",
        &[&id, &session_id, &key, &due_ms, &note, &now_ms],
    ))
}

/// A delimiter-joined dump of every ledger column, ordered by id, so a
/// refold can be compared at the SQL level as well as through the typed rows.
fn ledger_dump(client: &mut Client) -> Vec<String> {
    client
        .query(
            "select concat_ws('|', id::text, session_id, key, due_ms::text, note, set_by, \
                    set_at_ms::text, status, coalesce(closed_at_ms::text, '<null>'), \
                    coalesce(told_command_id::text, '<null>')) \
               from spawn_follow_ups \
              order by id",
            &[],
        )
        .expect("the ledger dump")
        .iter()
        .map(|row| row.get::<_, String>(0))
        .collect()
}

/// The five `follow_up.*` records in control-stream order, with their
/// session sequence and append time.
fn fetch_follow_up_records(client: &mut Client) -> Vec<(i64, i64, Value)> {
    client
        .query(
            "select session_seq, recorded_at_ms, kind -> 'detail' -> 'record' \
               from spawn_events \
              where session_id = 'session_control' \
                and event_name = 'control.recorded' \
                and kind -> 'detail' -> 'record' ->> 'type' like 'follow_up.%' \
              order by session_seq",
            &[],
        )
        .expect("fetch the follow-up control records")
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect()
}

#[test]
#[allow(clippy::too_many_lines)]
fn set_is_idempotent_and_lists_and_open_order_match_the_adt() {
    let (store, schema) = store("follow_ups_lifecycle");
    let mut admin = admin(&schema);
    let now = db_now(&mut admin);
    let due_a1 = now + 120_000;

    let session_a = session(SESSION_A);
    let session_b = session(SESSION_B);

    let req_a1 = validated("alpha", "first alpha reminder", now, 120_000);
    let alpha_reminder_id = store
        .follow_up_set(&session_a, &req_a1)
        .expect("the first A/alpha set");
    // The identical request is the same reminder: same id, no new row.
    let alpha_reminder_id_repeat = store
        .follow_up_set(&session_a, &req_a1)
        .expect("the idempotent repeat");
    assert_eq!(alpha_reminder_id, alpha_reminder_id_repeat);

    let beta_reminder_id = store
        .follow_up_set(
            &session_a,
            &validated("beta", "second alpha reminder", now, 300_000),
        )
        .expect("the A/beta set");
    let other_session_alpha_id = store
        .follow_up_set(
            &session_b,
            &validated("alpha", "beta session alpha reminder", now, 180_000),
        )
        .expect("the B/alpha set");
    assert!(alpha_reminder_id.as_i64() > 0);
    assert!(beta_reminder_id.as_i64() > alpha_reminder_id.as_i64());
    assert!(other_session_alpha_id.as_i64() > beta_reminder_id.as_i64());

    // A repeated (session, key) with a different due or note is a 23505
    // refusal at the SQL boundary, through raw clients ...
    assert_eq!(
        set_state(
            &mut admin,
            SESSION_A,
            "alpha",
            now + 121_000,
            "first alpha reminder"
        ),
        Some(SqlState::UNIQUE_VIOLATION),
        "mismatched due must conflict"
    );
    assert_eq!(
        set_state(&mut admin, SESSION_A, "alpha", due_a1, "a changed note"),
        Some(SqlState::UNIQUE_VIOLATION),
        "mismatched note must conflict"
    );
    // ... and through the typed store the same SQLSTATE survives in the
    // backend error text (23505 is not mapped to Rejected).
    let mismatch = validated("alpha", "first alpha reminder", now, 121_000);
    let error = store
        .follow_up_set(&session_a, &mismatch)
        .expect_err("a conflicting repeat is refused by the store");
    match error {
        StoreError::Backend(message) => {
            assert!(
                message.contains("23505"),
                "backend message should name 23505: {message}"
            );
        }
        other => panic!("expected a Backend(23505) refusal, got {other:?}"),
    }

    // The full list decodes every column through the validated newtypes.
    let (list_now, all) = store.list_follow_ups(None).expect("list every follow-up");
    assert_eq!(all.len(), 3);
    assert!(
        list_now.0 >= now,
        "the list clock is not before the fixture clock"
    );
    let a1 = all
        .iter()
        .find(|row| row.id == alpha_reminder_id)
        .expect("the A/alpha row is listed");
    assert_eq!(a1.session_id, session_a);
    assert_eq!(a1.key.as_str(), "alpha");
    assert_eq!(a1.due_at, Timestamp(due_a1));
    assert_eq!(a1.note.as_str(), "first alpha reminder");
    assert_eq!(
        a1.set_by, "human",
        "the owner connection records the human actor"
    );
    assert!(
        a1.set_at.0 >= now - 5_000 && a1.set_at.0 <= list_now.0 + 30_000,
        "set_at {} should sit around the fixture clock {now}..{}",
        a1.set_at.0,
        list_now.0
    );
    assert_eq!(a1.resolution, Resolution::Open {});

    // Session-filtered lists are exact.
    let (_, only_a) = store
        .list_follow_ups(Some(&session_a))
        .expect("list session A");
    assert_eq!(only_a.len(), 2);
    assert!(only_a.iter().all(|row| row.session_id == session_a));
    let (_, only_b) = store
        .list_follow_ups(Some(&session_b))
        .expect("list session B");
    assert_eq!(only_b.len(), 1);
    assert_eq!(
        only_b.first().expect("one B row").id,
        other_session_alpha_id
    );

    // The open scan is ordered by (due_ms, id): A/alpha (120s, id 1),
    // B/alpha (180s, id 3), A/beta (300s, id 2).
    let (open_now, open) = store.open_follow_ups().expect("the open scan");
    assert_eq!(open.len(), 3);
    let open_ids: Vec<i64> = open.iter().map(|item| item.id().as_i64()).collect();
    assert_eq!(
        open_ids,
        vec![
            alpha_reminder_id.as_i64(),
            other_session_alpha_id.as_i64(),
            beta_reminder_id.as_i64()
        ],
        "open rows order by (due_ms, id)"
    );
    assert_eq!(open.first().expect("first open").session_id(), &session_a);
    assert_eq!(
        open.first().expect("first open").note().as_str(),
        "first alpha reminder"
    );

    // Every fixture due is still strictly future at the database clock, so
    // the pure ADT's due partition is empty and next_due is the earliest.
    assert!(due(&open, open_now).is_empty());
    assert_eq!(next_due(&open, open_now), Some(Timestamp(due_a1)));
}

#[test]
#[allow(clippy::too_many_lines)]
fn thirty_two_open_cap_and_monotone_resolutions() {
    let (store, schema) = store("follow_ups_cap");
    let mut admin = admin(&schema);
    let now = db_now(&mut admin);
    let cap_session = session(SESSION_CAP);
    let due = now + 120_000;

    // Thirty-two open rows consume sequence ids 1..=32 exactly.
    let mut ids = Vec::with_capacity(32);
    for index in 0..32u32 {
        let key = format!("cap-{index:02}");
        let request = validated(
            &key,
            &format!("cap note {index}"),
            now,
            120_000 + i64::from(index) * 1_000,
        );
        ids.push(
            store
                .follow_up_set(&cap_session, &request)
                .expect("the 32 capped sets"),
        );
    }
    assert_eq!(
        ids.iter().map(|id| id.as_i64()).collect::<Vec<_>>(),
        (1..=32).collect::<Vec<_>>(),
        "the writer sequence assigns the record ids"
    );

    // The 33rd open row is refused with 23514 BEFORE the sequence advances.
    assert_eq!(
        set_state(&mut admin, SESSION_CAP, "cap-32", due, "cap note 32"),
        Some(SqlState::CHECK_VIOLATION),
        "the per-session open cap is 32"
    );

    // Cancelling id 1 frees a slot; the cancel is idempotent.
    let first = *ids.first().expect("32 ids");
    store.follow_up_cancel(first).expect("cancel id 1");
    store
        .follow_up_cancel(first)
        .expect("repeating the cancel is a no-op");
    let id_33 = store
        .follow_up_set(
            &cap_session,
            &validated("cap-32", "cap note 32", now, 120_000),
        )
        .expect("the freed slot accepts cap-32");
    assert_eq!(
        id_33.as_i64(),
        33,
        "the failed cap probe did not consume a sequence id"
    );

    // Telling id 2 with command 4242 frees another slot; the tell is
    // idempotent for the same command.
    let second = *ids.get(1).expect("the second id");
    store
        .follow_up_told(second, CommandId(4242))
        .expect("tell id 2 with command 4242");
    store
        .follow_up_told(second, CommandId(4242))
        .expect("repeating the same tell is a no-op");
    let id_34 = store
        .follow_up_set(
            &cap_session,
            &validated("cap-33", "cap note 33", now, 120_000),
        )
        .expect("the told slot accepts cap-33");
    assert_eq!(id_34.as_i64(), 34);

    // Monotone-resolution and missing-id SQLSTATE matrix through raw clients.
    assert_eq!(
        told_state(&mut admin, second.as_i64(), 4243),
        Some(SqlState::UNIQUE_VIOLATION),
        "a told row cannot move to a different command"
    );
    assert_eq!(
        told_state(&mut admin, first.as_i64(), 4242),
        Some(SqlState::CHECK_VIOLATION),
        "a cancelled row cannot be told"
    );
    assert_eq!(
        cancel_state(&mut admin, second.as_i64()),
        Some(SqlState::CHECK_VIOLATION),
        "a told row cannot be cancelled"
    );
    assert_eq!(
        cancel_state(&mut admin, 9_999_999_999),
        Some(SqlState::NO_DATA_FOUND),
        "cancelling a missing id raises P0002"
    );
    assert_eq!(
        told_state(&mut admin, 9_999_999_999, 1),
        Some(SqlState::NO_DATA_FOUND),
        "telling a missing id raises P0002"
    );
    let third = *ids.get(2).expect("the third id");
    assert_eq!(
        told_state(&mut admin, third.as_i64(), 0),
        Some(SqlState::INVALID_PARAMETER_VALUE),
        "command id 0 is rejected"
    );
    assert_eq!(
        told_state(&mut admin, third.as_i64(), -1),
        Some(SqlState::INVALID_PARAMETER_VALUE),
        "a negative command id is rejected"
    );

    // The decoded resolutions match the monotone transitions and the open
    // count is back at the cap (30 untouched originals + id 33 + id 34).
    let (_, rows) = store
        .list_follow_ups(Some(&cap_session))
        .expect("list the capped session");
    let cancelled_row = rows
        .iter()
        .find(|row| row.id == first)
        .expect("the cancelled row");
    match cancelled_row.resolution {
        Resolution::Cancelled { at } => assert!(at.0 >= now, "cancel instant is the DB clock"),
        other => panic!("id 1 should be cancelled, got {other:?}"),
    }
    let told_row = rows
        .iter()
        .find(|row| row.id == second)
        .expect("the told row");
    match told_row.resolution {
        Resolution::Told { at, command_id } => {
            assert!(at.0 >= now, "tell instant is the DB clock");
            assert_eq!(command_id, CommandId(4242));
        }
        other => panic!("id 2 should be told with command 4242, got {other:?}"),
    }
    let open_count = rows
        .iter()
        .filter(|row| matches!(row.resolution, Resolution::Open {}))
        .count();
    assert_eq!(
        open_count, 32,
        "closing two rows and adding two keeps the cap full"
    );
    let new_open = |key: &str| {
        rows.iter()
            .find(|row| row.key.as_str() == key)
            .map(|row| row.resolution)
            .expect("the replacement row exists")
    };
    assert_eq!(new_open("cap-32"), Resolution::Open {});
    assert_eq!(new_open("cap-33"), Resolution::Open {});

    // The schema guard is still the one this test owns; keep `schema` used.
    assert!(schema.starts_with("spawn_test_"));
}

#[test]
#[allow(clippy::too_many_lines)]
fn sql_checks_and_function_validation_reject_illegal_shapes() {
    let (_store, schema) = store("follow_ups_checks");
    let mut admin = admin(&schema);
    let now = db_now(&mut admin);
    let due = now + 120_000;

    // Direct table CHECK probes: every illegal shape is 23514. These inserts
    // use explicit ids and never call the sequence, so no positive writer
    // call shares this schema.
    let check_probes: [(&str, String); 7] = [
        (
            "id must be positive",
            format!(
                "insert into spawn_follow_ups (id, session_id, key, due_ms, note, set_by, set_at_ms, status) \
                 values (0, '{SESSION_CHECK}', 'k-id-zero', {due}, 'note', 'human', {now}, 'open')"
            ),
        ),
        (
            "blank key",
            format!(
                "insert into spawn_follow_ups (id, session_id, key, due_ms, note, set_by, set_at_ms, status) \
                 values (1, '{SESSION_CHECK}', '', {due}, 'note', 'human', {now}, 'open')"
            ),
        ),
        (
            "blank note",
            format!(
                "insert into spawn_follow_ups (id, session_id, key, due_ms, note, set_by, set_at_ms, status) \
                 values (2, '{SESSION_CHECK}', 'k-note-empty', {due}, '', 'human', {now}, 'open')"
            ),
        ),
        (
            "unknown status",
            format!(
                "insert into spawn_follow_ups (id, session_id, key, due_ms, note, set_by, set_at_ms, status) \
                 values (3, '{SESSION_CHECK}', 'k-status', {due}, 'note', 'human', {now}, 'waiting')"
            ),
        ),
        (
            "open row carrying a close marker",
            format!(
                "insert into spawn_follow_ups (id, session_id, key, due_ms, note, set_by, set_at_ms, status, closed_at_ms) \
                 values (4, '{SESSION_CHECK}', 'k-open-marker', {due}, 'note', 'human', {now}, 'open', {now})"
            ),
        ),
        (
            "told row without a command id",
            format!(
                "insert into spawn_follow_ups (id, session_id, key, due_ms, note, set_by, set_at_ms, status, closed_at_ms, told_command_id) \
                 values (5, '{SESSION_CHECK}', 'k-told-nocmd', {due}, 'note', 'human', {now}, 'told', {now}, null)"
            ),
        ),
        (
            "cancelled row carrying a command id",
            format!(
                "insert into spawn_follow_ups (id, session_id, key, due_ms, note, set_by, set_at_ms, status, closed_at_ms, told_command_id) \
                 values (6, '{SESSION_CHECK}', 'k-cancelled-cmd', {due}, 'note', 'human', {now}, 'cancelled', {now}, 7)"
            ),
        ),
    ];
    for (label, sql) in &check_probes {
        assert_eq!(
            exec_state(&mut admin, sql),
            Some(SqlState::CHECK_VIOLATION),
            "CHECK probe failed for: {label}"
        );
    }

    // The one legal terminal shape (told with both markers and a positive
    // command) inserts, and the (session, key) unique identity rejects a
    // second row with 23505.
    assert!(
        exec_state(&mut admin, &format!(
            "insert into spawn_follow_ups (id, session_id, key, due_ms, note, set_by, set_at_ms, status, closed_at_ms, told_command_id) \
             values (10, '{SESSION_CHECK}', 'valid-told', {due}, 'note', 'human', {now}, 'told', {now}, 7)"
        ))
        .is_none(),
        "a well-formed told row must insert"
    );
    assert_eq!(
        exec_state(
            &mut admin,
            &format!(
                "insert into spawn_follow_ups (id, session_id, key, due_ms, note, set_by, set_at_ms, status) \
             values (11, '{SESSION_CHECK}', 'valid-told', {due}, 'second note', 'human', {now}, 'open')"
            )
        ),
        Some(SqlState::UNIQUE_VIOLATION),
        "the (session_id, key) unique constraint is the idempotency identity"
    );

    // Function-level shape validation mirrors the pure ADT bounds with
    // 22023 for every illegal session/key/note/time argument.
    for bad_session in ["session-bad", "session_", "other_session"] {
        assert_eq!(
            set_state(&mut admin, bad_session, "k", due, "n"),
            Some(SqlState::INVALID_PARAMETER_VALUE),
            "bad session id {bad_session:?}"
        );
    }
    let overlong_session = format!("session_{}", "a".repeat(260));
    assert_eq!(
        set_state(&mut admin, &overlong_session, "k", due, "n"),
        Some(SqlState::INVALID_PARAMETER_VALUE),
        "a 268-byte session id exceeds the 256-byte bound"
    );
    for bad_key in ["", "   ", "k\t1"] {
        assert_eq!(
            set_state(&mut admin, SESSION_CHECK, bad_key, due, "n"),
            Some(SqlState::INVALID_PARAMETER_VALUE),
            "bad key {bad_key:?}"
        );
    }
    for bad_note in ["", "line\nbreak", "tab\there"] {
        assert_eq!(
            set_state(&mut admin, SESSION_CHECK, "k-note", due, bad_note),
            Some(SqlState::INVALID_PARAMETER_VALUE),
            "bad note {bad_note:?}"
        );
    }
    assert_eq!(
        set_state(&mut admin, SESSION_CHECK, "k-too-soon", now + 1_000, "n"),
        Some(SqlState::INVALID_PARAMETER_VALUE),
        "a 1 s lead is below the 60 s minimum"
    );
    assert_eq!(
        set_state(
            &mut admin,
            SESSION_CHECK,
            "k-too-far",
            now + 8_000_000_000,
            "n"
        ),
        Some(SqlState::INVALID_PARAMETER_VALUE),
        "a lead over 90 days is rejected"
    );
    let null_due: Option<i64> = None;
    assert_eq!(
        sql_state(admin.query_one(
            "select spawn_follow_up_set($1, $2, $3, $4)",
            &[&SESSION_CHECK, &"k-null-due", &null_due, &"n"],
        )),
        Some(SqlState::INVALID_PARAMETER_VALUE),
        "a NULL due time is rejected"
    );

    // The schema guard owns the isolated schema until the test passes.
    assert!(schema.starts_with("spawn_test_"));
}

#[test]
#[allow(clippy::too_many_lines)]
fn control_log_strict_parse_and_refold_rebuilds_ledger() {
    let (store, schema) = store("follow_ups_refold");
    let mut admin = admin(&schema);
    let now = db_now(&mut admin);
    let refold_session = session(SESSION_REFOLD);

    let id_a = store
        .follow_up_set(
            &refold_session,
            &validated("refold-a", "alpha note", now, 120_000),
        )
        .expect("set refold-a");
    let id_b = store
        .follow_up_set(
            &refold_session,
            &validated("refold-b", "beta note", now, 180_000),
        )
        .expect("set refold-b");
    let id_c = store
        .follow_up_set(
            &refold_session,
            &validated("refold-c", "gamma note", now, 240_000),
        )
        .expect("set refold-c");
    store.follow_up_cancel(id_a).expect("cancel refold-a");
    store
        .follow_up_told(id_b, CommandId(7777))
        .expect("tell refold-b with command 7777");

    let (_, before) = store.list_follow_ups(None).expect("list before refold");
    let dump_before = ledger_dump(&mut admin);

    // Full-log refold deletes the table and replays the five records; the
    // typed rows and the SQL dump must rebuild byte-for-byte.
    admin
        .batch_execute("select spawn_control_refold()")
        .expect("the first refold");
    let (_, after) = store.list_follow_ups(None).expect("list after refold");
    let dump_after = ledger_dump(&mut admin);
    assert_eq!(
        before, after,
        "typed ledger rows survive refold identically"
    );
    assert_eq!(
        dump_before, dump_after,
        "the column dump survives refold identically"
    );

    // A second refold is stable (the log is the truth and replay is pure).
    admin
        .batch_execute("select spawn_control_refold()")
        .expect("the second refold");
    let (_, after_again) = store
        .list_follow_ups(None)
        .expect("list after second refold");
    assert_eq!(after, after_again);
    assert_eq!(dump_after, ledger_dump(&mut admin));

    // The five control records strict-parse through the closed ADT and carry
    // the exact order, ids, actors and command.
    let records = fetch_follow_up_records(&mut admin);
    assert_eq!(records.len(), 5, "three sets, one cancel, one tell");
    let parsed: Vec<ControlRecord> = records
        .iter()
        .map(|(seq, recorded_at, value)| {
            ControlRecord::from_value_strict(value).unwrap_or_else(|error| {
                panic!("strict parse failed at session_seq {seq} recorded_at {recorded_at}: {error}\n{value}")
            })
        })
        .collect();
    assert_eq!(parsed[0].kind().as_str(), "follow_up.set");
    let ControlRecord::FollowUpSet(set_a) = parsed.first().expect("record 1") else {
        panic!("record 1 must be follow_up.set");
    };
    assert_eq!(set_a.id, id_a);
    assert_eq!(set_a.session_id, refold_session);
    assert_eq!(set_a.key.as_str(), "refold-a");
    assert_eq!(set_a.due_ms, Timestamp(now + 120_000));
    assert_eq!(set_a.note.as_str(), "alpha note");
    assert_eq!(set_a.set_by, "human");
    assert!(
        set_a.extra.is_empty(),
        "strict records carry no extra fields"
    );

    let ControlRecord::FollowUpSet(set_b) = parsed.get(1).expect("record 2") else {
        panic!("record 2 must be follow_up.set");
    };
    assert_eq!(set_b.id, id_b);
    assert_eq!(set_b.key.as_str(), "refold-b");
    assert_eq!(set_b.due_ms, Timestamp(now + 180_000));
    assert_eq!(set_b.note.as_str(), "beta note");

    let ControlRecord::FollowUpSet(set_c) = parsed.get(2).expect("record 3") else {
        panic!("record 3 must be follow_up.set");
    };
    assert_eq!(set_c.id, id_c);
    assert_eq!(set_c.key.as_str(), "refold-c");
    assert_eq!(set_c.due_ms, Timestamp(now + 240_000));
    assert_eq!(set_c.note.as_str(), "gamma note");

    let ControlRecord::FollowUpCancelled(cancel_a) = parsed.get(3).expect("record 4") else {
        panic!("record 4 must be follow_up.cancelled");
    };
    assert_eq!(cancel_a.id, id_a);
    assert_eq!(cancel_a.by, "human");
    assert!(cancel_a.extra.is_empty());

    let ControlRecord::FollowUpTold(told_b) = parsed.get(4).expect("record 5") else {
        panic!("record 5 must be follow_up.told");
    };
    assert_eq!(told_b.id, id_b);
    assert_eq!(told_b.command_id, CommandId(7777));
    assert!(told_b.extra.is_empty());

    // Every parsed record serializes back and strict-parses again unchanged.
    for record in &parsed {
        let encoded = record.to_value().expect("the record encodes");
        let reparsed =
            ControlRecord::from_value_strict(&encoded).expect("the encoded record strict-parses");
        assert_eq!(&reparsed, record);
    }

    assert!(schema.starts_with("spawn_test_"));
}

#[test]
#[allow(clippy::too_many_lines)]
fn role_matrix_holds_on_first_and_second_schema_apply() {
    let (owner, schema) = store("follow_ups_roles");
    let mut admin = admin(&schema);
    let now = db_now(&mut admin);
    let due = now + 120_000;

    // The owner seeds one row in a worker session and one in the
    // supervisor's own session.
    let worker_session = session(SESSION_WORKER);
    let supervisor_session = session(SESSION_SUPERVISOR);
    let worker_id = owner
        .follow_up_set(
            &worker_session,
            &validated("worker-k", "worker reminder", now, 120_000),
        )
        .expect("the owner seeds the worker row");
    let supervisor_id = owner
        .follow_up_set(
            &supervisor_session,
            &validated("sup-k", "supervisor reminder", now, 120_000),
        )
        .expect("the owner seeds the supervisor row");

    // The reader's typed store sees the whole ledger through its SELECT grant.
    let reader_store = login_store(&schema, "spawn_reader");
    let (_, reader_rows) = reader_store
        .list_follow_ups(None)
        .expect("the reader lists");
    assert_eq!(reader_rows.len(), 2);

    // ---- First apply: the exact SQLSTATE matrix over real SCRAM logins. ----
    let mut supervisor = as_login(&schema, "spawn_supervisor");
    assert_eq!(
        set_state(
            &mut supervisor,
            SESSION_SUPERVISOR,
            "sup-k2",
            due,
            "supervisor own set"
        ),
        None,
        "the supervisor may set its own session"
    );
    assert_eq!(
        set_state(
            &mut supervisor,
            SESSION_WORKER,
            "worker-k2",
            due,
            "supervisor reaching a worker"
        ),
        Some(SqlState::INSUFFICIENT_PRIVILEGE),
        "the supervisor may not set a worker session"
    );
    assert_eq!(
        cancel_state(&mut supervisor, supervisor_id.as_i64()),
        None,
        "the supervisor may cancel its own session's row"
    );
    assert_eq!(
        cancel_state(&mut supervisor, worker_id.as_i64()),
        Some(SqlState::INSUFFICIENT_PRIVILEGE),
        "the supervisor may not cancel a worker row"
    );
    assert_eq!(
        told_state(&mut supervisor, supervisor_id.as_i64(), 1),
        Some(SqlState::INSUFFICIENT_PRIVILEGE),
        "the supervisor has no EXECUTE on spawn_follow_up_told"
    );
    assert_eq!(
        query_state(
            &mut supervisor,
            "select id from spawn_follow_ups order by id"
        ),
        None,
        "the supervisor may SELECT the ledger"
    );
    assert_eq!(
        insert_state(
            &mut supervisor,
            900,
            SESSION_SUPERVISOR,
            "hack-insert",
            due,
            now
        ),
        Some(SqlState::INSUFFICIENT_PRIVILEGE),
        "the supervisor has no INSERT grant"
    );

    let mut reader = as_login(&schema, "spawn_reader");
    assert_eq!(
        query_state(&mut reader, "select id from spawn_follow_ups order by id"),
        None,
        "the reader may SELECT the ledger"
    );
    assert_eq!(
        set_state(&mut reader, SESSION_SUPERVISOR, "reader-set", due, "n"),
        Some(SqlState::INSUFFICIENT_PRIVILEGE),
        "the reader has no EXECUTE on set"
    );
    assert_eq!(
        cancel_state(&mut reader, supervisor_id.as_i64()),
        Some(SqlState::INSUFFICIENT_PRIVILEGE),
        "the reader has no EXECUTE on cancel"
    );
    assert_eq!(
        told_state(&mut reader, supervisor_id.as_i64(), 1),
        Some(SqlState::INSUFFICIENT_PRIVILEGE),
        "the reader has no EXECUTE on told"
    );
    assert_eq!(
        insert_state(
            &mut reader,
            901,
            SESSION_SUPERVISOR,
            "reader-insert",
            due,
            now
        ),
        Some(SqlState::INSUFFICIENT_PRIVILEGE),
        "the reader has no INSERT grant"
    );

    for base in ["spawn_human", "spawn_node_gateway"] {
        let mut login = as_login(&schema, base);
        assert_eq!(
            query_state(&mut login, "select id from spawn_follow_ups order by id"),
            Some(SqlState::INSUFFICIENT_PRIVILEGE),
            "{base} may not SELECT the ledger"
        );
        assert_eq!(
            set_state(&mut login, SESSION_SUPERVISOR, "base-set", due, "n"),
            Some(SqlState::INSUFFICIENT_PRIVILEGE),
            "{base} may not call set"
        );
        assert_eq!(
            cancel_state(&mut login, supervisor_id.as_i64()),
            Some(SqlState::INSUFFICIENT_PRIVILEGE),
            "{base} may not call cancel"
        );
        assert_eq!(
            told_state(&mut login, supervisor_id.as_i64(), 1),
            Some(SqlState::INSUFFICIENT_PRIVILEGE),
            "{base} may not call told"
        );
        assert_eq!(
            insert_state(&mut login, 902, SESSION_SUPERVISOR, "base-insert", due, now),
            Some(SqlState::INSUFFICIENT_PRIVILEGE),
            "{base} may not INSERT"
        );
    }

    // ---- Second apply: the tail DO block revokes and re-grants every ACL,
    // so the matrix must converge to exactly the same least-privilege shape.
    let _warnings = all_migrate_warnings(&schema);

    let mut supervisor_again = as_login(&schema, "spawn_supervisor");
    assert_eq!(
        set_state(
            &mut supervisor_again,
            SESSION_SUPERVISOR,
            "sup-k3",
            due,
            "supervisor after reapply"
        ),
        None,
        "supervisor own-set still works after the second apply"
    );
    assert_eq!(
        set_state(
            &mut supervisor_again,
            SESSION_WORKER,
            "worker-k3",
            due,
            "supervisor worker reach after reapply"
        ),
        Some(SqlState::INSUFFICIENT_PRIVILEGE),
        "supervisor worker refusal survives the second apply"
    );
    assert_eq!(
        told_state(&mut supervisor_again, supervisor_id.as_i64(), 1),
        Some(SqlState::INSUFFICIENT_PRIVILEGE),
        "supervisor told stays denied after the second apply"
    );
    assert_eq!(
        query_state(
            &mut supervisor_again,
            "select id from spawn_follow_ups order by id"
        ),
        None,
        "supervisor SELECT survives the second apply"
    );

    let mut reader_again = as_login(&schema, "spawn_reader");
    assert_eq!(
        query_state(
            &mut reader_again,
            "select id from spawn_follow_ups order by id"
        ),
        None,
        "reader SELECT survives the second apply"
    );
    assert_eq!(
        set_state(
            &mut reader_again,
            SESSION_SUPERVISOR,
            "reader-set-2",
            due,
            "n"
        ),
        Some(SqlState::INSUFFICIENT_PRIVILEGE),
        "reader set stays denied after the second apply"
    );

    let mut human_again = as_login(&schema, "spawn_human");
    assert_eq!(
        query_state(
            &mut human_again,
            "select id from spawn_follow_ups order by id"
        ),
        Some(SqlState::INSUFFICIENT_PRIVILEGE),
        "human SELECT stays denied after the second apply"
    );
    assert_eq!(
        set_state(
            &mut human_again,
            SESSION_SUPERVISOR,
            "human-set-2",
            due,
            "n"
        ),
        Some(SqlState::INSUFFICIENT_PRIVILEGE),
        "human set stays denied after the second apply"
    );

    let mut gateway_again = as_login(&schema, "spawn_node_gateway");
    assert_eq!(
        query_state(
            &mut gateway_again,
            "select id from spawn_follow_ups order by id"
        ),
        Some(SqlState::INSUFFICIENT_PRIVILEGE),
        "gateway SELECT stays denied after the second apply"
    );
    assert_eq!(
        cancel_state(&mut gateway_again, supervisor_id.as_i64()),
        Some(SqlState::INSUFFICIENT_PRIVILEGE),
        "gateway cancel stays denied after the second apply"
    );

    // The owner connection used for the clock stays valid and the schema
    // guard owns cleanup.
    assert!(db_now(&mut admin) >= now);
    assert!(schema.starts_with("spawn_test_"));
}

/// Build the canonical 25-point trim set as the exact E-string literal the
/// schema must carry, constructing the backslash from a char so the test
/// source itself contains no escape sequences that an editor could encode
/// differently.
fn canonical_ws_literal() -> String {
    // The leading space after `E'` is the U+0020 member of the set; every
    // other codepoint is emitted as an explicit `\uXXXX` escape.
    let mut literal = String::from("E' ");
    for &cp in &WHITESPACE_CPS {
        if cp == 0x0020 {
            continue;
        }
        literal.push(char::from(92));
        let _ = write!(literal, "u{cp:04x}");
    }
    literal.push('\'');
    literal
}

#[test]
#[allow(clippy::too_many_lines)]
fn r2_unicode_whitespace_parity_matches_rust_and_schema_literals() {
    // Rust's own White_Space report must be exactly the pinned 25 points.
    // `Iterator::filter` hands the predicate `&char`, so the method reference
    // `char::is_whitespace` (which takes `char` by value) needs a closure.
    // The range yields codepoint-ascending order (the C0 controls precede
    // U+0020), while the pinned list follows the SQL literal's space-first
    // order; compare the two as sorted sets.
    let mut rust_whitespace: Vec<char> = (char::MIN..=char::MAX)
        .filter(|c| c.is_whitespace())
        .collect();
    rust_whitespace.sort_unstable();
    let mut pinned: Vec<char> = WHITESPACE_CPS
        .iter()
        .map(|&cp| char::from_u32(cp).expect("a valid Unicode scalar"))
        .collect();
    pinned.sort_unstable();
    assert_eq!(
        rust_whitespace, pinned,
        "char::is_whitespace is the pinned 25 as a set"
    );
    assert_eq!(rust_whitespace.len(), 25);

    // The schema text must carry every explicit escape and the canonical
    // literal at all four trim sites (two table CHECKs + key/note function
    // validation). This test file lives in `tests/`, so the schema is one
    // directory up (`../sql/schema.sql`).
    let schema_sql = include_str!("../sql/schema.sql");
    let backslash = char::from(92);
    for &cp in &WHITESPACE_CPS {
        if cp == 0x0020 {
            assert!(
                schema_sql.contains("btrim(key, E' "),
                "U+0020 is the literal leading space in the key trim set"
            );
            assert!(
                schema_sql.contains("btrim(note, E' "),
                "U+0020 is the literal leading space in the note trim set"
            );
        } else {
            let escape = format!("{backslash}u{cp:04x}");
            assert!(
                schema_sql.contains(&escape),
                "schema.sql must carry the explicit {escape} escape for U+{cp:04X}"
            );
        }
    }
    let canonical = canonical_ws_literal();
    assert_eq!(
        schema_sql.matches(canonical.as_str()).count(),
        4,
        "key/note table CHECKs and key/note function checks each carry the parity set"
    );

    let (store, schema) = store("follow_ups_r2_unicode");
    let mut admin = admin(&schema);
    let now = db_now(&mut admin);
    let due = now + 120_000;

    // The single ASCII letter `v` must survive the trim set: if the schema
    // ever wrote `\v` as a PG E-string escape, PostgreSQL would decode it as
    // the literal letter `v` and this key/note would be trimmed to blank.
    assert_eq!(
        set_state(&mut admin, SESSION_R2_UNI, "v", due, "v"),
        None,
        "the single-letter v key and note are accepted"
    );
    let v_id: i64 = admin
        .query_one(
            "select id from spawn_follow_ups where session_id = $1 and key = 'v'",
            &[&SESSION_R2_UNI],
        )
        .expect("the v row exists")
        .get(0);
    assert!(v_id > 0);

    // Every one of the 25 Rust whitespace points as a KEY is rejected by the
    // writer with 22023 (the btrim set trims it to blank).
    for &cp in &WHITESPACE_CPS {
        let key = char::from_u32(cp).expect("valid scalar").to_string();
        assert_eq!(
            set_state(
                &mut admin,
                SESSION_R2_UNI,
                &key,
                due,
                "unicode parity probe"
            ),
            Some(SqlState::INVALID_PARAMETER_VALUE),
            "whitespace key U+{cp:04X} must be rejected by the function"
        );
    }

    // Direct table CHECK probes (owner insert bypasses the function): the
    // Unicode trim set and the control-char regex both fire with 23514.
    assert_eq!(
        insert_kv_state(
            &mut admin,
            9_201,
            SESSION_R2_UNI,
            "\u{00a0}",
            "nbsp key probe",
            due,
            now
        ),
        Some(SqlState::CHECK_VIOLATION),
        "U+00A0 key violates the table blank CHECK"
    );
    assert_eq!(
        insert_kv_state(
            &mut admin,
            9_202,
            SESSION_R2_UNI,
            "ideographic-note",
            "\u{3000}",
            due,
            now
        ),
        Some(SqlState::CHECK_VIOLATION),
        "U+3000 note violates the table blank CHECK"
    );
    assert_eq!(
        insert_kv_state(
            &mut admin,
            9_203,
            SESSION_R2_UNI,
            "k\tcontrol",
            "control key probe",
            due,
            now
        ),
        Some(SqlState::CHECK_VIOLATION),
        "a tab inside the key violates the cntrl CHECK"
    );
    assert_eq!(
        insert_kv_state(
            &mut admin,
            9_204,
            SESSION_R2_UNI,
            "control-note",
            "line\nbreak",
            due,
            now
        ),
        Some(SqlState::CHECK_VIOLATION),
        "a newline inside the note violates the cntrl CHECK"
    );

    // The store is part of the fixture contract even though these probes
    // drive SQL directly; the schema guard owns cleanup.
    let (_, rows) = store
        .list_follow_ups(Some(&session(SESSION_R2_UNI)))
        .expect("list unicode session");
    assert_eq!(rows.len(), 1, "only the accepted `v` row was inserted");
    assert!(schema.starts_with("spawn_test_"));
}

#[test]
#[allow(clippy::too_many_lines)]
fn r2_supervisor_scram_unicode_probes_and_direct_note_recovery() {
    let (store, schema) = store("follow_ups_r2_resilient");
    let mut admin = admin(&schema);
    let now = db_now(&mut admin);
    let due = now + 120_000;

    // Real SCRAM login as the restricted supervisor, targeting its own
    // session. The scope check passes first; the Unicode/control validation
    // then rejects with 22023 through the function.
    let mut supervisor = as_login(&schema, "spawn_supervisor");
    assert_eq!(
        set_state(
            &mut supervisor,
            SESSION_SUPERVISOR,
            "\u{00a0}",
            due,
            "nbsp key probe"
        ),
        Some(SqlState::INVALID_PARAMETER_VALUE),
        "supervisor U+00A0 key is a 22023 function rejection"
    );
    assert_eq!(
        set_state(
            &mut supervisor,
            SESSION_SUPERVISOR,
            "r2-ideographic-note",
            due,
            "\u{3000}"
        ),
        Some(SqlState::INVALID_PARAMETER_VALUE),
        "supervisor U+3000 note is a 22023 function rejection"
    );
    assert_eq!(
        set_state(
            &mut supervisor,
            SESSION_SUPERVISOR,
            "a\tb",
            due,
            "tab key probe"
        ),
        Some(SqlState::INVALID_PARAMETER_VALUE),
        "supervisor control-char key is a 22023 function rejection"
    );
    assert_eq!(
        set_state(
            &mut supervisor,
            SESSION_SUPERVISOR,
            "r2-control-note",
            due,
            "a\tb"
        ),
        Some(SqlState::INVALID_PARAMETER_VALUE),
        "supervisor control-char note is a 22023 function rejection"
    );

    // A healthy owner row in a worker session: its plain note must decode
    // byte-for-byte and keep every scan healthy.
    let ledger_session = session(SESSION_R2_LEDGER);
    let healthy_id = store
        .follow_up_set(
            &ledger_session,
            &validated("healthy-key", "healthy plain note", now, 120_000),
        )
        .expect("the healthy owner row");

    // The supervisor calls the definer directly, bypassing the Rust
    // redactor. The 1013-byte bomb passes the SQL byte CHECK but expands
    // past the note cap under single-pass redaction; the credential note is
    // stored raw.
    let mut bomb = "--password=a ".repeat(77);
    bomb.push_str("--password=a");
    assert_eq!(bomb.len(), 1_013);
    assert_eq!(
        set_state(
            &mut supervisor,
            SESSION_SUPERVISOR,
            "r2-bomb-key",
            due,
            &bomb
        ),
        None,
        "the SQL writer accepts the 1013-byte expansion bomb"
    );
    assert_eq!(
        set_state(
            &mut supervisor,
            SESSION_SUPERVISOR,
            "r2-cred-key",
            due,
            "--password=secret_tok"
        ),
        None,
        "the supervisor writes the raw credential note"
    );

    // Both read paths must succeed for every session: pre-R2 the bomb row
    // made decode return Corrupt and broke the whole ledger scan.
    let (open_now, open) = store
        .open_follow_ups()
        .expect("open scan survives the bomb rows");
    assert!(open_now.0 >= now);
    let (_, rows) = store
        .list_follow_ups(None)
        .expect("list scan survives the bomb rows");
    assert_eq!(rows.len(), 3, "healthy + bomb + credential rows");

    let healthy = rows
        .iter()
        .find(|row| row.id == healthy_id)
        .expect("the healthy row is listed");
    assert_eq!(
        healthy.note.as_str(),
        "healthy plain note",
        "normal rows decode byte-for-byte"
    );

    let bomb_row = rows
        .iter()
        .find(|row| row.key.as_str() == "r2-bomb-key")
        .expect("the bomb row is listed");
    assert!(
        bomb_row.note.as_str().contains("[redacted]"),
        "the bomb note is redacted on read: {}",
        bomb_row.note.as_str()
    );
    assert!(
        bomb_row.note.as_str().len() <= MAX_NOTE_BYTES,
        "the bomb note is bounded to {MAX_NOTE_BYTES}: {}",
        bomb_row.note.as_str().len()
    );
    assert!(
        !bomb_row.note.as_str().contains("--password=a"),
        "no raw short credential value survives: {}",
        bomb_row.note.as_str()
    );

    let cred_row = rows
        .iter()
        .find(|row| row.key.as_str() == "r2-cred-key")
        .expect("the credential row is listed");
    assert!(
        !cred_row.note.as_str().contains("secret_tok"),
        "the raw credential is redacted on read: {}",
        cred_row.note.as_str()
    );
    assert!(cred_row.note.as_str().contains("[redacted]"));
    assert!(cred_row.note.as_str().len() <= MAX_NOTE_BYTES);

    let open_bomb = open
        .iter()
        .find(|item| item.id() == bomb_row.id)
        .expect("the bomb row is still open");
    assert!(open_bomb.note().as_str().contains("[redacted]"));
    assert!(open_bomb.note().as_str().len() <= MAX_NOTE_BYTES);

    // Refold replays the raw notes from the control log through the same
    // table CHECKs; the read recovery must hold after the rebuild.
    admin
        .batch_execute("select spawn_control_refold()")
        .expect("refold completes with the supervisor bomb rows");
    let (_, rows_after) = store.list_follow_ups(None).expect("list scan after refold");
    assert_eq!(rows_after.len(), 3, "refold rebuilds the same three rows");
    let bomb_after = rows_after
        .iter()
        .find(|row| row.key.as_str() == "r2-bomb-key")
        .expect("the bomb row survives refold");
    assert!(bomb_after.note.as_str().contains("[redacted]"));
    assert!(bomb_after.note.as_str().len() <= MAX_NOTE_BYTES);
    let cred_after = rows_after
        .iter()
        .find(|row| row.key.as_str() == "r2-cred-key")
        .expect("the credential row survives refold");
    assert!(!cred_after.note.as_str().contains("secret_tok"));
    assert!(cred_after.note.as_str().contains("[redacted]"));
    store
        .open_follow_ups()
        .expect("the open scan stays healthy after refold");

    assert!(schema.starts_with("spawn_test_"));
}

#[test]
#[allow(clippy::too_many_lines)]
fn r2_exact_sixty_second_grace_and_idempotency_precedes_window() {
    let (store, schema) = store("follow_ups_r2_window");
    let mut admin = admin(&schema);
    let now = db_now(&mut admin);
    let window_session = session(SESSION_R2_WINDOW);

    // An exact When::In(60_000) validated against the DB clock resolves to
    // now+60_000; the store call lands a few milliseconds later and the SQL
    // 5 s transit grace (lower bound 55_000) accepts the slightly short lead.
    let exact_request = Request {
        when: When::In(60_000),
        note: "exact sixty second lead".to_owned(),
        key: "exact-60s".to_owned(),
    }
    .validate(Timestamp(now), 0)
    .expect("When::In(60_000) validates at the 60 s boundary");
    let exact_id = store
        .follow_up_set(&window_session, &exact_request)
        .expect("the exact 60 s lead survives validation-to-commit transit");
    assert!(exact_id.as_i64() > 0);

    // A SQL set at now+55_600 is inside the 55_000 lower grace bound. After
    // sleeping 800 ms the same due is roughly 54_800 ms ahead — below the
    // window — but the idempotency lookup runs first and returns the id.
    let near_due = now + 55_600;
    assert_eq!(
        set_state(
            &mut admin,
            SESSION_R2_WINDOW,
            "near-window",
            near_due,
            "near edge"
        ),
        None,
        "the first near-window set is inside the 55 s grace"
    );
    let near_id: i64 = admin
        .query_one(
            "select id from spawn_follow_ups where session_id = $1 and key = 'near-window'",
            &[&SESSION_R2_WINDOW],
        )
        .expect("the near-window row id")
        .get(0);
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(
        set_state(
            &mut admin,
            SESSION_R2_WINDOW,
            "near-window",
            near_due,
            "near edge"
        ),
        None,
        "the aged identical repeat returns the existing id before the window check"
    );
    let near_id_repeat: i64 = admin
        .query_one(
            "select id from spawn_follow_ups where session_id = $1 and key = 'near-window'",
            &[&SESSION_R2_WINDOW],
        )
        .expect("the near-window row id after the repeat")
        .get(0);
    assert_eq!(near_id, near_id_repeat, "the repeat keeps the same id");
    let near_count: i64 = admin
        .query_one(
            "select count(*) from spawn_follow_ups where session_id = $1 and key = 'near-window'",
            &[&SESSION_R2_WINDOW],
        )
        .expect("the near-window row count")
        .get(0);
    assert_eq!(
        near_count, 1,
        "the idempotent repeat inserts no duplicate row"
    );

    assert!(schema.starts_with("spawn_test_"));
}

#[test]
#[allow(clippy::too_many_lines)]
fn r2_cancelled_key_refused_told_repeat_returns_id_and_overflow_rejected() {
    let (store, schema) = store("follow_ups_r2_repeat");
    let mut admin = admin(&schema);
    let now = db_now(&mut admin);
    let repeat_session = session(SESSION_R2_REPEAT);

    // Set -> cancel -> identical typed re-set is a 23505 refusal and the
    // session has zero open rows afterwards.
    let cancel_req = validated("cancel-repeat", "cancel repeat note", now, 120_000);
    let cancel_id = store
        .follow_up_set(&repeat_session, &cancel_req)
        .expect("set the cancel-repeat row");
    store
        .follow_up_cancel(cancel_id)
        .expect("cancel the cancel-repeat row");
    let cancel_repeat_error = store
        .follow_up_set(&repeat_session, &cancel_req)
        .expect_err("a cancelled key blocks an identical re-set");
    match cancel_repeat_error {
        StoreError::Backend(message) => {
            assert!(
                message.contains("23505"),
                "the cancelled repeat must surface 23505, got: {message}"
            );
            assert!(
                message.contains("already cancelled"),
                "the cancelled-specific message must name the cancellation, got: {message}"
            );
        }
        other => panic!("expected a Backend(23505) refusal, got {other:?}"),
    }
    let open_count: i64 = admin
        .query_one(
            "select count(*) from spawn_follow_ups \
             where session_id = $1 and status = 'open'",
            &[&SESSION_R2_REPEAT],
        )
        .expect("the open count")
        .get(0);
    assert_eq!(
        open_count, 0,
        "no replacement open row exists after the refusal"
    );

    // The raw SQL path reports the same cancelled-specific 23505.
    assert_eq!(
        set_state(
            &mut admin,
            SESSION_R2_REPEAT,
            "cancel-repeat",
            now + 120_000,
            "cancel repeat note"
        ),
        Some(SqlState::UNIQUE_VIOLATION),
        "a direct SQL repeat of a cancelled key is 23505"
    );

    // Set -> told -> identical re-set returns the existing id: `told` is in
    // the idempotent match arm when due and note are exact.
    let told_req = validated("told-repeat", "told repeat note", now, 120_000);
    let told_id = store
        .follow_up_set(&repeat_session, &told_req)
        .expect("set the told-repeat row");
    store
        .follow_up_told(told_id, CommandId(9_090))
        .expect("mark the told-repeat row told with command 9090");
    let told_repeat_id = store
        .follow_up_set(&repeat_session, &told_req)
        .expect("an identical repeat after told returns the existing id");
    assert_eq!(told_repeat_id, told_id);

    // A u64 command above i64::MAX cannot bind the bigint column; the store
    // rejects it as Rejected before touching SQL.
    let overflow_error = store
        .follow_up_told(told_id, CommandId(u64::MAX))
        .expect_err("a u64::MAX command id is rejected");
    assert!(
        matches!(overflow_error, StoreError::Rejected(_)),
        "expected StoreError::Rejected, got {overflow_error:?}"
    );

    // The overflow call never wrote: the row still carries command 9090.
    let (_, rows) = store
        .list_follow_ups(Some(&repeat_session))
        .expect("list the repeat session");
    let told_row = rows
        .iter()
        .find(|row| row.id == told_id)
        .expect("the told-repeat row is listed");
    match told_row.resolution {
        Resolution::Told { command_id, .. } => assert_eq!(command_id, CommandId(9_090)),
        other => panic!("expected the told resolution with command 9090, got {other:?}"),
    }

    assert!(schema.starts_with("spawn_test_"));
}
