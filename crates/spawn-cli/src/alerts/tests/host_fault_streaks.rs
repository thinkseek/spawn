//! Pure fold tests for `host_fault_streak`: the fixed threshold decision,
//! the mission-level stable run key, in-place count updates, clear on a
//! breaking run / disappearance, run-identity replacement, restart and
//! owner-judgement semantics. The SQL run reconstruction is covered in
//! `crates/spawn-postgres/tests/alert_reds.rs`.

use super::super::state::Row;
use super::super::{Event, Monitor, Settings};
use super::{commit, decided, settings};
use serde_json::{Value, json};

const T0: i64 = 1_733_000_000_000;

fn streak(mission: i64, count: i64, first_event: i64, main_reds: i64, other: i64) -> Value {
    json!({
        "mission": mission,
        "count": count,
        "first_event": first_event,
        "last_event": first_event + count - 1,
        "first_ms": T0,
        "last_ms": T0 + count * 3_600_000,
        "main_reds": main_reds,
        "other_host_faults": other,
        "task_ids": ["task-1", "task-2"],
    })
}

fn reading(streaks: &[Value]) -> Value {
    json!({"streaks": streaks})
}

fn with_threshold(threshold: u32) -> Monitor {
    Monitor::with(Settings {
        host_fault_streak: threshold,
        ..settings()
    })
}

/// Run one reading through the decision + the store-side commit simulation.
fn read(monitor: &mut Monitor, now: i64, value: &Value) -> Vec<Event> {
    let mut out = Vec::new();
    monitor.host_fault_streaks(now, value, &mut out);
    let out = decided(monitor, out);
    commit(monitor, &out);
    out
}

fn streak_key(mission: i64, first_event: i64) -> String {
    format!("host_fault_streak:{mission}:{first_event}")
}

#[test]
fn counts_below_the_threshold_raise_nothing() {
    let mut monitor = with_threshold(3);
    let events = read(
        &mut monitor,
        T0 + 100_000,
        &reading(&[streak(4, 2, 9001, 2, 0)]),
    );
    assert!(events.is_empty(), "2 < threshold 3: {events:?}");
    assert!(monitor.known.is_empty());

    // The threshold is inclusive: exactly 3 fires.
    let events = read(
        &mut monitor,
        T0 + 200_000,
        &reading(&[streak(4, 3, 9001, 3, 0)]),
    );
    assert_eq!(super::fires(&events), [streak_key(4, 9001)]);
}

#[test]
fn the_default_threshold_fires_on_the_incident_shape_of_19_main_reds() {
    // `settings()` carries DEFAULT_HOST_FAULT_STREAK (5), the production
    // default from Settings::from_env.
    let mut monitor = Monitor::with(settings());
    let events = read(
        &mut monitor,
        T0 + 69 * 3_600_000 + 30 * 60_000,
        &reading(&[streak(3, 19, 8001, 19, 0)]),
    );
    assert_eq!(super::fires(&events), [streak_key(3, 8001)]);
    let Event::Fire {
        kind,
        subject,
        evidence,
        text,
        ..
    } = &events[0]
    else {
        panic!("expected Fire: {events:?}");
    };
    assert_eq!(*kind, "host_fault_streak");
    assert_eq!(subject, "mission #3");
    assert_eq!(evidence["count"], 19);
    assert_eq!(evidence["threshold"], 5);
    assert_eq!(evidence["main_reds"], 19);
    assert!(
        text.contains("mission #3 has 19 consecutive host-fault gate verdicts"),
        "{text}"
    );
    assert!(text.contains("all 19 on a red source main"), "{text}");
    assert!(text.contains("across 2 tasks"), "{text}");
    assert!(text.contains("source_main_red"), "{text}");
}

#[test]
fn a_pure_other_fault_run_fires_with_the_gate_logs_pointer_and_no_red_main_name() {
    // R1 review B2 at the fold level: five plain host faults (e.g. five
    // cannot_judge / database-crash verdicts) with main_reds == 0 cross the
    // default threshold and fire, but the alert text must not claim a
    // source_main_red alert exists.
    let mut monitor = Monitor::with(settings());
    let events = read(
        &mut monitor,
        T0 + 5 * 3_600_000,
        &reading(&[streak(6, 5, 9600, 0, 5)]),
    );
    assert_eq!(super::fires(&events), [streak_key(6, 9600)]);
    let Event::Fire { text, evidence, .. } = &events[0] else {
        panic!("expected Fire: {events:?}");
    };
    assert_eq!(evidence["main_reds"], 0);
    assert_eq!(evidence["other_host_faults"], 5);
    assert!(
        text.contains("mission #6 has 5 consecutive host-fault gate verdicts"),
        "{text}"
    );
    assert!(
        text.contains("(5 host-fault verdicts across 2 tasks)"),
        "{text}"
    );
    assert!(text.contains("gate logs"), "{text}");
    assert!(
        !text.contains("source_main_red"),
        "zero-main-red text must not name the red-main alert: {text}"
    );
}

#[test]
fn count_growth_updates_the_same_run_key_in_place() {
    let mut monitor = with_threshold(5);
    let first = read(
        &mut monitor,
        T0 + 5 * 3_600_000,
        &reading(&[streak(4, 5, 9001, 5, 0)]),
    );
    assert_eq!(super::fires(&first), [streak_key(4, 9001)]);

    let grown = streak(4, 6, 9001, 6, 0);
    let updates = read(
        &mut monitor,
        T0 + 6 * 3_600_000,
        &reading(std::slice::from_ref(&grown)),
    );
    assert_eq!(updates.len(), 1, "{updates:?}");
    match &updates[0] {
        Event::Update {
            key: update_key,
            evidence,
            text,
        } => {
            assert_eq!(update_key, &streak_key(4, 9001));
            assert_eq!(evidence["count"], 6);
            assert!(text.contains("6 consecutive"), "{text}");
        }
        other => panic!("expected Update: {other:?}"),
    }

    // Same fingerprint at a later pass: quiet.
    let repeat = read(&mut monitor, T0 + 7 * 3_600_000, &reading(&[grown]));
    assert!(repeat.is_empty(), "repeat must be quiet: {repeat:?}");
}

#[test]
fn a_breaking_verdict_clears_the_run_alert() {
    let mut monitor = with_threshold(5);
    let fired = read(
        &mut monitor,
        T0 + 5 * 3_600_000,
        &reading(&[streak(4, 5, 9001, 5, 0)]),
    );
    assert_eq!(super::fires(&fired).len(), 1);

    // The newest gate is an accepted verdict: the SQL returns no trailing
    // host run for the mission.
    let cleared = read(&mut monitor, T0 + 6 * 3_600_000, &reading(&[]));
    assert_eq!(cleared.len(), 1);
    assert!(matches!(&cleared[0], Event::Clear { key, .. } if key == &streak_key(4, 9001)));

    // No double clear on the next empty reading.
    let again = read(&mut monitor, T0 + 7 * 3_600_000, &reading(&[]));
    assert!(again.is_empty());
}

#[test]
fn a_new_run_after_a_break_replaces_the_key_with_clear_and_fire() {
    let mut monitor = with_threshold(5);
    read(
        &mut monitor,
        T0 + 5 * 3_600_000,
        &reading(&[streak(4, 5, 9001, 5, 0)]),
    );

    // An accepted gate breaks run 9001; five new host faults form run 9100.
    let events = read(
        &mut monitor,
        T0 + 20 * 3_600_000,
        &reading(&[streak(4, 5, 9100, 2, 3)]),
    );
    assert_eq!(events.len(), 2, "one clear + one fire: {events:?}");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Clear { key, .. } if key == &streak_key(4, 9001))),
        "the broken run clears: {events:?}"
    );
    let fire = events
        .iter()
        .find(|e| matches!(e, Event::Fire { .. }))
        .expect("the new run fires");
    assert!(matches!(fire, Event::Fire { key, .. } if key == &streak_key(4, 9100)));
    // The mixed split is carried in the new text.
    let Event::Fire { text, .. } = fire else {
        panic!()
    };
    assert!(
        text.contains("2 on a red source main and 3 other host faults"),
        "{text}"
    );
}

#[test]
fn each_mission_gets_one_alert_and_a_gone_mission_clears_only_its_own() {
    let mut monitor = with_threshold(3);
    let events = read(
        &mut monitor,
        T0 + 4 * 3_600_000,
        &reading(&[streak(4, 4, 9001, 4, 0), streak(5, 3, 9500, 0, 3)]),
    );
    let mut keys = super::fires(&events);
    keys.sort_unstable();
    assert_eq!(keys, vec![streak_key(4, 9001), streak_key(5, 9500)]);

    // Mission 5's run breaks; mission 4 keeps growing.
    let next = read(
        &mut monitor,
        T0 + 5 * 3_600_000,
        &reading(&[streak(4, 5, 9001, 5, 0)]),
    );
    assert_eq!(
        next.len(),
        2,
        "mission 4 update + mission 5 clear: {next:?}"
    );
    let has_clear_5 = next
        .iter()
        .any(|e| matches!(e, Event::Clear { key, .. } if key == &streak_key(5, 9500)));
    let has_update_4 = next
        .iter()
        .any(|e| matches!(e, Event::Update { key, .. } if key == &streak_key(4, 9001)));
    assert!(has_clear_5 && has_update_4, "{next:?}");
}

#[test]
fn a_restart_rebuilds_the_open_streak_row_and_does_not_refire() {
    let mut monitor = with_threshold(5);
    let run_key = streak_key(3, 8001);
    monitor.known.insert(
        run_key.clone(),
        Row {
            kind: "host_fault_streak".to_string(),
            subject: "mission #3".to_string(),
            state: "open".to_string(),
            evidence: json!({
                "mission": 3, "count": 19, "threshold": 5,
                "first_event": 8001, "last_event": 8019,
                "first_ms": T0, "main_reds": 19, "other_host_faults": 0,
                "task_ids": ["task-1", "task-2"],
                "reading_ms": T0 + 69 * 3_600_000,
            }),
            fired_event_id: 90,
            fired_at_ms: T0 + 69 * 3_600_000,
        },
    );
    let mut out = Vec::new();
    monitor.host_fault_streaks(
        T0 + 69 * 3_600_000 + 30_000,
        &reading(&[streak(3, 19, 8001, 19, 0)]),
        &mut out,
    );
    assert!(out.is_empty(), "restart must not refire/update: {out:?}");
}

#[test]
fn an_owner_judged_run_key_is_never_refired() {
    let mut monitor = with_threshold(5);
    let run_key = streak_key(4, 9001);
    monitor.known.insert(
        run_key.clone(),
        Row {
            kind: "host_fault_streak".to_string(),
            subject: "mission #4".to_string(),
            state: "cleared".to_string(),
            evidence: json!({"streak": false, "reading_ms": T0 + 6 * 3_600_000}),
            fired_event_id: 91,
            fired_at_ms: T0 + 5 * 3_600_000,
        },
    );
    let mut out = Vec::new();
    monitor.host_fault_streaks(
        T0 + 10 * 3_600_000,
        &reading(&[streak(4, 5, 9001, 5, 0)]),
        &mut out,
    );
    assert!(out.is_empty(), "a judged run stays judged: {out:?}");
}
