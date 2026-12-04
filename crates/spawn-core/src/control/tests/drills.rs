#![cfg(test)]

use serde_json::{Value, json};

use super::{ControlRecord, ControlRecordError, ControllersDrillOutcome, DrillOutcome};

/// What a drill record says, in words, through its closed outcome.
fn drill_says(record: &ControlRecord, wire: &Value) -> &'static str {
    match record {
        ControlRecord::BackupDrilledTranscripts(r)
        | ControlRecord::BackupDrilledMissions(r)
        | ControlRecord::BackupDrilledSync(r) => match r.outcome().expect("reads") {
            DrillOutcome::Passed => "passed",
            DrillOutcome::Failed { reason } => {
                assert_eq!(reason, wire["reason"]);
                "failed"
            }
        },
        ControlRecord::BackupDrilledControllers(r) => match r.outcome().expect("reads") {
            ControllersDrillOutcome::Compared {
                controller,
                outcome,
            } => {
                assert_eq!(controller, "spawn");
                match outcome {
                    DrillOutcome::Passed => "compared passed",
                    DrillOutcome::Failed { .. } => "compared failed",
                }
            }
            ControllersDrillOutcome::Unrestorable { reason } => {
                assert_eq!(reason, "no bundle to restore");
                "unrestorable"
            }
        },
        other => panic!("not a drill record: {other:?}"),
    }
}

/// The drill records exactly as their writers emit them
/// (`restore_drill::drill_record` for a pass, a mismatch and a backup
/// that cannot be restored; `restore_drill/controllers.rs::record` with
/// a previous tree and with none; the unrestorable controllers record of
/// the drill fields alone): each reads, says what it says, and writes
/// back the same JSON value, `"prev": null` included.
#[test]
fn drill_records_read_as_their_writers_wrote_them_and_write_back_unchanged() {
    let fields = |kind: &str, ok: bool, reason: &str, mismatches: u64| {
        json!({"type": kind, "ok": ok, "reason": reason,
               "bundle": "bundles/spawn/full/20261113-040000.tar.zst.gpg",
               "bundle_event_id": 41, "mismatches": mismatches, "duration_ms": 1234})
    };
    let tree = |commit: &str| {
        json!({"commit": commit.repeat(5),
        "live": {"ok": true, "files": 796, "differing": []}})
    };
    let controller = |prev: Value| {
        let mut record = fields("backup.drilled.controllers", true, "", 0);
        for (key, value) in [
            ("run", json!(1_763_190_000_000_i64)),
            ("controller", json!("spawn")),
            ("missions", json!([4])),
            (
                "source",
                json!("/home/spawn/.local/share/spawn-rsi/spawn.git"),
            ),
            ("current", tree("8adefdef")),
            ("prev", prev),
            (
                "left_out",
                json!([".controller", ".deps", "web/node_modules"]),
            ),
        ] {
            record[key] = value;
        }
        record
    };
    let mut failed_controller = controller(Value::Null);
    failed_controller["ok"] = json!(false);
    failed_controller["reason"] = json!("spawn: current 8adefdef: 1 of 796 live paths differ");
    failed_controller["mismatches"] = json!(1);
    let cases: Vec<(Value, &str)> = vec![
        (fields("backup.drilled.transcripts", true, "", 0), "passed"),
        (
            fields(
                "backup.drilled.missions",
                false,
                "missions: 2 older than bundle",
                2,
            ),
            "failed",
        ),
        (
            fields("backup.drilled.sync", false, "the chain is broken", 0),
            "failed",
        ),
        (controller(tree("53a3be15")), "compared passed"),
        (controller(Value::Null), "compared passed"),
        (failed_controller, "compared failed"),
        (
            fields(
                "backup.drilled.controllers",
                false,
                "no bundle to restore",
                0,
            ),
            "unrestorable",
        ),
    ];
    for (wire, says) in cases {
        let record = ControlRecord::from_value_strict(&wire)
            .unwrap_or_else(|error| panic!("{wire}: {error}"));
        assert_eq!(record.to_value().expect("serializes"), wire, "round trip");
        assert_eq!(
            serde_json::to_string(&record.to_value().expect("serializes")).expect("text"),
            serde_json::to_string(&wire).expect("text"),
            "the same JSON text"
        );
        let read = drill_says(&record, &wire);
        assert_eq!(read, says, "{wire}");
    }
}

/// Every `ok` with every kind of `reason` (absent, empty, a text), on
/// each of the four kinds: exactly a pass with an empty reason and a
/// failure with one read, as `DrillOutcome` and through the strict
/// parse; nothing else does.
#[test]
fn only_a_pass_without_a_reason_or_a_failure_with_one_is_a_drill_outcome() {
    for kind in [
        "backup.drilled.transcripts",
        "backup.drilled.missions",
        "backup.drilled.sync",
        "backup.drilled.controllers",
    ] {
        for ok in [true, false] {
            for reason in [None, Some(""), Some("why")] {
                let mut wire = json!({"type": kind, "ok": ok, "bundle": "b",
                    "bundle_event_id": 1, "mismatches": 0, "duration_ms": 5});
                if let Some(reason) = reason {
                    wire["reason"] = json!(reason);
                }
                let legal = matches!((ok, reason), (true, Some("")) | (false, Some("why")));
                // A passed controllers record must also name what it
                // compared: the drill fields alone are a failed run.
                let legal = legal && !(kind == "backup.drilled.controllers" && ok);
                let strict = ControlRecord::from_value_strict(&wire);
                assert_eq!(strict.is_ok(), legal, "{wire}: {strict:?}");
                let lax = ControlRecord::from_value(&wire).expect("the wire shape reads");
                let outcome = match &lax {
                    ControlRecord::BackupDrilledControllers(r) => r.outcome().map(|_| ()),
                    ControlRecord::BackupDrilledTranscripts(r)
                    | ControlRecord::BackupDrilledMissions(r)
                    | ControlRecord::BackupDrilledSync(r) => r.outcome().map(|_| ()),
                    other => panic!("{other:?}"),
                };
                assert_eq!(outcome.is_ok(), legal, "{wire}: {outcome:?}");
                if let Err(ControlRecordError::Invariant { message, .. }) = outcome {
                    assert!(
                        message.contains("reason") || message.contains("controller"),
                        "{message}"
                    );
                }
            }
        }
    }
}

/// R3 (PR #525): the controller-less unrestorable record carries the run
/// start (`run`) so the alert fold can order overlapping runs. With the
/// six controller identity/tree fields still absent it must read as
/// `Unrestorable` and round-trip unchanged; a passed run-only record is
/// still refused (a pass names a compared controller).
#[test]
fn a_controllerless_unrestorable_record_may_carry_only_run() {
    let mut wire = json!({"type": "backup.drilled.controllers", "ok": false,
        "reason": "the backup cannot be restored: decryption failed",
        "bundle": "bundle-x", "bundle_event_id": 15556, "mismatches": 0,
        "duration_ms": 5000});
    wire["run"] = json!(2_000);
    let record =
        ControlRecord::from_value_strict(&wire).unwrap_or_else(|error| panic!("{wire}: {error}"));
    assert_eq!(record.to_value().expect("serializes"), wire, "round trip");
    match &record {
        ControlRecord::BackupDrilledControllers(r) => match r.outcome().expect("reads") {
            ControllersDrillOutcome::Unrestorable { reason } => {
                assert_eq!(reason, "the backup cannot be restored: decryption failed");
            }
            ControllersDrillOutcome::Compared { .. } => {
                panic!("expected the controller-less record to read Unrestorable")
            }
        },
        other => panic!("not a controllers record: {other:?}"),
    }
    let mut passed = wire.clone();
    passed["ok"] = json!(true);
    passed["reason"] = json!("");
    assert!(
        ControlRecord::from_value_strict(&passed).is_err(),
        "a passed controllers record with no controller fields is refused: {passed}"
    );
}

/// A controllers record either names every field of the controller it
/// compared, or none (a failed run that could not restore the backup):
/// one field short, an empty controller, a `current` that is no object
/// or a `prev` that is neither an object nor null is refused.
#[test]
fn a_controllers_drill_names_all_of_its_controller_or_none() {
    let full = json!({"type": "backup.drilled.controllers", "ok": false,
        "reason": "spawn: 1 differs", "bundle": "b", "bundle_event_id": 1,
        "mismatches": 1, "duration_ms": 5, "run": 7, "controller": "spawn",
        "missions": [4], "source": "/s.git",
        "current": {"commit": "c", "live": {"ok": false, "files": 1, "differing": ["a"]}},
        "prev": null, "left_out": []});
    assert!(ControlRecord::from_value_strict(&full).is_ok());
    for field in [
        "run",
        "controller",
        "missions",
        "source",
        "current",
        "prev",
        "left_out",
    ] {
        let mut short = full.clone();
        short.as_object_mut().expect("object").remove(field);
        let error = ControlRecord::from_value_strict(&short).expect_err(field);
        assert!(
            error.to_string().contains("every one of"),
            "{field}: {error}"
        );
    }
    for (field, value, says) in [
        ("controller", json!(""), "never empty"),
        ("current", json!("c"), "`current` is an object"),
        ("current", Value::Null, "every one of"),
        ("prev", json!("53a3be15"), "`prev` is an object or null"),
    ] {
        let mut bad = full.clone();
        bad[field] = value;
        let error = ControlRecord::from_value_strict(&bad).expect_err(field);
        assert!(error.to_string().contains(says), "{field}: {error}");
    }
}
