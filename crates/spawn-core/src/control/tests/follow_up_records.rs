#![cfg(test)]

//! The follow-up ledger control records (`follow_up.set`,
//! `follow_up.cancelled`, `follow_up.told`, issue #417 / epic #426).
//!
//! These tests pin the control-log face of the canonical follow-up ADT:
//! - the three kinds complete the 74-variant registry at its tail and stay
//!   bijectively aligned with [`ControlRecord::ALL_KINDS`];
//! - strict parsing and serialization round-trip the exact SQL wire shapes;
//! - the compatible parser still accepts legacy string-encoded ids;
//! - strict mode refuses unknown flattened fields as `UnexpectedFields`;
//! - every domain bound is inherited from the validated newtypes (positive
//!   `FollowUpId`, non-blank bounded `FollowUpKey`/`FollowUpNote`, the
//!   `session_<body>` `SessionId` shape, numeric `CommandId`);
//! - blank actor strings are strict invariants;
//! - the pure task-episode replay folds none of the three.

use serde_json::{Value, json};

use super::{ControlRecord, ControlRecordError, ControlRecordKind};
use crate::control::replay_task_episodes;
use crate::redact::REDACTED;

const SET_WIRE: &str = r#"{"type":"follow_up.set","id":701,"session_id":"session_follow_1","key":"reminder:abc","due_ms":1700000000000,"note":"remind owner","set_by":"human"}"#;
const CANCEL_WIRE: &str = r#"{"type":"follow_up.cancelled","id":701,"by":"human"}"#;
const TOLD_WIRE: &str = r#"{"type":"follow_up.told","id":701,"command_id":42}"#;

fn parse_wire(wire: &str) -> Value {
    serde_json::from_str(wire).expect("wire is valid JSON")
}

fn strict(wire: &str) -> ControlRecord {
    ControlRecord::from_value_strict(&parse_wire(wire)).expect("strict parse")
}

#[test]
fn three_follow_up_kinds_complete_the_74_kind_registry_at_the_tail() {
    assert_eq!(ControlRecordKind::ALL.len(), 74);
    assert_eq!(ControlRecord::ALL_KINDS.len(), 74);

    assert_eq!(
        ControlRecord::ALL_KINDS[71..],
        ["follow_up.set", "follow_up.cancelled", "follow_up.told"]
    );
    assert_eq!(
        ControlRecordKind::ALL[71..],
        [
            ControlRecordKind::FollowUpSet,
            ControlRecordKind::FollowUpCancelled,
            ControlRecordKind::FollowUpTold,
        ]
    );
    assert_eq!(ControlRecordKind::FollowUpSet.as_str(), "follow_up.set");
    assert_eq!(
        ControlRecordKind::FollowUpCancelled.as_str(),
        "follow_up.cancelled"
    );
    assert_eq!(ControlRecordKind::FollowUpTold.as_str(), "follow_up.told");

    // The enum list and the wire-name list are a bijective alignment, and
    // every wire name parses back to its kind.
    for (kind, wire) in ControlRecordKind::ALL
        .iter()
        .zip(ControlRecord::ALL_KINDS.iter())
    {
        assert_eq!(kind.as_str(), *wire);
        assert_eq!(ControlRecordKind::parse(wire), Some(*kind));
    }

    let set = strict(SET_WIRE);
    assert_eq!(set.kind(), ControlRecordKind::FollowUpSet);
    assert_eq!(set.kind_str(), "follow_up.set");
    let cancelled = strict(CANCEL_WIRE);
    assert_eq!(cancelled.kind(), ControlRecordKind::FollowUpCancelled);
    assert_eq!(cancelled.kind_str(), "follow_up.cancelled");
    let told = strict(TOLD_WIRE);
    assert_eq!(told.kind(), ControlRecordKind::FollowUpTold);
    assert_eq!(told.kind_str(), "follow_up.told");
}

#[test]
fn follow_up_records_strict_round_trip_with_exact_wire_shapes() {
    let set_value = parse_wire(SET_WIRE);
    let set = ControlRecord::from_value_strict(&set_value).expect("set strict parse");
    match &set {
        ControlRecord::FollowUpSet(r) => {
            assert_eq!(r.id.as_i64(), 701);
            assert_eq!(r.session_id.as_str(), "session_follow_1");
            assert_eq!(r.key.as_str(), "reminder:abc");
            assert_eq!(r.due_ms.0, 1_700_000_000_000);
            assert_eq!(r.note.as_str(), "remind owner");
            assert_eq!(r.set_by, "human");
            assert!(r.extra.is_empty());
        }
        other => panic!("expected FollowUpSet, got {other:?}"),
    }
    let set_wire = set.to_value().expect("set serializes");
    assert_eq!(set_wire, set_value);
    assert_eq!(
        ControlRecord::from_value(&set_wire).expect("set reparse"),
        set
    );

    let cancel_value = parse_wire(CANCEL_WIRE);
    let cancelled = ControlRecord::from_value_strict(&cancel_value).expect("cancel strict parse");
    match &cancelled {
        ControlRecord::FollowUpCancelled(r) => {
            assert_eq!(r.id.as_i64(), 701);
            assert_eq!(r.by, "human");
            assert!(r.extra.is_empty());
        }
        other => panic!("expected FollowUpCancelled, got {other:?}"),
    }
    let cancel_wire = cancelled.to_value().expect("cancel serializes");
    assert_eq!(cancel_wire, cancel_value);
    assert_eq!(
        ControlRecord::from_value(&cancel_wire).expect("cancel reparse"),
        cancelled
    );

    let told_value = parse_wire(TOLD_WIRE);
    let told = ControlRecord::from_value_strict(&told_value).expect("told strict parse");
    match &told {
        ControlRecord::FollowUpTold(r) => {
            assert_eq!(r.id.as_i64(), 701);
            assert_eq!(r.command_id.0, 42);
            assert!(r.extra.is_empty());
        }
        other => panic!("expected FollowUpTold, got {other:?}"),
    }
    let told_wire = told.to_value().expect("told serializes");
    assert_eq!(told_wire, told_value);
    assert_eq!(
        ControlRecord::from_value(&told_wire).expect("told reparse"),
        told
    );
}

#[test]
fn compat_parser_accepts_string_encoded_ids_but_strict_wire_stays_numeric() {
    // `normalize_legacy_json` lists `id` and `command_id`, so the compatible
    // reader (used for older control logs) coerces numeric strings.
    let legacy = json!({"type": "follow_up.told", "id": "701", "command_id": "42"});
    let compat = ControlRecord::from_value_compat(&legacy).expect("compat parse");
    let super::CompatControlRecord::Known(rec) = compat else {
        panic!("expected Known record, got {compat:?}");
    };
    match *rec {
        ControlRecord::FollowUpTold(r) => {
            assert_eq!(r.id.as_i64(), 701);
            assert_eq!(r.command_id.0, 42);
        }
        other => panic!("expected FollowUpTold, got {other:?}"),
    }

    // The strict/typed wire contract requires JSON numbers; a string id is a
    // deserialization error there (the newtype `try_from` only accepts i64).
    assert!(matches!(
        ControlRecord::from_value(&legacy),
        Err(ControlRecordError::Deserialize { .. })
    ));
    assert!(ControlRecord::from_value_strict(&legacy).is_err());

    let legacy_set = json!({"type": "follow_up.set", "id": "701",
        "session_id": "session_follow_1", "key": "reminder:abc",
        "due_ms": 1_700_000_000_000_i64, "note": "remind owner", "set_by": "human"});
    let compat_set = ControlRecord::from_value_compat(&legacy_set).expect("compat set parse");
    let super::CompatControlRecord::Known(set_rec) = compat_set else {
        panic!("expected Known set record");
    };
    match *set_rec {
        ControlRecord::FollowUpSet(r) => {
            assert_eq!(r.id.as_i64(), 701);
            assert_eq!(r.due_ms.0, 1_700_000_000_000);
        }
        other => panic!("expected FollowUpSet, got {other:?}"),
    }
}

#[test]
fn extra_fields_are_rejected_by_strict_validation_for_all_three_kinds() {
    let cases = [
        json!({"type": "follow_up.set", "id": 1, "session_id": "session_1",
               "key": "k", "due_ms": 1, "note": "n", "set_by": "human", "bogus": 1}),
        json!({"type": "follow_up.cancelled", "id": 1, "by": "human", "bogus": 1}),
        json!({"type": "follow_up.told", "id": 1, "command_id": 1, "bogus": 1}),
    ];
    for value in &cases {
        let err = ControlRecord::from_value_strict(value).expect_err("unknown field refused");
        match err {
            ControlRecordError::UnexpectedFields { kind, fields } => {
                assert!(kind.starts_with("follow_up."), "unexpected kind {kind}");
                assert!(
                    fields.contains(&"bogus".to_string()),
                    "fields {fields:?} must name `bogus`"
                );
            }
            other => panic!("expected UnexpectedFields, got {other:?}"),
        }
    }
}

#[test]
fn inherited_newtype_bounds_reject_bad_ids_keys_notes_sessions_and_commands() {
    // `FollowUpId` is strictly positive on every one of the three records.
    for bad_id in [0_i64, -1] {
        let set = json!({"type": "follow_up.set", "id": bad_id,
            "session_id": "session_1", "key": "k", "due_ms": 1,
            "note": "n", "set_by": "human"});
        assert!(
            matches!(
                ControlRecord::from_value(&set),
                Err(ControlRecordError::Deserialize { .. })
            ),
            "set id={bad_id} must fail deserialization"
        );
        let cancel = json!({"type": "follow_up.cancelled", "id": bad_id, "by": "human"});
        assert!(
            ControlRecord::from_value(&cancel).is_err(),
            "cancel id={bad_id} must fail"
        );
        let told = json!({"type": "follow_up.told", "id": bad_id, "command_id": 1});
        assert!(
            ControlRecord::from_value(&told).is_err(),
            "told id={bad_id} must fail"
        );
    }

    // `FollowUpKey`: empty and whitespace-only keys are refused.
    for bad_key in ["", "   ", "\t"] {
        let value = json!({"type": "follow_up.set", "id": 1,
            "session_id": "session_1", "key": bad_key, "due_ms": 1,
            "note": "n", "set_by": "human"});
        assert!(
            ControlRecord::from_value(&value).is_err(),
            "key {bad_key:?} must be rejected by FollowUpKey"
        );
    }

    // `FollowUpNote`: empty and whitespace-only notes are refused (the
    // newtype also rejects line breaks and control chars).
    for bad_note in ["", "   ", "line\nbreak"] {
        let value = json!({"type": "follow_up.set", "id": 1,
            "session_id": "session_1", "key": "k", "due_ms": 1,
            "note": bad_note, "set_by": "human"});
        assert!(
            ControlRecord::from_value(&value).is_err(),
            "note {bad_note:?} must be rejected by FollowUpNote"
        );
    }

    // `SessionId` requires the `session_` prefix with a non-empty body of
    // [A-Za-z0-9_-]; a hyphenated bare name and an empty body both fail.
    for bad_session in ["session-1", "session_"] {
        let value = json!({"type": "follow_up.set", "id": 1,
            "session_id": bad_session, "key": "k", "due_ms": 1,
            "note": "n", "set_by": "human"});
        assert!(
            ControlRecord::from_value(&value).is_err(),
            "session_id {bad_session:?} must be rejected by SessionId"
        );
    }
    // The dispatch sample's session shape is accepted.
    let good_session = json!({"type": "follow_up.set", "id": 1,
        "session_id": "session_follow_1", "key": "k", "due_ms": 1,
        "note": "n", "set_by": "human"});
    assert!(ControlRecord::from_value_strict(&good_session).is_ok());

    // `CommandId` is a transparent positive-width u64: strings and negatives
    // are not valid JSON u64 values.
    let string_command = json!({"type": "follow_up.told", "id": 1, "command_id": "42"});
    assert!(matches!(
        ControlRecord::from_value(&string_command),
        Err(ControlRecordError::Deserialize { .. })
    ));
    let negative_command = json!({"type": "follow_up.told", "id": 1, "command_id": -1});
    assert!(ControlRecord::from_value(&negative_command).is_err());
}

#[test]
fn blank_actor_strings_are_strict_invariant_errors() {
    let blank_set_by = json!({"type": "follow_up.set", "id": 1,
        "session_id": "session_1", "key": "k", "due_ms": 1,
        "note": "n", "set_by": "   "});
    assert!(matches!(
        ControlRecord::from_value_strict(&blank_set_by),
        Err(ControlRecordError::Invariant { kind, message })
            if kind == "follow_up.set" && message.contains("blank")
    ));

    let blank_by = json!({"type": "follow_up.cancelled", "id": 1, "by": "\t\n"});
    assert!(matches!(
        ControlRecord::from_value_strict(&blank_by),
        Err(ControlRecordError::Invariant { kind, message })
            if kind == "follow_up.cancelled" && message.contains("blank")
    ));

    // A non-blank actor (including a supervisor login) passes strict.
    let supervisor_set = json!({"type": "follow_up.set", "id": 2,
        "session_id": "session_supervisor", "key": "sup:1",
        "due_ms": 1_700_000_000_000_i64, "note": "supervisor reminder",
        "set_by": "spawn_supervisor"});
    assert!(ControlRecord::from_value_strict(&supervisor_set).is_ok());
    let supervisor_cancel = json!({"type": "follow_up.cancelled", "id": 2,
        "by": "spawn_supervisor"});
    assert!(ControlRecord::from_value_strict(&supervisor_cancel).is_ok());
}

#[test]
fn zero_command_id_is_a_strict_invariant_error_but_positive_passes() {
    // `CommandId` is a transparent u64, so JSON `0` deserializes; the strict
    // validator (mirroring the SQL `command_id > 0` CHECK and function) must
    // reject the zero sentinel as an invariant error.
    let zero_command = json!({"type": "follow_up.told", "id": 1, "command_id": 0});
    assert!(matches!(
        ControlRecord::from_value_strict(&zero_command),
        Err(ControlRecordError::Invariant { kind, message })
            if kind == "follow_up.told"
                && message.contains("command_id")
                && message.contains("> 0")
    ));

    let positive_command = json!({"type": "follow_up.told", "id": 1, "command_id": 42});
    let record = ControlRecord::from_value_strict(&positive_command)
        .expect("a positive command id passes strict validation");
    match record {
        ControlRecord::FollowUpTold(told) => assert_eq!(told.command_id.0, 42),
        other => panic!("expected FollowUpTold record, got {other:?}"),
    }
}

#[test]
fn set_record_redacts_credentials_through_the_note_newtype() {
    let value = parse_wire(
        r#"{"type":"follow_up.set","id":1,"session_id":"session_1",
           "key":"k","due_ms":1,"note":"deploy with sk-ant-api03-AbCdEf0123456789xyz now",
           "set_by":"human"}"#,
    );
    let parsed = ControlRecord::from_value_strict(&value).expect("redacting parse");
    let ControlRecord::FollowUpSet(record) = parsed else {
        panic!("expected FollowUpSet");
    };
    assert!(
        record.note.as_str().contains(REDACTED),
        "note should carry the redaction marker: {}",
        record.note.as_str()
    );
    assert!(
        !record.note.as_str().contains("AbCdEf0123456789"),
        "credential must not survive parsing"
    );
}

#[test]
fn episode_replay_folds_none_of_the_follow_up_records() {
    let stream = vec![
        (1_i64, 100_i64, strict(SET_WIRE)),
        (2_i64, 101_i64, strict(CANCEL_WIRE)),
        (3_i64, 102_i64, strict(TOLD_WIRE)),
    ];
    let episodes = replay_task_episodes(&stream);
    assert!(
        episodes.is_empty(),
        "follow-up records create no task episodes: {episodes:?}"
    );
}
