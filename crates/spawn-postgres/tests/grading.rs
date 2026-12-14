//! Agent grading contract matrix (`docs/agent-grading.md`): catalog fold & refold parity,
//! validation & RBAC, routed/classified/objective assignment, rework rerouting (review & gate),
//! calibration windows & friction split, PV5 samples, preset cooling, and fallback degradation.

use std::collections::BTreeMap;

use postgres::Client;
use serde_json::{Value, json};
use spawn_core::event::{EventKind, GlobalPosition, ModelProfile};
use spawn_core::grading::{PresetState, SkillGrade, TaskDifficulty, route_preset_at};
use spawn_core::port::EventLog;
use spawn_postgres::{
    ConnectOptions, DeliveryFence, PostgresStore, RemoteJobKind, RemoteJobSpec,
    role_url_with_passfile,
};

mod common;
use common::{admin, schema_url, store};

fn count(client: &mut Client, sql: &str) -> i64 {
    client.query_one(sql, &[]).unwrap().get(0)
}

fn register(store: &PostgresStore, id: &str, engine: &str, model: &str, profile: &str, rank: u32) {
    store
        .grading_record(
            &json!({"type": "preset.registered", "preset_id": id, "engine_label": engine,
            "model_label": model, "model_profile": profile, "cost_rank": rank}),
        )
        .unwrap();
}

fn onboard(store: &PostgresStore, id: &str, from: &str, grade: &str) {
    store
        .grading_record(&json!({"type": "preset.onboarded", "preset_id": id, "from_state": from,
            "to_state": "active", "to_grade": grade, "passed": 3, "total": 3, "failed_cases": [], "suite": "evals/onb"}))
        .unwrap();
}

fn reported(
    store: &PostgresStore,
    m: i64,
    brief: &str,
    profile: &str,
    diff: TaskDifficulty,
    preset: &str,
    cmd: i64,
) -> i64 {
    let t = store
        .task_assign_routed(
            m,
            "ephemeral",
            "w",
            brief,
            profile,
            false,
            false,
            diff,
            Some(preset),
        )
        .unwrap();
    store.task_delivered(t, cmd).unwrap();
    assert!(store.task_reported(t, "done").unwrap());
    t
}

#[test]
fn catalog_fold_refold_validation_unlock_and_rbac() {
    let (store, schema) = store("grading_catalog");
    let mut client = admin(&schema);
    register(&store, "l1-cheap", "claude", "m-l1", "cheap", 0);
    register(&store, "l3-strong", "claude", "m-l3", "default", 5);
    onboard(&store, "l1-cheap", "unexamined", "l1");
    onboard(&store, "l3-strong", "unexamined", "l3");
    store.grading_record(&json!({"type": "preset.regraded", "preset_id": "l3-strong", "decision": "demote",
        "from_grade": "l3", "to_grade": "l2", "from_state": "active", "to_state": "demoted", "first_pass": 1, "total": 5})).unwrap();
    store
        .grading_record(
            &json!({"type": "preset.grade_locked", "preset_id": "l1-cheap", "from_grade": null,
        "to_grade": "l2", "from_state": "active", "to_state": "active"}),
        )
        .unwrap();
    store.grading_record(&json!({"type": "preset.state_changed", "preset_id": "l1-cheap", "from_state": "active", "to_state": "disabled"})).unwrap();

    let cat = store.grading_catalog().unwrap();
    assert_eq!(
        (cat[1].state, cat[1].routing_grade(), cat[1].model_profile),
        (
            PresetState::Demoted,
            Some(SkillGrade::L2),
            ModelProfile::Default
        )
    );
    assert_eq!(
        (cat[0].state, cat[0].locked_grade, cat[0].routing_grade()),
        (PresetState::Disabled, Some(SkillGrade::L2), None)
    );
    let log = store.read_global(GlobalPosition(0), 100).unwrap();
    assert_eq!(log.len(), 7);
    assert!(log.iter().all(
        |r| matches!(r.event.kind, EventKind::GradingRecorded { .. }) && r.event.kind.is_control()
    ));

    // Refold & control-refold parity after wiping grading_presets.
    let snap: Value = client.query_one("select coalesce(jsonb_agg(to_jsonb(g) order by g.preset_id),'[]') from grading_presets g", &[]).unwrap().get(0);
    client
        .batch_execute("delete from grading_presets; select spawn_control_refold()")
        .unwrap();
    store.grading_refold().unwrap();
    let after: Value = client.query_one("select coalesce(jsonb_agg(to_jsonb(g) order by g.preset_id),'[]') from grading_presets g", &[]).unwrap().get(0);
    assert_eq!(after, snap);

    // Invalid grading mutations record nothing.
    let ev_before = count(
        &mut client,
        "select count(*) from spawn_events where event_name = 'grading.recorded'",
    );
    for bad in [
        json!({"type": "preset.registered", "preset_id": "l1-cheap", "engine_label": "e", "model_label": "m", "model_profile": "default", "cost_rank": 1}),
        json!({"type": "preset.registered", "preset_id": "Bad", "engine_label": "e", "model_label": "m", "model_profile": "default", "cost_rank": 1}),
        json!({"type": "preset.registered", "preset_id": "q", "engine_label": "e", "model_label": "m", "model_profile": "opus", "cost_rank": 1}),
        json!({"type": "preset.onboarded", "preset_id": "l1-cheap", "from_state": "disabled", "to_state": "active", "to_grade": "l3", "passed": 3, "total": 3, "failed_cases": [], "suite": "s"}),
        json!({"type": "preset.regraded", "preset_id": "l3-strong", "decision": "demote", "from_grade": "l2", "to_grade": "l2", "from_state": "demoted", "to_state": "demoted", "first_pass": 0, "total": 5}),
    ] {
        assert!(store.grading_record(&bad).is_err(), "{bad}");
    }
    assert_eq!(
        count(
            &mut client,
            "select count(*) from spawn_events where event_name = 'grading.recorded'"
        ),
        ev_before
    );

    // Unlocking the only grade of an enabled preset returns it to unexamined; restricted logins read only.
    register(&store, "locked-only", "claude", "m", "default", 1);
    store.grading_record(&json!({"type": "preset.grade_locked", "preset_id": "locked-only", "from_grade": null, "to_grade": "l2", "from_state": "unexamined", "to_state": "unexamined"})).unwrap();
    store.grading_record(&json!({"type": "preset.state_changed", "preset_id": "locked-only", "from_state": "unexamined", "to_state": "active"})).unwrap();
    store.grading_record(&json!({"type": "preset.grade_locked", "preset_id": "locked-only", "from_grade": "l2", "to_grade": null, "from_state": "active", "to_state": "unexamined"})).unwrap();
    assert_eq!(
        store
            .grading_catalog()
            .unwrap()
            .iter()
            .find(|p| p.preset_id == "locked-only")
            .unwrap()
            .state,
        PresetState::Unexamined
    );

    for login in ["spawn_reader", "spawn_supervisor"] {
        let url = role_url_with_passfile(&schema_url(&schema), login, None).unwrap();
        let rs = PostgresStore::connect_with_options(&url, &ConnectOptions::default()).unwrap();
        assert_eq!(rs.grading_catalog().unwrap().len(), 3);
        assert!(rs.grading_record(&json!({"type": "preset.registered", "preset_id": "x", "engine_label": "e", "model_label": "m", "model_profile": "default", "cost_rank": 1})).is_err());
    }
}

#[test]
fn routed_classified_objective_assignments_and_atomic_rerouting() {
    let (store, schema) = store("grading_routing");
    let mut client = admin(&schema);
    register(&store, "small", "claude", "m-s", "cheap", 1);
    onboard(&store, "small", "unexamined", "l1");
    register(&store, "mid", "claude", "m-m", "default", 2);
    onboard(&store, "mid", "unexamined", "l2");

    store.resident_propose("r", "charter").unwrap();
    store.resident_approve("r").unwrap();
    let m = store
        .mission_add("Routing", &json!(["/tmp/g.git"]), "human")
        .unwrap();
    store
        .mission_configure(
            m,
            Some("/scenarios"),
            "gate",
            None,
            Some(&json!({"backlog": "/b", "resident": "r"})),
            &[],
        )
        .unwrap();

    // Classified objective emits tier_role; objectives.model validates & clears.
    let cls = json!({"difficulty": "l1", "score": -2, "signals": ["typo"], "rationale": "typo"});
    let obj_t = store
        .objective_assign_classified(
            m,
            4,
            Some("/s/4.sh"),
            "Obj 4",
            None,
            "cheap",
            1,
            Some("small"),
            Some(&cls),
        )
        .unwrap();
    let rec: Value = client.query_one("select kind -> 'detail' -> 'record' from spawn_events where session_id='session_control' and kind -> 'detail' -> 'record' ->> 'type' = 'task.assigned' and (kind -> 'detail' -> 'record' ->> 'id')::bigint = $1", &[&obj_t]).unwrap().get(0);
    assert_eq!(
        (&rec["tier_role"], &rec["classification"]),
        (&json!("mechanical-offload"), &cls)
    );
    assert_eq!(
        client
            .query_one(
                "select spawn_mission_reconfigure($1,$2)",
                &[&m, &json!({"objectives": {"model": "cheap"}})]
            )
            .unwrap()
            .get::<_, Value>(0)["after"]["objectives"]["model"],
        json!("cheap")
    );
    assert!(
        client
            .query_one(
                "select spawn_mission_reconfigure($1,$2)",
                &[&m, &json!({"objectives": {"model": "turbo"}})]
            )
            .is_err()
    );

    // Review rejection reroutes atomically (on a review-accepted mission).
    let m_rev = store.mission_add("Review", &json!([]), "human").unwrap();
    let t1 = reported(
        &store,
        m_rev,
        "reroute review",
        "cheap",
        TaskDifficulty::L1,
        "small",
        1,
    );
    let rerouted = store
        .task_reject_rerouted(t1, "again", None, "mid", 1, TaskDifficulty::L2)
        .unwrap();
    assert_eq!(
        (
            &rerouted["preset_id"],
            &rerouted["from_preset_id"],
            &rerouted["routed_difficulty"]
        ),
        (&json!("mid"), &json!("small"), &json!("l2"))
    );
    assert_eq!(store.routed_task(t1).unwrap().unwrap().state, "revise");
    assert_gate_reroute_and_restricted_reads(&store, &schema, m);
}

fn assert_gate_reroute_and_restricted_reads(store: &PostgresStore, schema: &str, m: i64) {
    // Gate rejection + reroute is atomic (invalid reroute leaves task reported & writes 0 gate records).
    let t2 = reported(
        store,
        m,
        "reroute gate",
        "cheap",
        TaskDifficulty::L1,
        "small",
        2,
    );
    let verdict = json!({"type": "task.gated", "id": t2, "revision": 0, "verdict": "rejected", "base": "b".repeat(40), "candidate": "c".repeat(40), "note": "fail"});
    assert!(
        store
            .integrator_record_rerouted(&verdict, "unknown-preset", 1, TaskDifficulty::L2)
            .is_err()
    );
    assert_eq!(store.routed_task(t2).unwrap().unwrap().state, "reported");
    let (_, gate_reroute) = store
        .integrator_record_rerouted(&verdict, "mid", 1, TaskDifficulty::L2)
        .unwrap();
    assert_eq!(gate_reroute["preset_id"], json!("mid"));
    assert_eq!(store.routed_task(t2).unwrap().unwrap().state, "revise");

    // Restricted logins read mission_board & mission_by_id with grading projections.
    for login in ["spawn_reader", "spawn_supervisor"] {
        let url = role_url_with_passfile(&schema_url(schema), login, None).unwrap();
        let rs = PostgresStore::connect_with_options(&url, &ConnectOptions::default()).unwrap();
        assert!(
            rs.mission_board(50).unwrap()["missions"]
                .as_array()
                .is_some()
        );
        assert!(rs.mission_by_id(m).unwrap().is_some());
    }
}

#[test]
fn calibration_windows_frictions_pv5_cooling_and_degrade() {
    let (store, schema) = store("grading_cal_cool");
    let mut client = admin(&schema);
    register(&store, "small-l1", "claude", "m1", "cheap", 1);
    onboard(&store, "small-l1", "unexamined", "l1");
    register(
        &store,
        "agy-l3",
        "agy",
        "gemini-pro-orchestrator-neon",
        "default",
        2,
    );
    onboard(&store, "agy-l3", "unexamined", "l3");
    register(&store, "opus-l3", "claude", "claude-opus-5-5", "default", 5);
    onboard(&store, "opus-l3", "unexamined", "l3");

    let m = store.mission_add("Cal", &json!([]), "human").unwrap();
    // 1 first-pass, 1 quality-rejected+cancelled, 1 clean cancel (ignored), 1 pre-window (excluded).
    let ok = reported(&store, m, "ok", "cheap", TaskDifficulty::L1, "small-l1", 1);
    store.task_review(ok, true, "", None).unwrap();
    let bad = reported(&store, m, "bad", "cheap", TaskDifficulty::L1, "small-l1", 2);
    client.query_one("select spawn_control_record($1)", &[&json!({"type": "task.gated", "id": bad, "revision": 0, "verdict": "rejected", "base": "b".repeat(40), "candidate": "c".repeat(40)})]).unwrap();
    store.task_cancel(bad).unwrap();
    let clean = reported(
        &store,
        m,
        "clean",
        "cheap",
        TaskDifficulty::L1,
        "small-l1",
        3,
    );
    store.task_cancel(clean).unwrap();
    let old = reported(&store, m, "old", "cheap", TaskDifficulty::L1, "small-l1", 4);
    store.task_review(old, true, "", None).unwrap();
    client
        .execute(
            "update mission_tasks set created_at_ms = 0 where id = $1",
            &[&old],
        )
        .unwrap();

    assert_eq!(
        store
            .grading_outcomes("small-l1", TaskDifficulty::L1, 1)
            .unwrap()
            .len(),
        2
    );
    assert_eq!(store.grading_judged_tasks(1).unwrap(), 2);
    assert!(store.grading_frictions(0).unwrap().is_empty());
    let pv5 = store.grading_pv5_samples().unwrap();
    let s1 = pv5.iter().find(|s| s.preset_id == "small-l1").unwrap();
    assert_eq!(
        (s1.difficulty, s1.total, s1.first_pass),
        (TaskDifficulty::L1, 2, 1)
    );

    // Cooling skips preset until until_ms, survives refold, clears on null/state change.
    store
        .grading_cool("agy-l3", Some(50_000), "quota_exhausted")
        .unwrap();
    let cat = store.grading_catalog().unwrap();
    assert_eq!(
        route_preset_at(TaskDifficulty::L3, 0, None, &cat, 49_999)
            .unwrap()
            .preset_id,
        "opus-l3"
    );
    assert_eq!(
        route_preset_at(TaskDifficulty::L3, 0, None, &cat, 50_000)
            .unwrap()
            .preset_id,
        "agy-l3"
    );
    store.grading_refold().unwrap();
    assert_eq!(
        store
            .grading_catalog()
            .unwrap()
            .iter()
            .find(|p| p.preset_id == "agy-l3")
            .unwrap()
            .cooling_until_ms,
        Some(50_000)
    );
    store.grading_cool("agy-l3", None, "recovered").unwrap();
    assert_eq!(
        store
            .grading_catalog()
            .unwrap()
            .iter()
            .find(|p| p.preset_id == "agy-l3")
            .unwrap()
            .cooling_until_ms,
        None
    );
    assert_task_degrade_fallback(&store, &mut client, m);
}

fn assert_task_degrade_fallback(store: &PostgresStore, client: &mut Client, m: i64) {
    // task_degrade atomically cools failing preset and moves delivered task onto fallback preset.
    let task = store
        .task_assign_routed(
            m,
            "ephemeral",
            "w",
            "degrade",
            "default",
            false,
            false,
            TaskDifficulty::L3,
            Some("agy-l3"),
        )
        .unwrap();
    let facts = store.task_remote_facts(task).unwrap().unwrap();
    let job = format!("agent-deg-{task:04}");
    let spec = RemoteJobSpec {
        job_id: job.clone(),
        kind: RemoteJobKind::Agent,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: Some(m),
        task_id: Some(task),
        spec: json!({"timeout_s": 60, "inputs": {"engine": "claude", "terminal": job, "workspace": {"repo": "spawn", "base": "c".repeat(40)}, "prompt_mode": "oneshot"}}),
        requires: BTreeMap::new(),
        cost: BTreeMap::from([("agent_claude".into(), 1), ("tmpfs_mb".into(), 32_768)]),
        base_commit: Some("c".repeat(40)),
        max_attempts: None,
        queue_wait_ms: None,
        attended_on: None,
        required_labels: Vec::new(),
    };
    let fence = DeliveryFence {
        revisions: i32::try_from(facts["revisions"].as_i64().unwrap()).unwrap(),
        agent_id: facts["agent_id"].as_str().unwrap(),
        session_id: facts["session_id"].as_str().unwrap(),
    };
    assert!(store.task_delivered_remote(task, &fence, &spec).unwrap());
    client.execute("update spawn_remote_jobs set state='completed', lease_epoch=1, result='{\"lease_epoch\":1}'::jsonb where job_id=$1", &[&job]).unwrap();

    let deg = store
        .task_degrade(task, "opus-l3", "agy-l3", 1_800_000, "quota_exhausted")
        .unwrap();
    assert_eq!(
        (&deg["preset_id"], &deg["engine"]),
        (&json!("opus-l3"), &json!("claude"))
    );
    let row = client
        .query_one(
            "select preset_id, state from mission_tasks where id = $1",
            &[&task],
        )
        .unwrap();
    assert_eq!(
        (
            row.get::<_, String>(0).as_str(),
            row.get::<_, String>(1).as_str()
        ),
        ("opus-l3", "assigned")
    );
    assert!(
        store
            .task_degrade(task, "opus-l3", "agy-l3", 1_800_000, "quota_exhausted")
            .is_err()
    );
}
