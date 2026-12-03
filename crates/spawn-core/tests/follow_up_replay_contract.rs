//! Replay and stored-note boundary contracts distilled from qa458-r4.

use serde_json::{Value, json};
use spawn_core::control::FollowUpSetRecord;
use spawn_core::follow_up::{
    FollowUpId, FollowUpNote, OpenFollowUp, Refusal, Request, TimeError, decode_stored_note,
};
use spawn_core::id::SessionId;
use spawn_core::time::Timestamp;

const NOW: i64 = 1_700_000_000_000;
const SESSION: &str = "session_follow_up_core_contract";

fn row(key: &str, due: i64, note: &str) -> OpenFollowUp {
    OpenFollowUp::new(
        FollowUpId::new(1).expect("id"),
        SessionId::new(SESSION).expect("session"),
        key.to_owned(),
        Timestamp(due),
        FollowUpNote::new(note).expect("note"),
    )
}

fn request(key: &str, due: i64, note: &str) -> Request {
    Request {
        when: spawn_core::follow_up::When::At(Timestamp(due)),
        note: note.to_owned(),
        key: key.to_owned(),
    }
}

fn record_json(note: &Value) -> Value {
    json!({
        "id": 9101,
        "session_id": SESSION,
        "key": "record-key",
        "due_ms": NOW,
        "note": note,
        "set_by": "contract",
    })
}

#[test]
fn replay_identity_covers_exact_aged_and_one_ms_short_boundaries() {
    let session = SessionId::new(SESSION).expect("session");
    for (due, count) in [
        (NOW - 60_000, 0),
        (NOW - 60_000, 32),
        (NOW + 59_999, 0),
        (NOW + 59_999, 32),
    ] {
        let key = format!("boundary-{due}-{count}");
        let note = "exact boundary replay note";
        let row = row(&key, due, note);
        let request = request(&key, due, note);
        assert_eq!(
            request.validate(Timestamp(NOW), 0),
            Err(Refusal::Time(TimeError::TooSoon))
        );
        let rescued = request
            .validate_with_open_replay(Timestamp(NOW), count, &session, &[row])
            .expect("exact identity rescues both boundary instants below and at cap");
        assert_eq!(rescued.due_at(), Timestamp(due));
        assert_eq!(rescued.key().as_str(), key);
        assert_eq!(rescued.note().as_str(), note);
    }

    // The 60 s future lead remains inclusive on the ordinary direct path.
    let inclusive = request("inclusive", NOW + 60_000, "inclusive note");
    assert!(inclusive.validate(Timestamp(NOW), 0).is_ok());
}

#[test]
fn set_record_recovery_matches_shared_decoder_and_enforces_boundaries() {
    let mut bomb = "--password=a ".repeat(77);
    bomb.push_str("--password=a");
    assert_eq!(bomb.len(), 1_013);

    for raw in [bomb, "plain stored note".to_owned(), "y".repeat(1_024)] {
        let decoded = decode_stored_note(&raw).expect("recoverable stored note");
        let record: FollowUpSetRecord =
            serde_json::from_value(record_json(&json!(raw))).expect("record uses same bridge");
        assert_eq!(record.note.as_str(), decoded.as_str());
    }

    for raw in [
        String::new(),
        "   ".to_owned(),
        "a\tb".to_owned(),
        "a\nb".to_owned(),
        "k\u{80}c1".to_owned(),
        "x".repeat(1_025),
    ] {
        assert!(decode_stored_note(&raw).is_err());
        assert!(serde_json::from_value::<FollowUpSetRecord>(record_json(&json!(raw))).is_err());
    }
}
