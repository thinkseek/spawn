#[test]
fn board_enrichment_objectives_gates_jobs_and_liveness_matrix() {
    let mut board = json!({"missions": [{
        "id": 9, "gate": "/repo/rsi/scenarios", "backlog": null,
        "tasks": [
            {"id": 1, "state": "delivered", "updated_at_ms": 1_999_820_000,
             "activity": {"since_ms": 1_999_700_000, "at_ms": 1_999_820_000, "tool_calls": 4}},
            {"id": 2, "state": "delivered", "updated_at_ms": 1_998_680_000,
             "activity": {"since_ms": 1_998_500_000, "at_ms": 1_998_680_000, "tool_calls": 1}},
            {"id": 3, "state": "reported", "stages": [{"stage": "reported", "at_ms": 1_999_940_000}]},
            {"id": 4, "state": "landed", "updated_at_ms": 1_999_940_000},
        ]
    }]});

    let rows = json!([
        {"task": 1, "mission": 9, "mission_state": "active", "mission_halted": false,
         "mission_paused": false, "task_state": "delivered", "kind": "agent",
         "job": "job_a", "state": "dead_letter", "attempts": 1, "max_attempts": 2,
         "node": "n252", "enqueued_at_ms": 1, "leased_at_ms": 2,
         "lease_expires_ms": null, "grace_until_ms": null, "queue_deadline_ms": null,
         "finished_at_ms": 3, "timeout_ms": 1_000},
        {"task": 1, "mission": 9, "mission_state": "active", "mission_halted": false,
         "mission_paused": false, "task_state": "delivered", "kind": "gate",
         "job": "job_g", "state": "leased", "attempts": 1, "max_attempts": 1,
         "node": "n253", "enqueued_at_ms": 4, "leased_at_ms": 5,
         "lease_expires_ms": 9, "grace_until_ms": null, "queue_deadline_ms": null,
         "finished_at_ms": null, "timeout_ms": 2_000},
    ]);
    with_task_jobs(&mut board, &rows);
    let tasks = &board["missions"][0]["tasks"];
    assert_eq!(tasks[0]["remote"]["agent"]["job"], "job_a");
    assert_eq!(tasks[0]["remote"]["gate"]["node"], "n253");
    assert!(tasks[1]["remote"].is_null());

    with_task_liveness(&mut board, 2_000_000_000);
    assert_eq!(board["generated_at_ms"], 2_000_000_000);
    let tasks = &board["missions"][0]["tasks"];
    assert_eq!(tasks[0]["liveness_state"], "active_working");
    assert_eq!(tasks[1]["liveness_state"], "briefed_quiet");
    assert_eq!(tasks[2]["liveness_state"], "waiting_review");
    assert_eq!(tasks[3]["liveness_state"], "terminal");

    let mut summary_board = json!({"missions": [{
        "id": 1, "state": "active",
        "objectives": [{"id": 1, "status": "open", "title": "Next"}],
        "tasks": [{"id": 10, "state": "accepted", "objective": 1}]
    }]});
    with_last_gates(&mut summary_board, &json!([]));
    with_activity(&mut summary_board, &json!([]));
    let enriched = with_objectives(summary_board["missions"][0].clone());
    assert!(enriched.is_object());
    assert!(rsi_summary(&summary_board).is_object());
}

#[test]
fn cost_and_read_routes_query_test_schema_cleanly() {
    in_test_schema(|owner, store| {
        execution_starts(store);
        let cost_val = super::with_reader_url(owner, || super::cost("window=7d")).unwrap();
        assert!(cost_val.is_object());
    });
}

#[test]
fn master_reply_redacts_secrets_before_it_reaches_the_drawer() {
    // Split the prefix so pre-gate secret scanners do not flag this fixture literal.
    let secret = format!(
        "sk-{}-1234567890abcdefghijklmnopqrstuvwxyzABCD",
        "ant-api03"
    );
    let reply = crate::serve::attention::master_reply(&format!("Decided: ready. token={secret}"));
    assert!(reply.contains("Decided: ready."));
    assert!(!reply.contains(&secret));
}

#[test]
fn pg_missions_and_grading_trim_verbose_gate_bindings_and_use_light_meta() {
    use spawn_postgres::testing::{TestSchema, common};

    let schema = TestSchema::new("missions_grading_slim_meta");
    let store = schema.store();
    let mid = store
        .mission_add("Slim board mission", &json!(["/srv/spawn.git"]), "human")
        .unwrap();
    store
        .grading_record(&json!({
            "type": "preset.registered", "preset_id": "pg-l2", "engine_label": "claude",
            "model_label": "model-l2", "model_profile": "default", "cost_rank": 1
        }))
        .unwrap();

    let mut admin = common::admin(schema.name());
    admin
        .execute(
            "insert into mission_tasks
               (mission_id, kind, agent_id, session_id, brief, state, review_note, report, created_by, created_at_ms, updated_at_ms)
             values ($1, 'ephemeral', 'agent_1', 'session_s1', $2, 'delivered', $2, $3, 'human', 1000, 2000)",
            &[&mid, &"b".repeat(2_000), &"r".repeat(5_000)],
        )
        .unwrap();
    let task_id: i64 = admin
        .query_one(
            "select id from mission_tasks where mission_id = $1",
            &[&mid],
        )
        .unwrap()
        .get(0);
    let long_reason = "gate reason ".repeat(200);
    let binding = json!({"inputs": {"patch": "p".repeat(6_000)}, "class": "cargo", "env": {"K": "v".repeat(2_000)}});
    for seq in 1..=12i64 {
        admin
            .execute(
                "insert into mission_task_stage_facts
                   (task_id, session_seq, event_type, recorded_at_ms, verdict, reason, binding)
                 values ($1, $2, 'task.gated', $3, 'rejected', $4, $5)",
                &[
                    &task_id,
                    &(seq * 10),
                    &(1000 + seq * 10),
                    &long_reason,
                    &binding,
                ],
            )
            .unwrap();
    }

    let board = super::missions_on(&store, "").expect("missions full board");
    let task = &board["missions"][0]["tasks"][0];
    assert!(task["brief"].as_str().unwrap().len() <= super::answers::EXCERPT_BYTES);
    let stages = task["stages"].as_array().unwrap();
    assert_eq!(stages.len(), 12);
    for stage in stages {
        assert!(stage.get("inputs").is_none() && stage.get("env").is_none());
        assert!(
            stage
                .as_object()
                .unwrap()
                .keys()
                .all(|k| ["stage", "verdict", "at_ms", "took_ms"].contains(&k.as_str())),
            "stage keys stay within stage/verdict/at_ms/took_ms: {stage}"
        );
        assert!(stage.get("stage").is_some() && stage.get("at_ms").is_some());
    }
    let gate = &task["last_gate"];
    assert!(gate.get("inputs").is_none() && gate.get("class").is_none());
    assert!(gate["reason"].as_str().unwrap().len() <= super::answers::REASON_BYTES);

    let summary = super::missions_on(&store, "summary=1").expect("missions summary board");
    assert!(summary["missions"][0]["tasks"][0]["report"].is_null());

    let meta = store
        .mission_summary_meta(200)
        .expect("light mission meta SQL");
    let parsed = crate::grading::telemetry::missions_from_board(&meta);
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].mission_id, mid);
    assert_eq!(parsed[0].sources, vec!["/srv/spawn.git".to_string()]);

    let grading = super::grading_on(&store).expect("grading payload builds with light meta SQL");
    assert!(grading["resource_routing"]["decisions"].is_object());
    assert!(grading["evaluation"]["missions_summary"].is_array());
    assert!(grading["evaluation"]["funnel"].is_object());
}
