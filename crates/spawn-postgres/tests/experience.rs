//! Consolidated experience, control-record contract pins, and stage-facts parity matrix
//! (objectives 049/P2): `spawn_decisions`/`spawn_interventions`/`spawn_outcomes`/`spawn_escalations`,
//! `experience_window`, `control_record_stream(true)` + `episode_parity_report`, and
//! `mission_task_stage_facts` exact projection parity against `legacy_mission_rows_prefix.sql`.

use postgres::Client;
use serde_json::{Value, json};
use spawn_core::control::ControlRecord;

mod common;
use common::{admin, as_login, coord, login_store, store};
use spawn_core::coord::Canonical;
use spawn_core::event::{EventKind, ModelProfile, NewEvent, Source};
use spawn_core::id::{AgentId, CommandId, ExecutionId, SessionId, WorkspaceId};
use spawn_core::port::EventLog;

const LEGACY_MISSION_PREFIX: &str = include_str!("fixtures/legacy_mission_rows_prefix.sql");

fn strip_feature_task_extras(mut missions: Value) -> Value {
    if let Some(arr) = missions.as_array_mut() {
        for m in arr {
            if let Some(tasks) = m.get_mut("tasks").and_then(Value::as_array_mut) {
                for t in tasks {
                    if let Some(obj) = t.as_object_mut() {
                        obj.remove("contract_goal");
                        obj.remove("landed_commit");
                        obj.remove("gate_gap");
                    }
                }
            }
        }
    }
    missions
}

fn ctrl(client: &mut Client, rec: &Value) -> i64 {
    client
        .query_one("select spawn_control_record($1)", &[rec])
        .unwrap()
        .get(0)
}

#[test]
fn experience_views_window_interventions_and_reader_rbac() {
    let (store, schema) = store("experience_matrix");
    let mut db = admin(&schema);

    let m = store
        .mission_add("Exp", &json!(["/tmp/exp.git"]), "human")
        .unwrap();
    store
        .mission_configure(m, Some("/s"), "gate", None, None, &[])
        .unwrap();
    let t = store
        .task_assign(m, "ephemeral", "w1", "work", "default")
        .unwrap();
    store.task_delivered(t, 1).unwrap();
    assert!(store.task_reported(t, "done").unwrap());
    store.integrator_record(&json!({"type": "task.gated", "id": t, "revision": 0, "verdict": "accepted", "base": "a".repeat(40), "candidate": "b".repeat(40)})).unwrap();
    store
        .integrator_record(
            &json!({"type": "task.landed", "id": t, "from": "a".repeat(40), "to": "b".repeat(40)}),
        )
        .unwrap();
    db.execute("insert into spawn_commands (principal,idempotency_key,agent_id,session_id,action,state,succeeded,created_at_ms,finished_at_ms) values ('human','exp-k1','agent_r','session_r','{\"type\":\"input\",\"text\":\"go\"}','finished',true,spawn_now_ms()-5000,spawn_now_ms()-4000)", &[]).unwrap();

    let now: i64 = db.query_one("select spawn_now_ms()", &[]).unwrap().get(0);
    let win = store.experience_window(now - 60_000, now + 60_000).unwrap();
    assert!(win["outcomes"].is_object() && win["ladder"].is_object());
    assert_eq!(
        store
            .interventions_window(now - 60_000, now + 60_000)
            .unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(store.fleet_health().unwrap()["ladder_24h"].is_object());

    // Reader selects all four experience views cleanly.
    let mut rdr = as_login(&schema, "spawn_reader");
    for view in [
        "spawn_decisions",
        "spawn_interventions",
        "spawn_outcomes",
        "spawn_escalations",
    ] {
        assert!(
            rdr.query_one(&format!("select count(*) from {view}"), &[])
                .unwrap()
                .get::<_, i64>(0)
                >= 0
        );
    }
}

#[test]
fn spawn_interventions_excludes_auto_recovery_resumes_and_indexes_human_intents() {
    let (store, schema) = store("interventions_resumed_by");
    let mut db = admin(&schema);

    let m = store
        .mission_add("AutoResume", &json!(["/tmp/ar.git"]), "human")
        .unwrap();
    ctrl(
        &mut db,
        &json!({"type": "mission.resumed", "id": m, "by": "auto-recovery"}),
    );
    ctrl(&mut db, &json!({"type": "mission.resumed", "id": m}));
    ctrl(
        &mut db,
        &json!({"type": "mission.resumed", "id": m, "by": "human"}),
    );
    ctrl(
        &mut db,
        &json!({"type": "mission.resumed", "id": m, "by": "owner"}),
    );
    ctrl(
        &mut db,
        &json!({"type": "mission.paused", "id": m, "reason": "hold"}),
    );
    ctrl(&mut db, &json!({"type": "mission.unpaused", "id": m}));

    let resumes: i64 = db
        .query_one(
            "select count(*) from spawn_interventions where mission_id = $1 and kind = 'resume'",
            &[&m],
        )
        .unwrap()
        .get(0);
    let pauses: i64 = db
        .query_one(
            "select count(*) from spawn_interventions where mission_id = $1 and kind = 'pause'",
            &[&m],
        )
        .unwrap()
        .get(0);
    assert_eq!(
        resumes, 3,
        "only human/owner mission.resumed and mission.unpaused count as resumes (auto-recovery and null by excluded)"
    );
    assert_eq!(pauses, 1);

    let idx_def: String = db
        .query_one(
            "select indexdef from pg_indexes where schemaname = current_schema() and indexname = 'spawn_commands_human_intent'",
            &[],
        )
        .unwrap()
        .get(0);
    assert!(
        idx_def.contains("human") && idx_def.contains("spawn"),
        "expected partial predicate on spawn_commands_human_intent: {idx_def}"
    );
    db.execute(
        "insert into spawn_commands (principal, idempotency_key, agent_id, session_id, action, state, succeeded, created_at_ms, finished_at_ms) \
         select 'spawn-dispatch', 'bulk-' || n, 'agent_w', 'session_w', '{\"type\":\"input\",\"text\":\"x\"}'::jsonb, 'finished', true, n, n + 1 \
           from generate_series(1, 2000) n",
        &[],
    )
    .unwrap();
    db.execute(
        "insert into spawn_commands (principal, idempotency_key, agent_id, session_id, action, state, succeeded, created_at_ms, finished_at_ms) \
         values ('human', 'h-1', 'agent_w', 'session_w', '{\"type\":\"input\",\"text\":\"hi\"}'::jsonb, 'finished', true, 2001, 2002)",
        &[],
    )
    .unwrap();
    db.batch_execute("analyze spawn_commands").unwrap();
    let plan: Value = db
        .query_one(
            "explain (format json) select * from spawn_human_intents",
            &[],
        )
        .unwrap()
        .get(0);
    let plan_text = plan.to_string();
    assert!(
        plan_text.contains("spawn_commands_human_intent"),
        "expected spawn_human_intents to use spawn_commands_human_intent index, got: {plan_text}"
    );
}

#[test]
fn control_record_stream_and_episode_parity_report_cover_full_lifecycle() {
    let (store, _schema) = store("control_records_parity");
    store
        .resident_propose_in("core", "charter", Some("pool_a"))
        .unwrap();
    store.resident_approve("core").unwrap();
    let m = store
        .mission_add("CR", &json!(["/tmp/cr.git"]), "human")
        .unwrap();
    store
        .mission_configure(
            m,
            Some("/s"),
            "gate",
            None,
            Some(&json!({"backlog": "/b", "resident": "core"})),
            &[],
        )
        .unwrap();

    let t1 = store
        .task_assign(m, "ephemeral", "w1", "task 1", "default")
        .unwrap();
    store.task_delivered(t1, 1).unwrap();
    assert!(
        store
            .task_reported_with(t1, "done", Some(&"1".repeat(40)))
            .unwrap()
    );
    store.integrator_record(&json!({"type": "task.gated", "id": t1, "revision": 0, "verdict": "accepted", "base": "0".repeat(40), "candidate": "1".repeat(40)})).unwrap();
    store
        .integrator_record(
            &json!({"type": "task.landed", "id": t1, "from": "0".repeat(40), "to": "1".repeat(40)}),
        )
        .unwrap();

    let t2 = store
        .task_assign(m, "ephemeral", "w2", "task 2", "default")
        .unwrap();
    store.task_delivered(t2, 2).unwrap();
    store.task_restart(t2, Some("retry")).unwrap();
    store.task_cancel(t2).unwrap();
    store.mission_pause(m, Some("p")).unwrap();
    store.mission_resume(m).unwrap();
    store.mission_close(m, "done", "shipped").unwrap();

    // Every emitted record decodes strictly through ControlRecord & episode_parity_report has 0 diffs.
    let (records, summary) = store.control_record_stream(true).unwrap();
    assert!(records.len() >= 10 && summary["warnings"] == json!(0));
    assert!(
        records
            .iter()
            .any(|(_, _, r)| matches!(r, ControlRecord::MissionAdded(_)))
    );
    let (episodes, _sum, parity_ok, diffs) = store.episode_parity_report(Some(m), true).unwrap();
    assert!(
        parity_ok && diffs.is_empty() && episodes.len() == 2,
        "diffs={diffs:?}"
    );
}

#[test]
fn stage_facts_fold_matches_legacy_mission_rows_and_survives_refold() {
    let (store, schema) = store("stage_facts_parity");
    let mut db = admin(&schema);
    let m = store
        .mission_add("SF", &json!(["/data01/perf-sf"]), "human")
        .unwrap();
    ctrl(
        &mut db,
        &json!({"type": "mission.configured", "id": m, "accept": "review", "objectives": {"backlog": "check.sh"}}),
    );
    let ta = store
        .task_assign(m, "ephemeral", "wa", "brief A", "default")
        .unwrap();
    let tb = store
        .task_assign(m, "ephemeral", "wb", "brief B", "default")
        .unwrap();

    ctrl(
        &mut db,
        &json!({"type": "task.delivered", "id": ta, "command_id": 4242}),
    );
    ctrl(
        &mut db,
        &json!({"type": "task.reported", "id": ta, "report": "done"}),
    );
    ctrl(
        &mut db,
        &json!({"type": "task.gated", "id": ta, "revision": 0, "verdict": "rejected", "base": "a".repeat(40), "candidate": "b".repeat(40), "note": "fix", "log": "g".repeat(500)}),
    );
    ctrl(
        &mut db,
        &json!({"type": "task.reviewed", "id": tb, "accept": false, "note": "revise"}),
    );

    let legacy_sql = format!(
        "{LEGACY_MISSION_PREFIX} (m.objectives is not null or jsonb_array_length(m.sources) > 0) and m.state in ('open','active')) x"
    );
    let legacy_feat: Value = db.query_one(&legacy_sql, &[]).unwrap().get(0);
    let current_feat = strip_feature_task_extras(store.feature_missions().unwrap());
    assert_eq!(
        current_feat, legacy_feat,
        "feature_missions matches legacy SQL exactly"
    );

    let stages_before = store.task_stages(ta).unwrap();
    let gates_before = store.last_gates().unwrap();
    assert!(!stages_before.as_array().unwrap().is_empty());
    db.batch_execute("select spawn_control_refold()").unwrap();
    assert_eq!(store.task_stages(ta).unwrap(), stages_before);
    assert_eq!(store.last_gates().unwrap(), gates_before);
    assert_eq!(
        strip_feature_task_extras(store.feature_missions().unwrap()),
        legacy_feat
    );
}

fn seed_chain_parity_mission(store: &spawn_postgres::PostgresStore, db: &mut Client) -> (i64, i64) {
    let src = "/data01/perf-chain";
    store
        .resident_propose_in("core", "charter", Some("pool_a"))
        .unwrap();
    store.resident_approve("core").unwrap();
    let m = store.mission_add("Chain", &json!([src]), "human").unwrap();
    store
        .mission_configure(
            m,
            Some("/gate"),
            "gate",
            None,
            Some(&json!({"backlog": "/backlog", "resident": "core"})),
            &[],
        )
        .unwrap();

    let t1 = store
        .task_assign(m, "ephemeral", "w1", "work 1", "default")
        .unwrap();
    let c1 = coord::contract(t1, m, src, 1, &[]);
    store.task_contract(&c1).unwrap();
    store.task_delivered(t1, 101).unwrap();
    let pkt1 = coord::sealed(t1, &c1);
    let hd1 = pkt1.digest().unwrap().to_string();
    assert!(store.task_reported_handoff(&pkt1).unwrap());
    let sig = "S".repeat(86);
    ctrl(
        db,
        &json!({
            "type": "task.gated", "id": t1, "revision": 0, "verdict": "accepted",
            "base": "a".repeat(40), "candidate": "b".repeat(40),
            "handoff_digest": hd1, "verifier": "orb-gate", "verifier_digest": "sha256:vd1",
            "attestation_signature": sig, "log": "L".repeat(20_000)
        }),
    );
    ctrl(
        db,
        &json!({
            "type": "task.reviewed", "id": t1, "accepted": true, "note": "ok",
            "by": "rev-1", "handoff_digest": hd1, "attestation_signature": sig
        }),
    );
    ctrl(
        db,
        &json!({"type": "task.landed", "id": t1, "from": "a".repeat(40), "to": "b".repeat(40)}),
    );

    let t2 = store
        .task_assign(m, "ephemeral", "w2", "work 2", "default")
        .unwrap();
    let c2 = coord::contract(t2, m, src, 1, &[]);
    store.task_contract(&c2).unwrap();
    store.task_delivered(t2, 102).unwrap();
    let c2_dig = c2.digest().unwrap().to_string();
    let hd2 = format!("sha256:{}", "2".repeat(64));
    ctrl(
        db,
        &json!({
            "type": "task.reported", "id": t2, "report": "done 2",
            "handoff_digest": hd2,
            "handoff": {"contract": c2_dig, "commit": "c".repeat(40)}
        }),
    );
    ctrl(
        db,
        &json!({
            "type": "task.gated", "id": t2, "revision": 0, "verdict": "accepted",
            "base": "a".repeat(40), "candidate": "c".repeat(40),
            "handoff_digest": hd2, "verifier": "orb-gate", "attestation_signature": ""
        }),
    );
    ctrl(
        db,
        &json!({
            "type": "task.reviewed", "id": t2, "accepted": true, "note": "ok",
            "by": "rev-2", "handoff_digest": hd2, "attestation_signature": ""
        }),
    );
    (t1, t2)
}

#[test]
fn stage_facts_chain_projection_matches_legacy_oracle_across_upgrade_and_refold() {
    let (store, schema) = store("stage_facts_chain_parity");
    let mut db = admin(&schema);
    let (t1, t2) = seed_chain_parity_mission(&store, &mut db);

    let legacy_sql = format!(
        "{LEGACY_MISSION_PREFIX} (m.objectives is not null or jsonb_array_length(m.sources) > 0) and m.state in ('open','active')) x"
    );
    let legacy: Value = db.query_one(&legacy_sql, &[]).unwrap().get(0);
    assert_eq!(
        strip_feature_task_extras(store.feature_missions().unwrap()),
        legacy
    );
    assert_eq!(store.objective_missions().unwrap(), legacy);

    let tasks = legacy[0]["tasks"].as_array().unwrap();
    let by_id = |id: i64| tasks.iter().find(|t| t["id"] == id).unwrap();
    assert_eq!(by_id(t1)["chain"]["gate_signed"], json!(true));
    assert_eq!(by_id(t1)["chain"]["review_signed"], json!(true));
    assert_eq!(by_id(t1)["chain"]["verifier_digest"], json!("sha256:vd1"));
    assert_eq!(by_id(t1)["chain"]["review_by"], json!("rev-1"));
    assert!(by_id(t1)["landed_seq"].as_i64().is_some());
    assert_eq!(by_id(t2)["chain"]["touched"], json!([]));
    assert_eq!(by_id(t2)["chain"]["gate_signed"], json!(false));
    assert_eq!(by_id(t2)["chain"]["review_signed"], json!(false));

    // Simulate live DB upgrade from pre-`chain` table shape, then re-migrate idempotently & refold.
    db.batch_execute("alter table mission_task_stage_facts drop column chain;")
        .unwrap();
    store.migrate().unwrap();
    store.migrate().unwrap();
    let col = db
        .query_one(
            "select is_nullable, column_default from information_schema.columns \
             where table_schema = current_schema() and table_name = 'mission_task_stage_facts' \
               and column_name = 'chain'",
            &[],
        )
        .unwrap();
    assert_eq!(col.get::<_, String>(0), "NO");
    assert_eq!(
        col.get::<_, Option<String>>(1).as_deref(),
        Some("'{}'::jsonb")
    );
    assert_eq!(
        strip_feature_task_extras(store.feature_missions().unwrap()),
        legacy
    );

    db.batch_execute("select spawn_control_refold()").unwrap();
    assert_eq!(
        strip_feature_task_extras(store.feature_missions().unwrap()),
        legacy
    );
}

#[test]
fn stall_facts_verdicts_reads_stage_facts_and_skips_stale() {
    let (store, schema) = store("stall_verdicts_parity");
    let mut db = admin(&schema);

    let m1 = store
        .mission_add("M1", &json!(["/data01/m1"]), "human")
        .unwrap();
    store
        .mission_configure(m1, Some("/gate"), "gate", None, None, &[])
        .unwrap();
    let t1 = store
        .task_assign(m1, "ephemeral", "w1", "work", "default")
        .unwrap();
    store.task_delivered(t1, 1).unwrap();
    assert!(store.task_reported(t1, "done").unwrap());
    let ev_rej = ctrl(
        &mut db,
        &json!({"type": "task.gated", "id": t1, "revision": 0, "verdict": "rejected", "base": "a".repeat(40), "candidate": "b".repeat(40)}),
    );
    // Re-deliver and re-report so task is open in 'reported', then add a newer stale verdict that must be skipped.
    store.task_delivered(t1, 11).unwrap();
    assert!(store.task_reported(t1, "done 2").unwrap());
    ctrl(
        &mut db,
        &json!({"type": "task.gated", "id": t1, "revision": 1, "verdict": "stale", "reason": "main moved"}),
    );

    let m2 = store
        .mission_add("M2", &json!(["/data01/m2"]), "human")
        .unwrap();
    store
        .mission_configure(m2, Some("/gate"), "review", None, None, &[])
        .unwrap();
    let t2 = store
        .task_assign(m2, "ephemeral", "w2", "work 2", "default")
        .unwrap();
    store.task_delivered(t2, 2).unwrap();
    assert!(store.task_reported(t2, "done").unwrap());
    store.task_review(t2, true, "ok", None).unwrap();
    let ev_hf = ctrl(
        &mut db,
        &json!({"type": "task.gated", "id": t2, "revision": 0, "verdict": "host_fault", "evidence": "cannot_judge"}),
    );

    let verdicts = store.stall_facts().unwrap()["verdicts"].clone();
    let rows = verdicts.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        (
            &rows[0]["mission_id"],
            &rows[0]["id"],
            &rows[0]["verdict"],
            &rows[0]["task"]
        ),
        (
            &json!(m1),
            &json!(ev_rej),
            &json!("rejected"),
            &json!(t1.to_string())
        )
    );
    assert_eq!(
        (
            &rows[1]["mission_id"],
            &rows[1]["id"],
            &rows[1]["verdict"],
            &rows[1]["task"]
        ),
        (
            &json!(m2),
            &json!(ev_hf),
            &json!("host_fault"),
            &json!(t2.to_string())
        )
    );
    assert!(
        rows.iter()
            .all(|r| r["at_ms"].is_i64() && r["age_ms"].is_i64())
    );
}

#[test]
fn fleet_json_projects_latest_prompt_once_per_session() {
    let (store, schema) = store("fleet_latest_task");
    let mut db = admin(&schema);

    for (agent, sess, exec) in [
        ("agent_worker_a", "session_worker_a", "exec_a"),
        ("agent_worker_b", "session_worker_b", "exec_b"),
    ] {
        store
            .append(NewEvent {
                agent_id: AgentId::new(agent).unwrap(),
                session_id: SessionId::new(sess).unwrap(),
                execution_id: Some(ExecutionId::new(exec).unwrap()),
                source: Source::Bridge,
                source_event_id: Some(format!("start-{exec}")),
                kind: EventKind::ExecutionStarted {
                    engine: "claude".into(),
                    workspace: WorkspaceId::new("local:/tmp/z").unwrap(),
                    command_id: CommandId(1),
                    fork: None,
                    model: ModelProfile::Default,
                    transcript_from: None,
                    launch: None,
                },
            })
            .unwrap();
    }
    let long_prompt = "P".repeat(350);
    db.execute(
        "insert into spawn_commands (principal, idempotency_key, agent_id, session_id, action, state, created_at_ms) values \
         ('human', 'k1', 'agent_worker_a', 'session_worker_a', '{\"type\":\"start\",\"prompt\":\"older prompt\"}'::jsonb, 'finished', 100), \
         ('human', 'k2', 'agent_worker_a', 'session_worker_a', jsonb_build_object('type', 'start', 'prompt', $1::text), 'finished', 200), \
         ('human', 'k3', 'agent_worker_a', 'session_worker_a', '{\"type\":\"stop\"}'::jsonb, 'finished', 300), \
         ('human', 'k4', 'agent_worker_b', 'session_worker_b', '{\"type\":\"stop\"}'::jsonb, 'finished', 400)",
        &[&long_prompt],
    )
    .unwrap();
    let expected_task = "P".repeat(300);
    for fleet in [
        store.fleet_json().unwrap(),
        login_store(&schema, "spawn_supervisor")
            .fleet_json()
            .unwrap(),
    ] {
        let items = fleet.as_array().unwrap();
        let a = items
            .iter()
            .find(|r| r["session_id"] == "session_worker_a")
            .unwrap();
        let b = items
            .iter()
            .find(|r| r["session_id"] == "session_worker_b")
            .unwrap();
        assert_eq!(a["task"], json!(expected_task));
        assert_eq!(b["task"], Value::Null);
    }
}
