//! PostgreSQL read-face contract for a legacy key that strict Rust input
//! can no longer produce. Distilled from qa458-r4; JSONB tags and note-bomb
//! recovery already have permanent coverage in `tests/follow_ups.rs` and
//! `src/follow_ups.rs`.

mod common;

use postgres::error::SqlState;
use serde_json::json;
use spawn_core::follow_up::{KeyError, Refusal, Request};
use spawn_core::id::SessionId;
use spawn_core::time::Timestamp;

const NOW: i64 = 1_700_000_000_000;
const SESSION: &str = "session_follow_up_pg_contract";

#[test]
fn open_scan_preserves_u0080_key_without_poisoning_sibling_or_write_validation() {
    let (store, schema) = common::store("follow_up_pg_contract_poison");
    let mut admin = common::admin(&schema);

    let poison = format!(
        "insert into spawn_follow_ups \
         (id, session_id, key, due_ms, note, set_by, set_at_ms, status) \
         values (9801, '{SESSION}', convert_from(decode('6bc2806331','hex'),'UTF8'), \
                 {NOW}, 'poison note', 'contract', {NOW}, 'open')"
    );
    match admin.batch_execute(&poison) {
        Ok(()) => {}
        Err(error) if error.code() == Some(&SqlState::CHECK_VIOLATION) => {
            let constraints: Vec<String> = admin
                .query(
                    "select quote_ident(conname) from pg_constraint \
                      where conrelid = 'spawn_follow_ups'::regclass \
                        and contype = 'c' \
                        and pg_get_constraintdef(oid) like '%[[:cntrl:]]%'",
                    &[],
                )
                .expect("find control CHECKs")
                .iter()
                .map(|row| row.get(0))
                .collect();
            assert!(
                !constraints.is_empty(),
                "CHECK rejected U+0080 but no control CHECK found"
            );
            for name in constraints {
                admin
                    .batch_execute(&format!(
                        "alter table spawn_follow_ups drop constraint {name}"
                    ))
                    .expect("drop disposable-schema control CHECK");
            }
            admin
                .batch_execute(&poison)
                .expect("stage poison after dropping CHECKs");
        }
        Err(error) => panic!("unexpected poison insert failure: {error}"),
    }
    admin
        .batch_execute(&format!(
            "insert into spawn_follow_ups \
             (id, session_id, key, due_ms, note, set_by, set_at_ms, status) \
             values (9802, '{SESSION}', 'healthy-key', {}, 'healthy sibling', \
                     'contract', {NOW}, 'open')",
            NOW + 1
        ))
        .expect("insert healthy sibling");

    let (_, rows) = store
        .open_follow_ups()
        .expect("one bad key must not abort the scan");
    assert_eq!(rows.len(), 2);
    let poison = rows
        .iter()
        .find(|row| row.id().as_i64() == 9801)
        .expect("poison row");
    let sibling = rows
        .iter()
        .find(|row| row.id().as_i64() == 9802)
        .expect("sibling row");
    assert_eq!(poison.key().as_bytes(), &[0x6b, 0xc2, 0x80, 0x63, 0x31]);
    assert_eq!(poison.key(), "k\u{80}c1");
    assert_eq!(sibling.key(), "healthy-key");
    assert_eq!(sibling.note().as_str(), "healthy sibling");

    let candidate: Request = serde_json::from_value(json!({
        "when": {"at": NOW}, "note": "poison note", "key": "k\u{80}c1",
    }))
    .expect("wire request");
    let session = SessionId::new(SESSION).expect("session");
    let refusal = candidate
        .validate_with_open_replay(Timestamp(NOW), 0, &session, &rows)
        .expect_err("strict write validation still rejects the control key");
    assert!(
        matches!(refusal, Refusal::Key(KeyError::ControlChar)),
        "{refusal:?}"
    );
}
