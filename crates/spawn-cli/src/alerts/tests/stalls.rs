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

/// Seed mission `4` as a gate-configured mission exactly as the store's
/// `mission_add` + `mission_configure(..., Some(gate), "gate", ...)` records
/// reach the fold: the add leaves the gate NULL, the configured record sets
/// `accept = "gate"` and a non-empty `gate`.
fn seed_gated_mission(monitor: &mut Monitor) {
    feed(
        monitor,
        1,
        T0,
        json!({"type": "mission.added", "id": 4, "state": "open"}),
    );
    feed(
        monitor,
        2,
        T0 + 1,
        json!({"type": "mission.configured", "id": 4, "accept": "gate",
               "gate": "/data00/watchdog-1204/gate", "budget": null,
               "objectives": null}),
    );
}

/// Seed mission `4` as a review-accept mission with no gate directory: the
/// `mission_configure(..., None, "review", ...)` shape (the table's accept
/// default is `review` and `gate` stays NULL).
fn seed_review_mission(monitor: &mut Monitor) {
    feed(
        monitor,
        1,
        T0,
        json!({"type": "mission.added", "id": 4, "state": "open"}),
    );
    feed(
        monitor,
        2,
        T0 + 1,
        json!({"type": "mission.configured", "id": 4, "accept": "review",
               "gate": null, "budget": null, "objectives": null}),
    );
}

fn stall_clears(events: &[Event], key: &str) -> bool {
    events
        .iter()
        .any(|event| matches!(event, Event::Clear { key: clear_key, .. } if clear_key == key))
}

/// The watchdog stall defaults are `SPAWN_ALERT_TASK_REVISE_STALL_SECS` =
/// 3600 s (one hour) and `SPAWN_ALERT_TASK_GATE_WAIT_STALL_SECS` = 7800 s
/// (130 minutes, deliberately above the 120-minute
/// `SPAWN_GATE_WALL_CLOCK_MINUTES` gate wall clock). The read goes through
/// the crate's configuration boundary (`config::env_value`, the same helper
/// `Settings::from_env` uses); the guard keeps a developer/CI environment
/// that exports the overrides from failing the default pin. The old
/// `SPAWN_GATE_REVISE_STALL_SECS` / `SPAWN_GATE_REPORTED_STALL_SECS` names
/// were renamed in the watchdog-1204 review round and are no longer read.
#[test]
fn the_stall_bounds_default_to_one_hour_and_one_hundred_thirty_minutes() {
    if crate::config::env_value("SPAWN_ALERT_TASK_REVISE_STALL_SECS").is_none()
        && crate::config::env_value("SPAWN_ALERT_TASK_GATE_WAIT_STALL_SECS").is_none()
    {
        let settings = Settings::from_env().0;
        assert_eq!(settings.revise_stall_ms, 3_600_000);
        assert_eq!(settings.reported_stall_ms, 7_800_000);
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
/// The mission is gate-configured, so the companion reported task below is
/// suppressed by the pause guard alone — not by the gate predicate.
#[test]
fn a_paused_mission_suppresses_its_stall_alerts_and_clears_open_ones() {
    let mut monitor = Monitor::with(stall_settings(1, 1));
    seed_gated_mission(&mut monitor);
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

    // A companion task that entered `reported` (gate-configured mission) but
    // never fired: pre-fix `plan` had no paused/closed guard and pinned
    // `next_bound_ms` to its past due (T0 + 2_001 with the 1 ms threshold),
    // so every later check saw `bound_due` and re-ran the bounds cycle. The
    // pause guard in `plan` must schedule nothing for it.
    let reported_since = reported_task(&mut monitor, 13, T0);
    assert_eq!(reported_since, T0 + 2_000);
    monitor.plan(T0 + 5_000_001);
    assert_eq!(monitor.next_bound_ms, None);
}

/// Finding 4's pure fold tooth: a review-accept mission with `gate = NULL`
/// has no gate verdict for a `reported` task to wait for, so the gate-wait
/// watch is suppressed even far past its threshold and plans no wake; the
/// revise watch on a task of the same mission still fires. The
/// store-backed companion is `review_mission_reported_task_raises_only_revise_stall`
/// in `through_the_store.rs`.
#[test]
fn a_review_only_mission_skips_gate_wait_but_revise_still_fires() {
    let mut monitor = Monitor::with(stall_settings(3_600_000, 900_000));
    seed_review_mission(&mut monitor);
    let reported_since = reported_task(&mut monitor, 14, T0);
    let revise_since = revise_task(&mut monitor, 15, T0);

    let mut events = Vec::new();
    monitor.bounds(T0 + 10_000_000, &mut events);
    let keys = fires(&events);
    assert!(
        !keys
            .iter()
            .any(|key| key.starts_with("task_gate_wait_stalled:14:")),
        "a gate-less review mission must not raise gate_wait: {keys:?}"
    );
    let revise_key = format!("task_revise_stalled:15:{revise_since}");
    assert_eq!(
        keys,
        [revise_key.as_str()],
        "only the revise watch fires on the review mission: {keys:?}"
    );

    monitor.plan(T0 + 10_000_000);
    assert_eq!(
        monitor.next_bound_ms,
        Some(revise_since + 3_600_000),
        "the suppressed gate watch plans nothing; the revise bound remains"
    );
    // The reported episode's own bound would have been this far in the past
    // under the old unconditional scheduling.
    assert!(reported_since + 900_000 < T0 + 10_000_000);
}

/// The control for the review-mission test: the same reported task on a
/// gate-configured mission fires `task_gate_wait_stalled` at its bound and
/// plans the wake.
#[test]
fn a_gate_configured_mission_fires_the_gate_wait_stall() {
    let mut monitor = Monitor::with(stall_settings(3_600_000, 900_000));
    seed_gated_mission(&mut monitor);
    let since = reported_task(&mut monitor, 16, T0);
    let key = format!("task_gate_wait_stalled:16:{since}");

    monitor.plan(since);
    assert_eq!(monitor.next_bound_ms, Some(since + 900_000));

    let mut due = Vec::new();
    monitor.bounds(since + 900_000, &mut due);
    assert_eq!(fires(&due), [key.as_str()]);
    let Event::Fire { evidence, text, .. } = &due[0] else {
        panic!("a fire");
    };
    assert_eq!(evidence["command"], "spawn task restart --id 16");
    assert!(
        text.contains("no gate verdict has moved the task out of reported"),
        "{text}"
    );
    assert!(
        text.contains(
            "check integrator and live gate state first; only if no gate is actively running"
        ),
        "{text}"
    );
    assert!(!text.contains("silent retry loop"), "{text}");
}

/// A halted mission intentionally stops the factory: both watches are
/// suppressed, the episodes open at the halt clear, and a far-future pass
/// fires nothing and plans no wake.
#[test]
fn a_halted_mission_suppresses_its_stall_alerts_and_clears_open_ones() {
    let mut monitor = Monitor::with(stall_settings(1, 1));
    seed_gated_mission(&mut monitor);
    let revise_since = revise_task(&mut monitor, 17, T0);
    let reported_since = reported_task(&mut monitor, 18, T0);
    let revise_key = format!("task_revise_stalled:17:{revise_since}");
    let gate_key = format!("task_gate_wait_stalled:18:{reported_since}");

    let mut due = Vec::new();
    monitor.bounds(T0 + 3_000, &mut due);
    let recorded = decided(&monitor, due);
    let fired = fires(&recorded);
    assert_eq!(fired.len(), 2, "{recorded:?}");
    assert!(fired.contains(&revise_key.as_str()), "{recorded:?}");
    assert!(fired.contains(&gate_key.as_str()), "{recorded:?}");
    commit(&mut monitor, &recorded);

    feed(
        &mut monitor,
        901,
        T0 + 5_000_000,
        json!({"type": "mission.halted", "id": 4, "reason": "three rejections"}),
    );
    let mut pass = Vec::new();
    monitor.bounds(T0 + 5_000_001, &mut pass);
    let cleared = decided(&monitor, pass);
    assert!(stall_clears(&cleared, &revise_key), "{cleared:?}");
    assert!(stall_clears(&cleared, &gate_key), "{cleared:?}");
    commit(&mut monitor, &cleared);

    // While halted, far past both bounds, no watch fires or is planned.
    let mut later = Vec::new();
    monitor.bounds(i64::MAX / 2, &mut later);
    assert!(fires(&later).is_empty(), "{later:?}");
    monitor.plan(i64::MAX / 2);
    assert_eq!(monitor.next_bound_ms, None);
}

/// `mission.resumed` restarts both watches of the tasks that waited across
/// the halt: their pre-halt entry times are stale, so each gets a fresh
/// window from the resume's own time and the old episodes never fire.
#[test]
fn a_resume_restarts_the_stall_windows_of_tasks_held_across_the_halt() {
    let mut monitor = Monitor::with(stall_settings(3_600_000, 900_000));
    seed_gated_mission(&mut monitor);
    let revise_since = revise_task(&mut monitor, 19, T0);
    let reported_since = reported_task(&mut monitor, 20, T0);

    // The halt comes long before either bound.
    feed(
        &mut monitor,
        902,
        T0 + 10_000,
        json!({"type": "mission.halted", "id": 4, "reason": "released"}),
    );
    monitor.plan(T0 + 10_001);
    assert_eq!(
        monitor.next_bound_ms, None,
        "a halted mission plans no stall wake"
    );
    let mut during = Vec::new();
    monitor.bounds(T0 + 100_000_000, &mut during);
    assert!(fires(&during).is_empty(), "{during:?}");

    // The resume is hours later: every watch starts again at it.
    let resume_at = T0 + 20_000_000;
    let gate_key = format!("task_gate_wait_stalled:20:{resume_at}");
    let revise_key = format!("task_revise_stalled:19:{resume_at}");
    feed(
        &mut monitor,
        903,
        resume_at,
        json!({"type": "mission.resumed", "id": 4}),
    );
    monitor.plan(resume_at);
    assert_eq!(monitor.next_bound_ms, Some(resume_at + 900_000));

    let mut early = Vec::new();
    monitor.bounds(resume_at + 899_999, &mut early);
    assert!(
        fires(&early).is_empty(),
        "a fresh window, not the old one: {early:?}"
    );
    let mut due = Vec::new();
    monitor.bounds(resume_at + 900_000, &mut due);
    assert_eq!(fires(&due), [gate_key.as_str()]);
    let recorded = decided(&monitor, due);
    commit(&mut monitor, &recorded);

    // The revise watch too: its own fresh window, keyed by the resume.
    let mut revise_due = Vec::new();
    monitor.bounds(resume_at + 3_600_000, &mut revise_due);
    assert_eq!(fires(&revise_due), [revise_key.as_str()]);

    // The pre-halt entry times would have fired long before the resume.
    assert!(reported_since + 900_000 < resume_at);
    assert!(revise_since + 3_600_000 < resume_at);
}

/// The owner's unpause restarts the watches the same way the halt's resume
/// does: the waiting tasks get a fresh window from the unpause's record.
#[test]
fn an_unpause_restarts_the_stall_windows_of_tasks_held_across_the_pause() {
    let mut monitor = Monitor::with(stall_settings(3_600_000, 900_000));
    seed_gated_mission(&mut monitor);
    revise_task(&mut monitor, 21, T0);
    reported_task(&mut monitor, 22, T0);

    feed(
        &mut monitor,
        904,
        T0 + 10_000,
        json!({"type": "mission.paused", "id": 4, "reason": "owner pause"}),
    );
    monitor.plan(T0 + 10_001);
    assert_eq!(monitor.next_bound_ms, None);

    let unpaused_at = T0 + 20_000_000;
    feed(
        &mut monitor,
        905,
        unpaused_at,
        json!({"type": "mission.unpaused", "id": 4, "reason": "owner resume"}),
    );
    monitor.plan(unpaused_at);
    assert_eq!(monitor.next_bound_ms, Some(unpaused_at + 900_000));

    let mut early = Vec::new();
    monitor.bounds(unpaused_at + 899_999, &mut early);
    assert!(fires(&early).is_empty(), "{early:?}");
    let mut due = Vec::new();
    monitor.bounds(unpaused_at + 900_000, &mut due);
    assert_eq!(
        fires(&due),
        [format!("task_gate_wait_stalled:22:{unpaused_at}")]
    );
}

/// A hold record from before a task reached its state must not rewind its
/// stall clock. At start the mirror has already timed every waiting task
/// (`seed_task_stall_since`) and the history replay then feeds the halt and
/// resume (or pause and unpause) of the past week, often days before those
/// tasks existed: writing that older time fired a false stall for an entry
/// time the task never had (the live #90/#91 regression after v0.1.1507).
/// The reset is strictly monotonic: an older record leaves the clock, a
/// newer one still advances it.
#[test]
fn an_older_resume_or_unpause_never_rewinds_a_newer_tasks_stall_clock() {
    let mut monitor = Monitor::with(stall_settings(3_600_000, 900_000));
    seed_gated_mission(&mut monitor);
    let revise_since = revise_task(&mut monitor, 23, T0);
    let reported_since = reported_task(&mut monitor, 24, T0);

    // The two kinds of hold, each closed long before either task reached
    // its state: exactly what the start's history replay feeds, in order.
    let oldest_resume = T0 - 100_000_000;
    let oldest_unpause = T0 - 70_000_000;
    for (event_id, at_ms, record) in [
        (
            906,
            T0 - 200_000_000,
            json!({"type": "mission.halted", "id": 4, "reason": "released"}),
        ),
        (
            907,
            oldest_resume,
            json!({"type": "mission.resumed", "id": 4}),
        ),
        (
            908,
            T0 - 80_000_000,
            json!({"type": "mission.paused", "id": 4, "reason": "owner pause"}),
        ),
        (
            909,
            oldest_unpause,
            json!({"type": "mission.unpaused", "id": 4, "reason": "owner resume"}),
        ),
    ] {
        feed(&mut monitor, event_id, at_ms, record);
    }
    assert!(oldest_resume < reported_since && oldest_unpause < reported_since);

    // Neither clock moved: the tasks did not wait across either hold.
    assert_eq!(
        monitor.tasks[&24].reported_since_ms,
        Some(reported_since),
        "an older resume/unpause must not rewind the reported entry time"
    );
    assert_eq!(
        monitor.tasks[&23].revise_since_ms,
        Some(revise_since),
        "an older resume/unpause must not rewind the revise entry time"
    );

    // The watches keep their own bounds: past the older records' windows
    // neither fires, and the planner still waits for the true bound.
    let mut early = Vec::new();
    monitor.bounds(oldest_unpause + 3_600_000, &mut early);
    assert!(
        fires(&early).is_empty(),
        "a replayed older hold fires nothing: {early:?}"
    );
    monitor.plan(oldest_unpause + 3_600_000);
    assert_eq!(
        monitor.next_bound_ms,
        Some(reported_since + 900_000),
        "the planned wake is the task's own reported bound"
    );
    let mut due = Vec::new();
    monitor.bounds(reported_since + 900_000, &mut due);
    assert_eq!(
        fires(&due),
        [format!("task_gate_wait_stalled:24:{reported_since}")],
        "the episode is keyed by the task's own entry time"
    );

    // A hold that really did span the wait still advances both clocks.
    feed(
        &mut monitor,
        910,
        T0 + 1_000_000,
        json!({"type": "mission.halted", "id": 4, "reason": "released"}),
    );
    let resumed_at = T0 + 1_100_000;
    feed(
        &mut monitor,
        911,
        resumed_at,
        json!({"type": "mission.resumed", "id": 4}),
    );
    assert_eq!(
        monitor.tasks[&24].reported_since_ms,
        Some(resumed_at),
        "a resume after the entry time still restarts the reported watch"
    );
    assert_eq!(
        monitor.tasks[&23].revise_since_ms,
        Some(resumed_at),
        "a resume after the entry time still restarts the revise watch"
    );
    monitor.plan(resumed_at);
    assert_eq!(monitor.next_bound_ms, Some(resumed_at + 900_000));
}

/// #742: a remote gate judging the task is not a stall. The ledger's lease
/// is what says so: a `leased` gate job, its lease unexpired and inside the
/// grant's own 7200 s timeout, keeps `task_gate_wait_stalled` from firing
/// and from being planned at a past due; a fresh lease that is removed,
/// expired, or past the gate's own timeout leaves the real stall to alert.
#[test]
fn a_live_remote_gate_holds_the_gate_wait_watch_and_a_dead_one_releases_it() {
    let since = T0 + 2_000;
    let due = since + 900_000;
    let job = |state: &str, leased: bool, expires: i64, timeout: i64| {
        json!([{
            "task": 8, "job": "gate-0000aaaa", "state": state,
            "enqueued_at_ms": since + 10_000,
            "leased_at_ms": if leased { json!(since + 60_000) } else { serde_json::Value::Null },
            "lease_expires_ms": if leased { json!(expires) } else { serde_json::Value::Null },
            "timeout_ms": timeout,
        }])
    };
    let run = |jobs: serde_json::Value, now: i64| {
        let mut monitor = Monitor::with(stall_settings(3_600_000, 900_000));
        seed_gated_mission(&mut monitor);
        reported_task(&mut monitor, 8, T0);
        let mut reading = Vec::new();
        monitor.gates(&jobs, now, &mut reading);
        monitor.plan(now);
        let mut bounds = Vec::new();
        monitor.bounds(now, &mut bounds);
        let planned_quiet = monitor.next_bound_ms.is_none();
        (
            decided(&monitor, reading),
            decided(&monitor, bounds),
            planned_quiet,
        )
    };
    // The gate is judging: no alert, no due planned at the past threshold.
    let (cleared, fired, quiet) = run(job("leased", true, due + 600_000, 7_200_000), due);
    assert!(
        cleared.is_empty() && fired.is_empty(),
        "{cleared:?} {fired:?}"
    );
    assert!(quiet, "a running gate's bound is not planned");
    // Its lease removed, expired, or the run past the gate's own timeout:
    // the same wait is a stall again. A job whose row never held a lease
    // (removed, or never taken) names no run, so the episode is the plain
    // one; a run that was leased and then lapsed or timed out names that run
    // in the key, so a re-fire is not refused as a key already fired.
    let key = |suffix: Option<&str>| match suffix {
        Some(job) => format!("task_gate_wait_stalled:8:{since}:{job}"),
        None => format!("task_gate_wait_stalled:8:{since}"),
    };
    for (what, jobs, suffix) in [
        ("removed", job("leased", false, 0, 7_200_000), None),
        (
            "expired",
            job("leased", true, due - 1, 7_200_000),
            Some("gate-0000aaaa"),
        ),
        (
            "timed out",
            job("leased", true, due + 600_000, 60_000),
            Some("gate-0000aaaa"),
        ),
        (
            "result pending",
            job("result_pending", true, due - 1, 7_200_000),
            Some("gate-0000aaaa"),
        ),
    ] {
        let (_, fired, quiet) = run(jobs, due);
        assert_eq!(
            fires(&fired),
            [key(suffix)],
            "{what}: the real stall alerts"
        );
        assert!(!quiet, "{what}: the future bound stays planned");
    }
}

/// #742: an alert that fired before the gate started is cleared, naming the
/// job, by the ledger's reading; when that gate ends with no verdict the
/// wait alerts again under a key of its own (the store refuses a second
/// `alert.fired` for a key), and a verdict then moves the task out and
/// clears it.
#[test]
fn a_running_gate_clears_the_earlier_stall_and_a_dead_run_realerts() {
    let mut monitor = Monitor::with(stall_settings(3_600_000, 900_000));
    seed_gated_mission(&mut monitor);
    let since = reported_task(&mut monitor, 8, T0);
    let base = format!("task_gate_wait_stalled:8:{since}");
    let mut due = Vec::new();
    monitor.bounds(since + 900_000, &mut due);
    assert_eq!(fires(&due), [base.as_str()]);
    let recorded = decided(&monitor, due);
    commit(&mut monitor, &recorded);

    // The gate starts: the open alert clears with the job and its lease.
    let leased = json!([{
        "task": 8, "job": "gate-0000bbbb", "state": "leased",
        "enqueued_at_ms": since + 1_000_000, "leased_at_ms": since + 1_100_000,
        "lease_expires_ms": since + 1_700_000, "timeout_ms": 7_200_000,
    }]);
    let mut reading = Vec::new();
    monitor.gates(&leased, since + 1_200_000, &mut reading);
    let cleared = decided(&monitor, reading);
    assert_eq!(cleared.len(), 1, "{cleared:?}");
    let Event::Clear { key, evidence } = &cleared[0] else {
        panic!("a clear");
    };
    assert_eq!(key, &base);
    assert_eq!(evidence["gate_job"], "gate-0000bbbb");
    assert_eq!(evidence["lease_expires_ms"], since + 1_700_000);
    commit(&mut monitor, &cleared);

    // The gate's lease lapses with no verdict: the wait alerts again, under
    // the key naming the run.
    let ended = json!([{
        "task": 8, "job": "gate-0000bbbb", "state": "result_pending",
        "enqueued_at_ms": since + 1_000_000, "leased_at_ms": since + 1_100_000,
        "lease_expires_ms": since + 1_700_000, "timeout_ms": 7_200_000,
    }]);
    let mut reading = Vec::new();
    monitor.gates(&ended, since + 1_800_000, &mut reading);
    assert!(decided(&monitor, reading).is_empty());
    let mut after = Vec::new();
    monitor.bounds(since + 1_800_000, &mut after);
    let again = format!("task_gate_wait_stalled:8:{since}:gate-0000bbbb");
    assert_eq!(fires(&after), [again.as_str()]);
    let Event::Fire { evidence, text, .. } = &after[0] else {
        panic!("a fire");
    };
    assert_eq!(evidence["gate_job"], "gate-0000bbbb");
    assert!(
        text.contains("`gate-0000bbbb` ended with no verdict and no gate is running now"),
        "{text}"
    );
    let recorded = decided(&monitor, after);
    commit(&mut monitor, &recorded);

    // A verdict moves the task out of reported: the alert clears.
    feed(
        &mut monitor,
        900,
        since + 2_000_000,
        json!({"type": "task.gated", "id": 8, "revision": 0,
               "verdict": "accepted", "reason": "green"}),
    );
    let mut out = Vec::new();
    monitor.bounds(since + 2_000_001, &mut out);
    assert!(stall_clears(&decided(&monitor, out), &again));
}

/// N252 / #742 follow-up: a suffixed-first alert (`:J0`) cleared by a newer
/// running gate (`J1`) must re-alert under `:J1` after a restart, whether the
/// ledger still holds the dead `J1` or has swept it. The old merge compared the
/// ledger's `(J1, leased_at=L1)` with the row's `(J0, cleared_at=C1)` by
/// timestamp; `C1 >= L1`, so the stale `J0` suffix won and `known` suppressing
/// the `:J1` key forever. The cleared row's own suffix is `J0` too, so the
/// cleared evidence must name `J1` and the live ledger must be authoritative.
#[test]
fn a_takeover_gate_j1_realarms_after_restart_with_or_without_ledger() {
    let since = T0 + 2_000;
    let due = since + 900_000;
    let j0 = "gate-j0";
    let j1 = "gate-j1";
    let j0_key = format!("task_gate_wait_stalled:8:{since}:{j0}");
    let j1_key = format!("task_gate_wait_stalled:8:{since}:{j1}");

    // The live loop first fires the suffixed `:J0` alert: J0 ran and died
    // without a verdict before the bound.
    let mut live = Monitor::with(stall_settings(3_600_000, 900_000));
    seed_gated_mission(&mut live);
    reported_task(&mut live, 8, T0);
    let j0_dead = json!([{
        "task": 8, "job": j0, "state": "result_pending", "node_id": "node_j0",
        "enqueued_at_ms": since + 10_000, "leased_at_ms": since + 60_000,
        "lease_expires_ms": since + 1_700_000, "timeout_ms": 7_200_000,
    }]);
    let mut reading = Vec::new();
    live.gates(&j0_dead, due, &mut reading);
    let mut fired = Vec::new();
    live.bounds(due, &mut fired);
    assert_eq!(fires(&fired), [j0_key.as_str()], "the suffixed-first alert");
    let recorded = decided(&live, fired);
    commit(&mut live, &recorded);

    // The newer gate J1 is judging and clears that row, naming J1 in the
    // clear evidence. Its lease L1 precedes the clear time C1.
    let lease1 = since + 1_100_000;
    let clear_at = since + 1_200_000;
    assert!(clear_at >= lease1, "the clear is stamped after the lease");
    let j1_live = json!([{
        "task": 8, "job": j1, "state": "leased", "node_id": "node_j1",
        "enqueued_at_ms": since + 1_000_000, "leased_at_ms": lease1,
        "lease_expires_ms": since + 1_700_000, "timeout_ms": 7_200_000,
    }]);
    let mut reading = Vec::new();
    live.gates(&j1_live, clear_at, &mut reading);
    let cleared = decided(&live, reading);
    assert_eq!(cleared.len(), 1, "{cleared:?}");
    let Event::Clear { key, evidence } = &cleared[0] else {
        panic!("a clear");
    };
    assert_eq!(key, &j0_key);
    assert_eq!(evidence["gate_job"], j1);
    let clear_evidence = evidence.clone();
    commit(&mut live, &cleared);

    // The row the store reads back: key suffix J0, state cleared, clear
    // evidence naming the newer J1, cleared at C1.
    let cleared_row = json!({
        "key": j0_key,
        "kind": "task_gate_wait_stalled",
        "subject": "task #8",
        "state": "cleared",
        "notice": false,
        "text": "old",
        "evidence": json!({"task": 8, "kind": "task_gate_wait_stalled",
                           "since_ms": since, "gate_job": j0, "reading_ms": due}),
        "fired_event_id": 608,
        "fired_at_ms": due,
        "cleared_event_id": 901,
        "cleared_at_ms": clear_at,
        "cleared_evidence": clear_evidence,
    });

    // J1 then dies without a verdict. A fresh loop restarts from the row and
    // reads the ledger either still holding the dead J1 or swept empty.
    let j1_dead = json!([{
        "task": 8, "job": j1, "state": "result_pending", "node_id": "node_j1",
        "enqueued_at_ms": since + 1_000_000, "leased_at_ms": lease1,
        "lease_expires_ms": since + 1_700_000, "timeout_ms": 7_200_000,
    }]);
    let dead_at = since + 1_800_000;
    for (case, ledger) in [
        ("ledger holds dead J1", Some(j1_dead)),
        ("ledger swept empty", None),
    ] {
        let mut restarted = Monitor::with(stall_settings(3_600_000, 900_000));
        seed_gated_mission(&mut restarted);
        reported_task(&mut restarted, 8, T0);
        // The exact two reads `Monitor::start` performs for alert rows.
        restarted.seed_rows(&json!([cleared_row.clone()]));
        restarted.seed_gate_episodes(&json!([cleared_row.clone()]));
        let mut reading = Vec::new();
        match &ledger {
            Some(jobs) => restarted.gates(jobs, dead_at, &mut reading),
            None => restarted.gates(&json!([]), dead_at, &mut reading),
        }
        let mut out = Vec::new();
        restarted.bounds(dead_at, &mut out);
        assert_eq!(
            fires(&out),
            [j1_key.as_str()],
            "{case}: the restart must re-alert under the clearing gate J1"
        );
        let Event::Fire { evidence, .. } = &out[0] else {
            panic!("a fire");
        };
        assert_eq!(evidence["gate_job"], j1, "{case}");
    }
}
