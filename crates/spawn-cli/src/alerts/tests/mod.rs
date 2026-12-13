#![cfg(test)]
#![allow(clippy::disallowed_methods)]
use super::cli::{line, window_ms};
use super::host::{Crossing, crossing};
use super::postgres_log::crash_stamp;
use super::scrub::scrub_value;
use super::sources::host_sources;
use super::state::Row;
use super::stuck::LIKELY;
use super::time::{civil, days_from_civil, parse_span};
use super::{Event, Monitor, Settings, scrub, time_text};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn settings() -> Settings {
    Settings {
        check_ms: 30_000,
        undelivered_ms: 300_000,
        admission_ms: 600_000,
        judge_down_ms: 900_000,
        message_taken_ms: 120_000,
        dump_max_age_ms: 7_200_000,
        bundle_max_age_ms: 93_600_000,
        memory_low_mb: 4096,
        memory_ok_mb: 8192,
        load_high_permille: 900,
        load_ok_permille: 750,
        tmpfs_path: PathBuf::from("/tmp"),
        tmpfs_high_mb: 8000,
        tmpfs_ok_mb: 6000,
        disk_root: None,
        disk_low_gb: 0,
        disk_ok_gb: 45,
        quiet_ms: 900_000,
        integrator_down_ms: 300_000,
        controller_behind_ms: 1_800_000,
        mission_idle_ms: 900_000,
        owner_request_ms: 3_600_000,
        unverified_ms: 86_400_000,
        window_ms: 86_400_000,
        test_log: None,
        live_log: None,
        database_ms: 600_000,
        database_floor_mb: 1024,
        database_ratio: 10,
        test_databases: Vec::new(),
        guardrail_ms: 300_000,
        guardrail_raise_ms: 7_200_000,
        guardrail_clear_ms: 3_600_000,
        stuck_idle_dwell_ms: 60_000,
        stuck_quiet_dwell_ms: 180_000,
        task_stalled_ms: 1_200_000,
        revise_stall_ms: 3_600_000,
        reported_stall_ms: 7_800_000,
        server_error_quiet_ms: 1_800_000,
        server_error_log: None,
        host_fault_streak: super::settings::DEFAULT_HOST_FAULT_STREAK,
    }
}

fn monitor() -> Monitor {
    Monitor::with(settings())
}

/// What `flush` would record: the events whose key is not already there
/// (and the clearings of open alerts only).
fn decided(monitor: &Monitor, events: Vec<Event>) -> Vec<Event> {
    events
        .into_iter()
        .filter(|event| match event {
            Event::Fire { .. } => !monitor.known.contains_key(event.key()),
            Event::Clear { key, evidence } => monitor.clears(key, evidence, i64::MAX),
            Event::Update { key, .. } => monitor.is_open(key),
        })
        .collect()
}

/// The store's side of a flush: the keys it now holds.
fn commit(monitor: &mut Monitor, events: &[Event]) {
    for event in events {
        match event {
            Event::Fire {
                key,
                kind,
                subject,
                evidence,
                ..
            } => {
                monitor.known.insert(
                    key.clone(),
                    Row {
                        kind: (*kind).to_string(),
                        subject: subject.clone(),
                        state: "open".to_string(),
                        evidence: evidence.clone(),
                        fired_event_id: 1,
                        fired_at_ms: 0,
                    },
                );
            }
            Event::Clear { key, .. } => {
                if let Some(row) = monitor.known.get_mut(key) {
                    row.state = "cleared".to_string();
                }
            }
            Event::Update { key, evidence, .. } => {
                if let Some(row) = monitor.known.get_mut(key) {
                    row.evidence = evidence.clone();
                }
            }
        }
    }
}

#[allow(clippy::needless_pass_by_value)]
fn feed(monitor: &mut Monitor, event_id: i64, at_ms: i64, record: Value) -> Vec<Event> {
    let mut out = Vec::new();
    monitor.feed(event_id, at_ms, &record, &mut out);
    out
}

fn fires(events: &[Event]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Fire { key, .. } => Some(key.as_str()),
            Event::Clear { .. } | Event::Update { .. } => None,
        })
        .collect()
}

/// Objective 092: `spawn alert judge <key> right|false|stale|duplicate`
/// (`right`, objective 148), its usage and what it refuses before
/// reaching the store, for one key.
#[test]
fn the_judge_verb_takes_a_key_and_one_of_three_verdicts() {
    let words = |list: &[&str]| -> Vec<String> { list.iter().map(ToString::to_string).collect() };
    assert_eq!(
        super::cli::VERDICTS,
        ["right", "false", "stale", "duplicate"]
    );
    for verdict in super::cli::VERDICTS {
        assert_eq!(
            super::cli::judge_arguments(&words(&["judge", "bb:a1", verdict])),
            Ok((words(&["bb:a1"]), verdict.to_string()))
        );
    }
    let usage = "usage: spawn alert judge <key> [<key>...] right|false|stale|duplicate\n       \
                     spawn alert record < <one alert.fired or alert.cleared JSON object>";
    for wrong in [&[][..], &["judge"][..], &["clear", "bb:a1", "false"][..]] {
        assert_eq!(
            super::cli::judge_arguments(&words(wrong)),
            Err(usage.to_string()),
            "{wrong:?}"
        );
    }
    // A key without a verdict, or a word after the verdict: still
    // refused, now because the last word is no verdict (issue #71 (A)).
    for wrong in [
        &["judge", "bb:a1", "wrong"][..],
        &["judge", "bb:a1"][..],
        &["judge", "bb:a1", "false", "more"][..],
    ] {
        let refused = super::cli::judge_arguments(&words(wrong)).expect_err("another verdict");
        assert!(
            refused.contains("not a verdict") && refused.ends_with(usage),
            "{wrong:?}: {refused}"
        );
    }
    assert!(super::cli::judge_arguments(&words(&["judge", " ", "false"])).is_err());
}

/// Issue #71 (A): `spawn alert judge <key> [<key>...] <verdict>`, several
/// keys, the verdict last; what it refuses before reaching the store.
#[test]
fn the_judge_verb_takes_several_keys_and_the_verdict_last() {
    let words = |list: &[&str]| -> Vec<String> { list.iter().map(ToString::to_string).collect() };
    // Three keys: each one, in order, and the last word the verdict.
    assert_eq!(
        super::cli::judge_arguments(&words(&[
            "judge",
            "scenario_red:5:008.sh:19157",
            "scenario_red:5:009.sh:19157",
            "scenario_red:5:018.sh:19157",
            "stale"
        ])),
        Ok((
            words(&[
                "scenario_red:5:008.sh:19157",
                "scenario_red:5:009.sh:19157",
                "scenario_red:5:018.sh:19157"
            ]),
            "stale".to_string()
        ))
    );
    let usage = "usage: spawn alert judge <key> [<key>...] right|false|stale|duplicate\n       \
                     spawn alert record < <one alert.fired or alert.cleared JSON object>";
    // A verdict and no key: the usage.
    assert_eq!(
        super::cli::judge_arguments(&words(&["judge", "false"])),
        Err(usage.to_string())
    );
    // Several keys and no verdict last: refused, naming it (a forgotten
    // verdict reads the last key as one).
    let refused = super::cli::judge_arguments(&words(&["judge", "bb:a1", "bb:a2"]))
        .expect_err("no verdict last");
    assert!(
        refused.contains("is not a verdict") && refused.ends_with(usage),
        "{refused}"
    );
    // A key that is a verdict word is not dropped, nor judged as a key:
    // the whole command is refused before the store.
    for wrong in [
        &["judge", "bb:a1", "false", "stale"][..],
        &["judge", "stale", "stale"][..],
        &["judge", "right", "bb:a1", "duplicate"][..],
    ] {
        let refused = super::cli::judge_arguments(&words(wrong)).expect_err("a verdict as a key");
        assert!(
            refused.contains("is a verdict, not a key") && refused.ends_with(usage),
            "{wrong:?}: {refused}"
        );
    }
    // An empty key among several.
    assert!(super::cli::judge_arguments(&words(&["judge", "bb:a1", "", "false"])).is_err());
}

/// Objective 172: `spawn alert record` takes one alert.fired or
/// alert.cleared object; anything else is refused before the store,
/// naming what it takes.
#[test]
fn the_record_verb_takes_one_alert_record() {
    for taken in [
        r#"{"type": "alert.fired", "key": "k", "kind": "nightly_red", "subject": "s"}"#,
        "{\"type\": \"alert.cleared\", \"key\": \"k\"}\n",
    ] {
        let record = super::cli::record_argument(taken).expect("taken");
        assert!(
            record["type"]
                .as_str()
                .is_some_and(|kind| kind.starts_with("alert."))
        );
    }
    for refused in [
        "",
        "not json",
        r#"[{"type": "alert.fired"}]"#,
        r#"{"type": "alert.judged", "key": "k"}"#,
        r#"{"type": "task.gated", "id": 1}"#,
        r#""alert.fired""#,
    ] {
        let error = super::cli::record_argument(refused).expect_err(refused);
        assert!(
            error.contains("alert.fired or alert.cleared"),
            "{refused}: {error}"
        );
    }
}

/// Objective 148: a need judged right stays open in the step's memory,
/// so the step still clears it when its condition does; any other
/// verdict clears it there.
#[test]
fn a_need_judged_right_stays_open_for_the_step() {
    let mut monitor = monitor();
    feed(
        &mut monitor,
        10,
        0,
        json!({"type": "task.assigned", "id": 7, "mission_id": 4, "agent_id": "a"}),
    );
    let defect = json!({"type": "task.gated", "id": 7, "verdict": "host_fault",
                        "revision": 0, "base": "b", "evidence": "validator_defect",
                        "validator_defects": ["028.sh"],
                        "fact": {"scenario": "028.sh", "on": "candidate and base"}});
    let first = feed(&mut monitor, 11, 0, defect);
    commit(&mut monitor, &first);
    let key = "validator_defect:4:028.sh:11";
    assert!(monitor.is_open(key), "{first:?}");
    // Judged right: still open, so its condition clears it.
    let judged = feed(
        &mut monitor,
        12,
        0,
        json!({"type": "alert.judged", "key": key, "verdict": "right"}),
    );
    assert!(judged.is_empty(), "{judged:?}");
    assert!(monitor.is_open(key), "a need judged right stays open");
    let accepted = feed(
        &mut monitor,
        13,
        0,
        json!({"type": "task.gated", "id": 7, "verdict": "accepted", "revision": 0,
               "base": "c"}),
    );
    let cleared = decided(&monitor, accepted);
    assert!(
        cleared
            .iter()
            .any(|event| matches!(event, Event::Clear { key: k, .. } if k == key)),
        "its condition clears it: {cleared:?}"
    );
    // Judged false, an open need is cleared in the step's memory.
    let mut other = Monitor::with(settings());
    feed(
        &mut other,
        10,
        0,
        json!({"type": "task.assigned", "id": 7, "mission_id": 4, "agent_id": "a"}),
    );
    let first = feed(
        &mut other,
        11,
        0,
        json!({"type": "task.gated", "id": 7, "verdict": "host_fault",
               "revision": 0, "base": "b", "evidence": "validator_defect",
               "validator_defects": ["028.sh"],
               "fact": {"scenario": "028.sh", "on": "candidate and base"}}),
    );
    commit(&mut other, &first);
    feed(
        &mut other,
        12,
        0,
        json!({"type": "alert.judged", "key": key, "verdict": "false"}),
    );
    assert!(!other.is_open(key), "judged false, it is cleared");
}

#[test]
fn a_task_records_each_state_change_once_with_from_and_to() {
    let mut monitor = monitor();
    let assigned = feed(
        &mut monitor,
        10,
        1000,
        json!({"type": "task.assigned", "id": 7, "mission_id": 4,
               "agent_id": "agent_x", "objective": 26, "revision": 0}),
    );
    assert_eq!(fires(&assigned), ["task_state:7:10"]);
    let Event::Fire {
        kind,
        subject,
        evidence,
        notice,
        ..
    } = &assigned[0]
    else {
        panic!("a fire");
    };
    assert_eq!(*kind, "task_state");
    assert_eq!(subject, "task #7");
    assert!(notice);
    assert_eq!(evidence["from"], json!(null));
    assert_eq!(evidence["to"], "assigned");
    assert_eq!(evidence["record"], "task.assigned");
    assert_eq!(evidence["event_id"], 10);
    assert_eq!(evidence["mission"], 4);
    commit(&mut monitor, &assigned);

    let delivered = feed(
        &mut monitor,
        11,
        2000,
        json!({"type": "task.delivered", "id": 7, "command_id": 3}),
    );
    assert_eq!(fires(&delivered), ["task_state:7:11"]);
    let Event::Fire { evidence, .. } = &delivered[0] else {
        panic!("a fire");
    };
    assert_eq!(evidence["from"], "assigned");
    assert_eq!(evidence["to"], "delivered");
    commit(&mut monitor, &delivered);

    let again = feed(
        &mut monitor,
        11,
        2000,
        json!({"type": "task.delivered", "id": 7, "command_id": 3}),
    );
    assert!(
        decided(&monitor, again).is_empty(),
        "a replay records nothing"
    );

    let restarted = feed(
        &mut monitor,
        12,
        3000,
        json!({"type": "task.restarted", "task": 7, "session_id": "session_x",
               "agent_id": "agent_x", "redispatch": true, "remote": true, "revisions": 0}),
    );
    assert_eq!(fires(&restarted), ["task_state:7:12"]);
    let Event::Fire { evidence, .. } = &restarted[0] else {
        panic!("a fire");
    };
    assert_eq!(evidence["from"], "delivered");
    assert_eq!(evidence["to"], "assigned");
    assert_eq!(evidence["record"], "task.restarted");
}

#[test]
fn a_gating_that_leaves_the_task_is_no_notice_and_moves_the_missions_counters() {
    let mut monitor = monitor();
    feed(
        &mut monitor,
        1,
        0,
        json!({"type": "mission.added", "id": 4, "text": "m"}),
    );
    feed(
        &mut monitor,
        2,
        0,
        json!({"type": "task.assigned", "id": 7, "mission_id": 4,
               "agent_id": "agent_x", "revision": 0}),
    );
    for (event, aborts) in [(3, 1), (4, 2), (5, 3)] {
        let events = feed(
            &mut monitor,
            event,
            0,
            json!({"type": "task.gated", "id": 7, "verdict": "aborted", "revision": 0}),
        );
        assert!(
            !fires(&events)
                .iter()
                .any(|key| key.starts_with("task_state:")),
            "an aborted gating leaves the task as it was"
        );
        let notice = events
            .iter()
            .find(|event| {
                matches!(
                    event,
                    Event::Fire {
                        kind: "mission_state",
                        ..
                    }
                )
            })
            .expect("the mission's abort count moved");
        let Event::Fire { evidence, .. } = notice else {
            panic!("a fire");
        };
        assert_eq!(evidence["record"], "task.gated");
        assert_eq!(evidence["after"]["gate_aborts"], aborts);
        assert_eq!(evidence["before"]["gate_aborts"], aborts - 1);
    }
}

/// The `gate_rejections` change a record's notices say: "<before> ->
/// <after> (by <record>)", or `None` when none says it.
fn rejections_change(events: &[Event]) -> Option<String> {
    events.iter().find_map(|event| match event {
        Event::Fire {
            kind: "mission_state",
            evidence,
            ..
        } if evidence["before"]["gate_rejections"] != evidence["after"]["gate_rejections"] => {
            Some(format!(
                "{} -> {} (by {})",
                evidence["before"]["gate_rejections"],
                evidence["after"]["gate_rejections"],
                evidence["record"].as_str().unwrap_or_default()
            ))
        }
        _ => None,
    })
}

/// Objective 053: a cancel of a task of the objective every rejection
/// of the run was ends the run, with its notice; a cancel outside the
/// run (another objective, a run of two, a task with none) changes
/// nothing, as the store's fold.
#[test]
fn a_cancel_that_ends_the_run_of_rejections_is_a_notice_as_the_fold() {
    let mut monitor = monitor();
    feed(
        &mut monitor,
        1,
        0,
        json!({"type": "mission.added", "id": 4, "text": "m"}),
    );
    for (task, objective) in [
        (1, json!(1)),
        (2, json!(2)),
        (3, json!(3)),
        (4, Value::Null),
    ] {
        feed(
            &mut monitor,
            1 + task,
            0,
            json!({"type": "task.assigned", "id": task, "mission_id": 4,
                   "agent_id": format!("agent_{task}"), "objective": objective}),
        );
    }
    let mut event = 10;
    let mut gate = |monitor: &mut Monitor, task: i64, verdict: &str| {
        event += 1;
        feed(
            monitor,
            event,
            0,
            json!({"type": "task.gated", "id": task, "verdict": verdict}),
        )
    };
    let cancel = |monitor: &mut Monitor, event: i64, task: i64| {
        feed(
            monitor,
            event,
            0,
            json!({"type": "task.cancelled", "id": task}),
        )
    };
    for want in ["0 -> 1", "1 -> 2", "2 -> 3"] {
        let events = gate(&mut monitor, 1, "rejected");
        assert_eq!(
            rejections_change(&events),
            Some(format!("{want} (by task.gated)"))
        );
    }
    // A cancel of another objective's task: nothing.
    assert_eq!(rejections_change(&cancel(&mut monitor, 20, 2)), None);
    // The yield of objective 1: the run ends.
    let yielded = cancel(&mut monitor, 21, 1);
    assert_eq!(
        rejections_change(&yielded),
        Some("3 -> 0 (by task.cancelled)".into())
    );
    let Some(Event::Fire { text, .. }) = yielded.first() else {
        panic!("a notice: {yielded:?}");
    };
    assert_eq!(
        text,
        "mission #4: gate_rejections 3 -> 0 (by task.cancelled)"
    );
    // Cancelled again: the run is gone, nothing more.
    assert_eq!(rejections_change(&cancel(&mut monitor, 22, 1)), None);

    // A run of two objectives: a cancel of either ends nothing.
    gate(&mut monitor, 2, "rejected");
    gate(&mut monitor, 3, "rejected");
    assert_eq!(rejections_change(&cancel(&mut monitor, 23, 3)), None);
    assert_eq!(rejections_change(&cancel(&mut monitor, 24, 2)), None);
    let events = gate(&mut monitor, 3, "rejected");
    assert_eq!(
        rejections_change(&events),
        Some("2 -> 3 (by task.gated)".into())
    );
    // An accept ends it; a run of a task with no objective is no cancel's.
    gate(&mut monitor, 3, "accepted");
    gate(&mut monitor, 4, "rejected");
    assert_eq!(rejections_change(&cancel(&mut monitor, 25, 4)), None);
    // A resume ends the run and its objective: a cancel after says nothing.
    gate(&mut monitor, 4, "accepted");
    gate(&mut monitor, 3, "rejected");
    feed(
        &mut monitor,
        26,
        0,
        json!({"type": "mission.resumed", "id": 4}),
    );
    assert_eq!(rejections_change(&cancel(&mut monitor, 27, 3)), None);
}

/// Missions for `mission_idle` (objective 058): 1 and 3 take their work
/// from a backlog, 2 is owner work, 4 a backlog mission whose task stays
/// in work; each has one task (its id the mission's), assigned at event
/// 10 + id. Returns the events of the cancels of tasks 1, 2 and 3.
fn idle_world(monitor: &mut Monitor) -> Vec<i64> {
    for id in 1..=4 {
        feed(
            monitor,
            id,
            0,
            json!({"type": "mission.added", "id": id, "text": "m"}),
        );
        let objectives = if id == 2 {
            Value::Null
        } else {
            json!({"backlog": "b", "resident": "r"})
        };
        feed(
            monitor,
            5 + id,
            0,
            json!({"type": "mission.configured", "id": id, "accept": "gate",
                   "objectives": objectives}),
        );
        feed(
            monitor,
            10 + id,
            0,
            json!({"type": "task.assigned", "id": id, "mission_id": id, "agent_id": "a"}),
        );
    }
    feed(
        monitor,
        20,
        0,
        json!({"type": "mission.closed", "id": 3, "state": "done"}),
    );
    [1, 2, 3]
        .into_iter()
        .map(|id| {
            feed(
                monitor,
                20 + id,
                1_000 * id,
                json!({"type": "task.cancelled", "id": id}),
            );
            20 + id
        })
        .collect()
}

fn read_idle(monitor: &Monitor, now: i64) -> Vec<Event> {
    let mut out = Vec::new();
    monitor.read_idle(now, &mut out);
    out
}

/// Objective 058 (a), (c): a backlog mission with no task in work fires
/// once, at the reading the bound has passed since its last task ended;
/// owner work, a closed mission and one with a task in work do not.
#[test]
fn a_backlog_mission_without_work_past_the_bound_is_one_alert() {
    let mut monitor = monitor();
    let cancels = idle_world(&mut monitor);
    assert!(
        read_idle(&monitor, 1_000 + 900_000 - 1).is_empty(),
        "not before the bound"
    );
    let fired = read_idle(&monitor, 1_000 + 900_000);
    assert_eq!(fires(&fired), ["mission_idle:1:21"], "{fired:?}");
    let Event::Fire {
        subject,
        evidence,
        text,
        notice,
        ..
    } = &fired[0]
    else {
        panic!("a fire");
    };
    assert_eq!(subject, "mission #1");
    assert_eq!(evidence["mission"], 1);
    assert_eq!(evidence["since_ms"], 1_000);
    assert_eq!(evidence["event_id"], cancels[0]);
    assert_eq!(
        text,
        "mission #1 has had no task in work for 15 min since its last task ended: its objective backlog has nothing open to assign"
    );
    assert!(!notice, "an alert: Needs you");
    commit(&mut monitor, &fired);
    assert!(
        read_idle(&monitor, 10_000_000).is_empty(),
        "once while open"
    );
}

/// Objective 058 (b): the mission's next assignment clears it, naming
/// that record, and so does its close; the bound starts again at the
/// next task's end.
#[test]
fn a_missions_next_task_or_its_close_clears_its_idle_alert() {
    let mut monitor = monitor();
    idle_world(&mut monitor);
    let fired = read_idle(&monitor, 2_000_000);
    commit(&mut monitor, &fired);
    let assigned = feed(
        &mut monitor,
        30,
        0,
        json!({"type": "task.assigned", "id": 5, "mission_id": 1, "agent_id": "a"}),
    );
    let cleared = decided(&monitor, assigned);
    assert!(
        matches!(&cleared[..], [.., Event::Clear { key, evidence }]
            if key == "mission_idle:1:21" && evidence["event_id"] == 30),
        "{cleared:?}"
    );
    commit(&mut monitor, &cleared);
    assert!(read_idle(&monitor, 9_000_000).is_empty(), "a task in work");
    feed(
        &mut monitor,
        31,
        3_000_000,
        json!({"type": "task.cancelled", "id": 5}),
    );
    let again = read_idle(&monitor, 3_000_000 + 900_000);
    assert_eq!(fires(&again), ["mission_idle:1:31"]);
    commit(&mut monitor, &again);
    let closed = feed(
        &mut monitor,
        32,
        0,
        json!({"type": "mission.closed", "id": 1, "state": "done"}),
    );
    let cleared = decided(&monitor, closed);
    assert!(
        cleared
            .iter()
            .any(|event| matches!(event, Event::Clear { key, evidence }
            if key == "mission_idle:1:31" && evidence["event_id"] == 32)),
        "{cleared:?}"
    );
}

/// Objective 099: a mission the owner paused fires no `mission_idle`,
/// however long it has had no task in work; a pause clears an open one,
/// naming the `mission.paused` record; the owner's resume starts the
/// idle time again from its own record.
#[test]
fn a_paused_mission_fires_no_idle_alert_and_its_pause_clears_one() {
    let mut monitor = monitor();
    idle_world(&mut monitor);
    // Mission 4 has a task in work; cancel it, then pause it before
    // the bound: it never fires, past the bound or long after.
    feed(
        &mut monitor,
        24,
        4_000,
        json!({"type": "task.cancelled", "id": 4}),
    );
    let paused = feed(
        &mut monitor,
        25,
        5_000,
        json!({"type": "mission.paused", "id": 4, "reason": "owner hold"}),
    );
    assert!(
        decided(&monitor, paused).is_empty(),
        "nothing open to clear"
    );
    let fired = read_idle(&monitor, 50_000_000);
    assert_eq!(
        fires(&fired),
        ["mission_idle:1:21"],
        "mission 1 is idle, paused mission 4 is not: {fired:?}"
    );
    commit(&mut monitor, &fired);
    // Mission 1's open alert clears at its pause, naming the record.
    let pause = feed(
        &mut monitor,
        40,
        60_000_000,
        json!({"type": "mission.paused", "id": 1, "reason": null}),
    );
    let cleared = decided(&monitor, pause);
    assert!(
        matches!(&cleared[..], [Event::Clear { key, evidence }]
            if key == "mission_idle:1:21" && evidence["event_id"] == 40
                && evidence["record"] == "mission.paused"),
        "{cleared:?}"
    );
    commit(&mut monitor, &cleared);
    assert!(read_idle(&monitor, 90_000_000).is_empty(), "both paused");
    // The resume of mission 4: idle again from the unpause, not from
    // its last task's end.
    feed(
        &mut monitor,
        41,
        100_000_000,
        json!({"type": "mission.unpaused", "id": 4, "pause_event": 25}),
    );
    assert!(read_idle(&monitor, 100_000_000 + 900_000 - 1).is_empty());
    let again = read_idle(&monitor, 100_000_000 + 900_000);
    assert_eq!(fires(&again), ["mission_idle:4:41"], "{again:?}");
}

/// Objective 058: `SPAWN_ALERT_MISSION_IDLE_SECS` is 900 s by default,
/// and 0 turns the alert off.
#[test]
fn the_idle_bound_defaults_to_fifteen_minutes_and_zero_disables_it() {
    if std::env::var_os("SPAWN_ALERT_MISSION_IDLE_SECS").is_none() {
        assert_eq!(super::Settings::from_env().0.mission_idle_ms, 900_000);
    }
    assert_eq!(settings().mission_idle_ms, 900_000);
    let mut off = Monitor::with(Settings {
        mission_idle_ms: 0,
        ..settings()
    });
    idle_world(&mut off);
    assert!(read_idle(&off, i64::MAX / 2).is_empty(), "disabled");
}

/// Objective 058 after a restart: an open alert read back fires nothing
/// again, and the next assignment still clears it.
#[test]
fn a_restart_keeps_a_mission_idle_alert_one_alert() {
    let mut restarted = monitor();
    idle_world(&mut restarted);
    restarted.known.insert(
        "mission_idle:1:21".to_string(),
        Row {
            kind: "mission_idle".to_string(),
            subject: "mission #1".to_string(),
            state: "open".to_string(),
            evidence: json!({"mission": 1, "since_ms": 1_000, "event_id": 21}),
            fired_event_id: 21,
            fired_at_ms: 0,
        },
    );
    assert!(read_idle(&restarted, 5_000_000).is_empty());
    let assigned = feed(
        &mut restarted,
        40,
        0,
        json!({"type": "task.assigned", "id": 6, "mission_id": 1, "agent_id": "a"}),
    );
    let cleared = decided(&restarted, assigned);
    assert!(
        cleared
            .iter()
            .any(|event| matches!(event, Event::Clear { key, .. } if key == "mission_idle:1:21")),
        "{cleared:?}"
    );
}

#[test]
fn a_halt_is_a_notice_and_an_alert_and_a_resume_clears_it() {
    let mut monitor = monitor();
    feed(
        &mut monitor,
        1,
        0,
        json!({"type": "mission.added", "id": 4, "text": "m"}),
    );
    let halted = feed(
        &mut monitor,
        2,
        0,
        json!({"type": "mission.halted", "id": 4, "reason": "three rejections"}),
    );
    assert_eq!(fires(&halted), ["mission_state:4:2", "mission_halted:4:2"]);
    let Event::Fire {
        evidence, notice, ..
    } = &halted[1]
    else {
        panic!("a fire");
    };
    assert_eq!(evidence["reason"], "three rejections");
    assert!(!notice);
    commit(&mut monitor, &halted);

    let resumed = feed(
        &mut monitor,
        3,
        0,
        json!({"type": "mission.resumed", "id": 4}),
    );
    let cleared = decided(&monitor, resumed);
    assert_eq!(cleared.len(), 2, "{cleared:?}");
    assert!(matches!(cleared[1], Event::Clear { ref key, .. } if key == "mission_halted:4:2"));
    let Event::Clear { evidence, .. } = &cleared[1] else {
        panic!("a clear");
    };
    assert_eq!(evidence["event_id"], 3);
}

#[test]
fn source_moved_clear_clears_open_mission_halted_alert() {
    let mut m = monitor();
    feed(
        &mut m,
        1,
        0,
        json!({"type": "mission.added", "id": 1, "text": "m"}),
    );
    let h = feed(
        &mut m,
        2,
        0,
        json!({"type": "mission.halted", "id": 1, "reason": "main"}),
    );
    commit(&mut m, &h);
    assert!(m.is_open("mission_halted:1:2") && m.missions[&1].halted.is_some());
    let empty = feed(&mut m, 3, 0, json!({"type": "source.moved", "clear": []}));
    assert!(decided(&m, empty).is_empty() && m.is_open("mission_halted:1:2"));
    let moved = feed(&mut m, 4, 0, json!({"type": "source.moved", "clear": [1]}));
    let cleared = decided(&m, moved);
    assert_eq!(cleared.len(), 1, "{cleared:?}");
    let Event::Clear { key, evidence } = &cleared[0] else {
        panic!("clear")
    };
    assert_eq!(key, "mission_halted:1:2");
    assert_eq!(*evidence, json!({"event_id": 4, "record": "source.moved"}));
    assert!(m.missions[&1].halted.is_none());
}

#[test]
fn reconcile_mission_halted_clears_stale_and_mission_closed_clears_live() {
    let mut m = monitor();
    for id in [1_i64, 2, 3, 4] {
        feed(
            &mut m,
            id,
            1_000,
            json!({"type": "mission.added", "id": id, "text": format!("m{id}")}),
        );
    }
    // Mission 1: halted then un-halted via mirror (simulating startup state).
    let h1 = feed(
        &mut m,
        10,
        1_000,
        json!({"type": "mission.halted", "id": 1, "reason": "main_moved"}),
    );
    commit(&mut m, &h1);
    m.missions.get_mut(&1).unwrap().halted = None;

    // Mission 2: halted then closed via mirror.
    let h2 = feed(
        &mut m,
        20,
        1_000,
        json!({"type": "mission.halted", "id": 2, "reason": "three_rejections"}),
    );
    commit(&mut m, &h2);
    m.missions.get_mut(&2).unwrap().state = "done".to_string();
    m.missions.get_mut(&2).unwrap().closed_event = Some(25);

    // Mission 3: open alert whose mission is absent from self.missions.
    let h3 = feed(
        &mut m,
        30,
        1_000,
        json!({"type": "mission.halted", "id": 3, "reason": "stale"}),
    );
    commit(&mut m, &h3);
    m.missions.remove(&3);

    // Mission 4: genuinely still active & halted.
    let h4 = feed(
        &mut m,
        40,
        1_000,
        json!({"type": "mission.halted", "id": 4, "reason": "still_halted"}),
    );
    commit(&mut m, &h4);

    let mut out = Vec::new();
    m.reconcile_mission_halted(5_000, &mut out);
    let cleared = decided(&m, out);
    let cleared_keys: BTreeSet<String> = cleared
        .iter()
        .filter_map(|e| match e {
            Event::Clear { key, .. } => Some(key.clone()),
            _ => None,
        })
        .collect();
    assert!(cleared_keys.contains("mission_halted:1:10"));
    assert!(cleared_keys.contains("mission_halted:2:20"));
    assert!(cleared_keys.contains("mission_halted:3:30"));
    assert!(!cleared_keys.contains("mission_halted:4:40"));
    commit(&mut m, &cleared);
    assert!(!m.is_open("mission_halted:1:10"));
    assert!(!m.is_open("mission_halted:2:20"));
    assert!(!m.is_open("mission_halted:3:30"));
    assert!(m.is_open("mission_halted:4:40"));

    // Live mission.closed on mission 4 also clears its open mission_halted alert.
    let closed4 = feed(
        &mut m,
        50,
        6_000,
        json!({"type": "mission.closed", "id": 4, "state": "done"}),
    );
    let live_cleared = decided(&m, closed4);
    assert!(
        live_cleared
            .iter()
            .any(|e| matches!(e, Event::Clear { key, .. } if key == "mission_halted:4:40")),
        "mission.closed must clear open mission_halted: {live_cleared:?}"
    );
}

/// What a restart reads again: an open halt of record 20, then the
/// records of the history in order. A resume older than the halt, a
/// good drill older than the failed one, an `up` older than its `down`
/// clear nothing; a later one clears.
#[test]
fn a_record_older_than_an_alerts_own_clears_nothing() {
    let mut monitor = monitor();
    let open = |kind: &str, subject: &str, evidence: Value| super::state::Row {
        kind: kind.to_string(),
        subject: subject.to_string(),
        state: "open".to_string(),
        evidence,
        fired_event_id: 100,
        fired_at_ms: 0,
    };
    monitor.known.insert(
        "mission_halted:4:20".into(),
        open("mission_halted", "mission #4", json!({"event_id": 20})),
    );
    monitor.known.insert(
        "drill_failed:30".into(),
        open("drill_failed", "drill", json!({"event_id": 30})),
    );
    monitor.known.insert(
        "judge_down:40".into(),
        open("judge_down", "jev", json!({"event_id": 40})),
    );
    feed(
        &mut monitor,
        1,
        0,
        json!({"type": "mission.added", "id": 4, "text": "m"}),
    );
    for (event_id, record) in [
        (15, json!({"type": "mission.resumed", "id": 4})),
        (
            25,
            json!({"type": "backup.verified", "ok": true, "key": "old"}),
        ),
        (
            30,
            json!({"type": "backup.verified", "ok": false, "key": "same"}),
        ),
        (
            35,
            json!({"type": "host.judge", "judge": "jev", "state": "up"}),
        ),
    ] {
        let events = feed(&mut monitor, event_id, 0, record);
        let cleared: Vec<Event> = decided(&monitor, events)
            .into_iter()
            .filter(|event| matches!(event, Event::Clear { .. }))
            .collect();
        assert!(cleared.is_empty(), "record {event_id} cleared {cleared:?}");
    }
    for (event_id, record, key) in [
        (
            50,
            json!({"type": "mission.resumed", "id": 4}),
            "mission_halted:4:20",
        ),
        (
            51,
            json!({"type": "backup.verified", "ok": true, "key": "new"}),
            "drill_failed:30",
        ),
        (
            52,
            json!({"type": "host.judge", "judge": "jev", "state": "up"}),
            "judge_down:40",
        ),
    ] {
        let events = feed(&mut monitor, event_id, 0, record);
        let cleared = decided(&monitor, events);
        assert!(
            cleared
                .iter()
                .any(|event| matches!(event, Event::Clear { key: at, evidence }
                    if at == key && evidence["event_id"] == event_id)),
            "record {event_id} clears {key}: {cleared:?}"
        );
    }
}

/// A reading-borne clear: a reading at or after the one the alert fired
/// on, or, when the alert names none, after its firing.
#[test]
fn a_reading_clears_only_after_the_reading_it_fired_on() {
    let row = |evidence: Value, fired_at_ms: i64| super::state::Row {
        kind: "memory_low".to_string(),
        subject: "host".to_string(),
        state: "open".to_string(),
        evidence,
        fired_event_id: 7,
        fired_at_ms,
    };
    let fired = row(json!({"reading_ms": 1_000}), 1_200);
    assert!(!super::record::after(
        &fired,
        &json!({"reading_ms": 900}),
        5_000
    ));
    assert!(super::record::after(
        &fired,
        &json!({"reading_ms": 1_500}),
        5_000
    ));
    let unnamed = row(json!({}), 1_200);
    assert!(!super::record::after(&unnamed, &json!({}), 1_100));
    assert!(super::record::after(&unnamed, &json!({}), 1_300));
    // An event names the order whatever the clocks say.
    let record = row(json!({"event_id": 9}), 0);
    assert!(!super::record::after(
        &record,
        &json!({"event_id": 9, "reading_ms": 9_999}),
        0
    ));
    assert!(super::record::after(&record, &json!({"event_id": 10}), 0));
}

#[test]
fn a_restarted_loop_reads_its_alerts_back_and_fires_nothing_twice() {
    let mut monitor = monitor();
    feed(
        &mut monitor,
        1,
        0,
        json!({"type": "mission.added", "id": 4, "text": "m"}),
    );
    let events = feed(
        &mut monitor,
        2,
        0,
        json!({"type": "mission.halted", "id": 4, "reason": "halted"}),
    );
    let recorded = decided(&monitor, events);
    commit(&mut monitor, &recorded);
    // The restart: the same records are read again with the keys the
    // store holds; the decision may repeat, but nothing is recorded.
    let replayed = feed(
        &mut monitor,
        2,
        0,
        json!({"type": "mission.halted", "id": 4, "reason": "halted"}),
    );
    assert!(decided(&monitor, replayed).is_empty());
    // And the open alert is still known, so a quiet re-reading of a
    // threshold does not fire it again.
    assert!(monitor.is_open("mission_halted:4:2"));
}

/// A `task.gated` of task 7 (mission 4), at the revision the integrator
/// writes (a rejection bumps the task's), naming the scenarios main is
/// red on.
fn red_gated(verdict: &str, revision: i64, red: &[&str]) -> Value {
    let mut record = json!({"type": "task.gated", "id": 7, "verdict": verdict,
                            "revision": revision,
                            "base": "0123abcd4567ef890123abcd4567ef890123abcd"});
    if !red.is_empty() {
        record["main_red_scenarios"] = json!(red);
    }
    record
}

/// `scenario_red`: once per mission and scenario while red, even when
/// two gatings naming it are read in one batch; a rejection clears
/// nothing (it may come before the base phase), nor does another
/// mission's acceptance; an accepted gating that no longer names it
/// clears it, and only it.
#[test]
fn main_red_on_a_scenario_is_one_alert_until_an_accepted_gate_clears_it() {
    let mut monitor = monitor();
    feed(
        &mut monitor,
        10,
        0,
        json!({"type": "task.assigned", "id": 7, "mission_id": 4, "agent_id": "a"}),
    );
    let first = feed(&mut monitor, 11, 0, red_gated("accepted", 0, &["046.sh"]));
    assert!(
        fires(&first).contains(&"scenario_red:4:046.sh:11"),
        "{first:?}"
    );
    // Not committed yet: the same batch reads a second gating.
    let second = feed(
        &mut monitor,
        12,
        0,
        red_gated("rejected", 0, &["046.sh", "047.sh"]),
    );
    let red: Vec<&str> = fires(&second)
        .into_iter()
        .filter(|key| key.starts_with("scenario_red:"))
        .collect();
    assert_eq!(red, ["scenario_red:4:047.sh:12"], "{second:?}");
    commit(&mut monitor, &first);
    commit(&mut monitor, &second);
    let Event::Fire {
        evidence,
        notice,
        text,
        ..
    } = first
        .iter()
        .find(|event| event.key() == "scenario_red:4:046.sh:11")
        .expect("the fire")
    else {
        panic!("a fire")
    };
    assert!(!notice, "a condition, not a notice");
    // Issue #71 (B): an observation, by which gate on which base.
    assert_eq!(
        text,
        "mission #4: task #7's gate found main red on 046.sh (base 0123abcd): solved on an \
             ancestor of the base, unsolved on it"
    );
    assert_eq!(evidence["task"], 7);
    assert_eq!(evidence["base"], "0123abcd4567ef890123abcd4567ef890123abcd");
    assert_eq!(evidence["scenario"], "046.sh");
    assert_eq!(evidence["mission"], 4);
    // Another mission's accepted gate is no word on mission 4's main.
    feed(
        &mut monitor,
        30,
        0,
        json!({"type": "task.assigned", "id": 8, "mission_id": 5, "agent_id": "b"}),
    );
    let elsewhere = feed(
        &mut monitor,
        31,
        0,
        json!({"type": "task.gated", "id": 8, "verdict": "accepted", "revision": 0, "base": "c"}),
    );
    assert!(
        !elsewhere
            .iter()
            .any(|event| matches!(event, Event::Clear { .. })),
        "{elsewhere:?}"
    );
    let rejected = feed(&mut monitor, 13, 0, red_gated("rejected", 1, &[]));
    assert!(
        !rejected
            .iter()
            .any(|event| matches!(event, Event::Clear { .. })),
        "{rejected:?}"
    );
    let accepted = feed(&mut monitor, 14, 0, red_gated("accepted", 2, &["047.sh"]));
    let cleared: Vec<&str> = accepted
        .iter()
        .filter(|event| matches!(event, Event::Clear { .. }))
        .map(Event::key)
        .collect();
    assert_eq!(cleared, ["scenario_red:4:046.sh:11"], "{accepted:?}");
    commit(&mut monitor, &accepted);
    assert!(monitor.is_open("scenario_red:4:047.sh:12"));
}

/// `task_parked` (sync/design-load-sensitive-bound.md): the bound's
/// parking fires it once per task, naming the pushed commit, each
/// scenario's root-fix owner and the release command; `no_room` and
/// `stale` leave it open, and the task's release clears it, naming who
/// and why. Parked again after: a new alert, which a later verdict
/// clears; parked again and cancelled: the cancel clears it.
#[test]
#[allow(clippy::too_many_lines)]
fn a_parked_task_is_an_alert_until_released_judged_or_ended() {
    let mut monitor = monitor();
    feed(
        &mut monitor,
        10,
        0,
        json!({"type": "task.assigned", "id": 7, "mission_id": 4, "agent_id": "a"}),
    );
    let parked = || {
        json!({"type": "task.gated", "id": 7, "revision": 0, "verdict": "host_fault",
               "evidence": "load_sensitive_parked", "pushed": "ab".repeat(20),
               "sensitive": ["099.sh", "046.sh"], "parked": true, "escalate": true,
               "owners": [{"scenario": "099.sh", "owner": "rev-f"},
                          {"scenario": "046.sh", "owner": null}]})
    };
    let first = feed(&mut monitor, 11, 0, parked());
    assert_eq!(fires(&first), ["task_parked:7:11"]);
    let Event::Fire {
        subject,
        evidence,
        text,
        notice,
        ..
    } = &first[0]
    else {
        panic!("{first:?}");
    };
    assert_eq!(subject, "task #7");
    assert!(!notice, "it needs a person");
    assert_eq!(
        evidence["command"],
        "spawn task release --id 7 --reason <why>"
    );
    assert_eq!(evidence["mission"], 4);
    assert_eq!(evidence["scenarios"], json!(["099.sh", "046.sh"]));
    for wanted in [
        "task #7 (mission #4)",
        "pushed commit abababababab",
        "099.sh (root fix: rev-f)",
        "046.sh (no root-fix owner named in scenario-owners)",
        "spawn task release --id 7",
    ] {
        assert!(text.contains(wanted), "{wanted:?} in {text}");
    }
    commit(&mut monitor, &first);
    assert!(
        fires(&feed(&mut monitor, 12, 0, parked())).is_empty(),
        "one per task"
    );
    for verdict in ["no_room", "stale"] {
        let kept = feed(
            &mut monitor,
            13,
            0,
            json!({"type": "task.gated", "id": 7, "revision": 0, "verdict": verdict}),
        );
        assert!(
            !decided(&monitor, kept)
                .iter()
                .any(|event| event.key().starts_with("task_parked:")),
            "{verdict} judges nothing"
        );
    }
    let released = feed(
        &mut monitor,
        14,
        0,
        json!({"type": "task.released", "id": 7, "by": "ckl", "reason": "099 fixed"}),
    );
    let released = decided(&monitor, released);
    let [Event::Clear { key, evidence }] = released.as_slice() else {
        panic!("{released:?}");
    };
    assert_eq!(key, "task_parked:7:11");
    assert_eq!(
        *evidence,
        json!({"event_id": 14, "record": "task.released", "by": "ckl", "reason": "099 fixed"})
    );
    commit(&mut monitor, &released);
    // Another task's release, or a release with none open, clears nothing.
    let none = feed(
        &mut monitor,
        15,
        0,
        json!({"type": "task.released", "id": 7, "by": "ckl", "reason": "again"}),
    );
    assert!(decided(&monitor, none).is_empty());

    let second = feed(&mut monitor, 16, 0, parked());
    assert_eq!(
        fires(&second),
        ["task_parked:7:16"],
        "parked again: a new alert"
    );
    commit(&mut monitor, &second);
    let judged = feed(
        &mut monitor,
        17,
        0,
        json!({"type": "task.gated", "id": 7, "revision": 0, "verdict": "rejected"}),
    );
    let judged = decided(&monitor, judged);
    assert!(
        judged.iter().any(|event| matches!(event,
            Event::Clear { key, evidence }
                if key == "task_parked:7:16" && evidence["verdict"] == "rejected")),
        "{judged:?}"
    );
    commit(&mut monitor, &judged);
    let third = feed(&mut monitor, 18, 0, parked());
    commit(&mut monitor, &third);
    let cancelled = feed(
        &mut monitor,
        19,
        0,
        json!({"type": "task.cancelled", "id": 7}),
    );
    assert!(
        decided(&monitor, cancelled)
            .iter()
            .any(|event| matches!(event,
            Event::Clear { key, evidence }
                if key == "task_parked:7:18" && evidence["record"] == "task.cancelled")),
        "the task's end clears it"
    );
    let mut monitor = monitor_parked(parked());
    let over = feed(
        &mut monitor,
        21,
        0,
        json!({"type": "task.over_budget", "id": 7, "reason": "r"}),
    );
    assert!(
        decided(&monitor, over)
            .iter()
            .any(|event| event.key() == "task_parked:7:20"),
        "over budget ends it too"
    );
}

/// A monitor that knows task 7 of mission 4, parked by `record` (event 20).
fn monitor_parked(record: Value) -> Monitor {
    let mut monitor = monitor();
    feed(
        &mut monitor,
        10,
        0,
        json!({"type": "task.assigned", "id": 7, "mission_id": 4, "agent_id": "a"}),
    );
    let parked = feed(&mut monitor, 20, 0, record);
    commit(&mut monitor, &parked);
    monitor
}

/// `validator_defect` (review-fix-gate.md F1 and N1): a task's gate that
/// ended on one opens it once per mission and scenario, and the
/// mission's next verdict clears it; an owner's accepted landing that
/// names one opens one for its source, naming the missions it moves,
/// which a verdict that says nothing of the scenario leaves open and a
/// gate naming it `quarantined` clears (objective 056).
#[test]
fn a_validator_defect_is_an_alert_until_judged_again_or_quarantined() {
    let mut monitor = monitor();
    feed(
        &mut monitor,
        10,
        0,
        json!({"type": "task.assigned", "id": 7, "mission_id": 4, "agent_id": "a"}),
    );
    let defect = |revision: i64| {
        json!({"type": "task.gated", "id": 7, "verdict": "host_fault", "revision": revision,
               "base": "b", "evidence": "validator_defect",
               "validator_defects": ["028.sh"],
               "fact": {"scenario": "028.sh", "on": "candidate and base"}})
    };
    let first = feed(&mut monitor, 11, 0, defect(0));
    assert_eq!(
        fires(&first)
            .into_iter()
            .filter(|key| key.starts_with("validator_defect:"))
            .collect::<Vec<_>>(),
        ["validator_defect:4:028.sh:11"],
        "{first:?}"
    );
    commit(&mut monitor, &first);
    let again = feed(&mut monitor, 12, 0, defect(0));
    assert!(
        !fires(&again)
            .iter()
            .any(|key| key.starts_with("validator_defect:")),
        "once while open: {again:?}"
    );
    commit(&mut monitor, &again);
    // The owner's landing accepted without 028.sh and 031.sh: its own
    // alert for mission 4 (and mission 9, which it moved too).
    let moved = feed(
        &mut monitor,
        13,
        0,
        json!({"type": "source.moved", "source": "/s", "request": 77, "from": "b",
               "to": "c", "missions": [4, 9], "verdict": "accepted",
               "validator_defects": ["028.sh"]}),
    );
    assert_eq!(
        fires(&moved),
        ["validator_defect:/s:028.sh:13"],
        "{moved:?}"
    );
    commit(&mut monitor, &moved);
    // The mission's next verdict clears the task's, not the owner's.
    let judged = feed(
        &mut monitor,
        14,
        0,
        json!({"type": "task.gated", "id": 7, "verdict": "accepted", "revision": 0,
               "base": "c"}),
    );
    let cleared: Vec<&str> = judged
        .iter()
        .filter(|event| matches!(event, Event::Clear { .. }))
        .map(Event::key)
        .collect();
    assert_eq!(cleared, ["validator_defect:4:028.sh:11"], "{judged:?}");
    commit(&mut monitor, &judged);
    assert!(monitor.is_open("validator_defect:/s:028.sh:13"));
    // A gate of mission 4 that names 028.sh quarantined: the owner chose.
    let quarantined = feed(
        &mut monitor,
        15,
        0,
        json!({"type": "task.gated", "id": 7, "verdict": "rejected", "revision": 0,
               "base": "c", "quarantined": ["028.sh"]}),
    );
    let cleared: Vec<&str> = quarantined
        .iter()
        .filter(|event| matches!(event, Event::Clear { .. }))
        .map(Event::key)
        .collect();
    assert_eq!(
        cleared,
        ["validator_defect:/s:028.sh:13"],
        "{quarantined:?}"
    );
    let Some(Event::Clear { evidence, .. }) = quarantined
        .iter()
        .find(|event| matches!(event, Event::Clear { .. }))
    else {
        panic!("a clear");
    };
    assert_eq!(evidence["cause"], "quarantined");
    assert_eq!(evidence["event_id"], 15);
}

/// The clearings of `validator_defect` (objective 056) and the evidence
/// each names.
fn clears_of(events: &[Event]) -> Vec<(String, Value, Value)> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Clear { key, evidence } => Some((
                key.clone(),
                evidence["cause"].clone(),
                evidence["event_id"].clone(),
            )),
            Event::Fire { .. } | Event::Update { .. } => None,
        })
        .collect()
}

/// A monitor that knows missions 1 and 2 (open) and 3 (closed), and a
/// task of each of 1 and 2 (tasks 1 and 2).
fn three_missions() -> Monitor {
    let mut monitor = monitor();
    for id in 1..=3 {
        feed(
            &mut monitor,
            id,
            0,
            json!({"type": "mission.added", "id": id, "text": "m"}),
        );
    }
    feed(
        &mut monitor,
        4,
        0,
        json!({"type": "mission.closed", "id": 3, "state": "done"}),
    );
    for id in 1..=2 {
        feed(
            &mut monitor,
            4 + id,
            0,
            json!({"type": "task.assigned", "id": id, "mission_id": id, "agent_id": "a"}),
        );
    }
    monitor
}

fn landing(missions: &[i64], defects: &[&str]) -> Value {
    json!({"type": "source.moved", "source": "/s", "request": 9, "from": "b", "to": "c",
           "missions": missions, "verdict": "accepted", "validator_defects": defects})
}

/// Objective 056 (b): an owner landing's defect is one alert per source
/// and scenario, naming the moved missions that are open; none when
/// none is; a second landing of the same source and scenario fires
/// nothing new.
#[test]
fn an_owner_landings_defect_is_one_alert_per_source_about_open_missions() {
    let mut monitor = three_missions();
    let moved = feed(&mut monitor, 10, 0, landing(&[1, 2, 3], &["v1.sh"]));
    let fired: Vec<(&str, &str, &Value, String)> = moved
        .iter()
        .filter_map(|event| match event {
            Event::Fire {
                key,
                subject,
                evidence,
                text,
                ..
            } => Some((key.as_str(), subject.as_str(), evidence, text.clone())),
            Event::Clear { .. } | Event::Update { .. } => None,
        })
        .collect();
    assert_eq!(fired.len(), 1, "{moved:?}");
    let (key, subject, evidence, text) = &fired[0];
    assert_eq!(*key, "validator_defect:/s:v1.sh:10");
    assert_eq!(*subject, "/s (mission #1, mission #2)");
    assert_eq!(evidence["missions"], json!([1, 2]));
    assert_eq!(evidence["source"], "/s");
    assert_eq!(evidence["owner"], true);
    assert_eq!(evidence["request"], 9);
    assert!(
        text.contains("mission #1, mission #2") && !text.contains("#3"),
        "{text}"
    );
    commit(&mut monitor, &moved);
    let again = feed(&mut monitor, 11, 0, landing(&[2], &["v1.sh"]));
    assert!(fires(&again).is_empty(), "{again:?}");
    let closed_only = feed(&mut monitor, 12, 0, landing(&[3], &["v0.sh"]));
    assert!(fires(&closed_only).is_empty(), "{closed_only:?}");
    // A task's defect stays one per mission.
    let task = feed(
        &mut monitor,
        13,
        0,
        json!({"type": "task.gated", "id": 1, "verdict": "host_fault",
               "evidence": "validator_defect", "validator_defects": ["v1.sh"]}),
    );
    assert_eq!(fires(&task), ["validator_defect:1:v1.sh:13"]);
}

/// Objective 056 (c): a gating of a mission it names clears it when the
/// scenario passed (`passed`, `reused`) or left the gate directory
/// (`scenario_names` without it); one that holds it and passed nothing
/// of it leaves it; a later landing of the source that passed it clears
/// it; closing every mission it names clears it, one of two does not.
#[test]
fn a_validator_defect_clears_once_passed_gone_or_its_missions_closed() {
    let mut monitor = three_missions();
    let moved = feed(
        &mut monitor,
        10,
        0,
        landing(&[1, 2], &["v2.sh", "v3.sh", "v4.sh"]),
    );
    commit(&mut monitor, &moved);
    let gated = feed(
        &mut monitor,
        11,
        0,
        json!({"type": "task.gated", "id": 1, "verdict": "rejected",
               "scenario_names": ["o.sh", "v2.sh", "v3.sh", "v4.sh"],
               "passed": ["o.sh", "v2.sh"], "reused": ["v3.sh"]}),
    );
    let mut cleared = clears_of(&gated);
    cleared.sort_by(|left, right| left.0.cmp(&right.0));
    assert_eq!(
        cleared,
        [
            (
                "validator_defect:/s:v2.sh:10".to_string(),
                json!("passed"),
                json!(11)
            ),
            (
                "validator_defect:/s:v3.sh:10".to_string(),
                json!("passed"),
                json!(11)
            ),
        ]
    );
    commit(&mut monitor, &gated);
    let gone = feed(
        &mut monitor,
        12,
        0,
        json!({"type": "task.gated", "id": 2, "verdict": "rejected",
               "scenario_names": ["o.sh", "v2.sh"]}),
    );
    assert_eq!(
        clears_of(&gone),
        [(
            "validator_defect:/s:v4.sh:10".to_string(),
            json!("gone"),
            json!(12)
        )]
    );
    commit(&mut monitor, &gone);

    // Passed in a later landing of the source.
    let moved = feed(&mut monitor, 13, 0, landing(&[1, 2], &["v5.sh", "v6.sh"]));
    commit(&mut monitor, &moved);
    let mut passed = landing(&[1], &[]);
    passed["passed"] = json!(["v6.sh"]);
    let relanded = feed(&mut monitor, 14, 0, passed);
    assert_eq!(
        clears_of(&relanded),
        [(
            "validator_defect:/s:v6.sh:13".to_string(),
            json!("passed"),
            json!(14)
        )]
    );
    commit(&mut monitor, &relanded);
    // Closed: one of two leaves it, both clear it.
    let one = feed(
        &mut monitor,
        15,
        0,
        json!({"type": "mission.closed", "id": 1, "state": "done"}),
    );
    assert!(clears_of(&one).is_empty(), "{one:?}");
    let both = feed(
        &mut monitor,
        16,
        0,
        json!({"type": "mission.closed", "id": 2, "state": "done"}),
    );
    assert_eq!(
        clears_of(&both),
        [(
            "validator_defect:/s:v5.sh:13".to_string(),
            json!("closed"),
            json!(16)
        )]
    );
    commit(&mut monitor, &both);
    assert!(decided(&monitor, both).is_empty(), "each clears once");
}

/// A restart that reads an open `scenario_red` back fires nothing again
/// for it, and still clears it at the accepted gating that no longer
/// names it.
#[test]
fn a_restart_keeps_main_red_one_alert() {
    // The restart: the open alert read back, with its evidence.
    let mut restarted = super::Monitor::with(settings());
    restarted.known.insert(
        "scenario_red:4:047.sh:12".to_string(),
        Row {
            kind: "scenario_red".to_string(),
            subject: "mission #4".to_string(),
            state: "open".to_string(),
            evidence: json!({"mission": 4, "scenario": "047.sh"}),
            fired_event_id: 12,
            fired_at_ms: 0,
        },
    );
    restarted.seed_red();
    feed(
        &mut restarted,
        20,
        0,
        json!({"type": "task.assigned", "id": 7, "mission_id": 4, "agent_id": "a"}),
    );
    let again = feed(&mut restarted, 21, 0, red_gated("rejected", 0, &["047.sh"]));
    assert!(
        !fires(&again)
            .iter()
            .any(|key| key.starts_with("scenario_red:")),
        "{again:?}"
    );
    let green = feed(&mut restarted, 22, 0, red_gated("accepted", 1, &[]));
    assert!(
        green.iter().any(
            |event| matches!(event, Event::Clear { key, .. } if key == "scenario_red:4:047.sh:12")
        ),
        "{green:?}"
    );
}

/// A restart that reads an open `message_not_taken` alert back: the
/// message, still not taken, fires nothing again; taken, it clears,
/// once. A message not due yet is pending, sets the step's next bound,
/// and fires once at it.
#[test]
fn a_restart_keeps_a_message_not_taken_one_alert() {
    let message = |id: i64, due: i64, not_taken: bool, taken: i64| {
        json!({"command_id": id, "agent_id": "agent_worker_a",
               "session_id": "session_worker_a", "action": "input",
               "created_at_ms": due - 120_000, "due_ms": due, "tracked": true,
               "not_taken": not_taken, "typed": true, "taken": taken,
               "taken_at_ms": if taken > 0 { json!(due) } else { Value::Null },
               "ended": false, "state": if taken > 0 { "taken" } else { "typed" }})
    };
    let mut restarted = super::Monitor::with(settings());
    restarted.known.insert(
        "message_not_taken:41".to_string(),
        Row {
            kind: "message_not_taken".to_string(),
            subject: "session_worker_a".to_string(),
            state: "open".to_string(),
            evidence: json!({"command": 41, "typed": true}),
            fired_event_id: 12,
            fired_at_ms: 0,
        },
    );
    assert_eq!(restarted.open_messages(), [41]);
    let still = json!({"now_ms": 500_000, "max_id": 42, "messages": [
        message(41, 121_000, true, 0), message(42, 610_000, false, 0)]});
    let mut out = Vec::new();
    restarted.messages(&still, &mut out);
    assert!(decided(&restarted, out).is_empty(), "not fired again");
    assert_eq!(restarted.messages_due, Some(610_000));
    assert_eq!(restarted.messages_after, 42);
    assert_eq!(
        restarted
            .pending
            .iter()
            .map(|(id, due)| (*id, *due))
            .collect::<Vec<_>>(),
        [(42, 610_000)]
    );
    assert_eq!(restarted.messages_since, 440_000);
    restarted.plan(500_000);
    assert_eq!(restarted.next_bound_ms, Some(610_000));

    let due = json!({"now_ms": 610_000, "max_id": 42, "messages": [
        message(41, 121_000, true, 1), message(42, 610_000, true, 0)]});
    let mut out = Vec::new();
    restarted.messages(&due, &mut out);
    let events = decided(&restarted, out);
    assert!(
        matches!(&events[..], [Event::Clear { key, evidence }, Event::Fire { key: fired, .. }]
            if key == "message_not_taken:41" && evidence["taken"] == 1
                && fired == "message_not_taken:42"),
        "{events:?}"
    );
    commit(&mut restarted, &events);
    let mut out = Vec::new();
    restarted.messages(&due, &mut out);
    assert!(decided(&restarted, out).is_empty(), "each once");
    assert!(restarted.pending.is_empty());
    assert_eq!(restarted.messages_due, None);
}

/// Issue #66 Part 1: transcript movement after typing suppresses a new
/// alert and leaves no pending bound. No movement, an unavailable count,
/// or an untyped message keeps the old firing behavior.
#[test]
fn transcript_movement_suppresses_only_a_typed_message_not_taken() {
    let message = |id: i64, typed: bool, read: Value, not_taken: bool| {
        json!({"command_id": id, "agent_id": "agent_worker_a",
               "session_id": "session_worker_a", "action": "input",
               "created_at_ms": 380_000, "due_ms": if not_taken { 500_000 } else { 610_000 },
               "tracked": true, "not_taken": not_taken, "typed": typed,
               "read_since_typed": read, "taken": 0, "ended": false,
               "state": if typed { "typed" } else { "recorded" }})
    };
    let mut monitor = monitor();
    let mut out = Vec::new();
    monitor.messages(
        &json!({"now_ms": 500_000, "max_id": 57, "messages": [
            message(50, true, json!(2), true),
            message(51, true, json!(0), true),
            message(52, false, json!(2), true),
            message(53, true, Value::Null, true),
            message(54, true, json!(2), false),
            message(55, true, json!(0), false),
            message(56, false, Value::Null, true),
            message(57, false, json!(2), false),
        ]}),
        &mut out,
    );
    assert_eq!(
        fires(&out),
        [
            "message_not_taken:51",
            "message_not_taken:52",
            "message_not_taken:53",
            "message_not_taken:56",
        ],
        "{out:?}"
    );
    assert_eq!(
        monitor.pending.keys().copied().collect::<Vec<_>>(),
        [51, 52, 53, 55, 56, 57],
        "moved messages 50 and 54 neither fire nor remain pending"
    );
}

/// For an open alert, transcript movement is the last clear rule: taken,
/// a later taking and the session's end all retain their evidence when
/// more than one is present. Zero or an untyped count clears nothing.
#[test]
fn transcript_movement_clears_an_open_alert_after_the_other_clear_rules() {
    let message =
        |id: i64, taken: i64, later_taken: Option<i64>, ended: bool, typed: bool, read: Value| {
            json!({"command_id": id, "agent_id": "agent_worker_a",
               "session_id": "session_worker_a", "action": "input",
               "created_at_ms": 380_000, "due_ms": 500_000, "tracked": true,
               "not_taken": taken == 0, "typed": typed, "read_since_typed": read,
               "taken": taken, "taken_at_ms": 500_001,
               "later_taken": later_taken, "later_taken_at_ms": 500_002,
               "ended": ended, "state": if ended { "ended" } else { "typed" }})
        };
    let mut monitor = monitor();
    for id in 60..=65 {
        monitor.known.insert(
            format!("message_not_taken:{id}"),
            Row {
                kind: "message_not_taken".to_string(),
                subject: "session_worker_a".to_string(),
                state: "open".to_string(),
                evidence: json!({"command": id}),
                fired_event_id: id,
                fired_at_ms: 0,
            },
        );
    }
    let mut out = Vec::new();
    monitor.messages(
        &json!({"now_ms": 500_000, "max_id": 65, "messages": [
            message(60, 2, Some(70), true, true, json!(2)),
            message(61, 0, Some(71), true, true, json!(2)),
            message(62, 0, None, true, true, json!(2)),
            message(63, 0, None, false, true, json!(2)),
            message(64, 0, None, false, true, json!(0)),
            message(65, 0, None, false, false, json!(2)),
        ]}),
        &mut out,
    );
    let clears = out
        .iter()
        .filter_map(|event| match event {
            Event::Clear { key, evidence } => Some((key.clone(), evidence.clone())),
            Event::Fire { .. } | Event::Update { .. } => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        clears,
        [
            (
                "message_not_taken:60".to_string(),
                json!({"taken": 2, "taken_at_ms": 500_001}),
            ),
            (
                "message_not_taken:61".to_string(),
                json!({"later_taken": 71, "taken_at_ms": 500_002}),
            ),
            (
                "message_not_taken:62".to_string(),
                json!({"ended": true, "state": "ended"}),
            ),
            (
                "message_not_taken:63".to_string(),
                json!({"read_since_typed": 2}),
            ),
        ],
        "{out:?}"
    );
}

/// A transient store failure leaves a message alert open. Its clear must
/// remain discoverable after the reading's watermark would otherwise have
/// advanced past the transcript event and its 60-second late-append
/// margin; the next pass retries the write and clears it once.
#[test]
fn a_transient_message_clear_failure_restores_its_reading_for_retry() {
    let mut monitor = monitor();
    let id = 66;
    let key = format!("message_not_taken:{id}");
    monitor.known.insert(
        key.clone(),
        Row {
            kind: "message_not_taken".to_string(),
            subject: "session_worker_a".to_string(),
            state: "open".to_string(),
            evidence: json!({"command": id}),
            fired_event_id: 12,
            fired_at_ms: 0,
        },
    );
    monitor.messages_since = 100_000;
    let reading = |now| {
        json!({"now_ms": now, "max_id": id, "messages": [
            {"command_id": id, "agent_id": "agent_worker_a",
             "session_id": "session_worker_a", "action": "input",
             "created_at_ms": 380_000, "due_ms": 500_000, "tracked": true,
             "not_taken": true, "typed": true, "read_since_typed": 1,
             "taken": 0, "ended": false, "state": "typed"}
        ]})
    };
    let mut out = Vec::new();
    monitor.messages(&reading(500_000), &mut out);
    assert!(matches!(&out[..], [Event::Clear { key: clear, .. }] if *clear == key));
    assert_eq!(monitor.messages_since, 440_000);
    assert_eq!(monitor.messages_due, None);

    let mut lines = Vec::new();
    monitor.flush_with(500_000, &out, &mut lines, |_record| {
        Err(spawn_core::port::StoreError::Unreachable(
            "connection reset".to_string(),
        ))
    });
    assert!(monitor.is_open(&key), "the failed clear stays open");
    assert_eq!(
        monitor.messages_since, 100_000,
        "the clearing event is inside the retry's window"
    );
    assert_eq!(monitor.messages_due, Some(500_000), "retry next pass");
    monitor.plan(500_000);
    assert_eq!(monitor.next_bound_ms, Some(500_000));

    let later = 500_000 + super::messages::MESSAGES_MARGIN_MS + 1_000;
    let mut retry = Vec::new();
    monitor.messages(&reading(later), &mut retry);
    assert!(matches!(&retry[..], [Event::Clear { key: clear, .. }] if *clear == key));
    let mut writes = 0;
    monitor.flush_with(later, &retry, &mut lines, |record| {
        writes += 1;
        assert_eq!(record["type"], "alert.cleared");
        assert_eq!(record["key"], json!(key));
        Ok(99)
    });
    assert_eq!(writes, 1);
    assert!(!monitor.is_open(&key), "the retry records the clear");
    assert!(lines.iter().any(|line| line.contains("connection reset")));
}

/// Objective 056 after a restart: an owner alert read back (per source)
/// fires nothing again for its source and clears when a gating passes
/// it; one of before 056 (per mission, no source) whose mission is
/// closed clears at the start, and one whose mission is open clears
/// once its scenario leaves the gate directory.
#[test]
fn a_restart_clears_the_validator_defects_it_reads_back_alike() {
    let mut restarted = three_missions();
    for (key, evidence, event) in [
        (
            "validator_defect:/s:v1.sh:20",
            json!({"source": "/s", "missions": [1, 2], "scenario": "v1.sh",
                   "owner": true, "event_id": 20}),
            20,
        ),
        (
            "validator_defect:3:v7.sh:8",
            json!({"mission": 3, "scenario": "v7.sh", "owner": true, "event_id": 8}),
            8,
        ),
        (
            "validator_defect:2:v8.sh:8",
            json!({"mission": 2, "scenario": "v8.sh", "owner": true, "event_id": 8}),
            8,
        ),
    ] {
        restarted.known.insert(
            key.to_string(),
            Row {
                kind: "validator_defect".to_string(),
                subject: "x".to_string(),
                state: "open".to_string(),
                evidence,
                fired_event_id: event,
                fired_at_ms: 0,
            },
        );
    }
    restarted.seed_defects();
    let mut out = Vec::new();
    restarted.closed_defects(None, 1_000, &mut out);
    let at_start = decided(&restarted, out);
    assert_eq!(
        at_start.iter().map(Event::key).collect::<Vec<_>>(),
        ["validator_defect:3:v7.sh:8"],
        "the closed mission's, at the start"
    );
    let Event::Clear { evidence, .. } = &at_start[0] else {
        panic!("a clear");
    };
    assert_eq!(evidence["cause"], "closed");
    commit(&mut restarted, &at_start);
    let again = feed(&mut restarted, 30, 0, landing(&[1], &["v1.sh"]));
    assert!(fires(&again).is_empty(), "{again:?}");
    let gated = feed(
        &mut restarted,
        31,
        0,
        json!({"type": "task.gated", "id": 2, "verdict": "rejected",
               "scenario_names": ["v1.sh"], "passed": ["v1.sh"]}),
    );
    let mut cleared = clears_of(&decided(&restarted, gated));
    cleared.sort_by(|left, right| left.0.cmp(&right.0));
    assert_eq!(
        cleared,
        [
            (
                "validator_defect:/s:v1.sh:20".to_string(),
                json!("passed"),
                json!(31)
            ),
            (
                "validator_defect:2:v8.sh:8".to_string(),
                json!("gone"),
                json!(31)
            ),
        ]
    );
}

/// The live shape of 2026-11-11 23:33 (lead-mac): two owner alerts from
/// before objective 056, one per mission (#4, gated, and #7, a review
/// mission with no gate of its own), both about 003.sh, which the source's
/// deployed scenario set no longer holds. A reading of the open missions'
/// gate directories clears both `gone` at once, naming the directory read;
/// no gating is needed. A scenario the directory still holds stays open,
/// and so does one whose source has no gate directory to read, or whose
/// directory is not there now (nothing can be told).
#[test]
fn a_reading_clears_a_validator_defect_whose_scenario_left_the_deployed_set() {
    let mut restarted = monitor();
    let open = |key: &str, evidence: Value| {
        (
            key.to_string(),
            Row {
                kind: "validator_defect".to_string(),
                subject: "x".to_string(),
                state: "open".to_string(),
                evidence,
                fired_event_id: 130_068,
                fired_at_ms: 0,
            },
        )
    };
    for (key, row) in [
        open(
            "validator_defect:4:003.sh:130068",
            json!({"mission": 4, "scenario": "003.sh", "owner": true, "event_id": 130_068}),
        ),
        open(
            "validator_defect:7:003.sh:130068",
            json!({"mission": 7, "scenario": "003.sh", "owner": true, "event_id": 130_068}),
        ),
        open(
            "validator_defect:4:041.sh:9",
            json!({"mission": 4, "scenario": "041.sh", "owner": false, "event_id": 9}),
        ),
        open(
            "validator_defect:9:003.sh:12",
            json!({"mission": 9, "scenario": "003.sh", "owner": false, "event_id": 12}),
        ),
    ] {
        restarted.known.insert(key, row);
    }
    restarted.seed_defects();
    // Missions 4 (its gate) and 7 (none) on the Spawn source; 9 on a
    // source whose open missions have no gate.
    let gates = [
        (
            4,
            Some("/ctl/rsi/scenarios".to_string()),
            Some("/m/spawn.git".to_string()),
        ),
        (7, None, Some("/m/spawn.git".to_string())),
        (9, None, Some("/m/other.git".to_string())),
    ];
    let held = |path: &str| path == "/ctl/rsi/scenarios/041.sh";
    let mut out = Vec::new();
    restarted.gone_defects(
        &gates,
        |dir| dir == "/ctl/rsi/scenarios",
        held,
        5_000,
        &mut out,
    );
    let mut cleared: Vec<(String, Value)> = out
        .iter()
        .filter_map(|event| match event {
            Event::Clear { key, evidence } => Some((key.clone(), evidence.clone())),
            Event::Fire { .. } | Event::Update { .. } => None,
        })
        .collect();
    cleared.sort_by(|left, right| left.0.cmp(&right.0));
    let gone = json!({"cause": "gone", "reading_ms": 5_000, "gates": ["/ctl/rsi/scenarios"]});
    assert_eq!(
        cleared,
        [
            ("validator_defect:4:003.sh:130068".to_string(), gone.clone()),
            ("validator_defect:7:003.sh:130068".to_string(), gone),
        ],
        "both of 003.sh's, at one reading"
    );
    let left: Vec<&str> = restarted
        .defects
        .iter()
        .map(|defect| defect.key.as_str())
        .collect();
    assert_eq!(
        left,
        [
            "validator_defect:4:041.sh:9",
            "validator_defect:9:003.sh:12"
        ],
        "a scenario still deployed, and one with no gate directory to read, stay open"
    );
    // A gate directory that is not there now tells nothing.
    let mut out = Vec::new();
    restarted.gone_defects(&gates, |_| false, |_| false, 6_000, &mut out);
    assert!(out.is_empty(), "{out:?}");
}

/// A restart that reads open `validator_defect` alerts back (rev-b F1),
/// one of each origin: a repeat of the task's defect fires nothing, the
/// mission's next verdict clears only the task's, and a gate naming the
/// scenario quarantined clears the owner's.
#[test]
fn a_restart_keeps_each_validator_defect_one_alert() {
    let mut restarted = super::Monitor::with(settings());
    for (key, owner, event) in [
        ("validator_defect:4:028.sh:11", false, 11),
        ("validator_defect:4:028.sh:13", true, 13),
    ] {
        restarted.known.insert(
            key.to_string(),
            Row {
                kind: "validator_defect".to_string(),
                subject: "mission #4".to_string(),
                state: "open".to_string(),
                evidence: json!({"mission": 4, "scenario": "028.sh", "owner": owner}),
                fired_event_id: event,
                fired_at_ms: 0,
            },
        );
    }
    restarted.seed_defects();
    feed(
        &mut restarted,
        20,
        0,
        json!({"type": "task.assigned", "id": 7, "mission_id": 4, "agent_id": "a"}),
    );
    let again = feed(
        &mut restarted,
        21,
        0,
        json!({"type": "task.gated", "id": 7, "verdict": "host_fault", "revision": 0,
               "base": "b", "evidence": "validator_defect",
               "validator_defects": ["028.sh"],
               "fact": {"scenario": "028.sh", "on": "candidate and base"}}),
    );
    assert!(
        !fires(&again)
            .iter()
            .any(|key| key.starts_with("validator_defect:")),
        "{again:?}"
    );
    let cleared = |events: &[Event]| -> Vec<String> {
        events
            .iter()
            .filter(|event| matches!(event, Event::Clear { .. }))
            .map(|event| event.key().to_string())
            .collect()
    };
    let judged = feed(
        &mut restarted,
        22,
        0,
        json!({"type": "task.gated", "id": 7, "verdict": "accepted", "revision": 0,
               "base": "c"}),
    );
    assert_eq!(
        cleared(&judged),
        ["validator_defect:4:028.sh:11"],
        "{judged:?}"
    );
    commit(&mut restarted, &judged);
    let quarantined = feed(
        &mut restarted,
        23,
        0,
        json!({"type": "task.gated", "id": 7, "verdict": "accepted", "revision": 0,
               "base": "c", "quarantined": ["028.sh"]}),
    );
    assert_eq!(
        cleared(&quarantined),
        ["validator_defect:4:028.sh:13"],
        "{quarantined:?}"
    );
}

#[test]
fn the_keys_name_the_occurrence() {
    let mut monitor = monitor();
    let events = feed(
        &mut monitor,
        12,
        0,
        json!({"type": "task.assigned", "id": 7, "mission_id": 4, "agent_id": "a"}),
    );
    assert_eq!(fires(&events), ["task_state:7:12"]);
    feed(
        &mut monitor,
        13,
        0,
        json!({"type": "mission.added", "id": 4}),
    );
    let gated = feed(
        &mut monitor,
        14,
        0,
        json!({"type": "task.gated", "id": 7, "verdict": "host_fault",
               "evidence": "base_disagrees", "alert": true, "revision": 0,
               "scenario": "011.sh", "base_disagrees": 3}),
    );
    assert!(
        fires(&gated).contains(&"gate_base_disagrees:14"),
        "{gated:?}"
    );
    let drilled = feed(
        &mut monitor,
        15,
        0,
        json!({"type": "backup.verified", "key": "k", "ok": false, "reason": "r"}),
    );
    assert_eq!(fires(&drilled), ["drill_failed:15"]);
    let auth = feed(
        &mut monitor,
        16,
        0,
        json!({"type": "execution.interrupted", "cause": "model_auth",
               "execution_id": "exec_1", "session_id": "session_x", "agent_id": "a"}),
    );
    assert_eq!(fires(&auth), ["model_auth:16"]);
}

/// A failed deploy (#54) fires one `deploy_failed`, naming the head and
/// the reason; a failure again while it is open fires nothing more (the
/// landing's deploy is tried again later); a success from any deploy
/// clears it, and the next failure is a new occurrence.
#[test]
fn a_failed_deploy_fires_once_until_a_deploy_succeeds() {
    let mut monitor = monitor();
    let head = "c".repeat(40);
    let failed = feed(
        &mut monitor,
        20,
        0,
        json!({"type": "deploy.finished", "ok": false, "head": head, "by": "landing",
               "reason": "cargo build failed"}),
    );
    assert_eq!(fires(&failed), ["deploy_failed:20"]);
    let Event::Fire {
        kind,
        subject,
        text,
        evidence,
        notice,
        ..
    } = &failed[0]
    else {
        panic!("a fire: {failed:?}");
    };
    assert_eq!(
        (*kind, subject.as_str(), *notice),
        ("deploy_failed", "deploy", false)
    );
    assert_eq!(
        text,
        "the landing's deploy of cccccccccccc failed: cargo build failed"
    );
    assert_eq!(evidence["head"], json!(head));
    commit(&mut monitor, &failed);
    let again = feed(
        &mut monitor,
        21,
        0,
        json!({"type": "deploy.finished", "ok": false, "head": head, "by": "landing",
               "reason": "cargo build failed"}),
    );
    assert!(again.is_empty(), "one alert while it is open: {again:?}");
    let fixed = feed(
        &mut monitor,
        22,
        0,
        json!({"type": "deploy.finished", "ok": true, "head": "d".repeat(40),
               "by": "owner", "reason": ""}),
    );
    assert!(
        matches!(fixed.as_slice(), [Event::Clear { key, .. }] if key == "deploy_failed:20"),
        "{fixed:?}"
    );
    commit(&mut monitor, &fixed);
    let next = feed(
        &mut monitor,
        23,
        0,
        json!({"type": "deploy.finished", "ok": false, "head": head, "by": "owner",
               "reason": ""}),
    );
    assert_eq!(fires(&next), ["deploy_failed:23"]);
    let Event::Fire { text, .. } = &next[0] else {
        panic!("a fire")
    };
    assert_eq!(
        text,
        "the owner's deploy of cccccccccccc failed: no reason given"
    );
}

/// Where a restarted step replays the deploys' records from (#498): the
/// newest deploy record a `deploy_failed` alert names, the failure it
/// fired on or the success that cleared it; for one the owner's
/// judgement cleared, the judgement; nothing of another kind.
#[test]
fn the_deploy_cursor_is_the_last_deploy_record_its_alerts_name() {
    assert_eq!(super::operations::deploy_cursor(&json!([])), 0);
    assert_eq!(super::operations::deploy_cursor(&Value::Null), 0);
    let open = json!({"kind": "deploy_failed", "state": "open",
                      "evidence": {"event_id": 40}, "fired_event_id": 41,
                      "cleared_event_id": null, "cleared_evidence": null});
    let cleared = json!({"kind": "deploy_failed", "state": "cleared",
                         "evidence": {"event_id": 20}, "fired_event_id": 21,
                         "cleared_event_id": 31, "cleared_evidence": {"event_id": 30}});
    let judged = json!({"kind": "deploy_failed", "state": "cleared",
                        "evidence": {"event_id": 50}, "fired_event_id": 51,
                        "cleared_event_id": 60, "cleared_evidence": {"judged": "false"}});
    let other = json!({"kind": "drill_failed", "state": "cleared",
                       "evidence": {"event_id": 90}, "fired_event_id": 91,
                       "cleared_event_id": 99, "cleared_evidence": {"event_id": 98}});
    assert_eq!(
        super::operations::deploy_cursor(&json!([cleared])),
        30,
        "the success, not the alert.cleared record after it"
    );
    assert_eq!(
        super::operations::deploy_cursor(&json!([cleared, open, other])),
        40,
        "the failure, not the alert.fired record after it"
    );
    assert_eq!(
        super::operations::deploy_cursor(&json!([open, judged, other])),
        60
    );
}

/// A mission whose controller lacks the owner's latest landing (P22) fires one
/// `controller_behind` once it has been behind for the bound, from the
/// first reading that found it so; nothing more while it stays behind;
/// clears when the controller catches up (or the mission no longer
/// waits); a mission caught up before the bound fires nothing.
#[test]
fn a_controller_behind_main_fires_after_the_bound_and_clears_when_caught_up() {
    let mut monitor = monitor();
    let c1 = "1".repeat(40);
    let m2 = "2".repeat(40);
    let behind = |missions: &[i64]| -> BTreeMap<i64, (String, String)> {
        missions
            .iter()
            .map(|mission| (*mission, (c1.clone(), m2.clone())))
            .collect()
    };
    assert!(monitor.controller_events(&behind(&[4, 6]), 1000).is_empty());
    assert!(
        monitor
            .controller_events(&behind(&[4, 6]), 900_000)
            .is_empty()
    );
    // Mission 6 caught up before the bound (its deploy came): it starts
    // again from its next reading behind.
    assert!(
        monitor
            .controller_events(&behind(&[4]), 1_000_000)
            .is_empty()
    );
    assert!(
        monitor
            .controller_events(&behind(&[4, 6]), 1_200_000)
            .is_empty()
    );
    let fired = monitor.controller_events(&behind(&[4, 6]), 1_801_000);
    assert_eq!(fires(&fired), ["controller_behind:4:1000"]);
    let Event::Fire {
        subject,
        evidence,
        text,
        notice,
        ..
    } = &fired[0]
    else {
        panic!("a fire: {fired:?}");
    };
    assert_eq!(subject, "mission #4");
    assert_eq!(evidence["controller"], c1.as_str());
    assert_eq!(evidence["landed"], m2.as_str());
    assert_eq!(evidence["since_ms"], 1000);
    assert_eq!(evidence["behind_ms"], 1_800_000);
    assert!(
        text.contains("controller 11111111 has not had the owner's landing 22222222 for 1800s")
            && !notice,
        "{text}"
    );
    commit(&mut monitor, &fired);
    assert!(
        monitor
            .controller_events(&behind(&[4, 6]), 2_000_000)
            .is_empty(),
        "once per occurrence; 6 is not yet behind for the bound"
    );
    let caught_up = monitor.controller_events(&behind(&[6]), 2_100_000);
    assert_eq!(
        caught_up.iter().map(Event::key).collect::<Vec<_>>(),
        ["controller_behind:4:1000"]
    );
    let Event::Clear { evidence, .. } = &caught_up[0] else {
        panic!("a clear: {caught_up:?}");
    };
    assert_eq!(evidence["behind"], false);
    commit(&mut monitor, &caught_up);
    let six = monitor.controller_events(&behind(&[4, 6]), 3_000_000);
    assert_eq!(fires(&six), ["controller_behind:6:1200000"]);
}

/// P12: a host-path source of an open or active mission that is not a
/// directory fires one `source_away` per mission and source while it is
/// away, clears when it is back or no longer watched, and fires anew
/// when it goes again.
#[test]
fn a_source_away_fires_once_and_clears_when_back_or_unwatched() {
    let mut monitor = monitor();
    let watched: BTreeSet<(i64, String)> = [
        (4, "/mnt/vol/a.git".to_string()),
        (4, "/srv/b.git".to_string()),
        (6, "/mnt/vol/a.git".to_string()),
    ]
    .into();
    let gone = |path: &str| !path.starts_with("/mnt/vol");
    // The first reading that finds them away only notes it.
    assert!(monitor.source_events(&watched, gone, 500).is_empty());
    let first = monitor.source_events(&watched, gone, 1000);
    assert_eq!(fires(&first), ["source_away:4:1000", "source_away:6:1000"]);
    let Event::Fire {
        subject,
        evidence,
        text,
        notice,
        ..
    } = &first[0]
    else {
        panic!("a fire: {first:?}");
    };
    assert_eq!(subject, "mission #4");
    assert_eq!(evidence["source"], "/mnt/vol/a.git");
    assert_eq!(
        evidence["away_since_ms"], 500,
        "since the first reading that found it"
    );
    assert!(
        text.contains("/mnt/vol/a.git is not a directory") && !notice,
        "{text}"
    );
    commit(&mut monitor, &first);
    // Still away: nothing more, however many readings.
    assert!(monitor.source_events(&watched, gone, 2000).is_empty());
    // Back for mission 4's and 6's, which share the path: both clear.
    let back = monitor.source_events(&watched, |_| true, 3000);
    assert_eq!(
        back.iter().map(Event::key).collect::<Vec<_>>(),
        ["source_away:4:1000", "source_away:6:1000"]
    );
    let Event::Clear { evidence, .. } = &back[0] else {
        panic!("a clear: {back:?}");
    };
    assert_eq!(evidence["present"], true);
    commit(&mut monitor, &back);
    // Away again: a new occurrence, a new key, after two readings again.
    assert!(monitor.source_events(&watched, gone, 3500).is_empty());
    let again = monitor.source_events(&watched, gone, 4000);
    assert_eq!(fires(&again), ["source_away:4:4000", "source_away:6:4000"]);
    commit(&mut monitor, &again);
    // Mission 6 closed (or dropped the source): its alert clears, still
    // away or not; mission 4's stays.
    let fewer: BTreeSet<(i64, String)> = watched
        .iter()
        .filter(|(mission, _)| *mission == 4)
        .cloned()
        .collect();
    let closed = monitor.source_events(&fewer, gone, 5000);
    assert_eq!(
        closed.iter().map(Event::key).collect::<Vec<_>>(),
        ["source_away:6:4000"]
    );
    let Event::Clear { evidence, .. } = &closed[0] else {
        panic!("a clear: {closed:?}");
    };
    assert_eq!(evidence["reason"], "no longer watched");
}

/// rev-f's N2: a path that is away at one reading and back at the next,
/// again and again, fires nothing; one away at two readings in a row
/// fires once.
#[test]
fn a_source_that_comes_and_goes_does_not_flap() {
    let mut flapping = monitor();
    let watched: BTreeSet<(i64, String)> = [(4, "/mnt/vol/a.git".to_string())].into();
    for reading in 0..6 {
        let away = reading % 2 == 0;
        let events = flapping.source_events(&watched, |_| !away, reading * 1000);
        assert!(events.is_empty(), "reading {reading}: {events:?}");
    }
    assert!(flapping.source_events(&watched, |_| false, 6000).is_empty());
    let fired = flapping.source_events(&watched, |_| false, 7000);
    assert_eq!(fires(&fired), ["source_away:4:7000"]);
    // Unwatched in between: the count starts again.
    let mut other = Monitor::with(settings());
    assert!(other.source_events(&watched, |_| false, 0).is_empty());
    assert!(
        other
            .source_events(&BTreeSet::new(), |_| false, 1000)
            .is_empty()
    );
    assert!(other.source_events(&watched, |_| false, 2000).is_empty());
    assert_eq!(
        fires(&other.source_events(&watched, |_| false, 3000)),
        ["source_away:4:3000"]
    );
}

#[test]
fn only_a_path_on_this_host_is_a_watched_source() {
    let listed = json!([
        {"mission": 4, "sources": ["/srv/a.git", "https://example.com/b.git", "relative/c",
                                   "git@example.com:d.git", 7]},
        {"mission": 6, "sources": ["/srv/a.git"]},
        {"mission": null, "sources": ["/srv/e.git"]},
    ]);
    let watched: Vec<(i64, String)> = host_sources(&listed).into_iter().collect();
    assert_eq!(
        watched,
        [(4, "/srv/a.git".to_string()), (6, "/srv/a.git".to_string())]
    );
}

/// A path that cannot be read is inaccessible, not "not a tmpfs" (GitHub
/// PR #72): clearing an open tmpfs_high as if the host had no tmpfs
/// would hide a real reading error. The failed statfs is a line in the
/// loop's log and the alert stays open.
#[test]
fn a_missing_path_is_not_cleared_as_not_a_tmpfs() {
    let missing = Path::new("/no/such/path/pr72-missing-tmpfs");
    assert!(
        std::fs::symlink_metadata(missing).is_err(),
        "needs a missing path"
    );
    let mut monitor = Monitor::with(Settings {
        tmpfs_path: missing.to_path_buf(),
        tmpfs_high_mb: 1,
        tmpfs_ok_mb: 1,
        ..settings()
    });
    monitor.known.insert(
        "tmpfs_high:1".to_string(),
        Row {
            kind: "tmpfs_high".to_string(),
            subject: "host".to_string(),
            state: "open".to_string(),
            evidence: json!({"reading_ms": 1}),
            fired_event_id: 1,
            fired_at_ms: 1,
        },
    );
    let mut out = Vec::new();
    let mut lines = Vec::new();
    monitor.read_tmpfs(2, &mut out, &mut lines);
    let events = decided(&monitor, out);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::Clear { .. })),
        "an inaccessible path must not clear tmpfs_high: {events:?} lines={lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("pr72-missing-tmpfs")),
        "the failed reading is logged: {lines:?}"
    );
}

#[test]
fn memory_and_tmpfs_do_not_flap_between_their_thresholds() {
    // MemAvailable: fire under 4096, clear at 8192; 5000 in between is
    // neither, whichever side it comes from.
    assert_eq!(crossing(false, 2000, 4096, 8192, true), Crossing::Fire);
    assert_eq!(crossing(true, 5000, 4096, 8192, true), Crossing::Nothing);
    assert_eq!(crossing(true, 9000, 4096, 8192, true), Crossing::Clear);
    assert_eq!(crossing(false, 9000, 4096, 8192, true), Crossing::Nothing);
    assert_eq!(crossing(true, 4096, 4096, 8192, true), Crossing::Nothing);
    // The filesystem: fire over 8000, clear under 6000.
    assert_eq!(crossing(false, 9000, 8000, 6000, false), Crossing::Fire);
    assert_eq!(crossing(true, 7000, 8000, 6000, false), Crossing::Nothing);
    assert_eq!(crossing(true, 5000, 8000, 6000, false), Crossing::Clear);
    assert_eq!(crossing(false, 5000, 8000, 6000, false), Crossing::Nothing);
    // A threshold the host never crosses: both equal, the usual run's
    // 1/1 and 100000000/100000000.
    assert_eq!(crossing(false, 19_000, 1, 1, true), Crossing::Nothing);
    assert_eq!(crossing(true, 19_000, 1, 1, true), Crossing::Clear);
    assert_eq!(
        crossing(false, 4000, 100_000_000, 100_000_000, false),
        Crossing::Nothing
    );
}

/// Objective 215 (GitHub #66): `tmpfs_high` reads a tmpfs alone. On a
/// tmpfs it fires over its threshold and clears under its margin as
/// before; on a filesystem that is not a tmpfs nothing is measured,
/// nothing fires, and an open one clears naming the type; the real
/// paths read their own type.
#[test]
fn tmpfs_high_reads_a_tmpfs_alone_and_clears_on_a_path_that_is_not_one() {
    const EXT4: u64 = 0xef53;
    let path = Path::new("/tmp");
    let mut monitor = monitor();
    let step = |monitor: &mut Monitor, now: i64, kind: u64, used: u64| {
        let (mut out, mut lines) = (Vec::new(), Vec::new());
        monitor.tmpfs_reading(now, path, kind, || Ok(used), &mut out, &mut lines);
        let events = decided(monitor, out);
        commit(monitor, &events);
        (events, lines)
    };
    // A tmpfs over its threshold: one alert, as before.
    let (fired, _) = step(&mut monitor, 1, super::TMPFS_MAGIC, 9000);
    assert_eq!(fired.len(), 1, "{fired:?}");
    let Event::Fire {
        key,
        kind,
        evidence,
        text,
        ..
    } = &fired[0]
    else {
        panic!("a fire: {fired:?}");
    };
    assert_eq!((key.as_str(), *kind), ("tmpfs_high:1", "tmpfs_high"));
    assert_eq!(evidence["measured_mb"], 9000);
    assert_eq!(text, "/tmp holds 9000 MiB, over 8000");
    // The same path read as the root disk: it clears, naming the type,
    // and nothing is measured.
    let (mut out, mut lines) = (Vec::new(), Vec::new());
    monitor.tmpfs_reading(
        2,
        path,
        EXT4,
        || panic!("a disk that is not a tmpfs is not measured"),
        &mut out,
        &mut lines,
    );
    let cleared = decided(&monitor, out);
    assert_eq!(
        cleared,
        [Event::Clear {
            key: "tmpfs_high:1".to_string(),
            evidence: json!({"path": "/tmp", "not_tmpfs": true, "fs_type": "0xef53",
                             "reading_ms": 2}),
        }]
    );
    assert!(lines.is_empty());
    commit(&mut monitor, &cleared);
    // However full it is, nothing fires on it.
    let (none, _) = step(&mut monitor, 3, EXT4, 61_053);
    assert!(none.is_empty(), "{none:?}");
    // A tmpfs under its margin with an alert open: cleared as before.
    step(&mut monitor, 4, super::TMPFS_MAGIC, 9000);
    let (cleared, _) = step(&mut monitor, 5, super::TMPFS_MAGIC, 5000);
    assert!(
        matches!(&cleared[..], [Event::Clear { evidence, .. }] if evidence["measured_mb"] == 5000),
        "{cleared:?}"
    );
    // The real type: /proc is no tmpfs; a missing path is a line.
    assert_ne!(super::fs_type(Path::new("/proc")), Ok(super::TMPFS_MAGIC));
    let missing = super::fs_type(Path::new("/no/such/path/215"));
    assert!(missing.is_err_and(|error| error.contains("statfs /no/such/path/215")));
}

/// The 15-minute load over its share of the host's cores fires one
/// `load_high` with its evidence and text; a higher reading fires no
/// second; one between the share and the margin holds it; one under the
/// margin clears it, that reading its evidence; a threshold of 0 reads
/// nothing.
#[test]
fn load_over_its_share_of_the_cores_alerts_once_and_clears_at_its_margin() {
    let mut monitor = Monitor::with(settings());
    let step = |monitor: &mut Monitor, now: i64, measured: u64| {
        let mut out = Vec::new();
        monitor.load_reading(measured, now, &mut out);
        let events = decided(monitor, out);
        commit(monitor, &events);
        events
    };
    assert_eq!(step(&mut monitor, 1, 899), [], "under the share: nothing");
    let fired = step(&mut monitor, 2, 1_170);
    assert_eq!(
        fired,
        [Event::Fire {
            key: "load_high:2".to_string(),
            kind: "load_high",
            subject: "host".to_string(),
            evidence: json!({
                "measured_permille": 1_170, "threshold_permille": 900, "reading_ms": 2,
            }),
            text: "the 15-minute load is at 1170 per-mille of the host's cores, over 900"
                .to_string(),
            notice: false,
        }]
    );
    assert_eq!(step(&mut monitor, 3, 1_500), [], "no second while open");
    assert_eq!(step(&mut monitor, 4, 800), [], "held between the two");
    assert_eq!(
        step(&mut monitor, 5, 749),
        [Event::Clear {
            key: "load_high:2".to_string(),
            evidence: json!({
                "measured_permille": 749, "threshold_permille": 750, "reading_ms": 5,
            }),
        }]
    );
    assert_eq!(step(&mut monitor, 6, 500), [], "cleared stays cleared");

    // A threshold of 0 reads nothing.
    let mut off = Monitor::with(Settings {
        load_high_permille: 0,
        ..settings()
    });
    let (mut out, mut lines) = (Vec::new(), Vec::new());
    off.read_load(7, &mut out, &mut lines);
    assert_eq!((out.len(), lines.len()), (0, 0));
}

/// Objective 204: free disk under its threshold fires one `disk_low`
/// with its evidence and text; a lower reading fires no second; one
/// between the threshold and the margin holds it; one at the margin
/// clears it, the margin in its evidence; a threshold of 0 reads
/// nothing; and a threshold over any disk fires on the real root's
/// reading.
#[test]
fn free_disk_under_its_threshold_alerts_once_and_clears_at_its_margin() {
    const GIB: u64 = 1 << 30;
    let root = Path::new("/srv/ws");
    let mut monitor = Monitor::with(Settings {
        disk_root: Some(root.to_path_buf()),
        disk_low_gb: 40,
        disk_ok_gb: 45,
        ..settings()
    });
    let step = |monitor: &mut Monitor, now: i64, free: u64| {
        let mut out = Vec::new();
        monitor.disk_reading(now, root, free, &mut out);
        let events = decided(monitor, out);
        commit(monitor, &events);
        events
    };
    assert_eq!(step(&mut monitor, 1, 50 * GIB), [], "50 GiB: nothing");
    let fired = step(&mut monitor, 2, 39 * GIB + GIB / 2);
    assert_eq!(
        fired,
        [Event::Fire {
            key: "disk_low:2".to_string(),
            kind: "disk_low",
            subject: "host".to_string(),
            evidence: json!({
                "path": "/srv/ws", "free_bytes": 39 * GIB + GIB / 2,
                "threshold_bytes": 40 * GIB, "reading_ms": 2,
            }),
            text: "/srv/ws has 39.5 GiB free, under 40 GiB".to_string(),
            notice: false,
        }]
    );
    assert_eq!(step(&mut monitor, 3, 30 * GIB), [], "no second while open");
    assert_eq!(step(&mut monitor, 4, 42 * GIB), [], "held between the two");
    assert_eq!(
        step(&mut monitor, 5, 45 * GIB),
        [Event::Clear {
            key: "disk_low:2".to_string(),
            evidence: json!({
                "path": "/srv/ws", "free_bytes": 45 * GIB,
                "threshold_bytes": 45 * GIB, "reading_ms": 5,
            }),
        }]
    );
    assert_eq!(step(&mut monitor, 6, 50 * GIB), [], "cleared stays cleared");

    // A threshold of 0 reads nothing, whatever the root holds.
    let mut off = Monitor::with(Settings {
        disk_root: Some(std::env::temp_dir()),
        ..settings()
    });
    let (mut out, mut lines) = (Vec::new(), Vec::new());
    off.read_disk(7, &mut out, &mut lines);
    assert_eq!((out.len(), lines.len()), (0, 0));

    // A threshold over any disk fires on the real root's reading.
    let real = std::env::temp_dir();
    let mut over = Monitor::with(Settings {
        disk_root: Some(real.clone()),
        disk_low_gb: 1_000_000,
        disk_ok_gb: 2_000_000,
        ..settings()
    });
    over.read_disk(8, &mut out, &mut lines);
    assert_eq!(lines, Vec::<String>::new());
    let [Event::Fire { kind, evidence, .. }] = out.as_slice() else {
        panic!("one fire: {out:?}");
    };
    assert_eq!(*kind, "disk_low");
    assert_eq!(evidence["path"], real.display().to_string());
    assert!(evidence["free_bytes"].is_u64(), "{evidence}");
    assert_eq!(evidence["threshold_bytes"], 1_000_000 * GIB);
}

#[test]
fn a_command_failure_is_a_notice_and_an_owner_note_is_not() {
    let mut monitor = monitor();
    let commands = json!([
        {"command": 5, "agent_id": "agent_a", "session_id": "session_a",
         "principal": "h", "action": "input", "key": "k-5", "error": "no execution"},
        {"command": 6, "agent_id": "owner", "session_id": "session_owner",
         "principal": "owner", "action": "input", "key": "owner-note-1", "error": "sent"},
    ]);
    let mut out = Vec::new();
    monitor.commands(&commands, &mut out);
    assert_eq!(fires(&out), ["command_failed:5"]);
    let Event::Fire {
        subject,
        evidence,
        notice,
        ..
    } = &out[0]
    else {
        panic!("a fire");
    };
    assert_eq!(subject, "command #5");
    assert!(notice);
    assert_eq!(evidence["error"], "no execution");
    assert_eq!(evidence["principal"], "h");
}

#[test]
fn a_crash_line_is_parsed_with_utc_and_offset_stamps() {
    let base = days_from_civil(2026, 11, 8) * 86_400_000 + (18 * 3600 + 25 * 60) * 1000 + 123;
    let now = base + 5_000;
    let (stamp, prefix) = crash_stamp(
        "2026-11-08 18:25:00.123 UTC [1] LOG:  server process (PID 4242) was \
terminated by signal 11: Segmentation fault",
        now,
    )
    .expect("a crash stamp");
    assert_eq!(stamp, base);
    assert_eq!(prefix, "2026-11-08T18:25:00.123UTC[1]");
    // +08:00 is eight hours ahead of UTC.
    let (stamp, prefix) = crash_stamp(
        "2026-11-09 02:25:00.123 +08:00 [77] ERROR:  could not resize shared memory \
segment \"/PostgreSQL.2051\" to 8388608 bytes: No space left on device",
        now,
    )
    .expect("an offset stamp");
    assert_eq!(stamp, base);
    assert_eq!(prefix, "2026-11-09T02:25:00.123+08:00[77]");
    // The third pattern, and a line that is not one at all.
    assert!(
        crash_stamp(
            "2026-11-08 18:25:00.123 UTC [3] FATAL:  No space left on device",
            now
        )
        .is_some()
    );
    assert!(
        crash_stamp(
            "2026-11-08 18:25:00.123 UTC [3] LOG:  checkpoint complete",
            now
        )
        .is_none()
    );
    assert!(crash_stamp("not a log line", now).is_none());
    // Older than the day: history, not a reading.
    assert!(
        crash_stamp(
            "2026-11-06 18:25:00.123 UTC [1] LOG:  terminated by signal 11",
            now
        )
        .is_none()
    );
}

#[test]
fn a_crash_clears_at_the_ready_line_or_by_quiet() {
    let mut monitor = monitor();
    let now = 1_000_000;
    let crash = "2026-11-08 18:25:00.123 UTC [1] LOG:  server process (PID 4242) was \
terminated by signal 11: Segmentation fault\n";
    let mut out = Vec::new();
    monitor.lines_of_log(0, Path::new("/var/log/pg.log"), now, crash, &mut out);
    assert_eq!(
        fires(&out),
        ["postgres_crash:test:2026-11-08T18:25:00.123UTC[1]"]
    );
    let recorded = decided(&monitor, out);
    commit(&mut monitor, &recorded);

    // The same lines read again: nothing fires twice.
    let mut again = Vec::new();
    monitor.lines_of_log(0, Path::new("/var/log/pg.log"), now, crash, &mut again);
    assert!(decided(&monitor, again).is_empty());

    // Quiet: no ready line for the bound clears it, with the last line.
    monitor.logs[0].last_match_ms = now;
    let mut quiet = Vec::new();
    monitor.quiet_crashes(now + settings().quiet_ms + 1, &mut quiet);
    assert_eq!(quiet.len(), 1);
    assert!(matches!(&quiet[0], Event::Clear { evidence, .. }
        if evidence["quiet_secs"] == 900));

    // A ready line clears it at once, quoting the line.
    let ready = "2026-11-08 18:26:00.000 UTC [1] LOG:  database system is ready to accept \
connections\n";
    let mut cleared = Vec::new();
    monitor.lines_of_log(0, Path::new("/var/log/pg.log"), now, ready, &mut cleared);
    assert_eq!(cleared.len(), 1);
    assert!(matches!(&cleared[0], Event::Clear { evidence, .. }
        if evidence["line"].as_str().is_some_and(|line| line.contains("ready to accept"))));
}

#[test]
fn backup_ages_fire_without_a_record_not_at_all_and_again_after_the_new_one_ages() {
    let mut monitor = monitor();
    let mut out = Vec::new();
    monitor.bounds(10_000_000, &mut out);
    assert!(out.is_empty(), "no backup record at all is no alert");

    let dumped = feed(
        &mut monitor,
        20,
        1000,
        json!({"type": "backup.dumped", "keys": ["postgres/hourly/a.dump"],
               "bytes": 1, "events": 2}),
    );
    assert!(dumped.is_empty(), "a fresh dump is no alert");
    let mut early = Vec::new();
    monitor.bounds(1000 + 7_199_999, &mut early);
    assert!(early.is_empty(), "never before its age");

    let mut due = Vec::new();
    monitor.bounds(1000 + 7_200_000, &mut due);
    assert_eq!(fires(&due), ["backup_stale:dump:20"]);
    let Event::Fire {
        evidence, subject, ..
    } = &due[0]
    else {
        panic!("a fire");
    };
    assert_eq!(subject, "dump");
    assert_eq!(evidence["age_secs"], 7200);
    assert_eq!(evidence["max_age_secs"], 7200);
    assert_eq!(evidence["key"], "postgres/hourly/a.dump");
    let recorded = decided(&monitor, due);
    commit(&mut monitor, &recorded);

    let newer = feed(
        &mut monitor,
        21,
        1000 + 7_200_000,
        json!({"type": "backup.dumped", "keys": ["postgres/hourly/b.dump"], "bytes": 1}),
    );
    let cleared = decided(&monitor, newer);
    assert_eq!(cleared.len(), 1);
    assert!(matches!(&cleared[0], Event::Clear { key, evidence }
        if key == "backup_stale:dump:20" && evidence["event_id"] == 21));
    commit(&mut monitor, &cleared);

    // The newer dump growing old is a new occurrence with its own key.
    let mut later = Vec::new();
    monitor.bounds(1000 + 2 * 7_200_000, &mut later);
    assert_eq!(fires(&later), ["backup_stale:dump:21"]);
}

#[test]
fn landed_objectives_unverified_over_the_bound_alert_once_and_clear_when_verified() {
    let mut monitor = monitor();
    let since = crate::verify::LISTED_SINCE_MS;
    let now = since + 3 * super::time::DAY_MS;
    let reading = |unverified: i64, old: i64, newest: Option<i64>| json!({"unverified": unverified, "old": old, "newest_old_ms": newest});
    let read = |monitor: &mut Monitor, at: i64, value: Value| {
        let mut out = Vec::new();
        monitor.unverified(at, &value, &mut out);
        let out = decided(monitor, out);
        commit(monitor, &out);
        out
    };
    assert!(
        read(&mut monitor, now, reading(3, 0, None)).is_empty(),
        "none old: nothing"
    );
    let landed = now - super::time::DAY_MS - 5000;
    let fired = read(&mut monitor, now + 2000, reading(3, 2, Some(landed)));
    let key = format!("unverified_landings:{landed}:{}", now + 2000);
    assert_eq!(fires(&fired), [key.as_str()]);
    let Event::Fire {
        kind,
        subject,
        text,
        evidence,
        notice,
        ..
    } = &fired[0]
    else {
        panic!("a fire");
    };
    assert_eq!(*kind, "unverified_landings");
    assert_eq!(subject, "objectives");
    assert!(!notice);
    assert_eq!(
        text,
        "2 landed objectives unverified for over a day: spawn verify list names them"
    );
    assert_eq!(
        evidence,
        &json!({"old": 2, "unverified": 3, "unverified_ms": super::time::DAY_MS,
                "newest_landed_ms": landed, "listed_since_ms": since,
                "reading_ms": now + 2000})
    );
    // More readings, more grown old: no other alert fires while one is
    // open (its update in place: objective 219's test).
    assert!(read(&mut monitor, now + 4000, reading(3, 2, Some(landed))).is_empty());
    assert!(
        fires(&read(
            &mut monitor,
            now + 6000,
            reading(4, 3, Some(landed + 1))
        ))
        .is_empty()
    );
    // None old: cleared, with what the reading saw.
    let cleared = read(&mut monitor, now + 8000, reading(1, 0, None));
    assert!(
        matches!(&cleared[..], [Event::Clear { key: cleared, evidence }]
            if *cleared == key
                && *evidence == json!({"old": 0, "unverified": 1, "reading_ms": now + 8000})),
        "{cleared:?}"
    );
    assert!(read(&mut monitor, now + 10_000, reading(1, 0, None)).is_empty());
    // A later one is a new occurrence, in the singular.
    let again = read(&mut monitor, now + 12_000, reading(1, 1, Some(landed)));
    assert_eq!(
        fires(&again),
        [format!("unverified_landings:{landed}:{}", now + 12_000).as_str()]
    );
    let Event::Fire { text, .. } = &again[0] else {
        panic!("a fire");
    };
    assert_eq!(
        text,
        "1 landed objective unverified for over a day: spawn verify list names it"
    );
}

/// Objective 219: an open unverified_landings alert says the count as it
/// is now: up, the same count with a newer old landing, down to the
/// singular, each one `Update` of the same key with `fired_old`; a
/// reading that finds the same says nothing; a restarted monitor reads
/// the evidence back and says nothing until the count moves; the clear
/// is as before.
#[test]
fn an_open_unverified_alert_says_the_count_as_it_is_now() {
    let mut monitor = monitor();
    let since = crate::verify::LISTED_SINCE_MS;
    let now = since + 3 * super::time::DAY_MS;
    let reading = |unverified: i64, old: i64, newest: i64| json!({"unverified": unverified, "old": old, "newest_old_ms": newest});
    let read = |monitor: &mut Monitor, at: i64, value: Value| {
        let mut out = Vec::new();
        monitor.unverified(at, &value, &mut out);
        let out = decided(monitor, out);
        commit(monitor, &out);
        out
    };
    let updated = |events: &[Event]| -> Vec<(String, String, Value)> {
        events
            .iter()
            .filter_map(|event| match event {
                Event::Update {
                    key,
                    evidence,
                    text,
                } => Some((key.clone(), text.clone(), evidence.clone())),
                Event::Fire { .. } | Event::Clear { .. } => None,
            })
            .collect()
    };
    let landed = now - super::time::DAY_MS - 60_000;
    let fired = read(&mut monitor, now, reading(2, 1, landed));
    let key = format!("unverified_landings:{landed}:{now}");
    assert_eq!(fires(&fired), [key.as_str()]);
    assert!(read(&mut monitor, now + 1000, reading(2, 1, landed)).is_empty());

    // Up: a second one old.
    let up = updated(&read(&mut monitor, now + 2000, reading(3, 2, landed + 10)));
    assert_eq!(up.len(), 1, "{up:?}");
    assert_eq!(up[0].0, key, "the same alert");
    assert_eq!(
        up[0].1,
        "2 landed objectives unverified for over a day: spawn verify list names them"
    );
    assert_eq!(
        up[0].2,
        json!({"old": 2, "unverified": 3, "unverified_ms": super::time::DAY_MS,
               "newest_landed_ms": landed + 10, "listed_since_ms": since,
               "reading_ms": now + 2000, "fired_old": 1})
    );
    assert!(
        read(&mut monitor, now + 3000, reading(3, 2, landed + 10)).is_empty(),
        "the same: nothing"
    );

    // The same count with a newer old landing.
    let newer = updated(&read(
        &mut monitor,
        now + 4000,
        reading(3, 2, landed + 30_000),
    ));
    assert_eq!(newer.len(), 1, "{newer:?}");
    assert_eq!(newer[0].2["old"], 2);
    assert_eq!(newer[0].2["newest_landed_ms"], landed + 30_000);
    assert_eq!(newer[0].2["fired_old"], 1);

    // A restarted monitor reads the evidence back: nothing until it
    // moves.
    let mut restarted = Monitor::with(settings());
    restarted
        .known
        .insert(key.clone(), monitor.known[&key].clone());
    assert!(read(&mut restarted, now + 5000, reading(3, 2, landed + 30_000)).is_empty());

    // Down to the singular.
    let down = updated(&read(
        &mut restarted,
        now + 6000,
        reading(1, 1, landed + 30_000),
    ));
    assert_eq!(down.len(), 1, "{down:?}");
    assert_eq!(down[0].0, key);
    assert_eq!(
        down[0].1,
        "1 landed objective unverified for over a day: spawn verify list names it"
    );
    assert_eq!(down[0].2["old"], 1);
    assert_eq!(down[0].2["fired_old"], 1);

    // None old: cleared, as before.
    let cleared = read(&mut restarted, now + 8000, reading(0, 0, 0));
    assert!(
        matches!(&cleared[..], [Event::Clear { key: cleared, evidence }]
            if *cleared == key && evidence["old"] == 0),
        "{cleared:?}"
    );
    assert!(updated(&read(&mut restarted, now + 9000, reading(0, 0, 0))).is_empty());
}

#[test]
fn another_unverified_bound_says_itself_and_zero_reads_nothing() {
    assert_eq!(monitor().unverified_old_at(100_000_000), Some(13_600_000));
    let off = Monitor::with(Settings {
        unverified_ms: 0,
        ..settings()
    });
    assert_eq!(off.unverified_old_at(100_000_000), None, "0: nothing read");
    let mut monitor = Monitor::with(Settings {
        unverified_ms: 10_000,
        ..settings()
    });
    let mut out = Vec::new();
    monitor.unverified(
        5_000_000,
        &json!({"unverified": 1, "old": 1, "newest_old_ms": 4_000_000}),
        &mut out,
    );
    let Some(Event::Fire { text, evidence, .. }) = out.first() else {
        panic!("a fire: {out:?}");
    };
    assert_eq!(
        text,
        "1 landed objective unverified for over 10 s: spawn verify list names it"
    );
    assert_eq!(evidence["unverified_ms"], 10_000);
}

#[test]
fn a_missions_daily_budget_alerts_once_a_day_and_clears_with_the_day_or_the_budget() {
    let mut monitor = monitor();
    // 2026-11-10 12:00 UTC.
    let noon = 1_794_312_000_000_i64;
    let reading = |spent: f64, budget: f64| {
        json!([{"mission": 4, "budget_usd": budget, "spent_usd": spent},
               {"mission": 5, "budget_usd": 1.0, "spent_usd": 0.06}])
    };
    let read = |monitor: &mut Monitor, now: i64, value: Value| {
        let mut out = Vec::new();
        monitor.budgets(now, &value, &mut out);
        let out = decided(monitor, out);
        commit(monitor, &out);
        out
    };
    assert!(
        read(&mut monitor, noon, reading(0.4855, 0.5)).is_empty(),
        "under: none"
    );
    let fired = read(&mut monitor, noon + 2000, reading(0.9355, 0.5));
    assert_eq!(fires(&fired), ["cost_budget:4:2026-11-10"]);
    let Event::Fire {
        subject,
        text,
        evidence,
        ..
    } = &fired[0]
    else {
        panic!("a fire");
    };
    assert_eq!(subject, "mission #4");
    assert_eq!(
        text,
        "mission #4 spent $0.94 today (UTC), over its $0.50 daily budget"
    );
    assert_eq!(evidence["day"], "2026-11-10");
    // More spending the same day: nothing more.
    assert!(read(&mut monitor, noon + 4000, reading(1.2355, 0.5)).is_empty());
    // The budget raised above the spend clears it, and the day's key is
    // spent: going over again that day fires nothing.
    let raised = read(&mut monitor, noon + 6000, reading(1.2355, 2.0));
    assert!(matches!(&raised[..], [Event::Clear { key, .. }] if key == "cost_budget:4:2026-11-10"));
    assert!(read(&mut monitor, noon + 8000, reading(2.5, 2.0)).is_empty());
    // The next UTC day is a new occurrence.
    let tomorrow = noon + super::time::DAY_MS;
    let next = read(&mut monitor, tomorrow, reading(0.6, 0.5));
    assert_eq!(fires(&next), ["cost_budget:4:2026-11-11"]);
    // Its day over: cleared at the next day's first reading.
    let after = read(
        &mut monitor,
        tomorrow + super::time::DAY_MS,
        reading(0.1, 0.5),
    );
    assert!(matches!(&after[..], [Event::Clear { key, .. }] if key == "cost_budget:4:2026-11-11"));
    // A budget removed clears its open alert.
    let third = tomorrow + super::time::DAY_MS + 1000;
    assert_eq!(
        fires(&read(&mut monitor, third, reading(0.7, 0.5))),
        ["cost_budget:4:2026-11-12"]
    );
    let removed = read(&mut monitor, third + 1000, json!([]));
    assert!(
        matches!(&removed[..], [Event::Clear { key, .. }] if key == "cost_budget:4:2026-11-12")
    );
}

#[test]
fn a_budget_over_alert_fires_once_and_clears_under_it() {
    let mut monitor = monitor();
    let over = feed(
        &mut monitor,
        30,
        1000,
        json!({"type": "backup.dumped", "keys": ["k1"], "over_alert": true,
               "held_bytes": 8_100_000_000_i64, "written_bytes": 2_400_100_i64,
               "alert_bytes": 8_000_000_000_i64, "limit_bytes": 10_000_000_000_i64,
               "skipped": []}),
    );
    assert_eq!(fires(&over), ["backup_budget:30"]);
    let Event::Fire {
        subject, evidence, ..
    } = &over[0]
    else {
        panic!("a fire");
    };
    assert_eq!(subject, "r2");
    assert_eq!(evidence["held_bytes"], 8_100_000_000_i64);
    assert_eq!(evidence["alert_bytes"], 8_000_000_000_i64);
    let recorded = decided(&monitor, over);
    commit(&mut monitor, &recorded);

    let still = feed(
        &mut monitor,
        31,
        2000,
        json!({"type": "backup.dumped", "keys": ["k2"], "over_alert": true,
               "held_bytes": 8_200_000_000_i64}),
    );
    assert!(
        !fires(&still)
            .iter()
            .any(|key| key.starts_with("backup_budget:")),
        "one alert while it is open"
    );

    let under = feed(
        &mut monitor,
        32,
        3000,
        json!({"type": "backup.dumped", "keys": ["k3"], "over_alert": false,
               "held_bytes": 7_900_000_000_i64}),
    );
    let cleared = decided(&monitor, under);
    assert!(cleared.iter().any(|event| matches!(event,
        Event::Clear { key, evidence } if key == "backup_budget:30"
            && evidence["event_id"] == 32)));
}

#[test]
fn a_base_disagreement_is_a_notice_only_when_its_record_says_alert() {
    let mut monitor = monitor();
    feed(
        &mut monitor,
        39,
        0,
        json!({"type": "task.assigned", "id": 7, "mission_id": 4, "agent_id": "a"}),
    );
    let record = json!({"type": "task.gated", "id": 7, "verdict": "host_fault",
                        "evidence": "base_disagrees", "alert": true, "revision": 0,
                        "scenario": "011.sh", "exits": [1, 0], "setup_s": 244,
                        "base_disagrees": 3, "due_ms": 5});
    let events = feed(&mut monitor, 40, 0, record.clone());
    assert!(fires(&events).contains(&"gate_base_disagrees:40"));
    let quiet = feed(
        &mut monitor,
        41,
        0,
        json!({"type": "task.gated", "id": 7, "verdict": "host_fault",
               "evidence": "base_disagrees", "revision": 0}),
    );
    assert!(
        !fires(&quiet)
            .iter()
            .any(|key| key.starts_with("gate_base_disagrees:")),
        "no alert without the record's own flag"
    );
}

#[test]
fn an_admission_fires_after_its_bound_and_clears_at_its_admission() {
    let mut monitor = monitor();
    let waiting = feed(
        &mut monitor,
        50,
        1000,
        json!({"type": "admission.waiting", "kind": "execution",
               "agent_id": "agent_worker_bb_wait", "session_id": "s",
               "envelope_bytes": 6_442_450_944_i64, "measure": "host",
               "measured_bytes": 2_147_483_648_i64,
               "threshold_bytes": 6_442_450_944_i64}),
    );
    assert!(waiting.is_empty(), "a wait is not yet an alert");
    let mut early = Vec::new();
    monitor.bounds(1000 + 599_999, &mut early);
    assert!(early.is_empty(), "never before its bound");
    let mut due = Vec::new();
    monitor.bounds(1000 + 600_000, &mut due);
    assert_eq!(fires(&due), ["admission_wait:50"]);
    let Event::Fire {
        subject, evidence, ..
    } = &due[0]
    else {
        panic!("a fire");
    };
    assert_eq!(subject, "agent_worker_bb_wait");
    assert_eq!(evidence["measure"], "host");
    let recorded = decided(&monitor, due);
    commit(&mut monitor, &recorded);

    let admitted = feed(
        &mut monitor,
        51,
        1000 + 610_000,
        json!({"type": "admission.admitted", "kind": "execution",
               "agent_id": "agent_worker_bb_wait", "waited_ms": 610_000}),
    );
    let cleared = decided(&monitor, admitted);
    assert_eq!(cleared.len(), 1);
    assert!(matches!(&cleared[0], Event::Clear { key, evidence }
        if key == "admission_wait:50" && evidence["waited_ms"] == 610_000));
}

#[test]
fn a_stuck_judgement_fires_once_and_a_calm_one_clears_it() {
    let mut monitor = monitor();
    let stuck = json!([{"session_id": "session_resident_r1", "agent_id": "agent_resident_r1",
                        "event_id": 60, "at_ms": 0,
                        "observation": {"stuck": 0.9, "state": "WAITING", "judge": "jev"}}]);
    let mut out = Vec::new();
    monitor.observe(&stuck, &mut out);
    assert_eq!(fires(&out), ["agent_stuck:session_resident_r1:60"]);
    let Event::Fire { evidence, .. } = &out[0] else {
        panic!("a fire");
    };
    assert_eq!(evidence["stuck"], 0.9);
    assert!(evidence["stuck"].as_f64().unwrap_or_default() >= LIKELY);
    let recorded = decided(&monitor, out);
    commit(&mut monitor, &recorded);

    let still = json!([{"session_id": "session_resident_r1", "agent_id": "agent_resident_r1",
                        "event_id": 61, "at_ms": 0,
                        "observation": {"stuck": 0.8, "state": "WAITING", "judge": "jev"}}]);
    let mut again = Vec::new();
    monitor.observe(&still, &mut again);
    assert!(
        decided(&monitor, again).is_empty(),
        "a later stuck fires nothing"
    );

    let calm = json!([{"session_id": "session_resident_r1", "agent_id": "agent_resident_r1",
                       "event_id": 62, "at_ms": 0,
                       "observation": {"stuck": 0.05, "state": "WAITING", "judge": "jev"}}]);
    let mut cleared = Vec::new();
    monitor.observe(&calm, &mut cleared);
    let cleared = decided(&monitor, cleared);
    assert!(matches!(&cleared[0], Event::Clear { evidence, .. }
        if evidence["stuck"] == 0.05 && evidence["event_id"] == 62));
}

/// A latest judgement of `session_resident_r1` at `event_id`: scored
/// `stuck` by `judge`, of the execution started at `execution`, ended
/// at `ended`.
fn judgement_of(
    event_id: i64,
    stuck: Option<f64>,
    judge: &str,
    execution: Option<i64>,
    ended: Option<i64>,
) -> Value {
    let mut observation = json!({"state": "WAITING", "judge": judge});
    if let Some(stuck) = stuck {
        observation["stuck"] = json!(stuck);
    }
    json!([{"session_id": "session_resident_r1", "agent_id": "agent_resident_r1",
            "event_id": event_id, "at_ms": 0, "observation": observation,
            "ended_event": ended, "ended_cause": ended.map(|_| "stopped"),
            "execution_event": execution}])
}

/// The owner judges `key` `verdict` (`spawn alert judge`), read as the
/// next pass reads the control stream.
fn judge(monitor: &mut Monitor, key: &str, verdict: &str) {
    let events = feed(
        monitor,
        500,
        0,
        json!({"type": "alert.judged", "key": key, "verdict": verdict}),
    );
    assert!(
        events.is_empty(),
        "a judgement decides no event: {events:?}"
    );
    assert!(!monitor.is_open(key), "judged {verdict}: cleared");
}

/// Issue #80 defect 2: an `agent_stuck` judged `false`, `stale` or
/// `duplicate` does not come back under the next observation's key.
/// Three more stuck judgements (new event ids) fire nothing; one under
/// 0.5 ends the stretch, and the next stuck one fires, once.
#[test]
fn a_judged_stuck_alert_holds_its_session_until_its_stretch_ends() {
    for verdict in ["false", "stale", "duplicate"] {
        let mut monitor = monitor();
        let stuck = |id| judgement_of(id, Some(0.9), "jev", Some(40), None);
        let fired = observed(&mut monitor, &stuck(100));
        assert_eq!(fires(&fired), ["agent_stuck:session_resident_r1:100"]);
        commit(&mut monitor, &fired);
        judge(&mut monitor, "agent_stuck:session_resident_r1:100", verdict);
        for id in 101..=103 {
            let again = observed(&mut monitor, &stuck(id));
            assert!(again.is_empty(), "{verdict}, judgement {id}: {again:?}");
        }
        let calm = observed(
            &mut monitor,
            &judgement_of(104, Some(0.2), "jev", Some(40), None),
        );
        assert!(calm.is_empty(), "{verdict}: nothing open: {calm:?}");
        let next = observed(&mut monitor, &stuck(105));
        assert_eq!(
            fires(&next),
            ["agent_stuck:session_resident_r1:105"],
            "{verdict}: a new stretch"
        );
        commit(&mut monitor, &next);
        assert!(
            observed(&mut monitor, &stuck(106)).is_empty(),
            "{verdict}: once"
        );
    }
}

/// Issue #80 (review 519-a F3): only an alert judged while open holds
/// its session. One its stretch's end cleared first (a score under
/// 0.5), judged after, holds nothing: the next stuck judgement fires.
#[test]
fn a_stuck_alert_judged_after_its_stretch_ended_holds_nothing() {
    for verdict in ["false", "stale", "duplicate"] {
        let mut monitor = monitor();
        let fired = observed(
            &mut monitor,
            &judgement_of(100, Some(0.9), "jev", Some(40), None),
        );
        commit(&mut monitor, &fired);
        let calm = observed(
            &mut monitor,
            &judgement_of(101, Some(0.2), "jev", Some(40), None),
        );
        assert!(
            matches!(calm.as_slice(), [Event::Clear { .. }]),
            "{verdict}: {calm:?}"
        );
        commit(&mut monitor, &calm);
        judge(&mut monitor, "agent_stuck:session_resident_r1:100", verdict);
        assert_eq!(
            fires(&observed(
                &mut monitor,
                &judgement_of(102, Some(0.9), "jev", Some(40), None)
            )),
            ["agent_stuck:session_resident_r1:102"],
            "{verdict}: a new stretch"
        );
    }
}

/// Issue #80: what ends a judged stretch besides a score under 0.5: a
/// rules judgement with no `stuck`, the end of its execution, another
/// execution current (a restart no pass saw end). A model judgement
/// with no score (a judge that failed) ends nothing.
#[test]
fn a_judged_stuck_stretch_ends_at_a_rules_judgement_an_end_or_a_new_execution() {
    // (what, the fired alert's execution, the judgement after the
    // verdict, the next stuck judgement's execution, it fires)
    let cases = [
        (
            "a rules judgement",
            Some(40),
            judgement_of(101, None, "rules", Some(40), None),
            Some(40),
            true,
        ),
        (
            "its execution's end",
            None,
            judgement_of(101, Some(0.9), "jev", None, Some(90)),
            None,
            true,
        ),
        (
            "another execution",
            Some(40),
            judgement_of(101, None, "jev", Some(50), None),
            Some(50),
            true,
        ),
        (
            "a judge with no score",
            Some(40),
            judgement_of(101, None, "jev", Some(40), None),
            Some(40),
            false,
        ),
    ];
    for (what, execution, ending, next_execution, fires_again) in cases {
        let mut monitor = monitor();
        let fired = observed(
            &mut monitor,
            &judgement_of(100, Some(0.9), "jev", execution, None),
        );
        assert_eq!(
            fires(&fired),
            ["agent_stuck:session_resident_r1:100"],
            "{what}"
        );
        assert_eq!(fired_evidence(&fired)["execution_event"], json!(execution));
        commit(&mut monitor, &fired);
        judge(&mut monitor, "agent_stuck:session_resident_r1:100", "stale");
        let between = observed(&mut monitor, &ending);
        assert!(between.is_empty(), "{what}: {between:?}");
        let next = observed(
            &mut monitor,
            &judgement_of(102, Some(0.9), "jev", next_execution, None),
        );
        if fires_again {
            assert_eq!(
                fires(&next),
                ["agent_stuck:session_resident_r1:102"],
                "{what}"
            );
        } else {
            assert!(next.is_empty(), "{what}: {next:?}");
        }
    }
}

fn fired_evidence(events: &[Event]) -> Value {
    match events {
        [Event::Fire { evidence, .. }] => evidence.clone(),
        _ => panic!("one fire: {events:?}"),
    }
}

/// The alert row the store holds for a fire, cleared with
/// `cleared_evidence`, fired at `fired_at_ms`.
fn stored_row(events: &[Event], fired_at_ms: i64, cleared_evidence: &Value) -> Value {
    let [
        Event::Fire {
            key,
            kind,
            subject,
            evidence,
            text,
            ..
        },
    ] = events
    else {
        panic!("one fire: {events:?}");
    };
    json!({"key": key, "kind": kind, "subject": subject, "state": "cleared",
           "notice": false, "text": text, "evidence": evidence,
           "fired_event_id": 1, "fired_at_ms": fired_at_ms,
           "cleared_event_id": 2, "cleared_at_ms": fired_at_ms + 1,
           "cleared_evidence": cleared_evidence})
}

/// Issue #80: the judged stretch is rebuilt from the alert rows a
/// restarted step starts with: its session's newest `agent_stuck`,
/// cleared by a judgement, holds it until its stretch ends. A newer
/// alert of the session (its stretch had ended), or another execution
/// current, holds nothing.
#[test]
fn a_judged_stuck_stretch_survives_a_restart_of_the_step() {
    let stuck = |id, execution| judgement_of(id, Some(0.9), "jev", Some(execution), None);
    let mut before = monitor();
    let first = observed(&mut before, &stuck(100, 40));
    let judged = stored_row(&first, 1000, &json!({"judged": "stale"}));

    let mut restarted = monitor();
    restarted.seed_rows(&json!([judged.clone()]));
    for id in 101..=103 {
        let again = observed(&mut restarted, &stuck(id, 40));
        assert!(
            again.is_empty(),
            "judgement {id} after a restart: {again:?}"
        );
    }
    assert!(
        observed(
            &mut restarted,
            &judgement_of(104, Some(0.2), "jev", Some(40), None)
        )
        .is_empty()
    );
    assert_eq!(
        fires(&observed(&mut restarted, &stuck(105, 40))),
        ["agent_stuck:session_resident_r1:105"]
    );

    // A newer alert of the session, cleared by its condition: the
    // judged stretch had ended before it.
    let mut later = monitor();
    let second = observed(&mut later, &stuck(200, 40));
    let newer = stored_row(&second, 2000, &json!({"stuck": 0.1, "event_id": 201}));
    let mut restarted = monitor();
    restarted.seed_rows(&json!([judged.clone(), newer]));
    assert_eq!(
        fires(&observed(&mut restarted, &stuck(202, 40))),
        ["agent_stuck:session_resident_r1:202"]
    );

    // Restarted with another execution current.
    let mut restarted = monitor();
    restarted.seed_rows(&json!([judged]));
    assert_eq!(
        fires(&observed(&mut restarted, &stuck(300, 50))),
        ["agent_stuck:session_resident_r1:300"]
    );
}

/// Issue #80: the alert says why the rules asked the model and how long
/// before that judgement the engine last moved, as the observation
/// records them; an observation without them says neither.
#[test]
fn a_stuck_alert_carries_its_ambiguity_and_its_last_progress() {
    let mut step = monitor();
    step.settings.stuck_idle_dwell_ms = 0;
    let observation = json!([{"session_id": "session_resident_r1",
        "agent_id": "agent_resident_r1", "event_id": 60, "at_ms": 0,
        "observation": {"stuck": 0.9, "state": "WAITING", "judge": "jev",
                        "ambiguity": "turn_stopped_idle",
                        "evidence": {"progress_ms": 8_400, "quiet_ms": 1_000}}}]);
    let fired = observed(&mut step, &observation);
    let evidence = fired_evidence(&fired);
    assert_eq!(evidence["ambiguity"], "turn_stopped_idle");
    assert_eq!(evidence["progress_secs"], 8);
    let Event::Fire { text, .. } = &fired[0] else {
        panic!("a fire");
    };
    assert!(
        text.ends_with("WAITING (turn_stopped_idle, last progress 8 s before)"),
        "{text}"
    );

    let mut plain = monitor();
    let fired = observed(&mut plain, &judgement_of(61, Some(0.9), "jev", None, None));
    let evidence = fired_evidence(&fired);
    assert!(evidence.get("ambiguity").is_none() && evidence.get("progress_secs").is_none());
    let Event::Fire { text, .. } = &fired[0] else {
        panic!("a fire");
    };
    assert_eq!(text, "session_resident_r1 is stuck (0.90): WAITING");
}

/// One mission (`accept`: `gate` or `review`) and its task #7 with
/// `agent_worker_w`, moved by `records` (each a control record, its
/// event id 10, 11, ...).
fn worker_monitor(accept: &str, records: &[Value]) -> Monitor {
    let mut monitor = monitor();
    let mut all = vec![
        (
            1,
            json!({"type": "mission.added", "id": 4, "text": "m", "origin": "human"}),
        ),
        (
            2,
            json!({"type": "mission.configured", "id": 4, "accept": accept}),
        ),
        (
            10,
            json!({"type": "task.assigned", "id": 7, "mission_id": 4,
                   "agent_id": "agent_worker_w", "objective": 26}),
        ),
        (
            11,
            json!({"type": "task.delivered", "id": 7, "command_id": 3}),
        ),
    ];
    all.extend((12..).zip(records.iter().cloned()));
    for (id, record) in all {
        let events = feed(&mut monitor, id, id * 1000, record);
        commit(&mut monitor, &events);
    }
    monitor
}

/// A judgement of `session` (`agent`) at event 100, stuck 0.9, WAITING.
fn stuck_of(session: &str, agent: &str) -> Value {
    json!([{"session_id": session, "agent_id": agent, "event_id": 100, "at_ms": 0,
            "observation": {"stuck": 0.9, "state": "WAITING", "judge": "jev"}}])
}

fn observed(monitor: &mut Monitor, observations: &Value) -> Vec<Event> {
    let mut out = Vec::new();
    monitor.observe(observations, &mut out);
    decided(monitor, out)
}

/// Objective 057 (a): a worker whose task is past its part fires
/// nothing, whatever the judge's score: reported (waiting for its gate,
/// or for a review), gated stale (reported again), accepted by its
/// review (waiting for its landing), landing after an accepted gate (or
/// held behind the owner's hold: `task.held` leaves it landing), landed.
#[test]
fn a_worker_whose_part_is_done_is_never_alerted_stuck() {
    let reported = json!({"type": "task.reported", "id": 7, "commit": "c"});
    let cases: Vec<(&str, &str, Vec<Value>)> = vec![
        (
            "reported, waiting for its gate",
            "gate",
            vec![reported.clone()],
        ),
        (
            "reported, waiting for a review",
            "review",
            vec![reported.clone()],
        ),
        (
            "gated stale: reported again",
            "gate",
            vec![
                reported.clone(),
                json!({"type": "task.gated", "id": 7, "verdict": "stale"}),
            ],
        ),
        (
            "gated accepted: landing",
            "gate",
            vec![
                reported.clone(),
                json!({"type": "task.gated", "id": 7, "verdict": "accepted"}),
            ],
        ),
        (
            "landing, held behind the owner's hold",
            "gate",
            vec![
                reported.clone(),
                json!({"type": "task.gated", "id": 7, "verdict": "accepted"}),
                json!({"type": "task.held", "id": 7, "hold": 2, "source": "/s"}),
            ],
        ),
        (
            "reviewed accepted",
            "review",
            vec![
                reported.clone(),
                json!({"type": "task.reviewed", "id": 7, "accepted": true}),
            ],
        ),
        (
            "landed",
            "gate",
            vec![
                reported.clone(),
                json!({"type": "task.gated", "id": 7, "verdict": "accepted"}),
                json!({"type": "task.landed", "id": 7}),
            ],
        ),
    ];
    for (what, accept, records) in cases {
        let mut monitor = worker_monitor(accept, &records);
        let out = observed(
            &mut monitor,
            &stuck_of("session_worker_w", "agent_worker_w"),
        );
        assert!(out.is_empty(), "{what}: {out:?}");
    }
}

/// Objective 057 (b): a worker stuck in its own work (its task
/// delivered) fires once, naming its task and the one command that acts
/// on it; one whose task went back for revision names its task, and no
/// command (a restart takes a delivered task only).
#[test]
fn a_worker_stuck_in_its_task_names_the_task_and_its_command() {
    let mut monitor = worker_monitor("gate", &[]);
    let out = observed(
        &mut monitor,
        &stuck_of("session_worker_w", "agent_worker_w"),
    );
    assert_eq!(fires(&out), ["agent_stuck:session_worker_w:100"]);
    let Event::Fire { evidence, text, .. } = &out[0] else {
        panic!("a fire");
    };
    assert_eq!(evidence["task"], 7);
    assert_eq!(evidence["task_state"], "delivered");
    assert_eq!(evidence["command"], "spawn task restart --id 7");
    assert_eq!(evidence["event_id"], 100);
    assert!(text.contains("spawn task restart --id 7"), "{text}");
    commit(&mut monitor, &out);
    let again = observed(
        &mut monitor,
        &stuck_of("session_worker_w", "agent_worker_w"),
    );
    assert!(again.is_empty(), "one alert: {again:?}");

    let mut revising = worker_monitor(
        "gate",
        &[
            json!({"type": "task.reported", "id": 7, "commit": "c"}),
            json!({"type": "task.gated", "id": 7, "verdict": "rejected", "revision": 0}),
        ],
    );
    let out = observed(
        &mut revising,
        &stuck_of("session_worker_w", "agent_worker_w"),
    );
    let Event::Fire { evidence, .. } = &out[0] else {
        panic!("a fire: {out:?}");
    };
    assert_eq!(evidence["task"], 7);
    assert_eq!(evidence["task_state"], "revise");
    assert_eq!(evidence["command"], json!(null));
}

/// Objective 057 (a): an open stuck alert of a worker clears at the
/// record that moved its task past its part, that record's id its
/// `event_id`: its `task.reported`, and as well a `task.gated` or a
/// `task.landed` for one still open.
#[test]
fn a_workers_stuck_alert_clears_at_its_tasks_report() {
    for (records, clearing) in [
        (
            vec![json!({"type": "task.reported", "id": 7, "commit": "c"})],
            "task.reported",
        ),
        (
            vec![
                json!({"type": "task.reported", "id": 7, "commit": "c"}),
                json!({"type": "task.gated", "id": 7, "verdict": "stale"}),
            ],
            "task.reported",
        ),
    ] {
        let mut monitor = worker_monitor("gate", &[]);
        let fired = observed(
            &mut monitor,
            &stuck_of("session_worker_w", "agent_worker_w"),
        );
        commit(&mut monitor, &fired);
        let mut cleared = Vec::new();
        for (offset, record) in records.iter().enumerate() {
            let id = 200 + i64::try_from(offset).unwrap_or_default();
            let events = feed(&mut monitor, id, 0, record.clone());
            let events = decided(&monitor, events);
            commit(&mut monitor, &events);
            cleared.extend(
                events
                    .into_iter()
                    .filter(|event| matches!(event, Event::Clear { .. })),
            );
        }
        assert_eq!(cleared.len(), 1, "{cleared:?}");
        assert!(matches!(&cleared[0], Event::Clear { key, evidence }
            if key == "agent_stuck:session_worker_w:100" && evidence["event_id"] == 200
                && evidence["record"] == clearing && evidence["task"] == 7));
        let after = observed(
            &mut monitor,
            &stuck_of("session_worker_w", "agent_worker_w"),
        );
        assert!(after.is_empty(), "nothing fires again: {after:?}");
    }
    // Landed by its gate's landing: cleared at the gated accepted.
    let mut monitor = worker_monitor(
        "gate",
        &[json!({"type": "task.reported", "id": 7, "commit": "c"})],
    );
    monitor.known.insert(
        "agent_stuck:session_worker_w:100".to_string(),
        Row {
            kind: "agent_stuck".to_string(),
            subject: "session_worker_w".to_string(),
            state: "open".to_string(),
            evidence: json!({"agent_id": "agent_worker_w", "event_id": 100}),
            fired_event_id: 101,
            fired_at_ms: 0,
        },
    );
    let events = feed(
        &mut monitor,
        300,
        0,
        json!({"type": "task.gated", "id": 7, "verdict": "accepted"}),
    );
    let cleared: Vec<Event> = decided(&monitor, events)
        .into_iter()
        .filter(|event| matches!(event, Event::Clear { .. }))
        .collect();
    assert!(matches!(&cleared[..], [Event::Clear { evidence, .. }]
        if evidence["event_id"] == 300 && evidence["record"] == "task.gated"
            && evidence["task_state"] == "landing"));
}

/// A resident outlives its tasks: one whose task is reported is still
/// alerted stuck (it takes other work), naming no task; its task's
/// report clears nothing.
#[test]
fn a_resident_whose_task_is_reported_is_still_alerted() {
    let mut monitor = monitor();
    for (id, record) in [
        (
            1,
            json!({"type": "mission.added", "id": 4, "text": "m", "origin": "human"}),
        ),
        (
            10,
            json!({"type": "task.assigned", "id": 8, "mission_id": 4,
                   "agent_id": "agent_resident_r1", "objective": null}),
        ),
        (
            11,
            json!({"type": "task.delivered", "id": 8, "command_id": 3}),
        ),
    ] {
        let events = feed(&mut monitor, id, 0, record);
        commit(&mut monitor, &events);
    }
    let out = observed(
        &mut monitor,
        &stuck_of("session_resident_r1", "agent_resident_r1"),
    );
    assert_eq!(fires(&out), ["agent_stuck:session_resident_r1:100"]);
    commit(&mut monitor, &out);
    let reported = feed(
        &mut monitor,
        120,
        0,
        json!({"type": "task.reported", "id": 8, "commit": "c"}),
    );
    assert!(
        !reported
            .iter()
            .any(|event| matches!(event, Event::Clear { .. })),
        "{reported:?}"
    );
    commit(&mut monitor, &reported);
    monitor.known.clear();
    let out = observed(
        &mut monitor,
        &stuck_of("session_resident_r1", "agent_resident_r1"),
    );
    let Event::Fire { evidence, .. } = &out[0] else {
        panic!("a fire: {out:?}");
    };
    assert_eq!(evidence["task"], json!(null));
    assert_eq!(evidence["command"], json!(null));
}

fn supervisor_stuck() -> Value {
    stuck_of("session_supervisor", "agent_supervisor")
}

fn item(tag: &str, agent: Option<&str>, judgement: bool) -> super::state::DispatchItem {
    super::state::DispatchItem {
        tag: tag.to_string(),
        agent: agent.map(str::to_string),
        judgement,
    }
}

/// Objective 057 (a): the supervisor with nothing to dispatch fires
/// nothing, whatever the judge's score; each of its three conditions
/// fires one: a question to the owner, a pending or told escalation
/// (a worker's own judgement excepted while it holds its task), a
/// mission waiting for its first task. Its plan unread: its judgement
/// alone, as before.
#[test]
fn the_supervisor_is_alerted_stuck_only_with_something_to_dispatch() {
    // Its one mission's task with a worker: nothing to dispatch.
    let mut monitor = worker_monitor("gate", &[]);
    monitor.supervisor = Some(super::Dispatch::default());
    assert!(observed(&mut monitor, &supervisor_stuck()).is_empty());
    // A worker's judgement about its task is the worker's (its own alert).
    monitor.supervisor = Some(super::Dispatch {
        question: false,
        items: vec![item("session_worker_w 99", Some("agent_worker_w"), true)],
    });
    assert!(observed(&mut monitor, &supervisor_stuck()).is_empty());

    let fired = |dispatch: super::Dispatch, monitor: &mut Monitor| {
        monitor.supervisor = Some(dispatch);
        let out = observed(monitor, &supervisor_stuck());
        assert_eq!(fires(&out), ["agent_stuck:session_supervisor:100"]);
        let Event::Fire { evidence, .. } = &out[0] else {
            panic!("a fire");
        };
        evidence["dispatch"].clone()
    };
    // 1. A question to the owner.
    let mut asking = worker_monitor("gate", &[]);
    let why = fired(
        super::Dispatch {
            question: true,
            items: Vec::new(),
        },
        &mut asking,
    );
    assert_eq!(why, json!(["a question to the owner"]));
    // 2. A pending or told escalation: a report to review, a stall, a
    // worker's judgement while it holds no task.
    for escalation in [
        item("session_worker_w report-7-0", Some("agent_worker_w"), false),
        item("missions stall-7-halted-3", None, false),
        item("session_worker_x 98", Some("agent_worker_x"), true),
    ] {
        let mut escalated = worker_monitor("gate", &[]);
        let tag = escalation.tag.clone();
        let why = fired(
            super::Dispatch {
                question: false,
                items: vec![escalation],
            },
            &mut escalated,
        );
        assert_eq!(why, json!([format!("escalation {tag}")]));
    }
    // 3. A mission of its own waiting for its first task (a gated
    // mission's objectives are the integrator's).
    let mut waiting = worker_monitor("gate", &[]);
    let mut events = Vec::new();
    waiting.feed(
        50,
        0,
        &json!({"type": "mission.added", "id": 5, "text": "n", "origin": "human"}),
        &mut events,
    );
    waiting.feed(
        51,
        0,
        &json!({"type": "mission.added", "id": 6, "text": "g", "origin": "human"}),
        &mut events,
    );
    waiting.feed(
        52,
        0,
        &json!({"type": "mission.configured", "id": 6, "accept": "gate"}),
        &mut events,
    );
    let why = fired(super::Dispatch::default(), &mut waiting);
    assert_eq!(why, json!(["mission #5 waits for its first task"]));
    // Unread: the judgement alone.
    let mut unread = worker_monitor("gate", &[]);
    unread.supervisor = None;
    assert_eq!(
        fires(&observed(&mut unread, &supervisor_stuck())),
        ["agent_stuck:session_supervisor:100"]
    );
}

/// Objective 057 (a): the supervisor's open stuck alert clears once it
/// has nothing to dispatch, at the latest record the step read.
#[test]
fn the_supervisors_stuck_alert_clears_once_nothing_is_to_dispatch() {
    let mut monitor = worker_monitor("gate", &[]);
    monitor.supervisor = Some(super::Dispatch {
        question: true,
        items: Vec::new(),
    });
    let fired = observed(&mut monitor, &supervisor_stuck());
    commit(&mut monitor, &fired);
    monitor.supervisor = Some(super::Dispatch::default());
    monitor.watermark = 120;
    let cleared = observed(&mut monitor, &supervisor_stuck());
    assert!(matches!(&cleared[..], [Event::Clear { key, evidence }]
        if key == "agent_stuck:session_supervisor:100" && evidence["event_id"] == 120
            && evidence["nothing_to_dispatch"] == true));
}

/// `owner_request_waiting` (S23): an owner's landing request with no
/// outcome fires once at SPAWN_ALERT_OWNER_REQUEST_SECS after it was
/// recorded, never before, naming the withdrawal that ends it; the step
/// plans its pass for that time; its outcome (a `source.moved` naming
/// it) clears it; one refused before its bound fires nothing; a
/// `source.push_no_verdict` is no outcome; 0 disables the check.
#[test]
fn an_owner_request_with_no_outcome_for_its_bound_fires_once_and_its_outcome_clears_it() {
    let mut monitor = monitor();
    let source = "/live/missions/spawn.git";
    let commit_a = "a".repeat(40);
    for (event_id, record) in [
        (
            10,
            json!({"type": "source.push_requested", "source": source, "commit": commit_a,
                   "ref": format!("refs/spawn-owner/{commit_a}")}),
        ),
        (
            11,
            json!({"type": "source.push_requested", "source": source, "commit": "b".repeat(40),
                   "ref": "refs/spawn-owner/b"}),
        ),
        (
            12,
            json!({"type": "source.push_refused", "request": 11, "reason": "a conflict"}),
        ),
        (
            13,
            json!({"type": "source.push_no_verdict", "request": 10, "reason": "host fault"}),
        ),
    ] {
        assert!(feed(&mut monitor, event_id, 1000, record).is_empty());
    }
    monitor.plan(1000);
    assert_eq!(
        monitor.next_bound_ms,
        Some(1000 + 3_600_000),
        "planned at its bound"
    );
    let mut early = Vec::new();
    monitor.bounds(1000 + 3_599_999, &mut early);
    assert!(early.is_empty(), "never before its bound: {early:?}");
    let mut due = Vec::new();
    monitor.bounds(1000 + 3_600_000, &mut due);
    assert_eq!(
        fires(&due),
        ["owner_request_waiting:10"],
        "the refused one fires nothing"
    );
    let Event::Fire {
        subject,
        evidence,
        text,
        ..
    } = &due[0]
    else {
        panic!("a fire");
    };
    assert_eq!(subject, source);
    assert_eq!(evidence["request"], 10);
    assert_eq!(evidence["commit"], commit_a.as_str());
    assert_eq!(evidence["event_id"], 10);
    assert_eq!(evidence["waited_ms"], 3_600_000);
    assert_eq!(evidence["withdraw"], "spawn mission push --withdraw 10");
    assert!(
        text.contains(
            "request #10 (aaaaaaaaaaaa) on /live/missions/spawn.git has had no outcome for 1 h"
        ) && text.contains("`spawn mission push --withdraw 10`"),
        "{text}"
    );
    let recorded = decided(&monitor, due);
    commit(&mut monitor, &recorded);
    let mut again = Vec::new();
    monitor.bounds(1000 + 7_200_000, &mut again);
    assert!(decided(&monitor, again).is_empty(), "once per request");
    monitor.plan(1000 + 7_200_000);
    assert_eq!(monitor.next_bound_ms, None, "nothing left to plan");

    let moved = feed(
        &mut monitor,
        20,
        9000,
        json!({"type": "source.moved", "source": source, "from": "c".repeat(40),
               "to": commit_a, "request": 10, "by": "human"}),
    );
    let cleared = decided(&monitor, moved);
    assert!(
        matches!(&cleared[..], [Event::Clear { key, evidence }]
            if key == "owner_request_waiting:10" && evidence["event_id"] == 20
                && evidence["record"] == "source.moved"),
        "{cleared:?}"
    );
    assert!(monitor.owner_requests.is_empty());

    let mut off = Monitor::with(Settings {
        owner_request_ms: 0,
        ..settings()
    });
    feed(
        &mut off,
        10,
        1000,
        json!({"type": "source.push_requested", "source": source, "commit": commit_a}),
    );
    let mut none = Vec::new();
    off.bounds(i64::MAX / 2, &mut none);
    assert!(none.is_empty(), "0 disables it");
}

/// The stuck alert against the real store: the session's events are
/// appended to a schema of its own in the test database
/// (`SPAWN_TEST_DATABASE_URL`, never the live one) and read back by
/// `alert_observations`, as the loop's step reads them.
/// An alert clears only on evidence after what it fired on, whatever
/// restarts (objective 050): the step meets a history with a halt, its
/// resume and a second halt, two dumps and a good then a failed drill.
/// Objective 193: `archive_failed`, from the archive's events
/// (alerts/archives.rs).
mod archive_failed;

mod drilled;

mod history_paging;

mod restarts;

mod server_errors;

mod host_fault_streaks;

mod source_reds;

mod stalls;

mod through_the_store;

#[test]
fn a_model_login_that_expired_clears_when_its_execution_does() {
    let mut monitor = monitor();
    let interrupted = feed(
        &mut monitor,
        70,
        0,
        json!({"type": "execution.interrupted", "agent_id": "agent_worker_a",
               "session_id": "session_worker_a", "execution_id": "exec_auth",
               "cause": "model_auth",
               "evidence": {"error": "authentication_failed", "status": 401}}),
    );
    assert_eq!(fires(&interrupted), ["model_auth:70"]);
    let Event::Fire {
        subject, evidence, ..
    } = &interrupted[0]
    else {
        panic!("a fire");
    };
    assert_eq!(subject, "session_worker_a");
    assert_eq!(evidence["execution_id"], "exec_auth");
    let recorded = decided(&monitor, interrupted);
    commit(&mut monitor, &recorded);

    let cleared = feed(
        &mut monitor,
        71,
        0,
        json!({"type": "execution.cleared", "execution_id": "exec_auth",
               "session_id": "session_worker_a", "waited_ms": 9000}),
    );
    let cleared = decided(&monitor, cleared);
    assert!(matches!(&cleared[0], Event::Clear { key, evidence }
        if key == "model_auth:70" && evidence["waited_ms"] == 9000));
}

#[test]
fn evidence_never_holds_a_url_password() {
    let secret = "postgres://spawn:pa55w0rd@db:5432/spawn_test";
    let scrubbed = scrub(&format!("cannot connect to {secret}: refused"));
    assert!(!scrubbed.contains("pa55w0rd"), "{scrubbed}");
    assert!(scrubbed.contains("postgres://spawn:***@db:5432/spawn_test"));
    let value = scrub_value(&json!({"error": format!("{secret} refused"), "n": 3}));
    assert!(!value.to_string().contains("pa55w0rd"), "{value}");
    assert_eq!(value["n"], 3);
    // A URL without a password, and plain text, are left as they are.
    assert_eq!(
        scrub("see postgres://db:5432/x"),
        "see postgres://db:5432/x"
    );
    assert_eq!(scrub("no url here"), "no url here");
}

#[test]
fn the_text_form_names_the_kind_and_the_subject_of_each_alert() {
    let alerts = json!([
        {"key": "mission_halted:4:9", "kind": "mission_halted", "subject": "mission #4",
         "state": "open", "fired_at_ms": 1_760_000_000_000_i64,
         "text": "mission #4 halted: three rejections"},
        {"key": "task_state:7:10", "kind": "task_state", "subject": "task #7",
         "state": "notice", "fired_at_ms": 1_760_000_000_000_i64,
         "text": "task #7: none -> assigned (by task.assigned)"},
    ]);
    let lines: Vec<String> = alerts.as_array().unwrap().iter().map(line).collect();
    assert!(lines[0].contains("mission_halted") && lines[0].contains("mission #4"));
    assert!(lines[0].starts_with("open "));
    assert!(lines[1].contains("task_state") && lines[1].contains("task #7"));
    assert!(lines[1].starts_with("notice "));
    // One line per alert, and the same array the API answers: both are
    // `window`'s answer, shaped by the store's one method.
    assert_eq!(lines.len(), alerts.as_array().unwrap().len());
}

#[test]
fn the_window_is_a_span_or_the_configured_default() {
    assert_eq!(window_ms(Some("90s")), Ok(90_000));
    assert_eq!(window_ms(Some("30m")), Ok(1_800_000));
    assert_eq!(window_ms(Some("2h")), Ok(7_200_000));
    assert_eq!(window_ms(Some("1d")), Ok(86_400_000));
    assert_eq!(window_ms(Some("1500")), Ok(1500));
    assert_eq!(parse_span("500ms"), Some(500));
    assert!(window_ms(Some("soon")).is_err());
}

#[test]
fn a_time_is_rendered_in_utc() {
    let (year, month, day, hour, minute, second) = civil(1_760_000_000_000);
    assert_eq!((year, month, day), (2025, 10, 9));
    assert_eq!((hour, minute, second), (8, 53, 20));
    assert_eq!(time_text(0), "1970-01-01 00:00:00");
}

/// Objective 074: a database that outgrows what the live event log
/// justifies (at or above the floor, above the ratio times the log's
/// bytes) opens one `database_size` alert; it clears at the first
/// reading that finds it no longer so.
mod database_size;

#[test]
fn stuck_alert_waits_for_idle_and_quiet_dwell_hysteresis() {
    let obs = |id: i64, amb: &str, quiet: i64| {
        json!([{
            "session_id": "session_worker_w",
            "agent_id": "agent_worker_w",
            "event_id": id,
            "at_ms": 0,
            "observation": {
                "stuck": 0.9, "state": "WAITING", "judge": "jev",
                "ambiguity": amb,
                "evidence": {"quiet_ms": quiet, "progress_ms": quiet}
            }
        }])
    };
    let mut m = monitor();
    assert!(observed(&mut m, &obs(10, "turn_stopped_idle", 59_999)).is_empty());
    assert_eq!(
        fires(&observed(&mut m, &obs(11, "turn_stopped_idle", 60_000))),
        ["agent_stuck:session_worker_w:11"]
    );
    let mut q = monitor();
    assert!(observed(&mut q, &obs(20, "quiet_live", 179_999)).is_empty());
    assert_eq!(
        fires(&observed(&mut q, &obs(21, "quiet_live", 180_000))),
        ["agent_stuck:session_worker_w:21"]
    );
}

#[test]
fn stuck_alert_clears_on_rules_progress_event_and_execution_cleared() {
    fn cleared_keys(evs: &[Event]) -> Vec<&str> {
        evs.iter()
            .filter_map(|e| match e {
                Event::Clear { key, .. } => Some(key.as_str()),
                _ => None,
            })
            .collect()
    }
    let mut m = monitor();
    let stuck_obs = |id: i64, progress: Option<i64>| {
        let mut row = json!({
            "session_id": "session_resident_r1", "agent_id": "agent_resident_r1",
            "event_id": id, "at_ms": 0, "execution_event": 50,
            "observation": {"stuck": 0.9, "state": "WAITING", "judge": "jev"}
        });
        if let Some(p) = progress {
            row["progress_event"] = json!(p);
        }
        json!([row])
    };
    let mut run_obs = |obs: &Value| {
        let ev = observed(&mut m, obs);
        let out = decided(&m, ev);
        commit(&mut m, &out);
        out
    };
    assert_eq!(
        fires(&run_obs(&stuck_obs(100, None))),
        ["agent_stuck:session_resident_r1:100"]
    );
    let rules = json!([{"session_id": "session_resident_r1", "agent_id": "agent_resident_r1",
        "event_id": 110, "at_ms": 0, "execution_event": 50,
        "observation": {"state": "WORKING", "judge": "rules"}}]);
    assert_eq!(
        cleared_keys(&run_obs(&rules)),
        ["agent_stuck:session_resident_r1:100"]
    );
    assert_eq!(
        fires(&run_obs(&stuck_obs(120, None))),
        ["agent_stuck:session_resident_r1:120"]
    );
    let progress_out = run_obs(&stuck_obs(120, Some(125)));
    assert_eq!(
        cleared_keys(&progress_out),
        ["agent_stuck:session_resident_r1:120"]
    );
    assert_eq!(
        fires(&run_obs(&stuck_obs(140, None))),
        ["agent_stuck:session_resident_r1:140"]
    );
    let exec_clr = feed(
        &mut m,
        150,
        0,
        json!({
            "type": "execution.cleared", "session_id": "session_resident_r1", "execution_id": "e1", "waited_ms": 100
        }),
    );
    assert_eq!(
        cleared_keys(&decided(&m, exec_clr)),
        ["agent_stuck:session_resident_r1:140"]
    );
}

#[test]
fn loop_principal_pane_not_ready_command_failure_is_suppressed() {
    let mut monitor = monitor();
    let commands = json!([
        {"command": 10, "agent_id": "a", "session_id": "s", "principal": "spawn-dispatch",
         "action": "input", "key": "dispatch-nudge-1",
         "error": format!("pane state Busy {}", spawn_core::bridge::PANE_NOT_READY)},
        {"command": 11, "agent_id": "a", "session_id": "s", "principal": "spawn-liveness",
         "action": "input", "key": "liveness-1",
         "error": spawn_core::bridge::PANE_NOT_READY},
        {"command": 12, "agent_id": "a", "session_id": "s", "principal": "spawn-dispatch",
         "action": "input", "key": "dispatch-2", "error": "terminal disappeared"},
        {"command": 13, "agent_id": "a", "session_id": "s", "principal": "human",
         "action": "input", "key": "human-1",
         "error": spawn_core::bridge::PANE_NOT_READY},
    ]);
    let mut out = Vec::new();
    monitor.commands(&commands, &mut out);
    assert_eq!(fires(&out), ["command_failed:12", "command_failed:13"]);
}

#[test]
fn delivered_task_silence_escalates_past_threshold_and_clears_on_activity_or_completion() {
    let mut m = monitor();
    // Seed task #7 in delivered state under active mission #1.
    let seeded = feed(
        &mut m,
        10,
        1_000,
        json!({
            "type": "mission.created",
            "id": 1,
            "origin": "human",
            "text": "Keep tasks observable",
            "accept": "review"
        }),
    );
    let ev_seeded = decided(&m, seeded);
    commit(&mut m, &ev_seeded);
    let assigned = feed(
        &mut m,
        11,
        2_000,
        json!({
            "type": "task.assigned",
            "id": 7,
            "mission_id": 1,
            "agent_id": "agent_worker_7",
            "kind": "ephemeral",
            "brief": "Run long corpus crawl"
        }),
    );
    let ev_assigned = decided(&m, assigned);
    commit(&mut m, &ev_assigned);
    let delivered = feed(
        &mut m,
        12,
        10_000,
        json!({ "type": "task.delivered", "id": 7, "command_id": 1 }),
    );
    let ev_delivered = decided(&m, delivered);
    commit(&mut m, &ev_delivered);

    // Within threshold (10 minutes quiet since engine output): no alert fires, and due time is planned.
    let t_ok = 10_000 + 10 * 60_000;
    let quiet_activity = json!({
        "7": { "since_ms": 10_000, "at_ms": 20_000, "event": "tool.completed", "tool_calls": 5 }
    });
    let mut out = Vec::new();
    m.task_activity(&quiet_activity, t_ok, &mut out);
    assert!(
        out.is_empty(),
        "quiet working within threshold must not alert: {out:?}"
    );
    m.plan(t_ok);
    assert_eq!(m.delivered_silence_due_ms, Some(20_000 + 1_200_000));

    // Past threshold (20 minutes silent): fires explicit task_stalled alert once.
    let t_stalled = 20_000 + 1_200_000;
    let mut out = Vec::new();
    m.task_activity(&quiet_activity, t_stalled, &mut out);
    let fired = decided(&m, out);
    assert_eq!(fires(&fired), ["task_stalled:7:20000"]);
    let Event::Fire { evidence, text, .. } = &fired[0] else {
        panic!("expected Fire");
    };
    assert_eq!(evidence["task"], 7);
    assert_eq!(evidence["silence_ms"], 1_200_000);
    assert_eq!(evidence["command"], "spawn task restart --id 7");
    assert!(text.contains("spawn task restart --id 7"), "{text}");
    commit(&mut m, &fired);

    // Idempotent while still silent.
    let mut repeat = Vec::new();
    m.task_activity(&quiet_activity, t_stalled + 30_000, &mut repeat);
    assert!(decided(&m, repeat).is_empty());

    // New engine output clears task_stalled immediately.
    let t_active = t_stalled + 40_000;
    let resumed_activity = json!({
        "7": { "since_ms": 10_000, "at_ms": t_active - 1_000, "event": "tool.started", "tool_calls": 6 }
    });
    let mut recovered = Vec::new();
    m.task_activity(&resumed_activity, t_active, &mut recovered);
    let cleared = decided(&m, recovered);
    assert_eq!(cleared.len(), 1);
    assert!(matches!(&cleared[0], Event::Clear { key, .. } if key == "task_stalled:7:20000"));
    commit(&mut m, &cleared);

    // A later silence past threshold after recovery fires under the new event timestamp key.
    let t_second_stall = (t_active - 1_000) + 1_200_000;
    let mut second = Vec::new();
    m.task_activity(&resumed_activity, t_second_stall, &mut second);
    let second_fired = decided(&m, second);
    assert_eq!(
        fires(&second_fired),
        [format!("task_stalled:7:{}", t_active - 1_000)]
    );
    commit(&mut m, &second_fired);

    // Transitioning out of delivered clears any open task_stalled alert.
    let reported = feed(
        &mut m,
        13,
        t_second_stall + 1_000,
        json!({ "type": "task.reported", "id": 7, "revision": 0, "report": "done" }),
    );
    assert!(
        reported
            .iter()
            .any(|ev| matches!(ev, Event::Clear { key, .. } if key == &format!("task_stalled:7:{}", t_active - 1_000))),
        "{reported:?}"
    );
}
