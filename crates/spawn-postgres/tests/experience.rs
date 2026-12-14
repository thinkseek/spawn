//! Consolidated experience, control-record contract pins, and stage-facts parity matrix
//! (objectives 049/P2): `spawn_decisions`/`spawn_interventions`/`spawn_outcomes`/`spawn_escalations`,
//! `experience_window`, `control_record_stream(true)` + `episode_parity_report`, and
//! `mission_task_stage_facts` exact projection parity against `legacy_mission_rows_prefix.sql`.

use postgres::Client;
use serde_json::{Value, json};
use spawn_core::control::ControlRecord;

mod common;
use common::{admin, as_login, store};

const LEGACY_MISSION_PREFIX: &str = include_str!("fixtures/legacy_mission_rows_prefix.sql");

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
    let current_feat = store.feature_missions().unwrap();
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
    assert_eq!(store.feature_missions().unwrap(), legacy_feat);
}
