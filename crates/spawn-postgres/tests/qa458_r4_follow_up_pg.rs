//! Independent Seed QA R4 for PR #458 (issues #435 / #440 / #442) —
//! PostgreSQL read-face and JSONB contract probes.
//!
//! Every non-ignored test runs in its own migrated disposable schema on the
//! ephemeral QA458-R4 PG16 cluster selected by `SPAWN_TEST_DATABASE_URL`
//! (the gate points it at the C.UTF-8 cluster on :56741). The ignored
//! locale probe is run explicitly against the strict `C`/`C` cluster on
//! :56742.
//!
//! Coverage:
//!
//! 1. **#440 JSONB tags scalar matrix** — `PostgresStore::delivered_dispatch_commands`
//!    tolerates `spawn_commands.action -> 'tags'` being a JSON string, number,
//!    null, object or missing (the `CASE jsonb_typeof(...) WHEN 'array' ...
//!    ELSE '[]'` coercion); array rows aggregate with `min(id)` and session
//!    filtering; an empty tag slice short-circuits.
//! 2. **#435 1013-byte expansion bomb on the table face** — a raw bomb
//!    inserted directly (passes the table `octet_length(note) <= 1024`
//!    CHECK but expands past the cap under redaction) is recovered by
//!    `open_follow_ups()` into exactly `decode_stored_note`'s output, with a
//!    healthy sibling returned alongside.
//! 3. **Area (6) U+0080 read-face on the real C.UTF-8 cluster (non-ignored)**
//!    — PG16.16's `[[:cntrl:]]` class matches `k`+U+0080+`c1` even under
//!    C.UTF-8 (direct regex assertion `true`), so the migrated key CHECK
//!    rejects the poison insert; the test stages the row inside its
//!    disposable schema by dropping the schema's control CHECK(s), then
//!    proves `open_follow_ups()` returns the opaque key verbatim (bytes and
//!    all) with the sibling, while core strict validation rejects the same
//!    candidate with `Key(ControlChar)`.
//! 4. **Same probe on the strict `C`/`C` cluster** (`#[ignore]`, run
//!    explicitly) — pins `datctype = 'C'`, `encoding = UTF8` and the same
//!    read/core split. The locale nuance for the verdict: on PG 16.16 the
//!    POSIX `[[:cntrl:]]` character class classifies U+0080 as a control in
//!    BOTH `C` and `C.UTF-8` databases, so CHECK-drop staging is required on
//!    both clusters rather than only the classic C-locale case.

mod common;

use postgres::Client;
use postgres::error::SqlState;
use serde_json::json;
use spawn_core::follow_up::{KeyError, Refusal, Request, decode_stored_note};
use spawn_core::id::SessionId;
use spawn_core::time::Timestamp;

/// Fixed evaluation instant for the U+0080 replay probes.
const U0080_NOW_MS: i64 = 1_700_000_000_000;

/// Session and tag text for the JSONB scalar/array matrix test.
const TAGS_SESSION: &str = "session_qa458_r4_tags";
const TAGS_TAG: &str = "session_qa458_r4_tags FOLLOWUP_777";

/// The traced 1013-byte redaction-expansion bomb (77 `--password=a ` plus
/// one final `--password=a`).
fn expansion_bomb() -> String {
    let mut bomb = "--password=a ".repeat(77);
    bomb.push_str("--password=a");
    assert_eq!(bomb.len(), 1_013, "the bomb fixture must stay 1013 bytes");
    bomb
}

/// `convert_from(decode('6bc2806331','hex'),'UTF8')` is `k` + U+0080
/// (C2 80) + `c1`. Return whether the migrated control class matches it.
fn u0080_matches_cntrl_regex(admin: &mut Client) -> bool {
    admin
        .query_one(
            "select convert_from(decode('6bc2806331','hex'),'UTF8') ~ '[[:cntrl:]]' as matches",
            &[],
        )
        .expect("the [[:cntrl:]] contrast query runs")
        .get::<_, bool>(0)
}

/// Assert the cluster locale/encoding and stage the U+0080 poison row plus
/// a healthy sibling inside the test's disposable schema.
///
/// The migrated `spawn_follow_ups` table carries two `[[:cntrl:]]` CHECKs
/// (key and note). On PG16.16 both C and C.UTF-8 classify U+0080 as a
/// control, so the poison insert hits CHECK_VIOLATION; we drop EVERY control
/// CHECK on the disposable table (test-DDL only — the schema guard drops the
/// whole schema at test end) and retry. Any other failure is fatal.
fn stage_u0080_rows(admin: &mut Client, poison_id: i64, sibling_id: i64, session: &str) {
    let poison_insert = format!(
        "insert into spawn_follow_ups \
         (id, session_id, key, due_ms, note, set_by, set_at_ms, status) \
         values ({poison_id}, '{session}', \
                 convert_from(decode('6bc2806331','hex'),'UTF8'), \
                 {U0080_NOW_MS}, 'qa458 r4 U+0080 poison note', \
                 'qa458_r4_seed', {U0080_NOW_MS}, 'open')"
    );
    match admin.batch_execute(&poison_insert) {
        Ok(()) => {
            // The CHECK admitted the control (a locale/classification where it
            // does not); nothing to drop.
        }
        Err(error) if error.code() == Some(&SqlState::CHECK_VIOLATION) => {
            // Locate every control-character CHECK on the disposable table and
            // drop it using the SQL-quoted identifier.
            let quoted_names: Vec<String> = admin
                .query(
                    "select quote_ident(conname) from pg_constraint \
                      where conrelid = 'spawn_follow_ups'::regclass \
                        and contype = 'c' \
                        and pg_get_constraintdef(oid) like '%[[:cntrl:]]%'",
                    &[],
                )
                .expect("locate the control CHECK constraints")
                .iter()
                .map(|row| row.get::<_, String>(0))
                .collect();
            assert!(
                !quoted_names.is_empty(),
                "CHECK_VIOLATION on the U+0080 insert but no [[:cntrl:]] CHECK found"
            );
            for quoted in &quoted_names {
                admin
                    .batch_execute(&format!(
                        "alter table spawn_follow_ups drop constraint {quoted}"
                    ))
                    .unwrap_or_else(|e| panic!("drop control CHECK {quoted}: {e}"));
            }
            admin
                .batch_execute(&poison_insert)
                .expect("the U+0080 poison row stages after dropping the control CHECKs");
        }
        Err(error) => panic!("unexpected failure staging the U+0080 row: {error}"),
    }

    let sibling_due = U0080_NOW_MS + 1;
    admin
        .batch_execute(&format!(
            "insert into spawn_follow_ups \
             (id, session_id, key, due_ms, note, set_by, set_at_ms, status) \
             values ({sibling_id}, '{session}', 'qa458_r4_valid_sibling_key', \
                     {sibling_due}, 'a healthy sibling row', \
                     'qa458_r4_seed', {sibling_due}, 'open')"
        ))
        .expect("the valid sibling row inserts");
}

/// Shared read-face + core-rejection assertions for a staged U+0080 pair.
fn assert_u0080_read_face_and_core_rejection(
    store: &spawn_postgres::PostgresStore,
    poison_id: i64,
    sibling_id: i64,
    session: &str,
) {
    let (_now, rows) = store
        .open_follow_ups()
        .expect("one U+0080 key must not abort the entire open-ledger scan");
    assert_eq!(
        rows.len(),
        2,
        "poison + valid sibling both returned: {rows:?}"
    );

    let poison = rows
        .iter()
        .find(|row| row.id().as_i64() == poison_id)
        .expect("the U+0080 poison row is decoded");
    let sibling = rows
        .iter()
        .find(|row| row.id().as_i64() == sibling_id)
        .expect("the valid sibling row is decoded");

    // The read face preserves the opaque key verbatim, bytes and all.
    assert_eq!(poison.key(), "k\u{80}c1");
    assert_eq!(poison.key().as_bytes(), &[0x6b, 0xc2, 0x80, 0x63, 0x31]);
    assert!(
        poison.key().chars().any(char::is_control),
        "the staged key really contains a Unicode control"
    );
    assert_eq!(poison.session_id().as_str(), session);
    assert_eq!(sibling.key(), "qa458_r4_valid_sibling_key");
    assert_eq!(sibling.note().as_str(), "a healthy sibling row");

    // The strict write/validation face still rejects the same candidate:
    // Key(ControlChar) is outside the replay-rescue set and propagates.
    let candidate: Request = serde_json::from_value(json!({
        "when": { "at": U0080_NOW_MS },
        "note": "qa458 r4 U+0080 poison note",
        "key": "k\u{80}c1",
    }))
    .expect("the candidate wire shape deserializes");
    let sess = SessionId::new(session).expect("valid session id");
    let refusal = candidate
        .validate_with_open_replay(Timestamp(U0080_NOW_MS), 0, &sess, &rows)
        .expect_err("a U+0080 key must be refused by strict validation");
    assert!(
        matches!(refusal, Refusal::Key(KeyError::ControlChar)),
        "expected Key(ControlChar), got {refusal:?}"
    );
}

// ---------------------------------------------------------------------------
// Area (2): JSONB tags scalar matrix
// ---------------------------------------------------------------------------

#[test]
fn qa458_r4_pg_jsonb_scalar_tag_shapes_coerce_and_array_aggregates() {
    let (store, schema) = common::store("qa458_r4_tags");
    let mut admin = common::admin(&schema);

    // One session carries every non-array tags shape the SRF must survive,
    // plus two array rows filing the same tag (min id must win) and one
    // array row for another session (session filter must apply).
    admin
        .batch_execute(
            r#"
            insert into spawn_commands
                (id, principal, idempotency_key, agent_id, session_id, action,
                 state, succeeded, created_at_ms)
            values
                (6201, 'spawn-dispatch', 'qa458r4-tags-scalar-str', 'agent_qa458_r4',
                 'session_qa458_r4_tags',
                 '{"type":"input","tags":"session_qa458_r4_tags SCALAR_TAG"}'::jsonb,
                 'finished', true, 1700000000001),
                (6202, 'spawn-dispatch', 'qa458r4-tags-scalar-num', 'agent_qa458_r4',
                 'session_qa458_r4_tags',
                 '{"type":"input","tags":123}'::jsonb,
                 'finished', true, 1700000000002),
                (6203, 'spawn-dispatch', 'qa458r4-tags-scalar-null', 'agent_qa458_r4',
                 'session_qa458_r4_tags',
                 '{"type":"input","tags":null}'::jsonb,
                 'finished', true, 1700000000003),
                (6204, 'spawn-dispatch', 'qa458r4-tags-scalar-obj', 'agent_qa458_r4',
                 'session_qa458_r4_tags',
                 '{"type":"input","tags":{"k":"v"}}'::jsonb,
                 'finished', true, 1700000000004),
                (6205, 'spawn-dispatch', 'qa458r4-tags-missing', 'agent_qa458_r4',
                 'session_qa458_r4_tags',
                 '{"type":"input"}'::jsonb,
                 'finished', true, 1700000000005),
                (6206, 'spawn-dispatch', 'qa458r4-tags-array-wanted', 'agent_qa458_r4',
                 'session_qa458_r4_tags',
                 '{"type":"input","tags":["session_qa458_r4_tags FOLLOWUP_777","session_qa458_r4_tags OTHER"]}'::jsonb,
                 'finished', true, 1700000000006),
                (6207, 'spawn-dispatch', 'qa458r4-tags-array-wanted-later', 'agent_qa458_r4',
                 'session_qa458_r4_tags',
                 '{"type":"input","tags":["session_qa458_r4_tags FOLLOWUP_777"]}'::jsonb,
                 'finished', true, 1700000000007),
                (6208, 'spawn-dispatch', 'qa458r4-tags-other-session', 'agent_qa458_r4',
                 'session_qa458_r4_other',
                 '{"type":"input","tags":["session_qa458_r4_tags FOLLOWUP_777"]}'::jsonb,
                 'finished', true, 1700000000008)
            "#,
        )
        .expect("seed the R4 scalar/array tags matrix");

    // The query scans every seeded row for the session; the four scalar
    // shapes and the missing tag must not raise and must not contribute.
    let map = store
        .delivered_dispatch_commands(
            TAGS_SESSION,
            &[TAGS_TAG.to_owned(), "qa458_r4_absent_tag".to_owned()],
        )
        .expect("non-array JSONB tags are coerced, not fatal");
    assert_eq!(map.len(), 1, "only the array tag aggregates: {map:?}");
    assert_eq!(
        map.get(TAGS_TAG).map(|command| command.0),
        Some(6206),
        "the earliest command id filing the tag wins (6206 < 6207)"
    );

    // Querying the exact string that sits in a scalar `tags` value extracts
    // nothing: the scalar is wrapped as an empty array.
    let scalar_only = store
        .delivered_dispatch_commands(
            TAGS_SESSION,
            &["session_qa458_r4_tags SCALAR_TAG".to_owned()],
        )
        .expect("a JSON string tags value is tolerated");
    assert!(
        scalar_only.is_empty(),
        "scalar tags never match: {scalar_only:?}"
    );

    // An empty tag slice is a pure short-circuit (no SQL round trip).
    assert!(
        store
            .delivered_dispatch_commands(TAGS_SESSION, &[])
            .expect("empty tags short-circuit")
            .is_empty()
    );

    // The same tag text filed under another session's command row is only
    // visible when that session is queried.
    let other = store
        .delivered_dispatch_commands("session_qa458_r4_other", &[TAGS_TAG.to_owned()])
        .expect("other-session query");
    assert_eq!(other.get(TAGS_TAG).map(|command| command.0), Some(6208));

    drop(schema);
}

// ---------------------------------------------------------------------------
// Area (1): 1013-byte bomb through the PG read face
// ---------------------------------------------------------------------------

#[test]
fn qa458_r4_pg_1013b_expansion_bomb_recovers_through_open_rows() {
    let (store, schema) = common::store("qa458_r4_bomb");
    let mut admin = common::admin(&schema);

    let bomb = expansion_bomb();
    let id_bomb: i64 = 9_501;
    let id_plain: i64 = 9_502;
    let session = "session_qa458_r4_bomb_face";
    let due: i64 = 1_700_000_000_000;

    // Direct owner insert of the RAW bomb: the table CHECK sees 1013 bytes
    // (within 1..=1024) and no control characters, so it is accepted exactly
    // like a restricted-login write that bypasses the Rust redactor.
    admin
        .execute(
            "insert into spawn_follow_ups \
             (id, session_id, key, due_ms, note, set_by, set_at_ms, status) \
             values ($1, $2, $3, $4, $5, $6, $7, 'open')",
            &[
                &id_bomb,
                &session,
                &"qa458_r4_bomb_key",
                &due,
                &bomb,
                &"qa458_r4_seed",
                &due,
            ],
        )
        .expect("the raw 1013-byte bomb passes the table CHECK");
    admin
        .execute(
            "insert into spawn_follow_ups \
             (id, session_id, key, due_ms, note, set_by, set_at_ms, status) \
             values ($1, $2, $3, $4, $5, $6, $7, 'open')",
            &[
                &id_plain,
                &session,
                &"qa458_r4_plain_key",
                &due,
                &"plain sibling note",
                &"qa458_r4_seed",
                &due,
            ],
        )
        .expect("the healthy sibling row inserts");

    // The column still holds the unredacted bomb: recovery happens at read.
    let raw_len: i64 = admin
        .query_one(
            "select octet_length(note)::bigint from spawn_follow_ups where id = $1",
            &[&id_bomb],
        )
        .expect("bomb length query")
        .get(0);
    assert_eq!(raw_len, 1_013);
    let raw_note: String = admin
        .query_one(
            "select note from spawn_follow_ups where id = $1",
            &[&id_bomb],
        )
        .expect("bomb note query")
        .get(0);
    assert_eq!(raw_note, bomb);

    // One open scan must decode BOTH rows; pre-#435 the bomb turned the whole
    // scan into a hard failure for every session.
    let (_now, rows) = store
        .open_follow_ups()
        .expect("open scan survives the redaction-expansion bomb");
    assert_eq!(rows.len(), 2, "bomb + healthy sibling are both returned");

    let bomb_row = rows
        .iter()
        .find(|row| row.id().as_i64() == id_bomb)
        .expect("the bomb row is present");
    let plain_row = rows
        .iter()
        .find(|row| row.id().as_i64() == id_plain)
        .expect("the plain row is present");

    // The table-read face must run the SAME shared recovery as the core
    // decoder (and the control-record bridge tested in the core binary).
    let expected = decode_stored_note(&bomb).expect("the core decoder recovers the bomb");
    assert_eq!(
        bomb_row.note().as_str(),
        expected.as_str(),
        "open_follow_ups note must be byte-identical to decode_stored_note"
    );
    assert!(
        bomb_row.note().as_str().len() <= 1_024,
        "recovered note is bounded to 1024 bytes: {}",
        bomb_row.note().as_str().len()
    );
    assert!(
        bomb_row.note().as_str().contains("[redacted]"),
        "the bomb is masked on read: {}",
        bomb_row.note().as_str()
    );
    assert!(
        !bomb_row.note().as_str().contains("--password=a"),
        "no raw short credential shape survives: {}",
        bomb_row.note().as_str()
    );
    assert_eq!(bomb_row.key(), "qa458_r4_bomb_key");
    assert_eq!(plain_row.note().as_str(), "plain sibling note");
    assert_eq!(plain_row.session_id().as_str(), session);

    drop(schema);
}

// ---------------------------------------------------------------------------
// Area (6): U+0080 read-face on the default C.UTF-8 cluster (non-ignored)
// ---------------------------------------------------------------------------

#[test]
fn qa458_r4_pg_u0080_poison_read_face_and_core_rejection_on_main_cluster() {
    let (store, schema) = common::store("qa458_r4_u0080_main");
    let mut admin = common::admin(&schema);

    // Fail loudly if the default gate env pointed at the strict-C cluster or
    // any other database: this non-ignored probe is the C.UTF-8 gate path.
    let locale_row = admin
        .query_one(
            "select datcollate, datctype, pg_encoding_to_char(encoding) \
               from pg_database where datname = current_database()",
            &[],
        )
        .expect("locale probe");
    let datcollate: String = locale_row.get(0);
    let datctype: String = locale_row.get(1);
    let encoding: String = locale_row.get(2);
    assert_eq!(encoding, "UTF8");
    assert_eq!(
        datctype, "C.UTF-8",
        "the non-ignored U+0080 probe must run on the QA458-R4 main C.UTF-8 cluster"
    );
    assert_eq!(datcollate, "C.UTF-8");

    // The key locale nuance: PG16.16's [[:cntrl:]] class matches U+0080 even
    // under C.UTF-8 (measured `t` in logs/pg-locales.log).
    assert!(
        u0080_matches_cntrl_regex(&mut admin),
        "U+0080 must match [[:cntrl:]] on PG16.16 C.UTF-8"
    );

    stage_u0080_rows(&mut admin, 9_511, 9_512, "session_qa458_r4_u0080_main");
    assert_u0080_read_face_and_core_rejection(&store, 9_511, 9_512, "session_qa458_r4_u0080_main");

    drop(schema);
}

// ---------------------------------------------------------------------------
// Area (6): same probe on the dedicated strict C/C cluster (ignored)
// ---------------------------------------------------------------------------

/// Run explicitly against the C-locale cluster:
///
/// ```sh
/// source /data01/t3-evidence/qa458-r4-seed-qa/env.sh
/// SPAWN_TEST_DATABASE_URL="$QA458_R4_C_URL" \
///   CARGO_TARGET_DIR=/data01/tmp/target-qa-458 \
///   cargo test -p spawn-postgres --test qa458_r4_follow_up_pg \
///     qa458_r4_pg_u0080_c_locale -- --ignored --test-threads=1
/// ```
#[test]
#[ignore = "requires the dedicated strict-C/C UTF8 PG16 cluster (QA458_R4_C_URL on :56742); run with SPAWN_TEST_DATABASE_URL overridden to it and -- --ignored --test-threads=1"]
fn qa458_r4_pg_u0080_c_locale_poison_read_face_and_core_rejection() {
    let (store, schema) = common::store("qa458_r4_c_u0080");
    let mut admin = common::admin(&schema);

    // This invocation MUST target the strict C/C cluster.
    let locale_row = admin
        .query_one(
            "select datcollate, datctype, pg_encoding_to_char(encoding) \
               from pg_database where datname = current_database()",
            &[],
        )
        .expect("locale probe");
    let datcollate: String = locale_row.get(0);
    let datctype: String = locale_row.get(1);
    let encoding: String = locale_row.get(2);
    assert_eq!(datctype, "C", "this probe must run against the C/C cluster");
    assert_eq!(datcollate, "C");
    assert_eq!(encoding, "UTF8");

    // Same classification nuance on the classic C locale: U+0080 is a cntrl.
    assert!(
        u0080_matches_cntrl_regex(&mut admin),
        "U+0080 must match [[:cntrl:]] on PG16.16 C/C"
    );

    stage_u0080_rows(&mut admin, 9_601, 9_602, "session_qa458_r4_c_poison");
    assert_u0080_read_face_and_core_rejection(&store, 9_601, 9_602, "session_qa458_r4_c_poison");

    drop(schema);
}
