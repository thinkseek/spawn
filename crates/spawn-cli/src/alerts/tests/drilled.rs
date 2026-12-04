//! Routing of the `backup.drilled.*` control records into the shared
//! `drill_failed` alert kind (the 2026-12-03 controllers-drill silence:
//! the records were folded into the control stream but the alert step had
//! no arm for them and discarded them at `_ => {}`).
//!
//! The key stays `drill_failed:<its control event>` — the same occurrence
//! key `backup.verified` uses — so the kind's existing Home critical
//! action, its EN/ZH titles and the web kind drift contract all apply
//! unchanged. The subject is the controller name for per-controller
//! records, the resource suffix (`missions`, `transcripts`, `sync`) for
//! the flat drills, and `controllers` for a run that could not restore
//! the backup and therefore names no controller.

use super::super::Event;
use super::{commit, decided, feed, fires, monitor};
use serde_json::{Value, json};

fn cleared_keys(events: &[Event]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Clear { key, .. } => Some(key.as_str()),
            _ => None,
        })
        .collect()
}

/// A realistic failed per-controller record, shaped like the 2026-12-03
/// event 15959 (`spawn` controller, the stamped commit absent from the
/// stale live source).
fn controllers_red(controller: &str, category: &str) -> Value {
    json!({
        "type": "backup.drilled.controllers",
        "ok": false,
        "reason": format!(
            "{controller}: current bca3fafc00000000000000000000000000000000: \
             {category}: git archive bca3fafc00000000000000000000000000000000 from \
             /data01/spawn/missions/spawn.git: fatal: not a tree object: \
             bca3fafc00000000000000000000000000000000"
        ),
        "bundle": "bundle-20261203T220000Z",
        "bundle_event_id": 15556,
        "mismatches": 0,
        "duration_ms": 108_388,
        "run": 1_796_336_592_879_i64,
        "controller": controller,
        "missions": [3077],
        "source": "/data01/spawn/missions/spawn.git",
        "failure_category": category,
        "current": {
            "commit": "bca3fafc00000000000000000000000000000000",
            "category": category,
            "error": "git archive ...: fatal: not a tree object: bca3fafc00000000000000000000000000000000",
            "live": {
                "ok": false,
                "files": 0,
                "differing": [],
                "counts": {
                    "live_only": 0,
                    "archive_only": 0,
                    "changed_bytes": 0,
                    "mode_or_symlink": 0
                }
            },
            "held": null,
            "held_error": "git rev-list --topo-order (the live source): fatal: bad object bca3fafc00000000000000000000000000000000"
        },
        "prev": null,
        "left_out": [".controller", ".deps", "web/node_modules", "bin/spawn-gate"]
    })
}

fn controllers_green(controller: &str, event_commit: &str) -> Value {
    json!({
        "type": "backup.drilled.controllers",
        "ok": true,
        "reason": "",
        "bundle": "bundle-20261204T220000Z",
        "bundle_event_id": 16000,
        "mismatches": 0,
        "duration_ms": 42_000,
        "run": 1_796_422_192_879_i64,
        "controller": controller,
        "missions": [3077],
        "source": "/data01/spawn/missions/spawn.git",
        "current": {
            "commit": event_commit,
            "category": null,
            "error": null,
            "live": {
                "ok": true,
                "files": 412,
                "differing": [],
                "counts": {
                    "live_only": 0,
                    "archive_only": 0,
                    "changed_bytes": 0,
                    "mode_or_symlink": 0
                }
            },
            "held": {
                "commit": event_commit,
                "lag_commits": 0,
                "lag_hours": 0,
                "ok": true,
                "files": 412,
                "differing": []
            },
            "held_error": null
        },
        "prev": null,
        "left_out": [".controller", ".deps", "web/node_modules", "bin/spawn-gate"]
    })
}

#[test]
fn a_failed_controllers_drill_fires_drill_failed_named_by_controller_and_category() {
    let mut monitor = monitor();
    let events = feed(
        &mut monitor,
        15959,
        0,
        controllers_red("spawn", "source_missing_commit"),
    );
    assert_eq!(fires(&events), ["drill_failed:15959"]);
    let Event::Fire {
        kind,
        subject,
        text,
        evidence,
        notice,
        ..
    } = &events[0]
    else {
        panic!("expected one Fire: {events:?}");
    };
    assert_eq!(*kind, "drill_failed");
    assert_eq!(subject, "spawn");
    assert!(
        !*notice,
        "drill occurrences stay notice=false like backup.verified"
    );
    assert_eq!(evidence["drill"], json!("backup.drilled.controllers"));
    assert_eq!(evidence["controller"], json!("spawn"));
    assert_eq!(evidence["failure_category"], json!("source_missing_commit"));
    assert_eq!(evidence["event_id"], json!(15959));
    assert_eq!(evidence["bundle_event_id"], json!(15556));
    assert!(
        text.contains("spawn") && text.contains("source_missing_commit"),
        "the alert text must name controller and category: {text}"
    );
    assert!(
        text.contains("not a tree object"),
        "the alert text must carry the reason summary: {text}"
    );
}

#[test]
fn every_drilled_record_type_routes_with_its_subject() {
    let cases: Vec<(Value, i64, &str)> = vec![
        (
            controllers_red("seed-cc", "tree_mismatch"),
            16001,
            "seed-cc",
        ),
        (
            json!({
                "type": "backup.drilled.controllers",
                "ok": false,
                "reason": "the backup cannot be restored: no bundle of the chain holds it",
                "bundle": "bundle-x",
                "bundle_event_id": 15556,
                "mismatches": 0,
                "duration_ms": 12_000,
                "failure_category": "backup_restore_unavailable",
            }),
            16002,
            "controllers",
        ),
        (
            json!({
                "type": "backup.drilled.missions",
                "ok": false,
                "reason": "missions: mirror spawn differs: 3 paths",
                "bundle": "bundle-x",
                "bundle_event_id": 15556,
                "mismatches": 3,
                "duration_ms": 90_000,
                "failure_category": "tree_mismatch",
            }),
            16003,
            "missions",
        ),
        (
            json!({
                "type": "backup.drilled.transcripts",
                "ok": false,
                "reason": "transcripts: 2 files differ",
                "bundle": "bundle-x",
                "mismatches": 2,
                "duration_ms": 30_000,
            }),
            16004,
            "transcripts",
        ),
        (
            json!({
                "type": "backup.drilled.sync",
                "ok": false,
                "reason": "sync: a subfolder moved aside failed the record",
                "bundle": "bundle-x",
                "mismatches": 1,
                "duration_ms": 20_000,
            }),
            16005,
            "sync",
        ),
    ];
    for (record, event_id, expected_subject) in cases {
        let mut monitor = monitor();
        let events = feed(&mut monitor, event_id, 0, record);
        let key = format!("drill_failed:{event_id}");
        assert_eq!(
            fires(&events),
            [key.as_str()],
            "type={} must fire exactly its occurrence key",
            events.len()
        );
        let Event::Fire { subject, .. } = &events[0] else {
            panic!("expected a Fire for {key}: {events:?}");
        };
        assert_eq!(subject, expected_subject, "subject for event {event_id}");
    }
}

#[test]
fn a_green_controller_drill_clears_that_controllers_open_failure() {
    let mut monitor = monitor();
    let red = feed(
        &mut monitor,
        100,
        0,
        controllers_red("spawn", "tree_mismatch"),
    );
    assert_eq!(fires(&red), ["drill_failed:100"]);
    commit(&mut monitor, &red);

    let green = feed(
        &mut monitor,
        101,
        0,
        controllers_green("spawn", "a".repeat(40).as_str()),
    );
    let green_decided = decided(&monitor, green);
    assert_eq!(cleared_keys(&green_decided), ["drill_failed:100"]);
    assert!(fires(&green_decided).is_empty());
}

#[test]
fn any_per_controller_record_closes_a_run_level_unrestorable_alert() {
    let mut monitor = monitor();
    // Run N: the bundle chain could not be restored; the run records one
    // controller-less failure under the fallback subject "controllers".
    let run_red = feed(
        &mut monitor,
        110,
        0,
        json!({
            "type": "backup.drilled.controllers",
            "ok": false,
            "reason": "the backup cannot be restored: decryption failed",
            "bundle": "bundle-bad",
            "bundle_event_id": 15550,
            "mismatches": 0,
            "duration_ms": 5_000,
            "failure_category": "backup_restore_unavailable",
        }),
    );
    assert_eq!(fires(&run_red), ["drill_failed:110"]);
    assert!(
        matches!(&run_red[0], Event::Fire { subject, .. } if subject == "controllers"),
        "the unrestorable run is subject 'controllers': {run_red:?}"
    );
    commit(&mut monitor, &run_red);

    // Run N+1 restores fine and reaches the per-controller loop; its spawn
    // leg is itself red on drift. That still means the run-level restore
    // failure is over, so the old `controllers` alert clears while the new
    // per-controller occurrence fires.
    let spawn_red = feed(
        &mut monitor,
        111,
        0,
        controllers_red("spawn", "tree_mismatch"),
    );
    let red_decided = decided(&monitor, spawn_red);
    assert_eq!(cleared_keys(&red_decided), ["drill_failed:110"]);
    assert_eq!(fires(&red_decided), ["drill_failed:111"]);
    commit(&mut monitor, &red_decided);

    // The next run's green spawn clears the per-controller occurrence.
    let spawn_green = feed(
        &mut monitor,
        112,
        0,
        controllers_green("spawn", "c".repeat(40).as_str()),
    );
    let green_decided = decided(&monitor, spawn_green);
    assert_eq!(cleared_keys(&green_decided), ["drill_failed:111"]);
}

#[test]
fn a_replayed_drill_occurrence_is_suppressed_by_its_known_key() {
    let mut monitor = monitor();
    let record = controllers_red("spawn", "source_missing_commit");
    let first = feed(&mut monitor, 300, 0, record.clone());
    let to_store = decided(&monitor, first);
    assert_eq!(fires(&to_store), ["drill_failed:300"]);
    commit(&mut monitor, &to_store);
    // A restart replays the same control record through the same feed.
    let replay = feed(&mut monitor, 300, 0, record);
    assert!(
        decided(&monitor, replay).is_empty(),
        "the exact occurrence key must not fire twice"
    );
}

#[test]
fn an_old_record_without_failure_category_still_alerts_with_a_useful_text() {
    // The 2026-12-03 records were written before `failure_category` existed;
    // restart replay must still turn them into alerts, naming the reason.
    let mut monitor = monitor();
    let events = feed(
        &mut monitor,
        400,
        0,
        json!({
            "type": "backup.drilled.controllers",
            "ok": false,
            "reason": "spawn: current bca3fafc: git archive ... fatal: not a tree object",
            "controller": "spawn",
        }),
    );
    assert_eq!(fires(&events), ["drill_failed:400"]);
    let Event::Fire { text, evidence, .. } = &events[0] else {
        panic!("a fire: {events:?}");
    };
    assert_eq!(evidence["failure_category"], Value::Null);
    assert!(
        text.contains("unclassified") && text.contains("not a tree object"),
        "missing category must fall back honestly and keep the reason: {text}"
    );
}

#[test]
fn a_green_drill_with_no_open_alert_emits_nothing() {
    let mut monitor = monitor();
    let events = feed(
        &mut monitor,
        401,
        0,
        controllers_green("seed-cc", "d".repeat(40).as_str()),
    );
    assert!(
        events.is_empty(),
        "a green drill clears nothing: {events:?}"
    );
}

#[test]
fn the_legacy_verified_drill_keeps_its_fixed_drill_subject() {
    // The shared kind/key is reused; the older `backup.verified` arm and
    // its fixed subject must not be rerouted onto a controller subject.
    let mut monitor = monitor();
    let events = feed(
        &mut monitor,
        500,
        0,
        json!({"type": "backup.verified", "key": "v1", "ok": false, "reason": "bad"}),
    );
    assert_eq!(fires(&events), ["drill_failed:500"]);
    assert!(
        matches!(&events[0], Event::Fire { subject, .. } if subject == "drill"),
        "backup.verified keeps subject 'drill': {events:?}"
    );
}
