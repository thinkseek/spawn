//! Watchdog-1204 item 2: the `task_revise_stalled` and
//! `task_gate_wait_stalled` bounds. Pure fold tests against `Monitor`
//! (the through-store wiring is in `through_the_store.rs`).

use super::super::{Event, Monitor, Settings};
use super::{commit, decided, feed, fires, settings};
use serde_json::json;

/// A fixed clock base (2025-10-09T08:53:20Z) so every synthetic timestamp
/// stays ordered after the fire readings.
const T0: i64 = 1_760_000_000_000;

fn stall_settings(revise_ms: i64, reported_ms: i64) -> Settings {
    Settings {
        revise_stall_ms: revise_ms,
        reported_stall_ms: reported_ms,
        ..settings()
    }
}

/// Feed `assigned -> delivered -> rejected gate` for task `id` on mission
/// 4; the rejection enters `revise` at `base_at + 2_000`. Returns that
/// revise-entry time (the alert key's timestamp).
fn revise_task(monitor: &mut Monitor, id: i64, base_at: i64) -> i64 {
    feed(
        monitor,
        100 + id,
        base_at,
        json!({"type": "task.assigned", "id": id, "mission_id": 4,
               "agent_id": "agent_worker_a", "objective": null}),
    );
    feed(
        monitor,
        200 + id,
        base_at + 1_000,
        json!({"type": "task.delivered", "id": id}),
    );
    feed(
        monitor,
        300 + id,
        base_at + 2_000,
        json!({"type": "task.gated", "id": id, "revision": 0,
               "verdict": "rejected", "reason": "red on the base",
               "base": "abc1234"}),
    );
    base_at + 2_000
}

/// Feed `assigned -> delivered -> reported` for task `id`; the report enters
/// `reported` at `base_at + 2_000`. Returns that reported-entry time.
fn reported_task(monitor: &mut Monitor, id: i64, base_at: i64) -> i64 {
    feed(
        monitor,
        400 + id,
        base_at,
        json!({"type": "task.assigned", "id": id, "mission_id": 4,
               "agent_id": "agent_worker_b", "objective": null}),
    );
    feed(
        monitor,
        500 + id,
        base_at + 1_000,
        json!({"type": "task.delivered", "id": id}),
    );
    feed(
        monitor,
        600 + id,
        base_at + 2_000,
        json!({"type": "task.reported", "id": id, "summary": "done"}),
    );
    base_at + 2_000
}

fn stall_clears(events: &[Event], key: &str) -> bool {
    events
        .iter()
        .any(|event| matches!(event, Event::Clear { key: clear_key, .. } if clear_key == key))
}

/// `SPAWN_GATE_REVISE_STALL_SECS` defaults to 3600 s and
/// `SPAWN_GATE_REPORTED_STALL_SECS` to 900 s. The read goes through the
/// crate's configuration boundary (`config::env_value`, the same helper
/// `Settings::from_env` uses); the guard keeps a developer/CI environment
/// that exports the overrides from failing the default pin.
#[test]
fn the_stall_bounds_default_to_one_hour_and_fifteen_minutes() {
    if crate::config::env_value("SPAWN_GATE_REVISE_STALL_SECS").is_none()
        && crate::config::env_value("SPAWN_GATE_REPORTED_STALL_SECS").is_none()
    {
        let settings = Settings::from_env().0;
        assert_eq!(settings.revise_stall_ms, 3_600_000);
        assert_eq!(settings.reported_stall_ms, 900_000);
    }
}

/// A task in `revise` with no re-delivery fires `task_revise_stalled`
/// exactly at the bound (never before), once per episode with the measured
/// evidence; the step plans its wake at the bound; a new `task.delivered`
/// moves the task out of revise and clears the open alert.
#[test]
fn a_revise_task_without_redelivery_fires_once_at_its_bound_and_clears() {
    let mut monitor = Monitor::with(stall_settings(3_600_000, 900_000));
    let since = revise_task(&mut monitor, 7, T0);
    let key = format!("task_revise_stalled:7:{since}");

    monitor.plan(since);
    assert_eq!(monitor.next_bound_ms, Some(since + 3_600_000));

    let mut early = Vec::new();
    monitor.bounds(since + 3_600_000 - 1, &mut early);
    assert!(
        fires(&early).is_empty(),
        "never before the bound: {early:?}"
    );

    let mut due = Vec::new();
    monitor.bounds(since + 3_600_000, &mut due);
    assert_eq!(fires(&due), [key.as_str()]);
    let Event::Fire {
        subject,
        evidence,
        text,
        kind,
        ..
    } = &due[0]
    else {
        panic!("a fire");
    };
    assert_eq!(*kind, "task_revise_stalled");
    assert_eq!(subject, "task #7");
    assert_eq!(evidence["task"], 7);
    assert_eq!(evidence["mission"], 4);
    assert_eq!(evidence["agent_id"], "agent_worker_a");
    assert_eq!(evidence["state"], "revise");
    assert_eq!(evidence["since_ms"], since);
    assert_eq!(evidence["waited_ms"], 3_600_000);
    assert_eq!(evidence["threshold_ms"], 3_600_000);
    assert!(
        text.contains("`revise`") && text.contains("3600 s") && text.contains("rework"),
        "{text}"
    );

    let recorded = decided(&monitor, due);
    commit(&mut monitor, &recorded);
    let mut again = Vec::new();
    monitor.bounds(since + 7_200_000, &mut again);
    assert!(decided(&monitor, again).is_empty(), "once per episode");
    monitor.plan(since + 7_200_000);
    assert_eq!(
        monitor.next_bound_ms, None,
        "the known episode plans nothing"
    );

    // The worker delivers its rework well after the fire: the task leaves
    // revise and the open episode clears.
    feed(
        &mut monitor,
        407,
        since + 4_000_000,
        json!({"type": "task.delivered", "id": 7}),
    );
    let mut clear_pass = Vec::new();
    monitor.bounds(since + 4_000_000, &mut clear_pass);
    let cleared = decided(&monitor, clear_pass);
    assert!(stall_clears(&cleared, &key), "{cleared:?}");
    commit(&mut monitor, &cleared);
    monitor.plan(since + 4_000_000);
    assert_eq!(monitor.next_bound_ms, None, "no revise episode remains");
}

/// A task in `reported` with no gate verdict fires
/// `task_gate_wait_stalled` at 15 minutes; repeated `host_fault` verdicts
/// (the loop-3 shape) leave the episode and its timestamp untouched; an
/// accepted gate moves the task out of reported and clears it.
#[test]
fn a_reported_task_without_a_gate_fires_at_its_bound_and_host_faults_do_not_retime_it() {
    let mut monitor = Monitor::with(stall_settings(3_600_000, 900_000));
    let since = reported_task(&mut monitor, 8, T0);
    let key = format!("task_gate_wait_stalled:8:{since}");

    monitor.plan(since);
    assert_eq!(monitor.next_bound_ms, Some(since + 900_000));

    let mut early = Vec::new();
    monitor.bounds(since + 899_999, &mut early);
    assert!(
        fires(&early).is_empty(),
        "never before the bound: {early:?}"
    );

    let mut due = Vec::new();
    monitor.bounds(since + 900_000, &mut due);
    assert_eq!(fires(&due), [key.as_str()]);
    let Event::Fire {
        evidence,
        text,
        kind,
        ..
    } = &due[0]
    else {
        panic!("a fire");
    };
    assert_eq!(*kind, "task_gate_wait_stalled");
    assert_eq!(evidence["state"], "reported");
    assert_eq!(evidence["waited_ms"], 900_000);
    assert_eq!(evidence["threshold_ms"], 900_000);
    assert!(
        text.contains("`reported`") && text.contains("900 s") && text.contains("gate"),
        "{text}"
    );
    let recorded = decided(&monitor, due);
    commit(&mut monitor, &recorded);

    // Loop 3's shape: host-fault verdicts every minute carrying a one-hour
    // backoff. They are not a state transition out of reported, so the
    // stall episode stays the original one and no second alert is due.
    for n in 1..=6 {
        feed(
            &mut monitor,
            700 + n,
            since + n * 60_000,
            json!({"type": "task.gated", "id": 8, "revision": 0,
                   "verdict": "host_fault", "reason": "003.sh exited 2 on the base",
                   "evidence": "cannot_judge", "scenario": "integrator-silent-repeat",
                   "host_faults": 6, "backoff_ms": 3_600_000, "escalate": true}),
        );
    }
    let mut during_faults = Vec::new();
    monitor.bounds(since + 1_000_000, &mut during_faults);
    assert!(
        decided(&monitor, during_faults.clone()).is_empty(),
        "host-fault records keep the reported episode: {during_faults:?}"
    );

    // The gate finally accepts: the task leaves reported and the alert clears.
    feed(
        &mut monitor,
        720,
        since + 2_000_000,
        json!({"type": "task.gated", "id": 8, "revision": 0, "verdict": "accepted"}),
    );
    let mut clear_pass = Vec::new();
    monitor.bounds(since + 2_000_000, &mut clear_pass);
    let cleared = decided(&monitor, clear_pass);
    assert!(stall_clears(&cleared, &key), "{cleared:?}");
}

/// `0` for either threshold disables that watch entirely: no fire and no
/// planned due, even for tasks long past any bound.
#[test]
fn zero_thresholds_disable_both_stall_checks() {
    let mut monitor = Monitor::with(stall_settings(0, 0));
    let revise_since = revise_task(&mut monitor, 9, T0);
    let reported_since = reported_task(&mut monitor, 10, T0);
    let mut events = Vec::new();
    monitor.bounds(i64::MAX / 2, &mut events);
    assert!(
        fires(&events).is_empty(),
        "disabled watches fire nothing: {events:?}"
    );
    monitor.plan(i64::MAX / 2);
    assert_eq!(monitor.next_bound_ms, None);
    // The timestamps were real enough to have bounded otherwise.
    assert!(revise_since > 0 && reported_since > 0);
}

/// A second visit to `revise` (rework delivered, rejected again at a new
/// revision and time) starts a new episode keyed by the new entry time; the
/// first episode's open alert clears at the state move and the new one
/// fires at its own bound.
#[test]
fn a_new_revise_episode_is_keyed_by_its_new_entry_time() {
    let mut monitor = Monitor::with(stall_settings(3_600_000, 900_000));
    let first = revise_task(&mut monitor, 11, T0);
    let old_key = format!("task_revise_stalled:11:{first}");

    let mut due = Vec::new();
    monitor.bounds(first + 3_600_000, &mut due);
    let recorded = decided(&monitor, due);
    commit(&mut monitor, &recorded);
    assert!(monitor.known.contains_key(&old_key));

    // Rework delivered: leaves revise; the old episode clears.
    feed(
        &mut monitor,
        411,
        first + 4_000_000,
        json!({"type": "task.delivered", "id": 11}),
    );
    let mut leave = Vec::new();
    monitor.bounds(first + 4_000_000, &mut leave);
    let clears = decided(&monitor, leave);
    assert!(stall_clears(&clears, &old_key), "{clears:?}");
    commit(&mut monitor, &clears);

    // Rejected again at revision 1, six million ms after the first entry.
    let second = first + 6_000_000;
    feed(
        &mut monitor,
        511,
        second,
        json!({"type": "task.gated", "id": 11, "revision": 1,
               "verdict": "rejected", "reason": "still red", "base": "abc1234"}),
    );
    let new_key = format!("task_revise_stalled:11:{second}");
    let mut due2 = Vec::new();
    monitor.bounds(second + 3_600_000, &mut due2);
    assert_eq!(fires(&due2), [new_key.as_str()], "{due2:?}");
}

/// A paused mission suppresses both watches and clears an episode that was
/// open before the pause (the owner's pause intentionally halts the work).
#[test]
fn a_paused_mission_suppresses_its_stall_alerts_and_clears_open_ones() {
    let mut monitor = Monitor::with(stall_settings(1, 1));
    feed(
        &mut monitor,
        1,
        T0,
        json!({"type": "mission.added", "id": 4, "state": "active"}),
    );
    let since = revise_task(&mut monitor, 12, T0);
    let key = format!("task_revise_stalled:12:{since}");

    let mut due = Vec::new();
    monitor.bounds(since + 10, &mut due);
    let recorded = decided(&monitor, due);
    commit(&mut monitor, &recorded);
    assert!(monitor.known.contains_key(&key));

    feed(
        &mut monitor,
        900,
        T0 + 5_000_000,
        json!({"type": "mission.paused", "id": 4, "reason": "owner pause"}),
    );
    let mut pass = Vec::new();
    monitor.bounds(T0 + 5_000_001, &mut pass);
    let cleared = decided(&monitor, pass);
    assert!(stall_clears(&cleared, &key), "{cleared:?}");

    // While paused, even a far-future pass fires nothing new.
    let mut later = Vec::new();
    monitor.bounds(i64::MAX / 2, &mut later);
    assert!(fires(&later).is_empty(), "{later:?}");
}
