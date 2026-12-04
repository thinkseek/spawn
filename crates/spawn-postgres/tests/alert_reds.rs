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

/// Cardinality regression for the `mission_source_reds` identity fix: two
/// scenarios red on one source concurrently must each keep their own row
/// under the composite primary key `(source, scenario)`, their own failure
/// arrays and task lists, and each appear in `SOURCE_REDS`. The pre-fix
/// source-only PRIMARY KEY made the second `source.main_red` overwrite the
/// first row (`on conflict (source) do update`), so one scenario vanished
/// from the ledger and the alert stream. This test uses only the store API
/// plus the red table itself, so it also copies verbatim onto the pre-fix
/// commit for the red-proof run.
#[test]
fn two_scenarios_on_one_source_keep_both_rows_and_ordered_names() {
    let (store, schema) = store("alert_reds_cardinality");
    let mut admin = common::admin(&schema);
    let source = "/data01/spawn-alert-reds-card";
    let (mission, task_a) = add_red_mission(&store, source);
    let task_b = store
        .task_assign(
            mission,
            "ephemeral",
            "worker-b",
            "second scenario brief",
            "default",
        )
        .expect("assign a second task");

    let failures_a = failure_array(3); // check_tests::case_00..02
    let failures_b = json!([
        {"test": "check_web::render_one", "message": "web mismatch 1", "class": "Class::Work"},
        {"test": "check_web::render_two", "message": "web mismatch 2", "class": "Class::Work"},
    ]);

    let event_a = record_main_red(
        &store,
        source,
        MAIN_A,
        "check-tests.sh",
        &failures_a,
        task_a,
        mission,
    );
    let event_b = record_main_red(
        &store,
        source,
        MAIN_A,
        "check-web.sh",
        &failures_b,
        task_b,
        mission,
    );
    assert!(event_b > event_a, "the two episodes are distinct records");

    // The fold table holds both identity rows under the composite key.
    let red_count: i64 = admin
        .query_one(
            "select count(*) from mission_source_reds where source = $1",
            &[&source],
        )
        .expect("count red rows")
        .get(0);
    assert_eq!(red_count, 2, "one row per (source, scenario)");
    let keys: Vec<(String, String)> = admin
        .query(
            "select source, scenario from mission_source_reds order by scenario",
            &[],
        )
        .expect("composite keys")
        .into_iter()
        .map(|row| (row.get::<_, String>(0), row.get::<_, String>(1)))
        .collect();
    assert_eq!(
        keys,
        vec![
            (source.to_string(), "check-tests.sh".to_string()),
            (source.to_string(), "check-web.sh".to_string()),
        ]
    );

    // The alert read enumerates both scenarios with their own bounded names.
    let reds = store.alert_source_reds().expect("SOURCE_REDS reads")["reds"]
        .as_array()
        .expect("reds is a list")
        .clone();
    assert_eq!(reds.len(), 2, "both scenario episodes are reading rows");
    let by_scenario: std::collections::BTreeMap<String, Value> = reds
        .into_iter()
        .map(|row| (row["scenario"].as_str().unwrap().to_string(), row))
        .collect();

    let tests = &by_scenario["check-tests.sh"];
    assert_eq!(tests["event"], event_a);
    assert_eq!(tests["failure_count"], 3);
    assert_eq!(
        tests["failure_names"],
        json!([
            "check_tests::case_00",
            "check_tests::case_01",
            "check_tests::case_02"
        ])
    );
    assert_eq!(tests["tasks"], json!([task_a]));
    assert_eq!(tests["missions"], json!([mission]));

    let web = &by_scenario["check-web.sh"];
    assert_eq!(web["event"], event_b);
    assert_eq!(web["failure_count"], 2);
    assert_eq!(
        web["failure_names"],
        json!(["check_web::render_one", "check_web::render_two"])
    );
    assert_eq!(web["tasks"], json!([task_b]));
    assert_eq!(web["missions"], json!([mission]));
}

/// Green semantics pinned from the producer (`integrate.rs` emits
/// `source.main_green` only when the gate verdict's `base_check` equals this
/// episode's `red.scenario`): green is SCENARIO-SCOPED, so it deletes exactly
/// the matching `(source, scenario)` row and leaves the other scenario. The
/// source-level probe ledger (`mission_source_red_probes`, one row per
/// source) is a separate concept shared by the scenarios and is reaped only
/// when the last red row for the source ends.
#[allow(clippy::too_many_lines)] // one end-to-end episode: two reds, probe split, two greens, refusal, asserted beat by beat
#[test]
fn a_green_for_one_scenario_deletes_only_that_row_and_reaps_probes_last() {
    let (store, schema) = store("alert_reds_green_card");
    let mut admin = common::admin(&schema);
    let source = "/data01/spawn-alert-reds-green-card";
    let (mission, task_a) = add_red_mission(&store, source);
    let task_b = store
        .task_assign(
            mission,
            "ephemeral",
            "worker-b",
            "second scenario brief",
            "default",
        )
        .expect("assign a second task");
    let failures_a = failure_array(2);
    let failures_b = json!([{"test": "check_web::x", "message": "m", "class": "Class::Work"}]);
    record_main_red(
        &store,
        source,
        MAIN_A,
        "check-tests.sh",
        &failures_a,
        task_a,
        mission,
    );
    record_main_red(
        &store,
        source,
        MAIN_A,
        "check-web.sh",
        &failures_b,
        task_b,
        mission,
    );

    // A source-level probe with a fresh candidate is due immediately: the
    // hour-scale probe_ms makes the interval clause false, so only the
    // fresh-candidate clause admits it. It lands in the separate probe table
    // with exactly one row per source.
    let candidate = "a1".repeat(20);
    store
        .integrator_record(&json!({
            "type": "source.main_probe", "source": source, "main": MAIN_A,
            "scenario": "check-tests.sh", "task": task_a, "mission": mission,
            "probe_ms": 3_600_000, "candidate": candidate,
        }))
        .expect("the first source probe is due via the fresh-candidate clause");
    let probe_count: i64 = admin
        .query_one(
            "select count(*) from mission_source_red_probes where source = $1",
            &[&source],
        )
        .expect("count probe rows")
        .get(0);
    assert_eq!(probe_count, 1, "the probe ledger is keyed by source alone");
    let candidates: Value = admin
        .query_one(
            "select probed_candidates from mission_source_red_probes where source = $1",
            &[&source],
        )
        .expect("probe candidates")
        .get(0);
    assert_eq!(candidates, json!([candidate]));

    // The SOURCE_REDS read joins the shared probe time onto every scenario row.
    let reds = store.alert_source_reds().expect("SOURCE_REDS reads")["reds"]
        .as_array()
        .expect("reds list")
        .clone();
    assert_eq!(reds.len(), 2);
    for row in &reds {
        assert!(
            row["probed_ms"].as_i64().is_some(),
            "the source probe time is joined onto {row}"
        );
    }

    // Green for check-tests only: that row goes; check-web and the probe
    // ledger survive.
    store
        .integrator_record(&json!({
            "type": "source.main_green", "source": source, "main": MAIN_A,
            "scenario": "check-tests.sh", "task": task_a, "mission": mission,
        }))
        .expect("record the check-tests green");
    let remaining: Vec<String> = admin
        .query(
            "select scenario from mission_source_reds where source = $1 order by scenario",
            &[&source],
        )
        .expect("remaining red rows")
        .into_iter()
        .map(|row| row.get::<_, String>(0))
        .collect();
    assert_eq!(remaining, vec!["check-web.sh".to_string()]);
    let probe_after_first_green: i64 = admin
        .query_one(
            "select count(*) from mission_source_red_probes where source = $1",
            &[&source],
        )
        .expect("probe count after first green")
        .get(0);
    assert_eq!(
        probe_after_first_green, 1,
        "the source probe ledger survives while any scenario is red"
    );
    let after_first = store.alert_source_reds().expect("read after first green");
    let reds = after_first["reds"].as_array().expect("reds list");
    assert_eq!(reds.len(), 1);
    assert_eq!(reds[0]["scenario"], "check-web.sh");
    assert_eq!(reds[0]["failure_count"], 1);

    // Green for the last scenario: the red row and the source probe row are
    // both reaped.
    store
        .integrator_record(&json!({
            "type": "source.main_green", "source": source, "main": MAIN_A,
            "scenario": "check-web.sh", "task": task_b, "mission": mission,
        }))
        .expect("record the check-web green");
    assert_eq!(
        store.alert_source_reds().expect("read after final green")["reds"],
        json!([]),
        "no red rows remain"
    );
    let red_count: i64 = admin
        .query_one(
            "select count(*) from mission_source_reds where source = $1",
            &[&source],
        )
        .expect("final red count")
        .get(0);
    let probe_count_final: i64 = admin
        .query_one(
            "select count(*) from mission_source_red_probes where source = $1",
            &[&source],
        )
        .expect("final probe count")
        .get(0);
    assert_eq!(red_count, 0);
    assert_eq!(
        probe_count_final, 0,
        "the probe ledger is reaped with the last episode"
    );

    // A green naming a scenario with no red row is refused fail-closed (the
    // validation already required the source+scenario row; it stays).
    let error = store
        .integrator_record(&json!({
            "type": "source.main_green", "source": source, "scenario": "check-tests.sh",
        }))
        .expect_err("a green without a matching red row is rejected");
    assert!(
        error.to_string().contains("is not red on"),
        "the refusal names the missing identity: {error}"
    );
}

/// R2 P1-2: the GATED scalar's `latest_ms` must be the commit-mapped
/// `max(red_ms)` over the SAME episode set the server's `source.main_probe`
/// due guard uses, and the representative episode must be the NEWEST one.
/// The executed divergence this pins: `check-tests.sh` red 70 minutes ago
/// and `check-web.sh` red 30 minutes ago on one commit; the old GATED read
/// picked the oldest (`since_ms asc`) and projected that row's `red_ms`
/// (4,200,027 ms), so the client's `red_holds` saw the 60-minute probe
/// interval as due while the server guard anchored on the max (30 minutes)
/// and rejected every probe with `no probe … is due` for thirty minutes.
#[allow(clippy::too_many_lines)] // reproduces the 70/30-minute divergence beat and the refusal/admission sequence
#[test]
fn gated_red_anchors_latest_ms_on_the_newest_episode_and_max_red_ms() {
    let (store, schema) = store("alert_reds_gated_anchor");
    let mut admin = common::admin(&schema);
    let source = "/data01/spawn-alert-reds-gated-anchor";
    let (mission, task) = add_red_mission(&store, source);
    admin
        .execute(
            "update mission_missions set gate = 'check-tests.sh' where id = $1",
            &[&mission],
        )
        .expect("the GATED filter requires a configured gate");

    record_main_red(
        &store,
        source,
        MAIN_A,
        "check-tests.sh",
        &failure_array(3),
        task,
        mission,
    );
    record_main_red(
        &store,
        source,
        MAIN_A,
        "check-web.sh",
        &json!([{"test": "check_web::render", "message": "m", "class": "Class::Work"}]),
        task,
        mission,
    );

    // Age the two episodes to the coord's executed window: check-tests 70 min
    // old (the old oldest-pick anchor), check-web 30 min old (the max anchor).
    admin
        .execute(
            "update mission_source_reds \
                set since_ms = spawn_now_ms() - 4_200_000, \
                    red_ms = spawn_now_ms() - 4_200_000 \
              where source = $1 and scenario = 'check-tests.sh'",
            &[&source],
        )
        .expect("age the check-tests episode");
    admin
        .execute(
            "update mission_source_reds \
                set since_ms = spawn_now_ms() - 1_800_000, \
                    red_ms = spawn_now_ms() - 1_800_000 \
              where source = $1 and scenario = 'check-web.sh'",
            &[&source],
        )
        .expect("age the check-web episode");
    let times: std::collections::BTreeMap<String, (i64, i64)> = admin
        .query(
            "select scenario, since_ms, red_ms from mission_source_reds where source = $1",
            &[&source],
        )
        .expect("read the aged anchors")
        .into_iter()
        .map(|row| {
            (
                row.get::<_, String>(0),
                (row.get::<_, i64>(1), row.get::<_, i64>(2)),
            )
        })
        .collect();
    let (tests_since, tests_red) = times["check-tests.sh"];
    let (web_since, web_red) = times["check-web.sh"];
    assert!(
        tests_red < web_red,
        "the window is ordered 70 min vs 30 min"
    );

    let gated = store.gated_missions().expect("GATED reads");
    let gated_mission = gated
        .as_array()
        .expect("gated is a list")
        .iter()
        .find(|row| row["id"] == mission)
        .expect("the mission is GATED");
    let red = &gated_mission["red"];
    assert_eq!(
        red["scenario"], "check-web.sh",
        "the newest episode is the representative, not the oldest"
    );
    assert_eq!(red["main"], MAIN_A);
    assert_eq!(
        red["since_ms"], web_since,
        "the pick's since_ms is the newest episode's"
    );
    assert_ne!(
        red["since_ms"], tests_since,
        "the representative must not be the oldest episode's since_ms"
    );
    assert_eq!(
        red["latest_ms"], web_red,
        "latest_ms is max(red_ms) over the set = the 30-minute anchor, \
         never the oldest row's 70-minute red_ms (tests_red={tests_red})"
    );
    assert_ne!(red["latest_ms"], tests_red);

    // The exact R2 divergence beat: a interval-only probe (no fresh
    // candidate) with probe_ms = 60 min is NOT due against the max anchor
    // (30 min), so the server guard refuses it. With the old GATED
    // projection the client believed the 70-minute anchor made it due and
    // sent this record every pass; the refusal is what the coord observed.
    let not_due = store
        .integrator_record(&json!({
            "type": "source.main_probe", "source": source, "main": MAIN_A,
            "task": task, "mission": mission, "probe_ms": 3_600_000,
        }))
        .expect_err("the 30-minute max anchor is inside the 60-minute interval");
    assert!(
        not_due.to_string().contains("no probe"),
        "the server due guard must refuse exactly as the client's corrected \
         math predicts: {not_due}"
    );
    let probe_rows: i64 = admin
        .query_one(
            "select count(*) from mission_source_red_probes where source = $1",
            &[&source],
        )
        .expect("no probe row lands on a refused record")
        .get(0);
    assert_eq!(
        probe_rows, 0,
        "the refused probe rolls its ledger write back"
    );

    // Once the max anchor itself is older than the interval (both episodes
    // aged past 60 min), the same interval-only probe is admitted and the
    // source ledger advances — the alignment fixes the storm without
    // blocking the legitimate probe.
    admin
        .execute(
            "update mission_source_reds \
                set since_ms = spawn_now_ms() - 4_000_000, \
                    red_ms = spawn_now_ms() - 4_000_000 \
              where source = $1 and scenario = 'check-web.sh'",
            &[&source],
        )
        .expect("age the newest anchor past the interval");
    store
        .integrator_record(&json!({
            "type": "source.main_probe", "source": source, "main": MAIN_A,
            "task": task, "mission": mission, "probe_ms": 3_600_000,
        }))
        .expect("the interval-elapsed probe is due and folds");
    let landed = admin
        .query_one(
            "select probed_ms, probed_candidates from mission_source_red_probes where source = $1",
            &[&source],
        )
        .expect("the landed probe ledger");
    let probed_ms: Option<i64> = landed.get(0);
    let candidates: Value = landed.get(1);
    assert!(probed_ms.is_some(), "the interval probe advances probed_ms");
    assert_eq!(
        candidates,
        json!([]),
        "a candidate-less probe leaves the list empty"
    );
}

/// R2 P1-3: an older permanently-stuck episode on one main (mission M1,
/// baseline A) must not shadow the current red on the mission that judges
/// main B (M2). GATED and MISSION_BLOCKERS filter the episode set by the
/// mission's commit-mapped baseline and pick the newest matching episode;
/// the alert enumeration still lists BOTH episodes (the stale one is a real
/// open episode until its own scenario goes green — that lifecycle gap is
/// tracked as its own issue, not hidden by the read model).
#[allow(clippy::too_many_lines)] // two missions, two mains, GATED + BLOCKERS + alert enumeration assertions
#[test]
fn a_stale_other_main_episode_does_not_shadow_the_current_main_in_gated_or_blockers() {
    let (store, schema) = store("alert_reds_shadow_main");
    let mut admin = common::admin(&schema);
    let source = "/data01/spawn-alert-reds-shadow";

    // M2: the mission currently judging on main B (the live main).
    let (m2, _task) = add_red_mission(&store, source);
    admin
        .execute(
            "update mission_missions set gate = 'check-tests.sh', baseline = $2 where id = $1",
            &[&m2, &MAIN_B],
        )
        .expect("configure M2 gate and baseline B");
    // M1: another mission on the same source still pinned to the old main A,
    // with a permanently stuck check-tests episode.
    let m1 = store
        .mission_add("stale main mission", &json!([source]), "human")
        .expect("add M1");
    admin
        .execute(
            "update mission_missions set gate = 'check-tests.sh', baseline = $2 where id = $1",
            &[&m1, &MAIN_A],
        )
        .expect("configure M1 gate and baseline A");

    // The stale M1/A episode (2 h old) and the current M2/B episode (30 min).
    admin
        .execute(
            "insert into mission_source_reds \
                (source, scenario, event, main, failures, since_ms, red_ms, tasks) \
             values ($1, 'check-tests.sh', 910001, $2, \
                     jsonb_build_array(jsonb_build_object('test', 'stale_m1::case', \
                                                         'message', 'stuck', 'class', 'Class::Work')), \
                     spawn_now_ms() - 7_200_000, spawn_now_ms() - 7_200_000, '[]'::jsonb)",
            &[&source, &MAIN_A],
        )
        .expect("insert the stale M1/A episode");
    admin
        .execute(
            "insert into mission_source_reds \
                (source, scenario, event, main, failures, since_ms, red_ms, tasks) \
             values ($1, 'check-web.sh', 910002, $2, \
                     jsonb_build_array(jsonb_build_object('test', 'current_m2::case', \
                                                         'message', 'fresh', 'class', 'Class::Work')), \
                     spawn_now_ms() - 1_800_000, spawn_now_ms() - 1_800_000, '[]'::jsonb)",
            &[&source, &MAIN_B],
        )
        .expect("insert the current M2/B episode");

    let anchors: std::collections::BTreeMap<String, (String, i64, i64)> = admin
        .query(
            "select scenario, main, since_ms, red_ms from mission_source_reds where source = $1",
            &[&source],
        )
        .expect("read the episode anchors")
        .into_iter()
        .map(|row| {
            (
                row.get::<_, String>(0),
                (
                    row.get::<_, String>(1),
                    row.get::<_, i64>(2),
                    row.get::<_, i64>(3),
                ),
            )
        })
        .collect();
    let (stale_main, stale_since, stale_red) = anchors["check-tests.sh"].clone();
    let (cur_main, cur_since, cur_red) = anchors["check-web.sh"].clone();
    assert_eq!(stale_main, MAIN_A);
    assert_eq!(cur_main, MAIN_B);

    // GATED per mission: each mission sees only its own baseline main's
    // episodes, newest-picked. The old query (source-wide oldest pick) gave
    // M2 the stale A/check-tests row, so red_holds' `red.main == main`
    // failed and the gate ran with the wrong BASE_CHECK.
    let gated = store.gated_missions().expect("GATED reads");
    let gated_by_id: std::collections::BTreeMap<i64, Value> = gated
        .as_array()
        .expect("gated is a list")
        .iter()
        .map(|row| (row["id"].as_i64().unwrap(), row.clone()))
        .collect();
    let m2_red = &gated_by_id[&m2]["red"];
    assert_eq!(
        m2_red["scenario"], "check-web.sh",
        "M2 gets its current B episode"
    );
    assert_eq!(m2_red["main"], MAIN_B);
    assert_eq!(m2_red["since_ms"], cur_since);
    assert_eq!(m2_red["latest_ms"], cur_red);
    let m1_red = &gated_by_id[&m1]["red"];
    assert_eq!(
        m1_red["scenario"], "check-tests.sh",
        "M1 keeps its own A episode"
    );
    assert_eq!(m1_red["main"], MAIN_A);
    assert_eq!(m1_red["since_ms"], stale_since);
    assert_eq!(m1_red["latest_ms"], stale_red);

    // MISSION_BLOCKERS applies the identical rule for the feature map.
    let blockers = store.mission_blockers().expect("blockers read");
    let blockers_by_id: std::collections::BTreeMap<i64, Value> = blockers
        .as_array()
        .expect("blockers is a list")
        .iter()
        .map(|row| (row["id"].as_i64().unwrap(), row.clone()))
        .collect();
    let m2_block = &blockers_by_id[&m2]["main_red"];
    assert_eq!(m2_block["scenario"], "check-web.sh");
    assert_eq!(m2_block["main"], MAIN_B);
    assert_eq!(m2_block["red_ms"], cur_red);
    let m1_block = &blockers_by_id[&m1]["main_red"];
    assert_eq!(m1_block["scenario"], "check-tests.sh");
    assert_eq!(m1_block["main"], MAIN_A);
    assert_eq!(m1_block["red_ms"], stale_red);

    // The source-wide alert enumeration is unaffected by the per-mission
    // pick: both episodes remain visible and alertable.
    let reds = store.alert_source_reds().expect("SOURCE_REDS reads")["reds"]
        .as_array()
        .expect("reds list")
        .clone();
    let by_scenario: std::collections::BTreeMap<String, Value> = reds
        .into_iter()
        .map(|row| (row["scenario"].as_str().unwrap().to_string(), row))
        .collect();
    assert_eq!(
        by_scenario.len(),
        2,
        "both episodes stay in the alert stream"
    );
    assert_eq!(by_scenario["check-tests.sh"]["main"], MAIN_A);
    assert_eq!(by_scenario["check-web.sh"]["main"], MAIN_B);
}
