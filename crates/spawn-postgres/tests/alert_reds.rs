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
    // Issue #541: the red-main fold admits ledger rows only while the source
    // has a mission with `gate is not null` (the GATED projection's
    // conjunct); this red-flow fixture therefore carries a gate.
    store
        .mission_configure(
            mission,
            Some(&format!("{SOURCE}/scenarios")),
            "gate",
            None,
            None,
            &[],
        )
        .expect("configure the red-flow mission's gate");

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
#[allow(clippy::too_many_lines)] // two episodes plus bounded-name assertions
#[test]
fn two_scenarios_on_one_source_keep_both_rows_and_ordered_names() {
    let (store, schema) = store("alert_reds_cardinality");
    let mut admin = common::admin(&schema);
    let source = "/data01/spawn-alert-reds-card";
    let (mission, task_a) = add_red_mission(&store, source);
    // Issue #541: the shared source's red ledger is gated by this mission's
    // configured gate (`m.gate is not null`), matching the GATED projection.
    store
        .mission_configure(
            mission,
            Some(&format!("{source}/scenarios")),
            "gate",
            None,
            None,
            &[],
        )
        .expect("configure the cardinality mission's gate");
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
    // Issue #541: this red/green lifecycle runs on a gated mission.
    store
        .mission_configure(
            mission,
            Some(&format!("{source}/scenarios")),
            "gate",
            None,
            None,
            &[],
        )
        .expect("configure the green-card mission's gate");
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

/// Issue #523 exit path A (a): closing the SOLE live mission on a source
/// reaps that source's `mission_source_reds` episodes and the source-level
/// `mission_source_red_probes` ledger. The cleanup is part of the
/// `mission.closed` fold, so `spawn_control_refold` (which deletes the fold
/// tables and replays the control log) reproduces the empty ledger; the
/// alert read then lists no `source_main_red` episode and the refold's
/// `delete from spawn_alerts` leaves no alert rows.
#[test]
fn closing_the_last_live_mission_on_a_source_reaps_reds_probes_and_survives_refold() {
    let (store, schema) = store("alert_reds_close_last");
    let mut admin = common::admin(&schema);
    let source = "/data01/spawn-alert-reds-close-last";
    let (mission, task) = add_red_mission(&store, source);
    // Issue #541: the ledger this test reaps is the gated red flow's, so the
    // sole mission carries a gate while it is live.
    let gate = format!("{source}/scenarios");
    store
        .mission_configure(mission, Some(&gate), "gate", None, None, &[])
        .expect("configure the close-last mission's gate");

    record_main_red(
        &store,
        source,
        MAIN_A,
        "check-old.sh",
        &failure_array(2),
        task,
        mission,
    );
    store
        .integrator_record(&json!({
            "type": "source.main_probe", "source": source, "main": MAIN_A,
            "scenario": "check-old.sh", "task": task, "mission": mission,
            "probe_ms": 3_600_000, "candidate": "b2".repeat(20),
        }))
        .expect("a source probe ledger row");

    let red_count = |admin: &mut postgres::Client| -> i64 {
        admin
            .query_one(
                "select count(*) from mission_source_reds where source = $1",
                &[&source],
            )
            .expect("count red rows")
            .get(0)
    };
    let probe_count = |admin: &mut postgres::Client| -> i64 {
        admin
            .query_one(
                "select count(*) from mission_source_red_probes where source = $1",
                &[&source],
            )
            .expect("count probe rows")
            .get(0)
    };
    assert_eq!(red_count(&mut admin), 1, "the red episode exists");
    assert_eq!(probe_count(&mut admin), 1, "the probe ledger exists");
    assert_eq!(
        store.alert_source_reds().expect("red read")["reds"]
            .as_array()
            .expect("reds")
            .len(),
        1
    );

    // Closing the sole mission (state -> done) runs the new fold cleanup.
    store
        .mission_close(mission, "done", "the only mission on this source ends")
        .expect("close the sole mission");
    assert_eq!(
        red_count(&mut admin),
        0,
        "closing the last live mission clears the red episode"
    );
    assert_eq!(
        probe_count(&mut admin),
        0,
        "the source probe ledger is reaped with the last episode"
    );
    assert_eq!(
        store.alert_source_reds().expect("red read after close")["reds"],
        json!([]),
        "the source_main_red read is empty so the monitor clears the alert"
    );

    // A control refold replays mission.closed and must keep the ledger empty:
    // the deletion lives in spawn_control_apply, not in a one-off migration.
    admin
        .execute("select spawn_control_refold()", &[])
        .expect("refold the control log");
    assert_eq!(
        red_count(&mut admin),
        0,
        "refold does not resurrect the red row"
    );
    assert_eq!(
        probe_count(&mut admin),
        0,
        "refold does not resurrect the probe ledger"
    );
    assert_eq!(
        store.alert_source_reds().expect("red read after refold")["reds"],
        json!([]),
        "the refolded read still has no red episode"
    );
    let alert_rows: i64 = admin
        .query_one("select count(*) from spawn_alerts", &[])
        .expect("count alert rows")
        .get(0);
    assert_eq!(
        alert_rows, 0,
        "refold truncates spawn_alerts; the next monitor reconciliation clears source_main_red"
    );
}

/// Issue #523 exit path A (b): two live missions share one source. Closing
/// the FIRST one must preserve the source's red episode and probe ledger for
/// the remaining `open`/`active` mission; closing the LAST one reaps both.
/// Issue #541 aligns the canonical predicate with the Rust GATED projection:
/// the surviving mission carries a gate (`m.gate is not null`); an ungated
/// active mission alone no longer keeps the ledger. Here m1 is ungated (the
/// red is observed from its task) and m2 — the survivor — is gated.
#[test]
fn closing_one_of_two_live_missions_sharing_a_source_preserves_the_red() {
    let (store, schema) = store("alert_reds_close_shared");
    let mut admin = common::admin(&schema);
    let source = "/data01/spawn-alert-reds-close-shared";
    let m1 = store
        .mission_add("shared source mission one", &json!([source]), "human")
        .expect("add m1");
    let m2 = store
        .mission_add("shared source mission two", &json!([source]), "human")
        .expect("add m2");
    // m2 is the mission that keeps the source gating after m1 closes.
    store
        .mission_configure(
            m2,
            Some(&format!("{source}/scenarios")),
            "gate",
            None,
            None,
            &[],
        )
        .expect("configure the surviving m2 gate");
    let t1 = store
        .task_assign(m1, "ephemeral", "worker-shared-a", "probe brief", "default")
        .expect("assign t1");

    record_main_red(
        &store,
        source,
        MAIN_A,
        "check-tests.sh",
        &failure_array(2),
        t1,
        m1,
    );
    store
        .integrator_record(&json!({
            "type": "source.main_probe", "source": source, "main": MAIN_A,
            "scenario": "check-tests.sh", "task": t1, "mission": m1,
            "probe_ms": 3_600_000, "candidate": "c3".repeat(20),
        }))
        .expect("a source probe ledger row");

    let red_scenarios = |admin: &mut postgres::Client| -> Vec<String> {
        admin
            .query(
                "select scenario from mission_source_reds where source = $1 order by scenario",
                &[&source],
            )
            .expect("red scenarios")
            .into_iter()
            .map(|row| row.get::<_, String>(0))
            .collect()
    };
    let probe_count = |admin: &mut postgres::Client| -> i64 {
        admin
            .query_one(
                "select count(*) from mission_source_red_probes where source = $1",
                &[&source],
            )
            .expect("probe count")
            .get(0)
    };
    assert_eq!(
        red_scenarios(&mut admin),
        vec!["check-tests.sh".to_string()]
    );
    assert_eq!(probe_count(&mut admin), 1);

    // Close m1; m2 is still `open` on the same source, so the red survives.
    store
        .mission_close(m1, "done", "mission one finished")
        .expect("close m1");
    assert_eq!(
        red_scenarios(&mut admin),
        vec!["check-tests.sh".to_string()],
        "the remaining live mission keeps the shared source red"
    );
    assert_eq!(
        probe_count(&mut admin),
        1,
        "the probe ledger survives while any live mission shares the source"
    );
    assert_eq!(
        store.alert_source_reds().expect("red read")["reds"]
            .as_array()
            .expect("reds")
            .len(),
        1,
        "the alert episode is still live for m2"
    );

    // Closing m2 (the last live mission) reaps the source ledger.
    store
        .mission_close(m2, "dropped", "mission two gone")
        .expect("close m2");
    assert!(
        red_scenarios(&mut admin).is_empty(),
        "the last close clears the red episode"
    );
    assert_eq!(
        probe_count(&mut admin),
        0,
        "the last close reaps the probe ledger"
    );
}

/// Issue #523: after the last mission on a source closes `done`, a
/// LATE `source.main_red` (and its `source.main_probe`) must not create a
/// fresh red episode or probe ledger. The fold guards both writes on the
/// source having at least one `mission_missions` row but no
/// `state in ('open','active')` mission; the guard lives in
/// `spawn_control_apply`, so `spawn_control_refold` replays the late records
/// and keeps the ledger empty. A source with NO mission rows (a standalone
/// fixture that records a red directly) keeps the historical insert path.
#[allow(clippy::too_many_lines)] // close-before-late-red, refold replay and mission-less insert
#[test]
fn a_closed_mission_without_continuing_tasks_reaps_and_rejects_late_reds() {
    let (store, schema) = store("alert_reds_closed_no_continuing");
    let mut admin = common::admin(&schema);
    let source = "/data01/spawn-alert-reds-closed-no-tasks";
    let (mission, task) = add_red_mission(&store, source);

    // Close the sole mission before any red exists (state -> done). A
    // `mission.closed` cleanup has nothing to reap.
    store
        .mission_close(mission, "done", "the only mission ends before the late red")
        .expect("close the sole mission");

    // A late red observation arrives after the close (a draining controller
    // still reporting). The all-closed-source guard must skip the red and probe inserts.
    record_main_red(
        &store,
        source,
        MAIN_A,
        "check-late.sh",
        &failure_array(2),
        task,
        mission,
    );
    // A late probe on the all-closed source arrives as a control-stream
    // replay/internal fold event: the integrator's live probe validator
    // anchors its due guard on an existing red row, which the all-closed-source red guard
    // just suppressed (the same replay shape `spawn_control_refold` uses).
    // Record it through the low-level control recorder so it is logged and
    // folded without integrator validation; the all-closed-source probe guard must skip
    // its insert.
    let late_probe = json!({
        "type": "source.main_probe", "source": source, "main": MAIN_A,
        "scenario": "check-late.sh", "task": task, "mission": mission,
        "probe_ms": 3_600_000, "candidate": "d5".repeat(20),
    })
    .to_string();
    admin
        .execute(
            "select spawn_control_record($1::text::jsonb)",
            &[&late_probe],
        )
        .expect("the late probe control event is recorded and folded");

    let table_count = |admin: &mut postgres::Client, table: &str| -> i64 {
        admin
            .query_one(&format!("select count(*) from {table}"), &[])
            .expect("count")
            .get(0)
    };
    assert_eq!(
        table_count(&mut admin, "mission_source_reds"),
        0,
        "a late red after every mission closed is not folded"
    );
    assert_eq!(
        table_count(&mut admin, "mission_source_red_probes"),
        0,
        "a late probe after every mission closed is not folded"
    );
    assert_eq!(
        store.alert_source_reds().expect("red read")["reds"],
        json!([]),
        "the source-wide alert read stays empty"
    );

    // Both late records are in the control log; refold replays them through
    // the same guarded fold and must not resurrect the ledger.
    let control_rows: i64 = admin
        .query_one(
            "select count(*) from spawn_events e
              where e.session_id = 'session_control'
                and e.kind -> 'detail' -> 'record' ->> 'type'
                    in ('source.main_red', 'source.main_probe')",
            &[],
        )
        .expect("count control events")
        .get(0);
    assert_eq!(
        control_rows, 2,
        "both late records remain in the control log"
    );

    admin
        .execute("select spawn_control_refold()", &[])
        .expect("refold the control log");
    assert_eq!(
        table_count(&mut admin, "mission_source_reds"),
        0,
        "refold does not insert the guarded late red"
    );
    assert_eq!(
        table_count(&mut admin, "mission_source_red_probes"),
        0,
        "refold does not insert the guarded late probe"
    );
    assert_eq!(
        store.alert_source_reds().expect("red read after refold")["reds"],
        json!([]),
        "the alert read stays empty after refold"
    );

    // Mission-less standalone source: the guard's outer EXISTS is false, so
    // the historical direct-insert path is preserved.
    let standalone = "/data01/spawn-alert-reds-standalone";
    record_main_red(
        &store,
        standalone,
        MAIN_B,
        "check-standalone.sh",
        &failure_array(1),
        999_999,
        999_999,
    );
    let standalone_reds: i64 = admin
        .query_one(
            "select count(*) from mission_source_reds where source = $1",
            &[&standalone],
        )
        .expect("standalone red count")
        .get(0);
    assert_eq!(
        standalone_reds, 1,
        "a red for a source with no mission rows still inserts"
    );
}

/// The unified gating invariant keeps the red ledger alive while a closed
/// (`done`) mission still has a `reported` task the closure rule continues:
/// `spawn_source_has_gating_mission` is true, so the `mission.closed` fold
/// does not reap the episode and repeated `source.main_red` observations
/// upsert the same row instead of being suppressed (the suppression that
/// produced the zero-backoff tight loop). The instant that last continuing
/// task lands, the terminal `task.landed` fold hook reaps the red and probe
/// ledgers; `spawn_control_refold` replays the whole sequence and reproduces
/// the empty ledger.
#[allow(clippy::too_many_lines)] // beat-by-beat lifecycle: close-keep, re-observe, land, refold
#[test]
fn a_closed_mission_with_a_continuing_reported_task_keeps_red_until_task_lands() {
    let (store, schema) = store("alert_reds_closed_continuing");
    let mut admin = common::admin(&schema);
    let source = "/data01/spawn-alert-reds-continuing-reported";
    let mission = store
        .mission_add("continuing reported mission", &json!([source]), "human")
        .expect("add a mission");
    // A gated mission (the red-main flow only exists for missions with a
    // gate): the close fold's closure-rule cancellation uses `m.gate is not
    // null` as p_gated, so the reported task survives the close.
    store
        .mission_configure(
            mission,
            Some(&format!("{source}/scenarios")),
            "gate",
            None,
            None,
            &[],
        )
        .expect("configure the mission gate");
    let task = reported_task(&store, mission, "worker-continuing");

    record_main_red(
        &store,
        source,
        MAIN_A,
        "check-tests.sh",
        &failure_array(2),
        task,
        mission,
    );
    store
        .integrator_record(&json!({
            "type": "source.main_probe", "source": source, "main": MAIN_A,
            "scenario": "check-tests.sh", "task": task, "mission": mission,
            "probe_ms": 3_600_000, "candidate": "c7".repeat(20),
        }))
        .expect("a source probe ledger row");

    let table_count = |admin: &mut postgres::Client, table: &str| -> i64 {
        admin
            .query_one(&format!("select count(*) from {table}"), &[])
            .expect("count")
            .get(0)
    };
    assert_eq!(table_count(&mut admin, "mission_source_reds"), 1);
    assert_eq!(table_count(&mut admin, "mission_source_red_probes"), 1);
    assert_eq!(
        store.alert_source_reds().expect("red read")["reds"]
            .as_array()
            .expect("reds")
            .len(),
        1
    );

    // Closing the mission `done` must NOT reap while the reported task
    // survives the closure rule and keeps the mission in the GATED set.
    store
        .mission_close(
            mission,
            "done",
            "closes while the reported task still gates",
        )
        .expect("close the mission");
    let task_state: String = admin
        .query_one("select state from mission_tasks where id = $1", &[&task])
        .expect("task state")
        .get(0);
    assert_eq!(
        task_state, "reported",
        "the continuing reported task survives close"
    );
    assert_eq!(
        table_count(&mut admin, "mission_source_reds"),
        1,
        "the red stays while the done mission still gates via its reported task"
    );
    assert_eq!(
        table_count(&mut admin, "mission_source_red_probes"),
        1,
        "the probe ledger stays with the continuing episode"
    );

    // A later main-red observation for the same episode upserts the row
    // (still one episode) rather than being guarded away.
    record_main_red(
        &store,
        source,
        MAIN_A,
        "check-tests.sh",
        &failure_array(1),
        task,
        mission,
    );
    assert_eq!(
        table_count(&mut admin, "mission_source_reds"),
        1,
        "repeated main_red keeps the single episode alive"
    );

    // The last continuing task lands: the terminal fold hook resolves the
    // source through the task and reaps both ledgers via the invariant.
    let landed = json!({
        "type": "task.landed", "id": task, "mission": mission,
        "source": source, "base": MAIN_A, "to": MAIN_A,
        "candidate": MAIN_A, "commit": MAIN_A,
    })
    .to_string();
    admin
        .execute("select spawn_control_record($1::text::jsonb)", &[&landed])
        .expect("record the task landing");
    assert_eq!(
        table_count(&mut admin, "mission_source_reds"),
        0,
        "the landing of the last continuing task reaps the red episode"
    );
    assert_eq!(
        table_count(&mut admin, "mission_source_red_probes"),
        0,
        "the probe ledger is reaped with the last episode"
    );
    assert_eq!(
        store.alert_source_reds().expect("red read after landing")["reds"],
        json!([]),
        "the source-wide alert read is empty"
    );

    // Refold replays assigned/delivered/reported -> red/probe -> close
    // (kept) -> landed (reaped) and must reproduce the empty ledger.
    admin
        .execute("select spawn_control_refold()", &[])
        .expect("refold the control log");
    assert_eq!(
        table_count(&mut admin, "mission_source_reds"),
        0,
        "refold keeps the red ledger empty"
    );
    assert_eq!(
        table_count(&mut admin, "mission_source_red_probes"),
        0,
        "refold keeps the probe ledger empty"
    );
    assert_eq!(
        store.alert_source_reds().expect("red read after refold")["reds"],
        json!([]),
        "the refolded alert read is empty"
    );
}

/// Count rows of a fold ledger table through the owner admin connection.
fn g541_count(admin: &mut postgres::Client, table: &str) -> i64 {
    admin
        .query_one(&format!("select count(*) from {table}"), &[])
        .expect("count ledger rows")
        .get(0)
}

/// The canonical issue-#541 predicate as the owner connection sees it (the
/// function is revoked from PUBLIC but the schema owner may execute it).
fn g541_has_gating(admin: &mut postgres::Client, source: &str) -> bool {
    admin
        .query_one("select spawn_source_has_gating_mission($1)", &[&source])
        .expect("spawn_source_has_gating_mission")
        .get(0)
}

/// Issue #541 (a): an ungated (`gate IS NULL`) `active` mission and a gated
/// (`gate IS NOT NULL`) `active` mission share `sources ->> 0`. The
/// corrected predicate matches the Rust `GATED` projection 1:1, so only the
/// gated mission counts. Closing the gated mission flips the predicate to
/// `false` and the `mission.closed` fold reaps the orphaned red/probe ledger
/// rows, while the ungated mission stays `active` and gate-less with its own
/// task untouched. A `spawn_control_refold` replay reproduces the exact
/// state (part (c) for the close path).
#[allow(clippy::too_many_lines)] // beat-by-beat shared-source close + refold
#[test]
fn closing_the_gated_shared_mission_reaps_ledger_while_ungated_active_mission_remains() {
    let (store, schema) = store("alert_reds_541_close_gated");
    let mut admin = common::admin(&schema);
    let source = "/data01/spawn-alert-reds-541-close-gated";

    // U: the ungated active mission that must NOT keep the red ledger alive.
    let ungated = store
        .mission_add("541 ungated shared mission", &json!([source]), "human")
        .expect("add the ungated mission");
    let task_ungated = store
        .task_assign(
            ungated,
            "ephemeral",
            "worker-ungated-541",
            "ungated mission brief",
            "default",
        )
        .expect("assign the ungated task (moves U to active)");

    // G: the gated active mission that owns the red-main flow.
    let gated = store
        .mission_add("541 gated shared mission", &json!([source]), "human")
        .expect("add the gated mission");
    store
        .mission_configure(
            gated,
            Some(&format!("{source}/scenarios")),
            "gate",
            None,
            None,
            &[],
        )
        .expect("configure the gated mission's gate");
    let task_gated = store
        .task_assign(
            gated,
            "ephemeral",
            "worker-gated-541",
            "gated mission brief",
            "default",
        )
        .expect("assign the gated task (moves G to active)");

    assert!(
        g541_has_gating(&mut admin, source),
        "with the gated active mission live the canonical predicate is true"
    );

    // The orphan candidates: one red episode and its source-level probe
    // ledger, folded while G gates the source.
    record_main_red(
        &store,
        source,
        MAIN_A,
        "check-541-close.sh",
        &failure_array(2),
        task_gated,
        gated,
    );
    store
        .integrator_record(&json!({
            "type": "source.main_probe", "source": source, "main": MAIN_A,
            "scenario": "check-541-close.sh", "task": task_gated, "mission": gated,
            "probe_ms": 3_600_000, "candidate": "e5".repeat(20),
        }))
        .expect("a source probe ledger row");
    assert_eq!(g541_count(&mut admin, "mission_source_reds"), 1);
    assert_eq!(g541_count(&mut admin, "mission_source_red_probes"), 1);

    // Close ONLY the gated mission. Its `assigned` task is not a task the
    // done closure rule continues, so after the close no branch of the
    // predicate matches G; U is active but has no gate.
    store
        .mission_close(gated, "done", "the gated shared mission closes")
        .expect("close the gated mission");

    assert!(
        !g541_has_gating(&mut admin, source),
        "closing the gated mission flips the predicate false even though U stays active and ungated"
    );
    assert_eq!(
        g541_count(&mut admin, "mission_source_reds"),
        0,
        "the orphaned red episode is reaped by the mission.closed fold"
    );
    assert_eq!(
        g541_count(&mut admin, "mission_source_red_probes"),
        0,
        "the orphaned probe ledger is reaped with the episode"
    );
    assert_eq!(
        store.alert_source_reds().expect("red read after close")["reds"],
        json!([]),
        "the source-wide alert read is empty"
    );

    // The ungated mission and its task are untouched by G's close.
    let u_row = admin
        .query_one(
            "select state, gate from mission_missions where id = $1",
            &[&ungated],
        )
        .expect("ungated mission row");
    assert_eq!(u_row.get::<_, String>(0), "active", "U stays active");
    assert!(
        u_row.get::<_, Option<String>>(1).is_none(),
        "U still has gate NULL"
    );
    let u_task_state: String = admin
        .query_one(
            "select state from mission_tasks where id = $1",
            &[&task_ungated],
        )
        .expect("ungated task state")
        .get(0);
    assert_eq!(
        u_task_state, "assigned",
        "U's task is not cancelled by G's close"
    );
    let g_state: String = admin
        .query_one(
            "select state from mission_missions where id = $1",
            &[&gated],
        )
        .expect("gated mission state")
        .get(0);
    assert_eq!(g_state, "done", "G closed as done");

    // (c) Refold replays add/assign/configure/red/probe/close/cancel and
    // must reproduce the exact empty-ledger, predicate-false state.
    admin
        .execute("select spawn_control_refold()", &[])
        .expect("refold the control log");
    assert!(
        !g541_has_gating(&mut admin, source),
        "refold reproduces the false predicate"
    );
    assert_eq!(g541_count(&mut admin, "mission_source_reds"), 0);
    assert_eq!(g541_count(&mut admin, "mission_source_red_probes"), 0);
    let u_row2 = admin
        .query_one(
            "select state, gate from mission_missions where id = $1",
            &[&ungated],
        )
        .expect("ungated mission row after refold");
    assert_eq!(u_row2.get::<_, String>(0), "active");
    assert!(u_row2.get::<_, Option<String>>(1).is_none());
    assert_eq!(
        store.alert_source_reds().expect("red read after refold")["reds"],
        json!([]),
        "the refolded alert read stays empty"
    );
}

/// Issue #541 (b): removing the gate from the SOLE gated mission through
/// `mission.configured` (the non-null -> null transition the fold now hooks)
/// while a shared ungated `active` mission stays live reaps the orphaned
/// red/probe ledger rows. The gate-cleared mission remains `active` (configure
/// never closes a mission), the ungated survivor is untouched, and a refold
/// reproduces the same state (part (c) for the gate-removal path).
#[allow(clippy::too_many_lines)] // configure gate removal + reap + refold
#[test]
fn clearing_the_gate_via_mission_configured_reaps_ledger_while_ungated_mission_stays_active() {
    let (store, schema) = store("alert_reds_541_clear_gate");
    let mut admin = common::admin(&schema);
    let source = "/data01/spawn-alert-reds-541-clear-gate";

    // U: the shared ungated active mission that remains after G loses its gate.
    let ungated = store
        .mission_add("541 ungated survivor", &json!([source]), "human")
        .expect("add the ungated mission");
    let task_ungated = store
        .task_assign(
            ungated,
            "ephemeral",
            "worker-ungated-clear-541",
            "ungated survivor brief",
            "default",
        )
        .expect("assign the ungated task");

    // G: the sole gated mission on the source.
    let gated = store
        .mission_add("541 sole gated mission", &json!([source]), "human")
        .expect("add the gated mission");
    store
        .mission_configure(
            gated,
            Some(&format!("{source}/scenarios")),
            "gate",
            None,
            None,
            &[],
        )
        .expect("set the gate");
    let task_gated = store
        .task_assign(
            gated,
            "ephemeral",
            "worker-gated-clear-541",
            "gated mission brief",
            "default",
        )
        .expect("assign the gated task");

    assert!(
        g541_has_gating(&mut admin, source),
        "the sole gated mission makes the source gating"
    );
    record_main_red(
        &store,
        source,
        MAIN_A,
        "check-541-clear.sh",
        &failure_array(3),
        task_gated,
        gated,
    );
    store
        .integrator_record(&json!({
            "type": "source.main_probe", "source": source, "main": MAIN_A,
            "scenario": "check-541-clear.sh", "task": task_gated, "mission": gated,
            "probe_ms": 3_600_000, "candidate": "f6".repeat(20),
        }))
        .expect("a source probe ledger row");
    assert_eq!(g541_count(&mut admin, "mission_source_reds"), 1);
    assert_eq!(g541_count(&mut admin, "mission_source_red_probes"), 1);

    // Clear G's gate through the checked configure entry (the same record
    // `spawn_mission_reconfigure` writes for a partial gate change). The
    // fold sees the previous gate non-null and the new one null.
    store
        .mission_configure(gated, None, "review", None, None, &[])
        .expect("clear the gated mission's gate");

    assert!(
        !g541_has_gating(&mut admin, source),
        "gate removal aligns the predicate with GATED: neither mission has a gate now"
    );
    assert_eq!(
        g541_count(&mut admin, "mission_source_reds"),
        0,
        "the configured-fold transition reaps the orphaned red episode"
    );
    assert_eq!(
        g541_count(&mut admin, "mission_source_red_probes"),
        0,
        "the configured-fold transition reaps the orphaned probe ledger"
    );
    assert_eq!(
        store
            .alert_source_reds()
            .expect("red read after gate clear")["reds"],
        json!([]),
        "the alert read is empty after the gate removal reap"
    );

    // Gate removal does not close G: it stays active with gate NULL. U is
    // still active and gate-less, and its task is untouched.
    let g_row = admin
        .query_one(
            "select state, gate, accept from mission_missions where id = $1",
            &[&gated],
        )
        .expect("gate-cleared mission row");
    assert_eq!(
        g_row.get::<_, String>(0),
        "active",
        "G stays active after gate removal"
    );
    assert!(
        g_row.get::<_, Option<String>>(1).is_none(),
        "G's gate is NULL"
    );
    assert_eq!(
        g_row.get::<_, String>(2),
        "review",
        "the configure record carries the new accept"
    );
    let u_row = admin
        .query_one(
            "select state, gate from mission_missions where id = $1",
            &[&ungated],
        )
        .expect("ungated survivor row");
    assert_eq!(u_row.get::<_, String>(0), "active", "U stays active");
    assert!(
        u_row.get::<_, Option<String>>(1).is_none(),
        "U remains ungated"
    );
    let u_task_state: String = admin
        .query_one(
            "select state from mission_tasks where id = $1",
            &[&task_ungated],
        )
        .expect("ungated task state")
        .get(0);
    assert_eq!(u_task_state, "assigned", "U's task is untouched");

    // (c) Refold replays the gate-set and gate-clear configured records in
    // order and reproduces the reaped ledger and the predicate-false state.
    admin
        .execute("select spawn_control_refold()", &[])
        .expect("refold the control log");
    assert!(
        !g541_has_gating(&mut admin, source),
        "refold reproduces the false predicate after gate removal"
    );
    assert_eq!(g541_count(&mut admin, "mission_source_reds"), 0);
    assert_eq!(g541_count(&mut admin, "mission_source_red_probes"), 0);
    let g_row2 = admin
        .query_one(
            "select state, gate from mission_missions where id = $1",
            &[&gated],
        )
        .expect("gate-cleared row after refold");
    assert_eq!(g_row2.get::<_, String>(0), "active");
    assert!(g_row2.get::<_, Option<String>>(1).is_none());
    let u_row2 = admin
        .query_one(
            "select state, gate from mission_missions where id = $1",
            &[&ungated],
        )
        .expect("ungated survivor row after refold");
    assert_eq!(u_row2.get::<_, String>(0), "active");
    assert!(u_row2.get::<_, Option<String>>(1).is_none());
    assert_eq!(
        store.alert_source_reds().expect("red read after refold")["reds"],
        json!([]),
        "the refolded alert read stays empty"
    );
}
