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
    Assignment, DeliveryFence, ObjectiveAssignment, PostgresStore, RemoteDeliveryFence,
    RemoteJobKind, RemoteJobSpec,
};

mod common;
use common::{admin, login_store, store};

fn count(client: &mut Client, sql: &str) -> i64 {
    client.query_one(sql, &[]).unwrap().get(0)
}

fn register(store: &PostgresStore, id: &str, engine: &str, model: &str, profile: &str, rank: u32) {
    let rec = json!({"type": "preset.registered", "preset_id": id, "engine_label": engine,
        "model_label": model, "model_profile": profile, "cost_rank": rank});
    store.grading_record(&rec).unwrap();
}

fn onboard(store: &PostgresStore, id: &str, from: &str, grade: &str) {
    let rec = json!({"type": "preset.onboarded", "preset_id": id, "from_state": from,
        "to_state": "active", "to_grade": grade, "passed": 3, "total": 3, "failed_cases": [], "suite": "evals/onb"});
    store.grading_record(&rec).unwrap();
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
        .task_assign_as(&Assignment {
            difficulty: i32::from(diff.rank()),
            preset: Some(preset),
            ..Assignment::new(m, "ephemeral", "w", brief, profile)
        })
        .unwrap();
    store.task_delivered(t, cmd).unwrap();
    assert!(store.task_reported(t, "done").unwrap());
    t
}

fn preset_cooling(store: &PostgresStore, id: &str) -> Option<i64> {
    store
        .grading_catalog()
        .unwrap()
        .into_iter()
        .find(|p| p.preset_id == id)
        .unwrap()
        .cooling_until_ms
}

#[test]
fn catalog_fold_refold_validation_unlock_and_rbac() {
    let (store, schema) = store("grading_catalog");
    let mut client = admin(&schema);
    register(&store, "l1-cheap", "claude", "m-l1", "cheap", 0);
    register(&store, "l3-strong", "claude", "m-l3", "default", 5);
    onboard(&store, "l1-cheap", "unexamined", "l1");
    onboard(&store, "l3-strong", "unexamined", "l3");
    for rec in [
        json!({"type": "preset.regraded", "preset_id": "l3-strong", "decision": "demote",
            "from_grade": "l3", "to_grade": "l2", "from_state": "active", "to_state": "demoted", "first_pass": 1, "total": 5}),
        json!({"type": "preset.grade_locked", "preset_id": "l1-cheap", "from_grade": null,
            "to_grade": "l2", "from_state": "active", "to_state": "active"}),
        json!({"type": "preset.state_changed", "preset_id": "l1-cheap", "from_state": "active", "to_state": "disabled"}),
    ] {
        store.grading_record(&rec).unwrap();
    }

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

    let snap_sql =
        "select coalesce(jsonb_agg(to_jsonb(g) order by g.preset_id),'[]') from grading_presets g";
    let snap: Value = client.query_one(snap_sql, &[]).unwrap().get(0);
    client
        .batch_execute("delete from grading_presets; select spawn_control_refold()")
        .unwrap();
    client
        .batch_execute("select spawn_grading_refold()")
        .unwrap();
    assert_eq!(
        client.query_one(snap_sql, &[]).unwrap().get::<_, Value>(0),
        snap
    );

    let ev_sql = "select count(*) from spawn_events where event_name = 'grading.recorded'";
    let ev_before = count(&mut client, ev_sql);
    for bad in [
        json!({"type": "preset.registered", "preset_id": "l1-cheap", "engine_label": "e", "model_label": "m", "model_profile": "default", "cost_rank": 1}),
        json!({"type": "preset.registered", "preset_id": "Bad", "engine_label": "e", "model_label": "m", "model_profile": "default", "cost_rank": 1}),
        json!({"type": "preset.registered", "preset_id": "q", "engine_label": "e", "model_label": "m", "model_profile": "opus", "cost_rank": 1}),
        json!({"type": "preset.onboarded", "preset_id": "l1-cheap", "from_state": "disabled", "to_state": "active", "to_grade": "l3", "passed": 3, "total": 3, "failed_cases": [], "suite": "s"}),
        json!({"type": "preset.regraded", "preset_id": "l3-strong", "decision": "demote", "from_grade": "l2", "to_grade": "l2", "from_state": "demoted", "to_state": "demoted", "first_pass": 0, "total": 5}),
    ] {
        assert!(store.grading_record(&bad).is_err(), "{bad}");
    }
    assert_eq!(count(&mut client, ev_sql), ev_before);

    register(&store, "locked-only", "claude", "m", "default", 1);
    for rec in [
        json!({"type": "preset.grade_locked", "preset_id": "locked-only", "from_grade": null, "to_grade": "l2", "from_state": "unexamined", "to_state": "unexamined"}),
        json!({"type": "preset.state_changed", "preset_id": "locked-only", "from_state": "unexamined", "to_state": "active"}),
        json!({"type": "preset.grade_locked", "preset_id": "locked-only", "from_grade": "l2", "to_grade": null, "from_state": "active", "to_state": "unexamined"}),
    ] {
        store.grading_record(&rec).unwrap();
    }
    let locked = store
        .grading_catalog()
        .unwrap()
        .into_iter()
        .find(|p| p.preset_id == "locked-only")
        .unwrap();
    assert_eq!(locked.state, PresetState::Unexamined);

    let bad_reg = json!({"type": "preset.registered", "preset_id": "x", "engine_label": "e", "model_label": "m", "model_profile": "default", "cost_rank": 1});
    for login in ["spawn_reader", "spawn_supervisor"] {
        let rs = login_store(&schema, login);
        assert_eq!(rs.grading_catalog().unwrap().len(), 3);
        assert!(rs.grading_record(&bad_reg).is_err());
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
    let obj_cfg = json!({"backlog": "/b", "resident": "r"});
    store
        .mission_configure(m, Some("/scenarios"), "gate", None, Some(&obj_cfg), &[])
        .unwrap();

    let cls = json!({"difficulty": "l1", "score": -2, "signals": ["typo"], "rationale": "typo"});
    let obj_t = store
        .objective_assign_as(&ObjectiveAssignment {
            mission: m,
            objective: 4,
            scenario: Some("/s/4.sh"),
            brief: "Obj 4",
            continues: None,
            model: "cheap",
            difficulty: 1,
            preset: Some("small"),
            classification: Some(&cls),
        })
        .unwrap();
    let rec: Value = client
        .query_one("select kind -> 'detail' -> 'record' from spawn_events where session_id='session_control' and kind -> 'detail' -> 'record' ->> 'type' = 'task.assigned' and (kind -> 'detail' -> 'record' ->> 'id')::bigint = $1", &[&obj_t])
        .unwrap()
        .get(0);
    assert_eq!(
        (&rec["tier_role"], &rec["classification"]),
        (&json!("mechanical-offload"), &cls)
    );
    let reconf: Value = client
        .query_one(
            "select spawn_mission_reconfigure($1,$2)",
            &[&m, &json!({"objectives": {"model": "cheap"}})],
        )
        .unwrap()
        .get(0);
    assert_eq!(reconf["after"]["objectives"]["model"], json!("cheap"));
    assert!(
        client
            .query_one(
                "select spawn_mission_reconfigure($1,$2)",
                &[&m, &json!({"objectives": {"model": "turbo"}})]
            )
            .is_err()
    );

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
    let rr = store
        .task_reject_rerouted(t1, "again", None, "mid", 1, TaskDifficulty::L2)
        .unwrap();
    assert_eq!(
        (
            &rr["preset_id"],
            &rr["from_preset_id"],
            &rr["routed_difficulty"]
        ),
        (&json!("mid"), &json!("small"), &json!("l2"))
    );
    assert_eq!(store.routed_task(t1).unwrap().unwrap().state, "revise");

    assert_gate_reroute_and_reads(&store, &schema, m);
}

fn assert_gate_reroute_and_reads(store: &PostgresStore, schema: &str, m: i64) {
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
    assert_eq!(
        (
            &gate_reroute["preset_id"],
            store.routed_task(t2).unwrap().unwrap().state.as_str()
        ),
        (&json!("mid"), "revise")
    );

    for login in ["spawn_reader", "spawn_supervisor"] {
        let rs = login_store(schema, login);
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
    for (id, eng, mdl, prof, rank, gr) in [
        ("small-l1", "claude", "m1", "cheap", 1, "l1"),
        (
            "agy-l3",
            "agy",
            "gemini-pro-orchestrator-neon",
            "default",
            2,
            "l3",
        ),
        ("opus-l3", "claude", "claude-opus-5-5", "default", 5, "l3"),
    ] {
        register(&store, id, eng, mdl, prof, rank);
        onboard(&store, id, "unexamined", gr);
    }

    let m = store.mission_add("Cal", &json!([]), "human").unwrap();
    let ok = reported(&store, m, "ok", "cheap", TaskDifficulty::L1, "small-l1", 1);
    store.task_review(ok, true, "", None).unwrap();
    let bad = reported(&store, m, "bad", "cheap", TaskDifficulty::L1, "small-l1", 2);
    let rej = json!({"type": "task.gated", "id": bad, "revision": 0, "verdict": "rejected", "base": "b".repeat(40), "candidate": "c".repeat(40)});
    client
        .query_one("select spawn_control_record($1)", &[&rej])
        .unwrap();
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
    client
        .batch_execute("select spawn_grading_refold()")
        .unwrap();
    assert_eq!(preset_cooling(&store, "agy-l3"), Some(50_000));
    store.grading_cool("agy-l3", None, "recovered").unwrap();
    assert_eq!(preset_cooling(&store, "agy-l3"), None);

    assert_task_degrade(&store, &mut client, m);
}

fn assert_task_degrade(store: &PostgresStore, client: &mut Client, m: i64) {
    let task = store
        .task_assign_as(&Assignment {
            difficulty: i32::from(TaskDifficulty::L3.rank()),
            preset: Some("agy-l3"),
            ..Assignment::new(m, "ephemeral", "w", "degrade", "default")
        })
        .unwrap();
    let facts = store.task_remote_facts(task).unwrap().unwrap();
    let job = format!("agent-deg-{task:04}");
    let base = "c".repeat(40);
    let spec = RemoteJobSpec {
        job_id: job.clone(),
        kind: RemoteJobKind::Agent,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: Some(m),
        task_id: Some(task),
        spec: json!({"timeout_s": 60, "inputs": {"engine": "claude", "terminal": job, "workspace": {"repo": "spawn", "base": base}, "prompt_mode": "oneshot"}}),
        requires: BTreeMap::new(),
        cost: BTreeMap::from([("agent_claude".into(), 1), ("tmpfs_mb".into(), 32_768)]),
        base_commit: Some(base),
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
    assert!(
        store
            .task_delivered_remote_as_built(task, &fence, &spec, &RemoteDeliveryFence::default())
            .unwrap()
    );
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
    assert_cost_task_conflict_partial_index(client, m);
    assert_grading_frictions_stage_ms_and_evidence(store, client, m, task);
    assert_task_gated_partial_indexes(store, client, task);
}

fn assert_grading_frictions_stage_ms_and_evidence(
    store: &PostgresStore,
    client: &mut Client,
    m: i64,
    task: i64,
) {
    let rec = json!({
        "type": "task.gated",
        "id": task,
        "verdict": "aborted",
        "reason": "no node's verdict on remote gate",
        "log": "boot\n  | stage gate build 12000ms total\n  | stage gate full 45000ms total\n",
    });
    client
        .query_one("select spawn_control_record($1)", &[&rec])
        .unwrap();
    let rows = store.grading_frictions(0).unwrap();
    let hit = rows
        .iter()
        .find(|r| r.task_id == task && r.incident.wasted_secs == 45)
        .expect("stage_ms fallback from gate log");
    assert_eq!(hit.mission_id, Some(m));
    assert_eq!(
        hit.sample.as_deref(),
        Some("no node's verdict on remote gate")
    );
}

#[test]
fn grading_frictions_remote_agent_job_seconds_for_refused_review() {
    let (store, schema) = store("grading_remote_waste");
    let mut client = admin(&schema);
    let m = store
        .mission_add("RemoteWaste", &json!([]), "human")
        .unwrap();
    let task = store
        .task_assign_as(&Assignment {
            difficulty: i32::from(TaskDifficulty::L2.rank()),
            ..Assignment::new(m, "ephemeral", "w", "lease refused", "default")
        })
        .unwrap();

    let facts = store.task_remote_facts(task).unwrap().unwrap();
    let job = format!("agent-waste-{task:04}");
    let base = "c".repeat(40);
    let spec = RemoteJobSpec {
        job_id: job.clone(),
        kind: RemoteJobKind::Agent,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: Some(m),
        task_id: Some(task),
        spec: json!({"timeout_s": 60, "inputs": {"engine": "claude", "terminal": job, "workspace": {"repo": "spawn", "base": base}, "prompt_mode": "oneshot"}}),
        requires: BTreeMap::new(),
        cost: BTreeMap::from([("agent_claude".into(), 1), ("tmpfs_mb".into(), 32_768)]),
        base_commit: Some(base),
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
    assert!(
        store
            .task_delivered_remote_as_built(task, &fence, &spec, &RemoteDeliveryFence::default())
            .unwrap()
    );
    // A 1,765s agent run finished just before the review was recorded.
    client
        .execute(
            "update spawn_remote_jobs \
                set state='completed', lease_epoch=1, \
                    leased_at_ms = (extract(epoch from now()) * 1000 - 1_770_000)::bigint, \
                    finished_at_ms = (extract(epoch from now()) * 1000 - 5_000)::bigint, \
                    result='{\"lease_epoch\":1}'::jsonb \
              where job_id=$1",
            &[&job],
        )
        .unwrap();

    let reviewed = json!({
        "type": "task.reviewed",
        "id": task,
        "verdict": "revise",
        "quality": false,
        "refusal_kind": "lease_violation",
        "reason": "agent crossed its leased paths",
    });
    client
        .query_one("select spawn_control_record($1)", &[&reviewed])
        .unwrap();

    let rows = store.grading_frictions(0).unwrap();
    let hit = rows
        .iter()
        .find(|r| r.task_id == task)
        .expect("a friction row for the lease-refused review");
    assert_eq!(hit.mission_id, Some(m));
    assert_eq!(
        hit.incident.wasted_secs, 1765,
        "wasted seconds must come from finished_at_ms - leased_at_ms"
    );
    let sf = store.scorecard_facts(i64::MAX).unwrap();
    let rev_fact = sf["control"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["type"] == "task.reviewed" && r["id"] == task)
        .expect("scorecard_facts projects task.reviewed");
    assert_eq!(
        rev_fact["review_job_ms"].as_i64(),
        Some(1_765_000),
        "scorecard_facts review_job_ms must match grading_frictions remote agent duration"
    );
    assert_no_agent_waste_amplification(&store, &mut client, task);
}

fn assert_no_agent_waste_amplification(store: &PostgresStore, client: &mut Client, task: i64) {
    let second_review = json!({
        "type": "task.reviewed",
        "id": task,
        "verdict": "revise",
        "quality": false,
        "refusal_kind": "draft_only",
        "reason": "second refusal on the same agent job",
    });
    let aborted_no_log = json!({
        "type": "task.gated",
        "id": task,
        "verdict": "aborted",
        "reason": "controller pack carries no gate binary",
    });
    let host_fault_with_log = json!({
        "type": "task.gated",
        "id": task,
        "verdict": "host_fault",
        "reason": "base red",
        "log": "  | stage gate full 42000ms total\n",
    });
    for rec in [
        &second_review,
        &aborted_no_log,
        &aborted_no_log,
        &host_fault_with_log,
    ] {
        client
            .query_one("select spawn_control_record($1)", &[rec])
            .unwrap();
    }
    let wasted: Vec<u64> = store
        .grading_frictions(0)
        .unwrap()
        .into_iter()
        .filter(|r| r.task_id == task)
        .map(|r| r.incident.wasted_secs)
        .collect();
    assert_eq!(
        wasted,
        vec![1765, 0, 0, 0, 42],
        "same agent job is counted once; aborted retries without gate_ms/log contribute 0; host_fault log still reports 42s"
    );
}

fn assert_cost_task_conflict_partial_index(client: &mut Client, m: i64) {
    assert_eq!(
        count(
            client,
            "select count(*) from pg_indexes where schemaname = current_schema() and indexname = 'spawn_cost_messages_task_conflict'"
        ),
        1
    );
    client.batch_execute(&format!(
        "insert into spawn_cost_messages (usage_source,message_id,execution_id,agent_id,session_id,task_id,mission_id,model,requested_model,at_ms,input_tokens,output_tokens,cache_write_tokens,cache_read_tokens,event_id,event_at_ms,recorded_at_ms) values \
         ('claude','idx-ok','e1','a1','s1',101,{m},'claude-opus-5-5','claude-opus-5-5',1,1,1,0,0,1,1,1), \
         ('claude','idx-bad','e2','a1','s1',102,{m},'claude-sonnet-4-5','claude-opus-5-5',2,1,1,0,0,2,2,2)"
    )).unwrap();
    let mut tx = client.transaction().unwrap();
    tx.batch_execute(
        "set local enable_seqscan = off; set local plan_cache_mode = force_generic_plan",
    )
    .unwrap();
    let sql = "explain (format json, costs off) select exists (select 1 from spawn_cost_messages c where c.task_id = $1 and c.task_id is not null and spawn_cost_model_mismatch(c.requested_model, c.model, c.attested_model))";
    let plan: Value = tx.query_one(sql, &[&102_i64]).unwrap().get(0);
    assert!(
        plan.to_string()
            .contains("spawn_cost_messages_task_conflict"),
        "{plan}"
    );
    assert!(
        !tx.query_one("select spawn_cost_task_conflict(101)", &[])
            .unwrap()
            .get::<_, bool>(0)
    );
    assert!(
        tx.query_one("select spawn_cost_task_conflict(102)", &[])
            .unwrap()
            .get::<_, bool>(0)
    );
}

fn assert_explain_uses_index(
    tx: &mut postgres::Transaction<'_>,
    sql: &str,
    params: &[&(dyn postgres::types::ToSql + Sync)],
    index_name: &str,
) {
    let plan: Value = tx.query_one(sql, params).unwrap().get(0);
    assert!(plan.to_string().contains(index_name), "{plan}");
}

fn assert_task_gated_partial_indexes(store: &PostgresStore, client: &mut Client, task: i64) {
    assert_eq!(
        count(
            client,
            "select count(*) from pg_indexes where schemaname = current_schema() \
              and indexname = 'spawn_events_control_task_gated_non_accepted'"
        ),
        0,
        "dead 0-scan non_accepted index must be dropped"
    );
    for idx in [
        "spawn_events_control_task_gated_verdict",
        "spawn_events_control_task_gated_id_verdict",
    ] {
        let q = format!(
            "select count(*) from pg_indexes where schemaname = current_schema() and indexname = '{idx}'"
        );
        assert_eq!(count(client, &q), 1, "missing partial index {idx}");
    }
    for verdict in ["accepted", "stale", "rejected", "host_fault"] {
        let rec = json!({
            "type": "task.gated", "id": task, "verdict": verdict,
            "gate_ms": 12_000, "reason": format!("verdict-{verdict}"),
        });
        client
            .query_one("select spawn_control_record($1)", &[&rec])
            .unwrap();
    }
    client
        .execute(
            "select spawn_control_record(jsonb_build_object(\
                'type', 'host.disk', 'path', '/tmp', 'free_bytes', g, 'state', 'recovered')) \
               from generate_series(1, 500) g",
            &[],
        )
        .unwrap();
    client
        .execute(
            "select spawn_control_record(jsonb_build_object(\
                'type', 'task.gated', 'id', case when g <= 30 then $1::bigint else $1::bigint + 1000 + g end, \
                'verdict', case when g <= 30 then 'rejected' else 'accepted' end, \
                'gate_ms', 5000, 'log', repeat('x', 400))) \
               from generate_series(1, 250) g",
            &[&task],
        )
        .unwrap();
    client.batch_execute("analyze spawn_events").unwrap();
    let frictions = store.grading_frictions(0).unwrap();
    let samples: Vec<&str> = frictions
        .iter()
        .filter(|r| r.task_id == task)
        .filter_map(|r| r.sample.as_deref())
        .collect();
    assert!(samples.contains(&"verdict-host_fault"), "{samples:?}");
    assert!(samples.contains(&"verdict-stale"), "{samples:?}");
    for ignored in ["verdict-accepted", "verdict-rejected"] {
        assert!(!samples.contains(&ignored), "{samples:?}");
    }
    assert_task_gated_index_plans(client, task);
}

fn assert_task_gated_index_plans(client: &mut Client, task: i64) {
    let mut tx = client.transaction().unwrap();
    tx.batch_execute(
        "set local enable_seqscan = off; set local plan_cache_mode = force_generic_plan",
    )
    .unwrap();
    let since_ms: i64 = tx
        .query_one("select max(recorded_at_ms) from spawn_events", &[])
        .unwrap()
        .get(0);
    assert_explain_uses_index(
        &mut tx,
        "explain (format json, costs off) \
         select e.session_seq from unnest(array['conflict', 'incompatible', 'aborted', 'no_room', 'host_fault']) as v(verdict) \
         cross join lateral ( \
           select e.session_seq from spawn_events e \
            where e.session_id = 'session_control' and e.event_name = 'control.recorded' \
              and e.recorded_at_ms >= $1 and (e.kind -> 'detail' -> 'record' ->> 'type') = 'task.gated' \
              and (e.kind -> 'detail' -> 'record' ->> 'verdict') = v.verdict \
            offset 0 \
         ) e",
        &[&since_ms],
        "spawn_events_control_task_gated_verdict",
    );
    assert_explain_uses_index(
        &mut tx,
        "explain (format json, costs off) select e.id from spawn_events e \
          where e.session_id = 'session_control' and e.event_name = 'control.recorded' \
            and (e.kind -> 'detail' -> 'record' ->> 'type') = 'task.gated' \
            and (e.kind -> 'detail' -> 'record' ->> 'verdict') = 'host_fault'",
        &[],
        "spawn_events_control_task_gated_verdict",
    );
    assert_explain_uses_index(
        &mut tx,
        "explain (format json, costs off) select e.session_seq from spawn_events e \
          where e.session_id = 'session_control' and e.event_name = 'control.recorded' \
            and e.session_seq > 0 \
            and (e.kind -> 'detail' -> 'record' ->> 'type') = 'task.gated' \
            and (e.kind -> 'detail' -> 'record' ->> 'id') = $1 \
            and (e.kind -> 'detail' -> 'record' ->> 'verdict') = 'accepted' \
            and (e.kind -> 'detail' -> 'record' ->> 'handoff_digest') = 'sha256:abc' \
          order by e.session_seq desc limit 1",
        &[&task.to_string()],
        "spawn_events_control_task_gated_id_verdict",
    );
}

#[test]
fn quota_cooldown_is_monotonic_and_survives_state_toggle() {
    let (store, schema) = store("grading_cool_mono");
    let mut client = admin(&schema);
    register(&store, "agy-l3", "agy", "gemini-pro", "default", 2);
    onboard(&store, "agy-l3", "unexamined", "l3");
    register(&store, "opus-l3", "claude", "claude-opus", "default", 5);
    onboard(&store, "opus-l3", "unexamined", "l3");

    let now_ms: i64 = client
        .query_one("select spawn_now_ms()", &[])
        .unwrap()
        .get(0);
    let thirty_min = now_ms + 1_800_000;
    let thirty_sec = now_ms + 30_000;
    let sixty_min = now_ms + 3_600_000;

    // 30-minute quota cooldown must not be truncated by a shorter 30-second backoff.
    store
        .grading_cool("agy-l3", Some(thirty_min), "quota_exhausted")
        .unwrap();
    assert_eq!(preset_cooling(&store, "agy-l3"), Some(thirty_min));
    store
        .grading_cool("agy-l3", Some(thirty_sec), "rate_limited")
        .unwrap();
    assert_eq!(
        preset_cooling(&store, "agy-l3"),
        Some(thirty_min),
        "short failure backoff must not shorten active 30m cooldown"
    );

    // Extending cooldown monotonically works, and a subsequent short backoff still cannot truncate it.
    store
        .grading_cool("agy-l3", Some(sixty_min), "quota_exhausted")
        .unwrap();
    assert_eq!(preset_cooling(&store, "agy-l3"), Some(sixty_min));
    store
        .grading_cool("agy-l3", Some(thirty_sec), "rate_limited")
        .unwrap();
    assert_eq!(preset_cooling(&store, "agy-l3"), Some(sixty_min));

    // Toggling disabled -> active must preserve an unexpired cooldown and keep routing off agy-l3.
    for (from_state, to_state) in [("active", "disabled"), ("disabled", "active")] {
        store
            .grading_record(&json!({
                "type": "preset.state_changed",
                "preset_id": "agy-l3",
                "from_state": from_state,
                "to_state": to_state,
            }))
            .unwrap();
        assert_eq!(
            preset_cooling(&store, "agy-l3"),
            Some(sixty_min),
            "state toggle {from_state} -> {to_state} must preserve unexpired cooldown"
        );
    }
    let cat = store.grading_catalog().unwrap();
    assert_eq!(
        route_preset_at(TaskDifficulty::L3, 0, None, &cat, now_ms + 1_000)
            .unwrap()
            .preset_id,
        "opus-l3"
    );

    // Refold replays the exact same monotonic cooldown.
    client
        .batch_execute("select spawn_grading_refold()")
        .unwrap();
    assert_eq!(preset_cooling(&store, "agy-l3"), Some(sixty_min));

    // Explicit clear (`None`) still ends cooldown; an expired cooldown is cleared on toggle.
    store.grading_cool("agy-l3", None, "recovered").unwrap();
    assert_eq!(preset_cooling(&store, "agy-l3"), None);
    let expired = now_ms - 10_000;
    store
        .grading_cool("agy-l3", Some(expired), "old_quota")
        .unwrap();
    store
        .grading_record(&json!({
            "type": "preset.state_changed",
            "preset_id": "agy-l3",
            "from_state": "active",
            "to_state": "disabled",
        }))
        .unwrap();
    assert_eq!(preset_cooling(&store, "agy-l3"), None);
    client
        .batch_execute("select spawn_grading_refold()")
        .unwrap();
    assert_eq!(preset_cooling(&store, "agy-l3"), None);
}

fn record_control_at(client: &mut Client, rec: &Value, at_ms: i64) {
    let event_id: i64 = client
        .query_one("select spawn_control_record($1)", &[rec])
        .unwrap()
        .get(0);
    let updated = client
        .execute(
            "update spawn_events set recorded_at_ms = $1 where id = $2",
            &[&at_ms, &event_id],
        )
        .unwrap();
    assert_eq!(updated, 1);
}

#[test]
fn grading_frictions_use_gate_jobs_not_agent_jobs_and_match_delivery_outcome() {
    let (store, schema) = store("grading_gate_job_parity");
    let mut client = admin(&schema);
    let t0 = 1_797_500_000_000_i64;
    let m = store
        .mission_add("GateParity", &json!(["/tmp/repo.git"]), "human")
        .unwrap();
    let task = store
        .task_assign_as(&Assignment {
            difficulty: i32::from(TaskDifficulty::L2.rank()),
            ..Assignment::new(m, "ephemeral", "w", "task 1796 parity", "default")
        })
        .unwrap();
    client
        .execute(
            "update mission_tasks set created_at_ms = $1 where id = $2",
            &[&(t0 + 1_000), &task],
        )
        .unwrap();

    record_control_at(
        &mut client,
        &json!({"type": "task.delivered", "id": task, "remote_job": "agent-parity-01"}),
        t0 + 2_000,
    );
    client
        .execute(
            "insert into spawn_remote_jobs (job_id, kind, state, mission_id, task_id, spec, enqueued_at_ms, leased_at_ms, finished_at_ms) \
             values ('agent-parity-01', 'agent', 'completed', $1, $2, '{}'::jsonb, $3, $4, $5)",
            &[&m, &task, &(t0 + 2_000), &(t0 + 5_000), &(t0 + 5_000 + 2_700_000)],
        )
        .unwrap();
    record_control_at(
        &mut client,
        &json!({"type": "task.reported", "id": task, "report": "ready"}),
        t0 + 2_710_000,
    );
    for i in 0..10_i64 {
        record_control_at(
            &mut client,
            &json!({
                "type": "task.gated", "id": task, "verdict": "aborted",
                "reason": "not queued for a node: controller pack carries no gate binary"
            }),
            t0 + 2_740_000 + i * 30_000,
        );
    }
    client
        .execute(
            "insert into spawn_remote_jobs (job_id, kind, state, mission_id, task_id, spec, enqueued_at_ms, leased_at_ms, finished_at_ms) \
             values ('gate-parity-01', 'gate', 'completed', $1, $2, '{}'::jsonb, $3, $4, $5)",
            &[&m, &task, &(t0 + 3_011_000), &(t0 + 3_012_000), &(t0 + 3_612_000)],
        )
        .unwrap();
    record_control_at(
        &mut client,
        &json!({
            "type": "task.gated", "id": task, "verdict": "host_fault",
            "reason": "remote gate fault"
        }),
        t0 + 3_613_000,
    );

    let frictions: Vec<u64> = store
        .grading_frictions(t0)
        .unwrap()
        .into_iter()
        .filter(|r| r.task_id == task)
        .map(|r| r.incident.wasted_secs)
        .collect();
    assert_eq!(frictions, vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 600]);
    let report = store
        .delivery_outcome_report(t0, t0 + 7 * 86_400_000, Some(m))
        .unwrap();
    assert_eq!(report["overall"]["system_wasted_secs"], 600);
}

#[test]
fn landing_infra_stale_drift_and_mission_resumed_semantics() {
    use spawn_core::grading::FrictionBucket;

    let (store, schema) = store("grading_obs_semantics");
    let mut client = admin(&schema);
    register(&store, "p", "claude", "m2", "default", 1);
    onboard(&store, "p", "unexamined", "l2");
    let m = store.mission_add("ObsSem", &json!([]), "human").unwrap();
    let t_infra = reported(&store, m, "infra", "default", TaskDifficulty::L2, "p", 1);
    let t_legacy = reported(&store, m, "legacy", "default", TaskDifficulty::L2, "p", 2);
    let t_qual = reported(&store, m, "qual", "default", TaskDifficulty::L2, "p", 3);
    let t_drift = reported(&store, m, "drift", "default", TaskDifficulty::L2, "p", 4);
    let rec = |c: &mut Client, v: &Value| {
        c.query_one("select spawn_control_record($1)", &[v])
            .unwrap();
    };

    for ev in [
        json!({"type": "task.gated", "id": t_infra, "revision": 0, "verdict": "rejected",
               "refusal_kind": "landing_infra", "gate_ms": 0,
               "reason": "verify_chain refused task: bad signature", "note": "verify_chain refused task: bad signature"}),
        json!({"type": "task.gated", "id": t_legacy, "verdict": "rejected", "gate_ms": 0,
               "reason": "verify_chain refused task #9: link_not_done"}),
        json!({"type": "task.gated", "id": t_legacy, "verdict": "rejected", "gate_ms": 0,
               "reason": "graft quarantine rejected: policy mismatch"}),
        json!({"type": "task.gated", "id": t_legacy, "verdict": "stale", "gate_ms": 15_000,
               "reason": "main moved during gate"}),
        json!({"type": "task.gated", "id": t_qual, "revision": 0, "verdict": "rejected",
               "gate_ms": 12_000, "reason": "cargo test failed", "note": "cargo test failed"}),
    ] {
        rec(&mut client, &ev);
    }
    let qr = |id| store.routed_task(id).unwrap().unwrap().quality_rejections;
    assert_eq!((qr(t_infra), qr(t_legacy), qr(t_qual)), (0, 0, 1));

    // task.drifted maps to DriftAndStall with wasted_secs = 0 even with a finished agent job.
    let now_ms: i64 = client
        .query_one("select spawn_now_ms()", &[])
        .unwrap()
        .get(0);
    client
        .execute(
            "insert into spawn_remote_jobs (job_id, kind, state, mission_id, task_id, spec, enqueued_at_ms, leased_at_ms, finished_at_ms) \
             values ('agent-drift-01', 'agent', 'completed', $1, $2, '{}'::jsonb, $3, $4, $5)",
            &[&m, &t_drift, &(now_ms - 900_000), &(now_ms - 800_000), &(now_ms - 1_000)],
        )
        .unwrap();
    rec(
        &mut client,
        &json!({
            "type": "task.drifted", "id": t_drift, "contract": "a".repeat(64),
            "cause": {"type": "main_moved", "from": "0".repeat(40), "to": "1".repeat(40), "event": 1},
            "action": {"type": "rebase", "paths": ["src/lib.rs"]},
        }),
    );
    rec(
        &mut client,
        &json!({
            "type": "task.drifted", "id": t_drift, "contract": "a".repeat(64),
            "cause": {"type": "main_moved", "from": "1".repeat(40), "to": "2".repeat(40), "event": 2},
            "action": {"type": "refresh_facts", "stale": ["b".repeat(64)]},
        }),
    );

    let frictions = store.grading_frictions(0).unwrap();
    let by_task = |tid: i64| -> Vec<(FrictionBucket, u64)> {
        frictions
            .iter()
            .filter(|r| r.task_id == tid)
            .map(|r| (r.incident.bucket, r.incident.wasted_secs))
            .collect()
    };
    assert_eq!(
        by_task(t_infra),
        vec![(FrictionBucket::LeaseOrPatchCap {}, 0)]
    );
    assert_eq!(
        by_task(t_legacy),
        vec![
            (FrictionBucket::LeaseOrPatchCap {}, 0),
            (FrictionBucket::LeaseOrPatchCap {}, 0),
            (FrictionBucket::LeaseOrPatchCap {}, 15),
        ]
    );
    assert!(
        by_task(t_qual).is_empty(),
        "quality rejection is not friction"
    );
    assert_eq!(
        by_task(t_drift),
        vec![(FrictionBucket::DriftAndStall {}, 0)]
    );
    assert_resume_and_facts_projection(&store, &mut client, m, t_infra, t_drift, now_ms);
}

fn assert_resume_and_facts_projection(
    store: &PostgresStore,
    client: &mut Client,
    m: i64,
    t_infra: i64,
    t_drift: i64,
    now_ms: i64,
) {
    // 5. spawn_mission_resume writes explicit non-null `by = 'owner'`.
    client
        .query_one(
            "select spawn_control_record($1)",
            &[&json!({"type": "mission.halted", "id": m, "reason": "test halt"})],
        )
        .unwrap();
    store.mission_resume(m).unwrap();
    let resumed_by: Option<String> = client
        .query_one(
            "select kind -> 'detail' -> 'record' ->> 'by' from spawn_events \
              where session_id = 'session_control' and event_name = 'control.recorded' \
                and kind -> 'detail' -> 'record' ->> 'type' = 'mission.resumed' \
                and (kind -> 'detail' -> 'record' ->> 'id')::bigint = $1 \
              order by id desc limit 1",
            &[&m],
        )
        .unwrap()
        .get(0);
    assert_eq!(resumed_by.as_deref(), Some("owner"));

    // 6. scorecard_facts projects task.gated reason, task.drifted, and mission.resumed.by.
    let facts = store.scorecard_facts(now_ms + 60_000).unwrap();
    let ctrl = facts["control"].as_array().unwrap();
    assert!(
        ctrl.iter()
            .any(|r| r["type"] == "task.drifted" && r["id"] == t_drift)
    );
    assert!(ctrl.iter().any(|r| {
        r["type"] == "task.gated"
            && r["id"] == t_infra
            && r["refusal_kind"] == "landing_infra"
            && r["reason"]
                .as_str()
                .is_some_and(|s| s.starts_with("verify_chain refused"))
    }));
    assert!(
        ctrl.iter()
            .any(|r| r["type"] == "mission.resumed" && r["id"] == m && r["by"] == "owner")
    );
}

#[test]
fn episode_replay_sql_parity_for_non_quality_refusals_and_multi_delivery() {
    let (store, schema) = store("grading_replay_parity");
    let mut client = admin(&schema);
    register(&store, "p", "claude", "m2", "default", 1);
    onboard(&store, "p", "unexamined", "l2");
    let m = store.mission_add("Parity", &json!([]), "human").unwrap();
    let t_remote = reported(&store, m, "remote", "default", TaskDifficulty::L2, "p", 1);
    let t_human = reported(&store, m, "human", "default", TaskDifficulty::L2, "p", 2);
    let t_base = reported(&store, m, "base", "default", TaskDifficulty::L2, "p", 3);
    let t_vc = reported(&store, m, "vc", "default", TaskDifficulty::L2, "p", 4);
    let rec = |c: &mut Client, v: &Value| {
        c.query_one("select spawn_control_record($1)", &[v])
            .unwrap();
    };
    rec(
        &mut client,
        &json!({"type": "task.reviewed", "id": t_remote, "accepted": false, "revision": 0, "by": "remote-report-refused", "note": "handoff refused"}),
    );
    rec(
        &mut client,
        &json!({"type": "task.delivered", "id": t_remote, "command_id": 11}),
    );
    rec(
        &mut client,
        &json!({"type": "task.reviewed", "id": t_human, "accepted": false, "revision": 0, "by": "owner", "note": "fix logic"}),
    );
    rec(
        &mut client,
        &json!({"type": "task.gated", "id": t_base, "revision": 0, "verdict": "rejected", "reason": "base does not build"}),
    );
    rec(
        &mut client,
        &json!({"type": "task.gated", "id": t_vc, "revision": 0, "verdict": "rejected", "note": "verify_chain: untrusted_verifier_digest"}),
    );

    client
        .batch_execute("select spawn_control_refold()")
        .unwrap();
    let (eps, _, ok, drifts) = store.episode_parity_report(Some(m), false).unwrap();
    assert!(ok, "drifts: {drifts:?}");
    let qr = |id| {
        eps.iter()
            .find(|e| e.task_id == id)
            .unwrap()
            .quality_rejections
    };
    assert_eq!(
        (qr(t_remote), qr(t_human), qr(t_base), qr(t_vc)),
        (0, 1, 0, 0)
    );
    let ep_remote = eps.iter().find(|e| e.task_id == t_remote).unwrap();
    assert_eq!(ep_remote.deliveries, 2);
    assert!(ep_remote.first_delivered_at_ms.unwrap() <= ep_remote.delivered_at_ms.unwrap());

    assert_remote_report_refused_quality(&store, &mut client, m);
}

fn assert_remote_report_refused_quality(store: &PostgresStore, client: &mut Client, m: i64) {
    // spawn_task_remote_report_refused must emit explicit quality=true when p_quality is true
    // so #1120's quality-is-null rule only exempts legacy omitted-quality rows.
    let assign = |brief: &str| {
        store
            .task_assign_as(&Assignment {
                difficulty: i32::from(TaskDifficulty::L2.rank()),
                preset: Some("p"),
                ..Assignment::new(m, "ephemeral", "w", brief, "default")
            })
            .unwrap()
    };
    let (t_quality, t_non_quality) = (assign("rq"), assign("rnq"));
    for (tid, jid, cmd, q) in [
        (t_quality, "agent-rq-01", 21, true),
        (t_non_quality, "agent-rnq-01", 22, false),
    ] {
        client
            .execute(
                "insert into spawn_remote_jobs (job_id, kind, state, mission_id, task_id, spec, enqueued_at_ms) \
                 values ($1, 'agent', 'completed', $2, $3, '{}'::jsonb, 1000)",
                &[&jid, &m, &tid],
            )
            .unwrap();
        client
            .query_one(
                "select spawn_control_record($1)",
                &[&json!({"type": "task.delivered", "id": tid, "command_id": cmd, "remote_job": jid})],
            )
            .unwrap();
        store
            .task_remote_report_refused(tid, jid, "refused", 3, q, "draft_only")
            .unwrap();
    }
    let mut stored_q = |tid: i64| -> Option<bool> {
        client
            .query_one(
                "select (kind -> 'detail' -> 'record' -> 'quality')::boolean from spawn_events \
                  where session_id = 'session_control' and event_name = 'control.recorded' \
                    and kind -> 'detail' -> 'record' ->> 'type' = 'task.reviewed' \
                    and (kind -> 'detail' -> 'record' ->> 'id')::bigint = $1 \
                  order by id desc limit 1",
                &[&tid],
            )
            .unwrap()
            .get(0)
    };
    assert_eq!(
        (stored_q(t_quality), stored_q(t_non_quality)),
        (Some(true), Some(false))
    );
    client
        .batch_execute("select spawn_control_refold()")
        .unwrap();
    let (eps2, _, ok2, drifts2) = store.episode_parity_report(Some(m), false).unwrap();
    assert!(ok2, "drifts2: {drifts2:?}");
    let eps_qr = |id| {
        eps2.iter()
            .find(|e| e.task_id == id)
            .unwrap()
            .quality_rejections
    };
    assert_eq!((eps_qr(t_quality), eps_qr(t_non_quality)), (1, 0));
    assert_non_poisoning_refusal_kinds(store, client, m, &assign);
}

fn assert_non_poisoning_refusal_kinds(
    store: &PostgresStore,
    client: &mut Client,
    m: i64,
    assign: &dyn Fn(&str) -> i64,
) {
    for (idx, kind) in [
        "empty_report",
        "unrelated_head",
        "empty_report_unrelated_head",
    ]
    .into_iter()
    .enumerate()
    {
        let tid = assign(kind);
        let jid = format!("agent-rr-{idx:02}");
        client
            .execute(
                "insert into spawn_remote_jobs (job_id, kind, state, mission_id, task_id, spec, enqueued_at_ms) \
                 values ($1, 'agent', 'completed', $2, $3, '{}'::jsonb, 1000)",
                &[&jid, &m, &tid],
            )
            .unwrap();
        client
            .query_one(
                "select spawn_control_record($1)",
                &[&json!({"type": "task.delivered", "id": tid, "command_id": 30 + idx, "remote_job": jid})],
            )
            .unwrap();
        assert_eq!(
            store
                .task_remote_report_refused(tid, &jid, kind, 3, false, kind)
                .unwrap(),
            spawn_postgres::RemoteReportRefusedOutcome::Bounced { revisions: 1 }
        );
        let qr: i32 = client
            .query_one(
                "select quality_rejections from mission_tasks where id = $1",
                &[&tid],
            )
            .unwrap()
            .get(0);
        assert_eq!(qr, 0, "{kind} must not increment quality_rejections");
        let facts = store.task_remote_facts(tid).unwrap().unwrap();
        assert_eq!(
            facts["draft_only"],
            json!(false),
            "{kind} must not be treated as draft_only"
        );
        let err = store
            .task_remote_report_refused(tid, &jid, "bad", 3, false, "bogus_kind")
            .expect_err("unknown refusal_kind must be rejected");
        assert!(err.to_string().contains("22023"), "{err}");
    }
}

#[test]
fn grading_frictions_capture_note_infra_and_omitted_quality_remote_refusal() {
    use spawn_core::grading::FrictionBucket;

    let (store, schema) = store("grading_frictions_parity");
    let mut client = admin(&schema);
    register(&store, "p", "claude", "m2", "default", 1);
    onboard(&store, "p", "unexamined", "l2");
    let m = store
        .mission_add("FrictionParity", &json!([]), "human")
        .unwrap();
    let t_rev = reported(&store, m, "rev", "default", TaskDifficulty::L2, "p", 1);
    let t_gate = reported(&store, m, "gate", "default", TaskDifficulty::L2, "p", 2);
    let t_human = reported(&store, m, "human", "default", TaskDifficulty::L2, "p", 3);
    for ev in [
        json!({"type": "task.reviewed", "id": t_rev, "accepted": false, "revision": 0, "by": "remote-report-refused", "note": "handoff too large"}),
        json!({"type": "task.gated", "id": t_gate, "revision": 0, "verdict": "rejected", "gate_ms": 0, "reason": "gate stopped", "note": "\tverify_chain: untrusted_verifier_digest"}),
        json!({"type": "task.reviewed", "id": t_human, "accepted": false, "revision": 0, "by": "owner", "note": "fix logic"}),
    ] {
        client
            .query_one("select spawn_control_record($1)", &[&ev])
            .unwrap();
    }
    let frictions = store.grading_frictions(0).unwrap();
    let buckets = |tid: i64| -> Vec<FrictionBucket> {
        frictions
            .iter()
            .filter(|f| f.task_id == tid)
            .map(|f| f.incident.bucket)
            .collect()
    };
    assert_eq!(buckets(t_rev), vec![FrictionBucket::HandoffSchemaReject {}]);
    assert_eq!(buckets(t_gate), vec![FrictionBucket::LeaseOrPatchCap {}]);
    assert!(buckets(t_human).is_empty(), "human review is AgentQuality");
    assert!(frictions.iter().all(|f| f.recorded_at_ms > 0));
}

#[path = "grading/eval_funnel.rs"]
mod eval_funnel;

#[test]
fn urgency_changed_validation_preserves_window_and_cooling_and_refolds() {
    let (store, schema) = store("grading_urgency_changed");
    let mut client = admin(&schema);
    register(&store, "slow", "claude", "m-slow", "default", 1);
    onboard(&store, "slow", "unexamined", "l2");

    let initial = store.grading_catalog().unwrap().remove(0);
    assert!(!initial.async_only);
    let cool_until = 9_999_999_999_999_i64;
    store
        .grading_cool("slow", Some(cool_until), "rate-limit")
        .unwrap();

    // Validation rejects malformed types, stale from_async_only, no-ops, extra keys, and non-owners.
    for bad in [
        json!({"type": "preset.urgency_changed", "preset_id": "slow", "from_async_only": "false", "to_async_only": true}),
        json!({"type": "preset.urgency_changed", "preset_id": "slow", "from_async_only": true, "to_async_only": false}),
        json!({"type": "preset.urgency_changed", "preset_id": "slow", "from_async_only": false, "to_async_only": false}),
        json!({"type": "preset.urgency_changed", "preset_id": "slow", "from_async_only": false, "to_async_only": true, "extra": 1}),
        json!({"type": "preset.urgency_changed", "preset_id": "missing", "from_async_only": false, "to_async_only": true}),
    ] {
        assert!(store.grading_record(&bad).is_err(), "{bad}");
    }
    let reader = login_store(&schema, "spawn_reader");
    assert!(
        reader
            .grading_record(&json!({
                "type": "preset.urgency_changed",
                "preset_id": "slow",
                "from_async_only": false,
                "to_async_only": true
            }))
            .is_err()
    );

    // Restrict to async-only: preserves window_start_ms and unexpired cooldown.
    store
        .grading_record(&json!({
            "type": "preset.urgency_changed",
            "preset_id": "slow",
            "from_async_only": false,
            "to_async_only": true
        }))
        .unwrap();
    let restricted = store.grading_catalog().unwrap().remove(0);
    assert!(restricted.async_only);
    assert_eq!(restricted.window_start_ms, initial.window_start_ms);
    assert_eq!(restricted.cooling_until_ms, Some(cool_until));

    // Refold reproduces exact table snapshot.
    let snap_sql =
        "select coalesce(jsonb_agg(to_jsonb(g) order by g.preset_id),'[]') from grading_presets g";
    let snap: Value = client.query_one(snap_sql, &[]).unwrap().get(0);
    client
        .batch_execute("delete from grading_presets; select spawn_grading_refold()")
        .unwrap();
    assert_eq!(
        client.query_one(snap_sql, &[]).unwrap().get::<_, Value>(0),
        snap
    );

    // Relax back to any urgency.
    store
        .grading_record(&json!({
            "type": "preset.urgency_changed",
            "preset_id": "slow",
            "from_async_only": true,
            "to_async_only": false
        }))
        .unwrap();
    assert!(!store.grading_catalog().unwrap().remove(0).async_only);
}
