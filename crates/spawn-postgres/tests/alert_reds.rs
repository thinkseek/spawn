//! The SQL reads behind `source_main_red` and `host_fault_streak` against a
//! migrated schema of their own (`SPAWN_TEST_DATABASE_URL`, a disposable
//! scratch database — never the live one). These tests pin the query
//! contracts the pure fold tests in `spawn-cli` decide on: the ledger
//! shape with bounded names and stable `since_ms`, and the control-stream
//! trailing-run reconstruction with its break/reset and mission-state
//! filter.

use serde_json::{Value, json};

mod common;
use common::store;
use spawn_postgres::PostgresStore;

const SOURCE: &str = "/data01/spawn-alert-reds-probe";
const MAIN_A: &str = "6d8e10cbc0000000000000000000000000000000";
const MAIN_B: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn add_red_mission(store: &PostgresStore, source: &str) -> (i64, i64) {
    let mission = store
        .mission_add("red-main probe mission", &json!([source]), "human")
        .expect("add a mission");
    let task = store
        .task_assign(mission, "ephemeral", "worker-a", "probe brief", "default")
        .expect("assign a task");
    (mission, task)
}

/// A task carried through assign → delivered → reported, the state a gate
/// verdict is allowed to judge (`task.gated` waits on `reported`).
fn reported_task(store: &PostgresStore, mission: i64, worker: &str) -> i64 {
    let task = store
        .task_assign(
            mission,
            "ephemeral",
            worker,
            "gate fixture brief",
            "default",
        )
        .expect("assign a task");
    store.task_delivered(task, 1).expect("deliver the task");
    assert!(store.task_reported(task, "done").expect("report the task"));
    task
}

fn failure_array(n: usize) -> Value {
    let failures: Vec<Value> = (0..n)
        .map(|i| {
            json!({
                "test": format!("check_tests::case_{i:02}"),
                "message": format!("long failure message {i} that must never be dumped"),
                "class": if i % 2 == 0 { "Class::Work" } else { "Class::Gate" },
            })
        })
        .collect();
    json!(failures)
}

fn record_main_red(
    store: &PostgresStore,
    source: &str,
    main: &str,
    scenario: &str,
    failures: &Value,
    task: i64,
    mission: i64,
) -> i64 {
    store
        .integrator_record(&json!({
            "type": "source.main_red",
            "source": source,
            "main": main,
            "scenario": scenario,
            "runs": "1, then 1; 1",
            "failures": failures,
            "task": task,
            "mission": mission,
        }))
        .expect("record source.main_red")
}

/// A `task.gated` `host_fault` in one of the two evidence shapes the streak
/// split counts: `main_red` (the incident path, which increments no mission
/// counter and escalates not at all) and `cannot_judge` (a plain host fault
/// that increments `gate_host_faults`, which "counts toward no halt" — it
/// drives doubling backoff and the at-2 supervisor escalation, while
/// `HALT_AFTER = 3` applies only to rejections/aborts). Repeated calls with
/// the same task are legal: a host fault leaves the task `reported` at
/// revision 0.
fn gated_host_fault(store: &PostgresStore, task: i64, evidence: &str) -> i64 {
    let mut record = json!({
        "type": "task.gated",
        "id": task,
        "revision": 0,
        "verdict": "host_fault",
        "base": "b1",
        "scenario": "check-tests.sh",
        "evidence": evidence,
        "reason": "not a verdict on the work",
        "backoff_ms": 0,
        "escalate": false,
    });
    if evidence == "main_red" {
        record["fact"] = json!({
            "on": "main",
            "scenario": "check-tests.sh",
            "failures": [{"test": "check_tests::case_00", "class": "Class::Work"}],
        });
    }
    store
        .integrator_record(&record)
        .unwrap_or_else(|error| panic!("record a host_fault gate ({evidence}): {error}"))
}

fn gated_verdict(store: &PostgresStore, task: i64, verdict: &str) -> i64 {
    store
        .integrator_record(&json!({
            "type": "task.gated",
            "id": task,
            "revision": 0,
            "verdict": verdict,
            "base": "b1",
            "note": "a real code verdict breaks the host-fault run",
        }))
        .expect("record a gate verdict")
}

#[test]
fn source_reds_read_the_ledger_bounded_names_and_stable_episode() {
    let (store, _schema) = store("alert_reds_source");
    let (mission, task) = add_red_mission(&store, SOURCE);

    let first_event = record_main_red(
        &store,
        SOURCE,
        MAIN_A,
        "check-tests.sh",
        &failure_array(21),
        task,
        mission,
    );

    let reading = store.alert_source_reds().expect("SOURCE_REDS reads");
    let reds = reading["reds"].as_array().expect("reds is a list");
    assert_eq!(reds.len(), 1, "one ledger row per source");
    let row = &reds[0];
    assert_eq!(row["source"], SOURCE);
    assert_eq!(row["main"], MAIN_A);
    assert_eq!(row["scenario"], "check-tests.sh");
    assert_eq!(row["event"], first_event);
    assert!(row["since_ms"].as_i64().unwrap() > 0);
    assert_eq!(row["failure_count"], 21, "the exact count survives");
    let names = row["failure_names"].as_array().expect("bounded names");
    assert_eq!(names.len(), 5, "SQL bounds the names to five");
    assert_eq!(names[0], "check_tests::case_00");
    assert_eq!(names[4], "check_tests::case_04");
    // Ordinality ordering: the bounded slice is the array's first five in
    // original order, not an unordered `limit 5` pick.
    let expected_names: Vec<Value> = json!([
        "check_tests::case_00",
        "check_tests::case_01",
        "check_tests::case_02",
        "check_tests::case_03",
        "check_tests::case_04",
    ])
    .as_array()
    .unwrap()
    .clone();
    assert_eq!(
        names, &expected_names,
        "failure_names stay in first-five array order"
    );
    let classes = row["failure_classes"].as_array().expect("classes");
    assert!(classes.contains(&json!("Class::Work")), "{classes:?}");
    assert!(classes.contains(&json!("Class::Gate")), "{classes:?}");
    // Distinct classes are aggregated in first-occurrence order
    // (failure_array alternates Work at even indices, Gate at odd): the
    // deterministic ordinality list is Work then Gate.
    let expected_classes: Vec<Value> = json!(["Class::Work", "Class::Gate"])
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(
        classes, &expected_classes,
        "failure_classes stay in first-occurrence order: {classes:?}"
    );
    assert_eq!(
        row["missions"],
        json!([mission]),
        "the source correlates to its mission"
    );
    assert_eq!(row["tasks"][0], json!(task));

    // A later red probe moves main/failures but the fold keeps the episode's
    // first event and since_ms (the alert key stays stable).
    let since_first = row["since_ms"].as_i64().unwrap();
    record_main_red(
        &store,
        SOURCE,
        MAIN_B,
        "check-tests.sh",
        &failure_array(2),
        task,
        mission,
    );
    let moved = store.alert_source_reds().expect("re-read")["reds"]
        .as_array()
        .unwrap()[0]
        .clone();
    assert_eq!(moved["main"], MAIN_B);
    assert_eq!(moved["failure_count"], 2);
    assert_eq!(moved["failure_names"].as_array().unwrap().len(), 2);
    assert_eq!(moved["since_ms"], since_first, "since_ms is preserved");
    assert_eq!(moved["event"], first_event, "event is preserved");

    // Green deletes the ledger row; the read then reports an empty list.
    store
        .integrator_record(&json!({
            "type": "source.main_green",
            "source": SOURCE,
            "scenario": "check-tests.sh",
            "main": MAIN_B,
        }))
        .expect("record source.main_green");
    let after_green = store.alert_source_reds().expect("after green");
    assert_eq!(
        after_green["reds"],
        json!([]),
        "the row is deleted on green"
    );
}

#[test]
fn host_fault_streaks_reconstruct_the_trailing_run_and_reset_on_a_break() {
    let (store, _schema) = store("alert_reds_streak");
    let source = "/data01/spawn-alert-reds-streak";
    let mission = store
        .mission_add("streak mission", &json!([source]), "human")
        .expect("add a mission");
    let task_a = reported_task(&store, mission, "worker-a");
    let task_b = reported_task(&store, mission, "worker-b");

    // Three main-red host faults on task A, then two ordinary host faults on
    // task B: one contiguous trailing run of five across two tasks.
    let first_event = gated_host_fault(&store, task_a, "main_red");
    gated_host_fault(&store, task_a, "main_red");
    gated_host_fault(&store, task_a, "main_red");
    gated_host_fault(&store, task_b, "cannot_judge");
    let fifth_event = gated_host_fault(&store, task_b, "cannot_judge");

    let reading = store
        .alert_host_fault_streaks()
        .expect("HOST_FAULT_STREAKS reads");
    let streaks = reading["streaks"].as_array().expect("streaks is a list");
    assert_eq!(
        streaks.len(),
        1,
        "one trailing run for the mission: {streaks:?}"
    );
    let run = &streaks[0];
    assert_eq!(run["mission"], mission);
    assert_eq!(run["count"], 5);
    assert_eq!(run["first_event"], first_event);
    assert_eq!(run["last_event"], fifth_event);
    assert_eq!(run["main_reds"], 3);
    assert_eq!(run["other_host_faults"], 2);
    let task_ids = run["task_ids"].as_array().expect("task ids");
    assert!(
        task_ids.contains(&json!(task_a.to_string())),
        "{task_ids:?}"
    );
    assert!(
        task_ids.contains(&json!(task_b.to_string())),
        "{task_ids:?}"
    );
    assert!(run["first_ms"].as_i64().unwrap() > 0);

    // A real code verdict breaks the run: the mission's newest gate is not a
    // host_fault, so no streak is returned (the old alert clears).
    gated_verdict(&store, task_a, "rejected");
    let broken = store.alert_host_fault_streaks().expect("after break");
    assert_eq!(
        broken["streaks"],
        json!([]),
        "a non-host verdict ends the trailing run"
    );

    // A new run after the break uses a fresh reported task and gets a new
    // first-event identity.
    let task_c = reported_task(&store, mission, "worker-c");
    let new_first = gated_host_fault(&store, task_c, "main_red");
    gated_host_fault(&store, task_c, "main_red");
    let new_run = store.alert_host_fault_streaks().expect("new run")["streaks"]
        .as_array()
        .unwrap()[0]
        .clone();
    assert_eq!(new_run["count"], 2);
    assert_eq!(new_run["first_event"], new_first);
    assert!(
        new_first > first_event,
        "the new run's identity is a later event"
    );
    assert_eq!(new_run["main_reds"], 2);
}

#[test]
fn host_fault_streaks_exclude_closed_missions() {
    let (store, _schema) = store("alert_reds_closed");
    let source = "/data01/spawn-alert-reds-closed";
    let mission = store
        .mission_add("closing streak mission", &json!([source]), "human")
        .expect("add a mission");
    let task = reported_task(&store, mission, "worker-a");
    for _ in 0..6 {
        gated_host_fault(&store, task, "main_red");
    }
    let open = store
        .alert_host_fault_streaks()
        .expect("open mission reads");
    assert_eq!(open["streaks"].as_array().unwrap().len(), 1);

    store
        .mission_close(mission, "done", "finished")
        .expect("close the mission");
    let closed = store
        .alert_host_fault_streaks()
        .expect("closed mission reads");
    assert_eq!(
        closed["streaks"],
        json!([]),
        "done/dropped missions have no streak alert"
    );
}

#[test]
fn host_fault_streaks_are_partitioned_per_mission() {
    let (store, _schema) = store("alert_reds_partition");
    let m1 = store
        .mission_add("mission one", &json!(["/data01/p1"]), "human")
        .expect("m1");
    let m2 = store
        .mission_add("mission two", &json!(["/data01/p2"]), "human")
        .expect("m2");
    let t1 = reported_task(&store, m1, "w");
    let t2 = reported_task(&store, m2, "w");
    for _ in 0..4 {
        gated_host_fault(&store, t1, "main_red");
    }
    for _ in 0..2 {
        gated_host_fault(&store, t2, "cannot_judge");
    }
    let streaks = store.alert_host_fault_streaks().expect("partitioned reads")["streaks"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(streaks.len(), 2, "one run per mission: {streaks:?}");
    let by_mission: std::collections::BTreeMap<i64, Value> = streaks
        .into_iter()
        .map(|row| (row["mission"].as_i64().unwrap(), row))
        .collect();
    assert_eq!(by_mission[&m1]["count"], 4);
    assert_eq!(by_mission[&m1]["main_reds"], 4);
    assert_eq!(by_mission[&m2]["count"], 2);
    assert_eq!(by_mission[&m2]["other_host_faults"], 2);
}
