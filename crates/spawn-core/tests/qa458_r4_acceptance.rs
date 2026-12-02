//! Independent Seed QA R4 for PR #458 (issues #435 / #440 / #442).
//!
//! Pure domain contracts, no database and no environment:
//!
//! * **#435** — the shared stored-note recovery (`decode_stored_note`) and the
//!   strict control-record bridge (`FollowUpSetRecord`'s `note` field) recover
//!   the traced 1013-byte `--password=a ` expansion bomb byte-identically on
//!   both faces, while blank / control-char / genuinely-overlong raw notes
//!   fail closed on both faces and the exactly-1024-byte boundary is stable.
//! * **#440** — `Request::validate_with_open_replay` rescues an exact
//!   four-field identity `(session_id, key, due, redacted_note)` only from the
//!   `TooManyOpen` / `Time(TooSoon)` refusals, pins the 60 s inclusive
//!   boundary on the fresh-validation path and the identity-only replay path
//!   at the exact aged boundary (`now - 60_000`) and one millisecond inside
//!   the future window (`now + 59_999`), survives a 32-row snapshot with the
//!   match buried among the cap rows, and stays fail-closed on every
//!   one-field mismatch, malformed component and closed wire shape — including
//!   the explicit scalar `when` matrix (`"str"` / `123` / `null` / `{}` /
//!   missing / array) and `deny_unknown_fields`.
//! * **R5 redact hygiene** — the global redactor at the PR HEAD (restored to
//!   the merge-base blob, zero `redact.rs` diff in the PR) still produces the
//!   exact mandated header pair and leaves the `model-sk-learn-feature-import.json`
//!   filename untouched (the `-` before `sk-` is a word byte, so the prefix
//!   boundary does not fire). No CLI-local glue is asserted here; that lives
//!   in the black-box collector suite.

use serde_json::{Value, json};
use spawn_core::control::FollowUpSetRecord;
use spawn_core::follow_up::{
    FollowUpId, FollowUpNote, KeyError, MIN_DELAY_MS, NoteError, OpenFollowUp, Refusal, Request,
    TimeError, decode_stored_note,
};
use spawn_core::id::SessionId;
use spawn_core::redact::redact;
use spawn_core::time::Timestamp;

/// Fixed evaluation clock (epoch ms); every scenario derives its instants from
/// it so the boundary arithmetic is exact.
const NOW_MS: i64 = 1_700_000_000_000;
/// The traced table-CHECK-valid bomb: 77 copies of `--password=a ` plus one
/// final `--password=a` = 1013 raw bytes. Redaction expands every short
/// password value to `[redacted]`, pushing the masked form past the 1024 cap.
fn expansion_bomb() -> String {
    let mut bomb = "--password=a ".repeat(77);
    bomb.push_str("--password=a");
    assert_eq!(bomb.len(), 1_013, "the bomb fixture must stay 1013 bytes");
    bomb
}

fn session(label: &str) -> SessionId {
    SessionId::new(format!("session_qa458_r4_{label}")).expect("a valid qa458_r4 session label")
}

fn open_row(id: i64, sess: &SessionId, key: &str, due_ms: i64, note: &str) -> OpenFollowUp {
    OpenFollowUp::new(
        FollowUpId::new(id).expect("positive id"),
        sess.clone(),
        key.to_owned(),
        Timestamp(due_ms),
        FollowUpNote::new(note).expect("fixture note valid"),
    )
}

fn request_json(when: &Value, note: &str, key: &str) -> Request {
    serde_json::from_value(json!({ "when": when, "note": note, "key": key }))
        .expect("the request wire shape deserializes")
}

fn set_record_json(note: &Value) -> Value {
    json!({
        "id": 9101,
        "session_id": "session_qa458_r4_record_face",
        "key": "qa458_r4_record_key",
        "due_ms": NOW_MS,
        "note": note,
        "set_by": "qa458_r4_seed",
    })
}

// ---------------------------------------------------------------------------
// #435 shared stored-note recovery — area (1)
// ---------------------------------------------------------------------------

#[test]
fn qa458_r4_435_expansion_bomb_1013_recovers_identically_on_both_faces() {
    let bomb = expansion_bomb();

    // The shared decoder recovers a bounded, redacted note.
    let decoded = decode_stored_note(&bomb)
        .expect("the 1013-byte expansion bomb is recoverable, not Corrupt");
    assert!(
        decoded.as_str().len() <= 1_024,
        "recovered note bounded to 1024 bytes: {}",
        decoded.as_str().len()
    );
    assert!(
        decoded.as_str().contains("[redacted]"),
        "the expansion bomb is masked on recovery: {}",
        decoded.as_str()
    );
    assert!(
        !decoded.as_str().contains("--password=a"),
        "no raw short credential shape survives recovery: {}",
        decoded.as_str()
    );
    // The recovered form is itself a strict, redaction-fixed-point note.
    let restable = FollowUpNote::new(decoded.as_str())
        .expect("the recovered note passes the strict constructor again");
    assert_eq!(restable.as_str(), decoded.as_str());
    // And the recovered text is a fixed point of the global redactor.
    assert_eq!(redact(decoded.as_str()), decoded.as_str());

    // The control-record face runs the SAME recovery via its serde bridge.
    let record: FollowUpSetRecord =
        serde_json::from_value(set_record_json(&json!(bomb))).expect("the bomb set record decodes");
    assert_eq!(
        record.note.as_str(),
        decoded.as_str(),
        "FollowUpSetRecord recovery must be byte-identical to decode_stored_note"
    );
    assert_eq!(record.id.as_i64(), 9101);
    assert_eq!(record.session_id.as_str(), "session_qa458_r4_record_face");
    assert_eq!(record.key.as_str(), "qa458_r4_record_key");
    assert_eq!(record.due_ms.0, NOW_MS);
    assert_eq!(record.set_by, "qa458_r4_seed");

    // A normal stored note takes the fast path byte-for-byte on both faces.
    let plain = "plain one-line follow-up note without secrets";
    let plain_decoded = decode_stored_note(plain).expect("plain note decodes");
    assert_eq!(plain_decoded.as_str(), plain);
    let plain_record: FollowUpSetRecord =
        serde_json::from_value(set_record_json(&json!(plain))).expect("plain record decodes");
    assert_eq!(plain_record.note.as_str(), plain);
}

#[test]
fn qa458_r4_435_blank_control_and_1025_fail_both_faces_1024_boundary_holds() {
    let bad_notes: Vec<(&'static str, String)> = vec![
        ("empty", String::new()),
        ("blank whitespace", "   ".to_owned()),
        ("tab control", "a\tb".to_owned()),
        ("newline control", "a\nb".to_owned()),
        ("unicode control U+0080", "k\u{80}c1".to_owned()),
        ("genuinely overlong raw 1025", "x".repeat(1_025)),
    ];
    for (label, raw) in &bad_notes {
        assert!(
            decode_stored_note(raw).is_err(),
            "decode_stored_note must reject {label}"
        );
        let parsed: Result<FollowUpSetRecord, _> =
            serde_json::from_value(set_record_json(&json!(raw)));
        assert!(
            parsed.is_err(),
            "FollowUpSetRecord serde bridge must reject {label}"
        );
    }

    // Boundary: exactly 1024 plain ASCII bytes are table-valid and stable on
    // both faces (the raw cap is inclusive).
    let at_cap = "y".repeat(1_024);
    assert_eq!(at_cap.len(), 1_024);
    let recovered = decode_stored_note(&at_cap).expect("exactly 1024 bytes recovers");
    assert_eq!(recovered.as_str().len(), 1_024);
    let record: FollowUpSetRecord =
        serde_json::from_value(set_record_json(&json!(at_cap))).expect("1024-byte record decodes");
    assert_eq!(record.note.as_str(), at_cap);

    // 1024 bytes of a redaction-STABLE secret-free shape stays a fixed point.
    let stable = format!("note-{}", "z".repeat(1_019));
    assert_eq!(stable.len(), 1_024);
    assert_eq!(
        FollowUpNote::new(stable.clone())
            .expect("stable 1024 note valid")
            .as_str(),
        stable
    );
}

// ---------------------------------------------------------------------------
// #440 exact replay rescue — area (2), boundary pins
// ---------------------------------------------------------------------------

#[test]
fn qa458_r4_440_exact_aged_boundary_minus_60s_rescues_at_count_0_and_cap_32() {
    let now = Timestamp(NOW_MS);
    let sess = session("aged_exact_60");
    let key = "qa458_r4_aged_boundary_key";
    let note = "qa458 r4 exact 60-second aged replay note";
    // Exactly on the aged boundary: the At instant is precisely 60 s before
    // the replay clock. The fresh lead is -60000 < MIN_DELAY_MS, so the
    // ordinary validator refuses TooSoon; the identity replay must still
    // rescue the exact row (the bypass is identity-based, not a window relax).
    let due_boundary = NOW_MS - MIN_DELAY_MS;
    assert_eq!(due_boundary, NOW_MS - 60_000);
    let row = open_row(9201, &sess, key, due_boundary, note);
    let request = request_json(&json!({ "at": due_boundary }), note, key);

    assert_eq!(
        request.validate(now, 0),
        Err(Refusal::Time(TimeError::TooSoon)),
        "At exactly 60 s in the past fails the fresh lead window"
    );

    let rescued = request
        .validate_with_open_replay(now, 0, &sess, std::slice::from_ref(&row))
        .expect("the exact -60s boundary identity is rescued below cap");
    assert_eq!(rescued.due_at(), Timestamp(due_boundary));
    assert_eq!(rescued.key().as_str(), key);
    assert_eq!(rescued.note().as_str(), note);

    // At the cap the cap refusal is the entry arm and the same row rescues.
    let rescued_cap = request
        .validate_with_open_replay(now, 32, &sess, std::slice::from_ref(&row))
        .expect("the exact -60s boundary identity is rescued at cap=32");
    assert_eq!(rescued_cap.due_at(), Timestamp(due_boundary));
}

#[test]
fn qa458_r4_440_one_ms_inside_future_window_59999_rescues_with_matching_row() {
    let now = Timestamp(NOW_MS);
    let sess = session("sub_window_59999");
    let key = "qa458_r4_subwindow_key";
    let note = "qa458 r4 one-millisecond-short lead replay note";
    // 59_999 ms of future lead is one millisecond inside the inclusive 60 s
    // minimum: fresh validation refuses TooSoon, but a verbatim retry of a
    // stored row with that exact due is rescued by identity.
    let due_short = NOW_MS + 59_999;
    let row = open_row(9202, &sess, key, due_short, note);
    let request = request_json(&json!({ "at": due_short }), note, key);

    assert_eq!(
        request.validate(now, 0),
        Err(Refusal::Time(TimeError::TooSoon)),
        "At(now+59999) is just under the inclusive minimum"
    );
    let rescued = request
        .validate_with_open_replay(now, 0, &sess, std::slice::from_ref(&row))
        .expect("the exact now+59999 identity is rescued");
    assert_eq!(rescued.due_at(), Timestamp(due_short));

    // The inclusive boundary itself validates directly with no row needed.
    let due_inclusive = NOW_MS + MIN_DELAY_MS;
    let boundary_req = request_json(&json!({ "at": due_inclusive }), note, key);
    let valid = boundary_req
        .validate(now, 0)
        .expect("At(now+60000) is the inclusive minimum lead and validates");
    assert_eq!(valid.due_at(), Timestamp(due_inclusive));
}

#[test]
fn qa458_r4_440_in_60000_is_inclusive_direct_and_59999_is_too_soon() {
    let now = Timestamp(NOW_MS);
    let note = "qa458 r4 in-boundary note";
    let key = "qa458_r4_in_boundary_key";

    let in_boundary = request_json(&json!({ "in": 60_000 }), note, key);
    let validated = in_boundary
        .validate(now, 0)
        .expect("In(60000) is the inclusive minimum lead");
    assert_eq!(validated.due_at(), Timestamp(NOW_MS + 60_000));

    let in_short = request_json(&json!({ "in": 59_999 }), note, key);
    assert_eq!(
        in_short.validate(now, 0),
        Err(Refusal::Time(TimeError::TooSoon))
    );

    // The far boundary is inclusive too: exactly 90 days is accepted.
    let in_max = request_json(&json!({ "in": 7_776_000_000i64 }), note, key);
    assert!(in_max.validate(now, 0).is_ok());
    let in_over = request_json(&json!({ "in": 7_776_000_001i64 }), note, key);
    assert_eq!(
        in_over.validate(now, 0),
        Err(Refusal::Time(TimeError::TooFar))
    );
}

#[test]
fn qa458_r4_440_valid_future_at_is_rescued_at_cap_32() {
    let now = Timestamp(NOW_MS);
    let sess = session("cap32_future");
    let key = "qa458_r4_cap_future_key";
    let note = "qa458 r4 cap-bound future replay note";
    let due_future = NOW_MS + 120_000;
    let row = open_row(9203, &sess, key, due_future, note);
    let request = request_json(&json!({ "at": due_future }), note, key);

    let fresh = request
        .validate(now, 0)
        .expect("valid At request validates");
    assert_eq!(fresh.due_at(), Timestamp(due_future));
    assert_eq!(request.validate(now, 32), Err(Refusal::TooManyOpen));

    let rescued = request
        .validate_with_open_replay(now, 32, &sess, std::slice::from_ref(&row))
        .expect("the exact cap-bound future identity is rescued");
    assert_eq!(rescued.key().as_str(), key);
    assert_eq!(rescued.due_at(), Timestamp(due_future));
    assert_eq!(rescued.note().as_str(), note);

    // count 31 is below the cap and the request validates outright.
    assert!(request.validate(now, 31).is_ok());
}

#[test]
fn qa458_r4_440_match_among_32_open_rows_at_cap_is_found_by_identity() {
    let now = Timestamp(NOW_MS);
    let sess = session("cap32_mixed_snapshot");
    let key = "qa458_r4_cap_mix_match_key";
    let note = "qa458 r4 matching row buried in a full cap snapshot";
    let due_old = NOW_MS - 90_000;

    // A full 32-row open snapshot for the session; the exact match sits at
    // index 17 with a distinct id and distinct neighbours.
    let mut snapshot: Vec<OpenFollowUp> = (0..32)
        .map(|i| {
            let id = 9300 + i;
            if i == 17 {
                open_row(id, &sess, key, due_old, note)
            } else {
                open_row(
                    id,
                    &sess,
                    &format!("qa458_r4_neighbour_key_{i}"),
                    NOW_MS + 60_000 + i * 1_000,
                    &format!("qa458 r4 neighbour note {i}"),
                )
            }
        })
        .collect();
    assert_eq!(snapshot.len(), 32);
    // Sanity: the matching row is the only one carrying the identity.
    assert_eq!(snapshot[17].key(), key);
    assert_eq!(snapshot[17].due_at(), Timestamp(due_old));

    let request = request_json(&json!({ "at": due_old }), note, key);
    assert_eq!(request.validate(now, 32), Err(Refusal::TooManyOpen));
    let rescued = request
        .validate_with_open_replay(now, 32, &sess, &snapshot)
        .expect("the exact identity is found anywhere in the 32-row snapshot");
    assert_eq!(rescued.due_at(), Timestamp(due_old));

    // Remove the match (simulate it having been told/cancelled): no rescue.
    snapshot.remove(17);
    assert_eq!(snapshot.len(), 31);
    assert_eq!(
        request.validate_with_open_replay(now, 32, &sess, &snapshot),
        Err(Refusal::TooManyOpen),
        "a terminal/absent match must not be rescued from the open snapshot"
    );
}

#[test]
fn qa458_r4_440_every_one_field_mismatch_stays_fail_closed() {
    let now = Timestamp(NOW_MS);
    let sess = session("mismatch");
    let other_sess = session("other_owner");
    let key = "qa458_r4_mismatch_key";
    let note = "qa458 r4 mismatch replay note";
    let stored_due = NOW_MS - 120_000;
    let row = open_row(9204, &sess, key, stored_due, note);
    let snapshot = [row];

    // Baseline exact match rescues.
    let exact = request_json(&json!({ "at": stored_due }), note, key);
    assert!(
        exact
            .validate_with_open_replay(now, 0, &sess, &snapshot)
            .is_ok()
    );

    // Different due instant: one millisecond off is enough; the original
    // Time refusal is returned (not a fuzzy nearest-row match).
    let different_due = request_json(&json!({ "at": stored_due + 1 }), note, key);
    assert_eq!(
        different_due.validate_with_open_replay(now, 0, &sess, &snapshot),
        Err(Refusal::Time(TimeError::TooSoon))
    );
    // One millisecond EARLIER is likewise a mismatch.
    let different_due_earlier = request_json(&json!({ "at": stored_due - 1 }), note, key);
    assert!(matches!(
        different_due_earlier.validate_with_open_replay(now, 0, &sess, &snapshot),
        Err(Refusal::Time(TimeError::TooSoon))
    ));

    // Different key.
    let different_key = request_json(&json!({ "at": stored_due }), note, "qa458_r4_other_key");
    assert!(matches!(
        different_key.validate_with_open_replay(now, 0, &sess, &snapshot),
        Err(Refusal::Time(TimeError::TooSoon))
    ));

    // Different note.
    let different_note = request_json(
        &json!({ "at": stored_due }),
        "qa458 r4 a different note",
        key,
    );
    assert!(matches!(
        different_note.validate_with_open_replay(now, 0, &sess, &snapshot),
        Err(Refusal::Time(TimeError::TooSoon))
    ));

    // Different owning session (ownership is supplied by facts, never wire).
    assert!(matches!(
        exact.validate_with_open_replay(now, 0, &other_sess, &snapshot),
        Err(Refusal::Time(TimeError::TooSoon))
    ));

    // Empty snapshot: no row can rescue.
    assert!(matches!(
        exact.validate_with_open_replay(now, 0, &sess, &[]),
        Err(Refusal::Time(TimeError::TooSoon))
    ));
}

#[test]
fn qa458_r4_440_malformed_components_propagate_or_keep_cap_refusal() {
    let now = Timestamp(NOW_MS);
    let sess = session("malformed");
    let stored_due = NOW_MS - 120_000;
    let row = open_row(
        9205,
        &sess,
        "qa458_r4_mal_key",
        stored_due,
        "qa458 r4 malformed note",
    );
    let snapshot = [row];

    // U+0080 (C1 control) in the key: Key(ControlChar) is outside the rescue
    // entry set and propagates even though the aged At also fails time.
    let control_key = request_json(
        &json!({ "at": stored_due }),
        "qa458 r4 malformed note",
        "k\u{80}c1",
    );
    let err = control_key
        .validate_with_open_replay(now, 0, &sess, &snapshot)
        .expect_err("U+0080 control key must be refused");
    assert!(
        matches!(err, Refusal::Key(KeyError::ControlChar)),
        "expected Key(ControlChar), got {err:?}"
    );

    // Blank key propagates as Key(Empty).
    let blank_key = request_json(
        &json!({ "at": stored_due }),
        "qa458 r4 malformed note",
        "   ",
    );
    assert!(matches!(
        blank_key.validate_with_open_replay(now, 0, &sess, &snapshot),
        Err(Refusal::Key(KeyError::Empty))
    ));

    // Overlong key (>240 bytes) is a Key refusal too.
    let long_key = "k".repeat(241);
    let long_key_req = request_json(
        &json!({ "at": stored_due }),
        "qa458 r4 malformed note",
        &long_key,
    );
    assert!(matches!(
        long_key_req.validate_with_open_replay(now, 0, &sess, &snapshot),
        Err(Refusal::Key(_))
    ));

    // Control character in the note propagates as Note(ControlChar).
    let control_note = request_json(&json!({ "at": stored_due }), "a\tb", "qa458_r4_mal_key");
    assert!(matches!(
        control_note.validate_with_open_replay(now, 0, &sess, &snapshot),
        Err(Refusal::Note(NoteError::ControlChar))
    ));

    // A multiline note propagates as Note(Multiline).
    let multiline_note = request_json(
        &json!({ "at": stored_due }),
        "line one\nline two",
        "qa458_r4_mal_key",
    );
    assert!(matches!(
        multiline_note.validate_with_open_replay(now, 0, &sess, &snapshot),
        Err(Refusal::Note(NoteError::Multiline))
    ));

    // At the cap the cap check fires first in validate(); replay only runs
    // the identity match with rebuilt newtypes, so a blank key cannot build
    // an identity and the original TooManyOpen refusal stands.
    let blank_at_cap = request_json(
        &json!({ "at": NOW_MS + 120_000 }),
        "qa458 r4 malformed note",
        "   ",
    );
    assert_eq!(
        blank_at_cap.validate_with_open_replay(now, 32, &sess, &snapshot),
        Err(Refusal::TooManyOpen)
    );
}

#[test]
fn qa458_r4_440_in_shape_clock_skew_at_cap_stays_too_many_open() {
    let now = Timestamp(NOW_MS);
    let sess = session("in_skew");
    let key = "qa458_r4_in_skew_key";
    let note = "qa458 r4 in-shape skew note";
    let in_request = request_json(&json!({ "in": 60_000 }), note, key);

    // Production replay reality: the stored row's due was projected from an
    // earlier pass clock (5 s earlier), so the fresh candidate projection
    // differs by 5000 ms and no exact identity exists. At the cap the
    // original TooManyOpen refusal must stand rather than a fuzzy rescue.
    let earlier_pass_due = NOW_MS - 5_000 + 60_000;
    let skew_row = open_row(9206, &sess, key, earlier_pass_due, note);
    let err = in_request
        .validate_with_open_replay(now, 32, &sess, std::slice::from_ref(&skew_row))
        .expect_err("clock-skewed In candidate must not be rescued at the cap");
    assert_eq!(err, Refusal::TooManyOpen);

    // Below the cap the fresh `In(60000)` request validates on its own clock
    // and resolves to NOW+60000: the success arm never consults the snapshot
    // (the replay bypass is strictly a refusal-rescue path). The stored row's
    // earlier-pass projection is NOW+55000 — a different instant — so the
    // same-key collision is left to the store's idempotency SELECT, not to a
    // fuzzy core match.
    let fresh = in_request
        .validate(now, 0)
        .expect("In(60000) is valid below the cap");
    assert_eq!(fresh.due_at(), Timestamp(NOW_MS + 60_000));
    assert_ne!(fresh.due_at(), skew_row.due_at());
    assert_eq!(skew_row.due_at(), Timestamp(NOW_MS - 5_000 + 60_000));
}

// ---------------------------------------------------------------------------
// Wire contract — area (2): closed tagged shapes + explicit scalar matrix
// ---------------------------------------------------------------------------

#[test]
fn qa458_r4_440_wire_shapes_are_closed_externally_tagged_and_round_trip() {
    // Both tags, neither tag, an unknown tag, a wrong value type and an
    // unknown Request field all fail deserialization.
    let bad_shapes = [
        r#"{"when":{"in":60000,"at":1700000120000},"note":"n","key":"k"}"#,
        r#"{"when":{},"note":"n","key":"k"}"#,
        r#"{"when":{"later":60000},"note":"n","key":"k"}"#,
        r#"{"when":{"at":"not-a-ms"},"note":"n","key":"k"}"#,
        r#"{"when":{"in":"60000"},"note":"n","key":"k"}"#,
        // deny_unknown_fields at the Request level: a claimed session_id is
        // exactly what the collector must reject (ownership comes from facts).
        r#"{"when":{"in":60000},"note":"n","key":"k","session_id":"session_evil"}"#,
        // Unknown nested field inside the tag content.
        r#"{"when":{"in":60000,"extra":1},"note":"n","key":"k"}"#,
    ];
    for raw in bad_shapes {
        assert!(
            serde_json::from_str::<Request>(raw).is_err(),
            "closed wire shape must reject: {raw}"
        );
    }

    // Explicit scalar / missing `when` matrix: the enum only accepts the
    // externally-tagged object shapes.
    let scalar_when_values = [
        json!("str"),
        json!(123),
        json!(null),
        json!({}),
        json!([]),
        json!(true),
        json!(1.5),
    ];
    for when_value in scalar_when_values {
        let raw = json!({ "when": when_value, "note": "n", "key": "k" }).to_string();
        assert!(
            serde_json::from_str::<Request>(&raw).is_err(),
            "scalar/empty `when` matrix value must fail: {raw}"
        );
    }
    let missing_when = r#"{"note":"n","key":"k"}"#;
    assert!(serde_json::from_str::<Request>(missing_when).is_err());

    // The two canonical shapes round-trip through serde with the exact
    // externally-tagged JSON representation.
    let in_req: Request =
        serde_json::from_str(r#"{"when":{"in":120000},"note":"one","key":"k1"}"#).expect("in");
    assert_eq!(
        serde_json::to_value(&in_req).expect("serialize"),
        json!({"when":{"in":120_000},"note":"one","key":"k1"})
    );
    let at_req: Request =
        serde_json::from_str(r#"{"when":{"at":1700000120000},"note":"two","key":"k2"}"#)
            .expect("at");
    assert_eq!(
        serde_json::to_value(&at_req).expect("serialize"),
        json!({"when":{"at": NOW_MS + 120_000},"note":"two","key":"k2"})
    );
}

#[test]
fn qa458_r4_440_request_debug_never_echoes_raw_note_secret() {
    // The manual Debug impl routes the note through the global redactor.
    let req = request_json(
        &json!({ "in": 60_000 }),
        "X-sk-service-account-token: opaquevalue",
        "qa458_r4_debug_key",
    );
    let debug = format!("{req:?}");
    assert!(
        !debug.contains("opaquevalue"),
        "Request Debug must not leak the raw header value: {debug}"
    );
    assert!(
        debug.contains("[redacted]"),
        "Request Debug must render the redacted note: {debug}"
    );
    // The key and when are not secret by contract and remain visible.
    assert!(debug.contains("qa458_r4_debug_key"));
    assert!(debug.contains("In(60000)"));
}

// ---------------------------------------------------------------------------
// R5 global redact pair — area (4)
// ---------------------------------------------------------------------------

#[test]
fn qa458_r4_redact_exact_r5_header_pair_and_learn_filename_boundary() {
    // The exact global pair mandated by the R4 brief: a credential-header
    // suffix name keeps its casing and separator, the value is masked.
    let header_line = "X-sk-service-account-token: opaquevalue";
    let masked = redact(header_line);
    assert_eq!(
        masked, "X-sk-service-account-token: [redacted]",
        "the R5 global header rule must produce the exact mandated pair"
    );
    // Fixed point: re-redacting the masked line is a no-op.
    assert_eq!(redact(&masked), masked);
    assert!(!masked.contains("opaquevalue"));

    // The feature-import filename must pass through UNCHANGED: the `sk-`
    // prefix scanner requires a non-word boundary before `sk-`, and the
    // preceding `-` is a word byte (`word_byte` treats '-' as a word byte).
    let filename = "model-sk-learn-feature-import.json";
    assert_eq!(redact(filename), filename);
    assert_eq!(redact(&redact(filename)), filename);

    // The same token shape at a true boundary IS masked by the prefix rule,
    // proving the filename unchanged is a boundary effect, not a disabled
    // scanner.
    let bare = "token sk-learn-feature-import-0123456789abcdef";
    let bare_masked = redact(bare);
    assert!(
        bare_masked.contains("[redacted]"),
        "a real boundary `sk-` token must still be masked: {bare_masked}"
    );
    assert!(
        !bare_masked.contains("sk-learn-feature-import-0123456789abcdef"),
        "the long sk- body must not survive: {bare_masked}"
    );

    // The header rule is case-insensitive on the name and preserves the
    // scheme word for Authorization while masking only the credential.
    let auth = "Authorization: Bearer abcdef0123456789abcdef0123456789";
    let auth_masked = redact(auth);
    assert!(
        auth_masked.contains("Authorization:"),
        "header name preserved: {auth_masked}"
    );
    assert!(
        !auth_masked.contains("abcdef0123456789abcdef0123456789"),
        "bearer credential masked: {auth_masked}"
    );
}
