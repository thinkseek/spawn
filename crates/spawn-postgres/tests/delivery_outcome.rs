//! PostgreSQL integration tests for the read-only delivery outcome report covering
//! accepted/landed/failed/in-flight/unknown outcomes, human intervention signals,
//! system friction wasted time, P50/P95 percentiles, coverage gaps, and `spawn_reader` RBAC.

use postgres::Client;
use serde_json::{Value, json};
use spawn_core::command::{CommandAction, Submission};
use spawn_core::id::{AgentId, IdempotencyKey, Principal, SessionId};
use spawn_core::port::CommandQueue;
use spawn_postgres::{Assignment, PostgresStore};

mod common;
use common::{admin, login_store, store};

const BASE_SHA: &str = "0000000000000000000000000000000000000000";

fn assign_task(
    store: &PostgresStore,
    client: &mut Client,
    mission: i64,
    brief: &str,
    objective: Option<i32>,
) -> i64 {
    let id = store
        .task_assign_as(&Assignment::new(
            mission,
            "ephemeral",
            "w",
            brief,
            "default",
        ))
        .unwrap();
    if let Some(obj) = objective {
        client
            .execute(
                "update mission_tasks set objective = $1 where id = $2",
                &[&obj, &id],
            )
            .unwrap();
    }
    id
}

fn task_session(client: &mut Client, task_id: i64) -> (String, String) {
    let row = client
        .query_one(
            "select agent_id, session_id from mission_tasks where id = $1",
            &[&task_id],
        )
        .unwrap();
    (row.get(0), row.get(1))
}

fn set_task_created(client: &mut Client, task_id: i64, at_ms: i64) {
    client
        .execute(
            "update mission_tasks set created_at_ms = $1 where id = $2",
            &[&at_ms, &task_id],
        )
        .unwrap();
}

fn set_control_event_time(client: &mut Client, task_id: i64, rec_type: &str, at_ms: i64) {
    client
        .execute(
            "update spawn_events set recorded_at_ms = $1
              where session_id = 'session_control' and event_name = 'control.recorded'
                and kind -> 'detail' -> 'record' ->> 'type' = $2
                and coalesce(kind -> 'detail' -> 'record' ->> 'id',
                             kind -> 'detail' -> 'record' ->> 'task') = $3",
            &[&at_ms, &rec_type, &task_id.to_string()],
        )
        .unwrap();
}

fn record_gate(
    store: &PostgresStore,
    task_id: i64,
    verdict: &str,
    revision: i32,
    cand: &str,
    gate_ms: Option<i64>,
) {
    let mut rec = json!({
        "type": "task.gated", "id": task_id, "verdict": verdict,
        "revision": revision, "candidate": cand, "base": BASE_SHA
    });
    if let Some(ms) = gate_ms {
        rec["gate_ms"] = json!(ms);
    }
    store.integrator_record(&rec).unwrap();
}

fn record_land(store: &PostgresStore, task_id: i64, cand: &str, head: &str) {
    store
        .integrator_record(&json!({
            "type": "task.landed", "id": task_id, "candidate": cand,
            "base": BASE_SHA, "head": head
        }))
        .unwrap();
}

fn submit_steer(store: &PostgresStore, client: &mut Client, task_id: i64, key: &str, at_ms: i64) {
    let (agent, sess) = task_session(client, task_id);
    let cmd = store
        .submit(
            &Principal::new("human").unwrap(),
            &Submission {
                idempotency_key: IdempotencyKey::new(key).unwrap(),
                agent_id: AgentId::new(agent).unwrap(),
                session_id: SessionId::new(sess).unwrap(),
                action: CommandAction::Input {
                    text: "steer".to_string(),
                    tags: vec![],
                },
            },
        )
        .unwrap();
    client
        .execute(
            "update spawn_commands set created_at_ms = $1 where id = $2",
            &[&at_ms, &i64::try_from(cmd.0).unwrap()],
        )
        .unwrap();
}

struct MatrixIds {
    m_gate: i64,
    t_landed_auto: i64,
    t_landed_rescued: i64,
    t_review_ok: i64,
    t_reassigned_old: i64,
    t_reassigned_new: i64,
    t_quality_fail: i64,
    t_manual_cancel: i64,
    t_dropped: i64,
    t_reissued_old: i64,
    t_reissued_new: i64,
    t_gated_accepted: i64,
    t_unknown_fail: i64,
    t_missing_ts: i64,
}

fn seed_gated_matrix_tasks(
    store: &PostgresStore,
    client: &mut Client,
    m_gate: i64,
    t0: i64,
) -> (i64, i64, i64, i64) {
    let sha_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let sha_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let sha_c = "cccccccccccccccccccccccccccccccccccccccc";
    let sha_d = "dddddddddddddddddddddddddddddddddddddddd";
    let sha_e = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    let sha_1 = "1111111111111111111111111111111111111111";

    let t_landed_auto = assign_task(store, client, m_gate, "obj 1 auto", Some(1));
    store.task_delivered(t_landed_auto, 101).unwrap();
    assert!(
        store
            .task_reported_with(t_landed_auto, "done", Some(sha_a))
            .unwrap()
    );
    record_gate(store, t_landed_auto, "accepted", 0, sha_a, Some(2000));
    record_land(store, t_landed_auto, sha_a, sha_b);
    set_task_created(client, t_landed_auto, t0 + 1_000);
    set_control_event_time(client, t_landed_auto, "task.landed", t0 + 11_000);

    let t_landed_rescued = assign_task(store, client, m_gate, "obj 2 rescued", Some(2));
    store.task_delivered(t_landed_rescued, 102).unwrap();
    store
        .task_restart(t_landed_rescued, Some("owner reset"))
        .unwrap();
    submit_steer(
        store,
        client,
        t_landed_rescued,
        "owner-steer-t2",
        t0 + 25_000,
    );
    assert!(
        store
            .task_reported_with(t_landed_rescued, "attempt 1", Some(sha_c))
            .unwrap()
    );
    record_gate(store, t_landed_rescued, "conflict", 0, sha_c, Some(12000));
    store.task_delivered(t_landed_rescued, 103).unwrap();
    assert!(
        store
            .task_reported_with(t_landed_rescued, "attempt 2", Some(sha_d))
            .unwrap()
    );
    record_gate(store, t_landed_rescued, "accepted", 1, sha_d, Some(3000));
    record_land(store, t_landed_rescued, sha_d, sha_e);
    set_task_created(client, t_landed_rescued, t0 + 10_000);
    set_control_event_time(client, t_landed_rescued, "task.restarted", t0 + 20_000);
    set_control_event_time(client, t_landed_rescued, "task.landed", t0 + 70_000);

    let t_quality_fail = assign_task(store, client, m_gate, "obj 3 bad patch", Some(3));
    store.task_delivered(t_quality_fail, 107).unwrap();
    assert!(
        store
            .task_reported_with(t_quality_fail, "broken", Some(sha_1))
            .unwrap()
    );
    record_gate(store, t_quality_fail, "rejected", 0, sha_1, Some(4000));
    store.task_cancel(t_quality_fail).unwrap();
    set_task_created(client, t_quality_fail, t0 + 400_000);

    let t_gated_accepted = assign_task(store, client, m_gate, "obj 4 waiting gate", Some(4));
    store.task_delivered(t_gated_accepted, 108).unwrap();
    assert!(store.task_reported(t_gated_accepted, "ready").unwrap());
    client
        .execute(
            "update mission_tasks set state = 'accepted', created_at_ms = $1 where id = $2",
            &[&(t0 + 750_000), &t_gated_accepted],
        )
        .unwrap();

    (
        t_landed_auto,
        t_landed_rescued,
        t_quality_fail,
        t_gated_accepted,
    )
}

fn seed_matrix(store: &PostgresStore, client: &mut Client, t0: i64) -> MatrixIds {
    let m_gate = store
        .mission_add(
            "Gated engineering mission",
            &json!(["/tmp/repo.git"]),
            "owner",
        )
        .unwrap();
    store
        .mission_configure(
            m_gate,
            Some("/tmp/rsi/scenarios"),
            "gate",
            None,
            Some(&json!({"backlog": "/tmp/rsi/backlog", "resident": "ops"})),
            &[],
        )
        .unwrap();
    let m_review = store
        .mission_add(
            "[workspace:general] Research synthesis",
            &json!([]),
            "owner",
        )
        .unwrap();
    let m_dropped = store
        .mission_add("Benchmark scratch mission", &json!([]), "owner")
        .unwrap();

    let (t_landed_auto, t_landed_rescued, t_quality_fail, t_gated_accepted) =
        seed_gated_matrix_tasks(store, client, m_gate, t0);

    let t_review_ok = assign_task(store, client, m_review, "write summary", None);
    store.task_delivered(t_review_ok, 104).unwrap();
    assert!(store.task_reported(t_review_ok, "summary ready").unwrap());
    store
        .task_review(t_review_ok, true, "looks good", None)
        .unwrap();
    set_task_created(client, t_review_ok, t0 + 100_000);
    set_control_event_time(client, t_review_ok, "task.reviewed", t0 + 130_000);

    let t_reassigned_old = assign_task(store, client, m_review, "reassigned work", None);
    store.task_delivered(t_reassigned_old, 105).unwrap();
    let t_reassigned_new = store
        .task_reassign(t_reassigned_old, Some("fresh worker"))
        .unwrap()["task"]
        .as_i64()
        .unwrap();
    store.task_delivered(t_reassigned_new, 106).unwrap();
    assert!(store.task_reported(t_reassigned_new, "done").unwrap());
    store
        .task_review(t_reassigned_new, true, "good", None)
        .unwrap();
    set_task_created(client, t_reassigned_old, t0 + 200_000);
    set_task_created(client, t_reassigned_new, t0 + 210_000);
    set_control_event_time(client, t_reassigned_new, "task.reviewed", t0 + 310_000);

    let t_manual_cancel = assign_task(store, client, m_review, "stop this", None);
    store.task_cancel(t_manual_cancel).unwrap();
    set_task_created(client, t_manual_cancel, t0 + 500_000);

    let t_dropped = assign_task(store, client, m_dropped, "scratch task", None);
    store
        .mission_close(m_dropped, "dropped", "not needed")
        .unwrap();
    set_task_created(client, t_dropped, t0 + 600_000);

    let t_reissued_old = assign_task(store, client, m_review, "stuck delivery", None);
    let t_reissued_new = store
        .task_reissue(t_reissued_old, &json!(["timeout"]))
        .unwrap();
    set_task_created(client, t_reissued_old, t0 + 700_000);
    set_task_created(client, t_reissued_new, t0 + 705_000);

    let t_unknown_fail = assign_task(store, client, m_review, "mystery cancel", None);
    client
        .execute(
            "update mission_tasks set state = 'cancelled', created_at_ms = $1 where id = $2",
            &[&(t0 + 800_000), &t_unknown_fail],
        )
        .unwrap();

    let t_missing_ts = assign_task(store, client, m_review, "mystery accept", None);
    client
        .execute(
            "update mission_tasks set state = 'accepted', created_at_ms = $1 where id = $2",
            &[&(t0 + 850_000), &t_missing_ts],
        )
        .unwrap();

    let t_old = assign_task(store, client, m_review, "before window", None);
    set_task_created(client, t_old, t0 - 1_000);

    MatrixIds {
        m_gate,
        t_landed_auto,
        t_landed_rescued,
        t_review_ok,
        t_reassigned_old,
        t_reassigned_new,
        t_quality_fail,
        t_manual_cancel,
        t_dropped,
        t_reissued_old,
        t_reissued_new,
        t_gated_accepted,
        t_unknown_fail,
        t_missing_ts,
    }
}

fn has_inter(f: &Value) -> bool {
    f["interventions"]
        .as_object()
        .is_some_and(|m| !m.is_empty())
}

fn assert_matrix_tasks(facts: &[Value], ids: &MatrixIds) {
    let by_id = |id: i64| facts.iter().find(|f| f["task_id"] == id).unwrap();

    assert_eq!(
        by_id(ids.t_landed_auto)["outcome"],
        json!({"outcome": "accepted", "delivery_ms": 10_000})
    );
    assert!(!has_inter(by_id(ids.t_landed_auto)));

    let rescued = by_id(ids.t_landed_rescued);
    assert_eq!(
        rescued["outcome"],
        json!({"outcome": "accepted", "delivery_ms": 60_000})
    );
    assert_eq!(rescued["interventions"]["manual_restart"], 1);
    assert_eq!(rescued["interventions"]["steer_command"], 1);
    assert_eq!(rescued["system_wasted_ms"], 12_000);

    assert_eq!(
        by_id(ids.t_review_ok)["outcome"],
        json!({"outcome": "accepted", "delivery_ms": 30_000})
    );
    assert_eq!(by_id(ids.t_review_ok)["task_type"], "review_adhoc");

    assert_eq!(
        by_id(ids.t_reassigned_old)["outcome"],
        json!({"outcome": "failed", "reason": "reassigned"})
    );
    assert_eq!(
        by_id(ids.t_reassigned_old)["interventions"]["manual_reassign"],
        1
    );
    assert_eq!(
        by_id(ids.t_reassigned_new)["outcome"],
        json!({"outcome": "accepted", "delivery_ms": 100_000})
    );
    assert_eq!(
        by_id(ids.t_reassigned_new)["interventions"]["manual_reassign"],
        1
    );

    assert_eq!(
        by_id(ids.t_quality_fail)["outcome"],
        json!({"outcome": "failed", "reason": "quality_rejected"})
    );
    assert_eq!(
        by_id(ids.t_manual_cancel)["outcome"],
        json!({"outcome": "failed", "reason": "manual_cancel"})
    );
    assert_eq!(
        by_id(ids.t_manual_cancel)["interventions"]["manual_cancel"],
        1
    );
    assert_eq!(
        by_id(ids.t_dropped)["outcome"],
        json!({"outcome": "failed", "reason": "mission_dropped"})
    );
    assert!(!has_inter(by_id(ids.t_dropped)));
    assert_eq!(
        by_id(ids.t_reissued_old)["outcome"],
        json!({"outcome": "failed", "reason": "delivery_reissued"})
    );
    assert_eq!(
        by_id(ids.t_reissued_new)["outcome"],
        json!({"outcome": "in_flight"})
    );
    assert_eq!(
        by_id(ids.t_gated_accepted)["outcome"],
        json!({"outcome": "in_flight"})
    );
    assert_eq!(
        by_id(ids.t_unknown_fail)["outcome"],
        json!({"outcome": "failed", "reason": "unknown"})
    );
    assert_eq!(
        by_id(ids.t_missing_ts)["outcome"],
        json!({"outcome": "unknown", "gap": "missing_accepted_timestamp"})
    );
}

#[test]
fn delivery_outcome_covers_outcomes_interventions_frictions_percentiles_and_reader_rbac() {
    let (store, schema) = store("delivery_outcome_matrix");
    let mut client = admin(&schema);
    let t0 = 1_790_000_000_000_i64;
    let since_ms = t0;
    let until_ms = t0 + 7 * 86_400_000;
    let ids = seed_matrix(&store, &mut client, t0);

    let reader = login_store(&schema, "spawn_reader");
    let facts = reader
        .delivery_outcome_tasks(since_ms, until_ms, None)
        .unwrap();
    let report = reader
        .delivery_outcome_report(since_ms, until_ms, None)
        .unwrap();

    assert_eq!(facts.len(), 13);
    assert_eq!(report["coverage"]["window_tasks"], 13);
    assert_eq!(report["overall"]["accepted_tasks"], 4);
    assert_eq!(report["overall"]["failed_tasks"], 6);
    assert_eq!(report["overall"]["closed_tasks"], 10);
    assert_eq!(report["overall"]["in_flight_tasks"], 2);
    assert_eq!(report["overall"]["unknown_tasks"], 2);
    assert_eq!(report["coverage"]["classified_tasks"], 9);
    assert_matrix_tasks(&facts, &ids);

    assert_eq!(report["overall"]["delivery_p50_ms"], 30_000);
    assert_eq!(report["overall"]["delivery_p95_ms"], 100_000);
    assert_eq!(report["overall"]["autonomous_accepted_tasks"], 2);
    assert_eq!(report["overall"]["system_wasted_secs"], 12);
    assert_eq!(
        report["overall"]["system_wasted_by_bucket_secs"]["lease_or_patch_cap"],
        12
    );
    assert_eq!(report["coverage"]["gaps"]["in_flight"], 2);
    assert_eq!(report["coverage"]["gaps"]["unknown_failure_reason"], 1);
    assert_eq!(report["coverage"]["gaps"]["missing_accepted_timestamp"], 1);
    assert_eq!(report["coverage"]["meets_target"], false);

    let gate_only = reader
        .delivery_outcome_report(since_ms, until_ms, Some(ids.m_gate))
        .unwrap();
    assert_eq!(gate_only["coverage"]["window_tasks"], 4);
    assert_eq!(gate_only["overall"]["accepted_tasks"], 2);
    assert_eq!(gate_only["overall"]["failed_tasks"], 1);
    assert_eq!(gate_only["overall"]["in_flight_tasks"], 1);
    assert_eq!(gate_only["by_mission"].as_array().unwrap().len(), 1);
    assert_eq!(gate_only["by_task_type"].as_array().unwrap().len(), 1);
    assert_eq!(gate_only["by_task_type"][0]["task_type"], "gated_objective");
}

#[test]
fn delivery_outcome_distinguishes_human_vs_auto_resume_and_review_infra_friction() {
    let (store, schema) = store("delivery_outcome_resume_friction");
    let mut client = admin(&schema);
    let t0 = 1_795_000_000_000_i64;
    let since_ms = t0;
    let until_ms = t0 + 7 * 86_400_000;

    let m = store
        .mission_add("Review mission with friction", &json!([]), "owner")
        .unwrap();

    let t_infra = assign_task(&store, &mut client, m, "bad handoff", None);
    store.task_delivered(t_infra, 201).unwrap();
    assert!(store.task_reported(t_infra, "draft").unwrap());
    client
        .execute(
            "select spawn_control_record($1)",
            &[&json!({
                "type": "task.reviewed", "id": t_infra, "accepted": false,
                "quality": false, "refusal_kind": "handoff_schema",
                "note": "handoff schema invalid"
            })],
        )
        .unwrap();
    store.task_cancel(t_infra).unwrap();
    set_task_created(&mut client, t_infra, t0 + 1_000);
    set_control_event_time(&mut client, t_infra, "task.reviewed", t0 + 16_000);

    let t_auto_res = assign_task(&store, &mut client, m, "auto recovered", None);
    store.task_delivered(t_auto_res, 202).unwrap();
    assert!(store.task_reported(t_auto_res, "ok").unwrap());
    store.task_review(t_auto_res, true, "ok", None).unwrap();
    set_task_created(&mut client, t_auto_res, t0 + 100_000);
    set_control_event_time(&mut client, t_auto_res, "task.reviewed", t0 + 140_000);
    record_mission_resume(&mut client, m, "auto-recovery", t0 + 120_000);

    let t_human_res = assign_task(&store, &mut client, m, "human resumed", None);
    store.task_delivered(t_human_res, 203).unwrap();
    assert!(store.task_reported(t_human_res, "ok").unwrap());
    store.task_review(t_human_res, true, "ok", None).unwrap();
    set_task_created(&mut client, t_human_res, t0 + 200_000);
    set_control_event_time(&mut client, t_human_res, "task.reviewed", t0 + 250_000);
    record_mission_resume(&mut client, m, "human", t0 + 220_000);

    let reader = login_store(&schema, "spawn_reader");
    let facts = reader
        .delivery_outcome_tasks(since_ms, until_ms, Some(m))
        .unwrap();
    let report = reader
        .delivery_outcome_report(since_ms, until_ms, Some(m))
        .unwrap();

    let by_id = |id: i64| facts.iter().find(|f| f["task_id"] == id).unwrap();
    assert_eq!(
        by_id(t_infra)["outcome"],
        json!({"outcome": "failed", "reason": "infra_friction"})
    );
    assert_eq!(by_id(t_infra)["system_wasted_ms"], 15_000);
    assert!(!has_inter(by_id(t_auto_res)));
    assert_eq!(by_id(t_human_res)["interventions"]["mission_resume"], 1);
    assert_eq!(report["coverage"]["coverage_rate"], 1.0);
    assert_eq!(report["coverage"]["meets_target"], true);
    assert_eq!(report["overall"]["system_wasted_secs"], 15);
    assert_eq!(
        report["overall"]["system_wasted_by_bucket_secs"]["handoff_schema_reject"],
        15
    );
}

fn record_mission_resume(client: &mut Client, mission: i64, by: &str, at_ms: i64) {
    client
        .execute(
            "select spawn_control_record($1)",
            &[&json!({"type": "mission.resumed", "id": mission, "by": by})],
        )
        .unwrap();
    client
        .execute(
            "update spawn_events set recorded_at_ms = $1
              where session_id = 'session_control' and event_name = 'control.recorded'
                and kind -> 'detail' -> 'record' ->> 'type' = 'mission.resumed'
                and kind -> 'detail' -> 'record' ->> 'by' = $2",
            &[&at_ms, &by],
        )
        .unwrap();
}

fn seed_long_conflict_task(store: &PostgresStore, client: &mut Client, m: i64, t0: i64) -> i64 {
    let sha_1 = "1212121212121212121212121212121212121212";
    let sha_2 = "3434343434343434343434343434343434343434";
    let sha_3 = "5656565656565656565656565656565656565656";
    let t_a = assign_task(store, client, m, "long task", None);
    store.task_delivered(t_a, 301).unwrap();
    assert!(
        store
            .task_reported_with(t_a, "attempt 1", Some(sha_1))
            .unwrap()
    );
    record_gate(store, t_a, "conflict", 0, sha_1, None);
    store.task_delivered(t_a, 302).unwrap();
    assert!(
        store
            .task_reported_with(t_a, "attempt 2", Some(sha_2))
            .unwrap()
    );
    record_gate(store, t_a, "accepted", 1, sha_2, Some(1000));
    record_land(store, t_a, sha_2, sha_3);

    let twenty_hours = 20 * 3_600_000_i64;
    client
        .execute(
            "update mission_tasks set created_at_ms = $1, delivered_at_ms = $2, updated_at_ms = $3 where id = $4",
            &[&(t0 + 1_000), &(t0 + 5_000), &(t0 + twenty_hours + 60_000), &t_a],
        )
        .unwrap();
    client
        .execute(
            "update spawn_events set recorded_at_ms = $1
              where id = (select min(id) from spawn_events
                           where session_id='session_control' and event_name='control.recorded'
                             and kind->'detail'->'record'->>'type'='task.reported'
                             and kind->'detail'->'record'->>'id'=$2)",
            &[&(t0 + twenty_hours), &t_a.to_string()],
        )
        .unwrap();
    client
        .execute(
            "update spawn_events set recorded_at_ms = $1
              where session_id='session_control' and event_name='control.recorded'
                and kind->'detail'->'record'->>'type'='task.gated'
                and kind->'detail'->'record'->>'verdict'='conflict'
                and kind->'detail'->'record'->>'id'=$2",
            &[&(t0 + twenty_hours + 25_000), &t_a.to_string()],
        )
        .unwrap();
    set_control_event_time(client, t_a, "task.landed", t0 + twenty_hours + 60_000);
    t_a
}

#[test]
fn delivery_outcome_bounds_friction_fallback_to_attempt_and_attributes_resident_steer_uniquely() {
    let (store, schema) = store("delivery_outcome_audit_fixes");
    let mut client = admin(&schema);
    let t0 = 1_796_000_000_000_i64;
    let since_ms = t0;
    let until_ms = t0 + 7 * 86_400_000;

    let m = store
        .mission_add("Gated resident mission", &json!(["/tmp/repo.git"]), "owner")
        .unwrap();
    store
        .mission_configure(m, Some("/tmp/rsi/scenarios"), "gate", None, None, &[])
        .unwrap();

    let t_a = seed_long_conflict_task(&store, &mut client, m, t0);
    let (agent_a, sess_a) = task_session(&mut client, t_a);

    let t_b = assign_task(&store, &mut client, m, "queued sibling", None);
    client
        .execute(
            "update mission_tasks set session_id = $1, agent_id = $2, created_at_ms = $3, delivered_at_ms = null where id = $4",
            &[&sess_a, &agent_a, &(t0 + 10_000), &t_b],
        )
        .unwrap();
    submit_steer(
        &store,
        &mut client,
        t_a,
        "owner-steer-running-a",
        t0 + 20_000,
    );

    let reader = login_store(&schema, "spawn_reader");
    let facts = reader
        .delivery_outcome_tasks(since_ms, until_ms, Some(m))
        .unwrap();
    let by_id = |id: i64| facts.iter().find(|f| f["task_id"] == id).unwrap();

    // `task.gated(conflict)` with no gate_ms, no stage log, and no `kind = 'gate'` job
    // records 0ms instead of charging 20h task age or idle queue wait since `task.reported`.
    assert_eq!(by_id(t_a)["system_wasted_ms"], 0);
    assert_eq!(by_id(t_a)["interventions"]["steer_command"], 1);
    assert!(!has_inter(by_id(t_b)));

    // Meanwhile, a `task.reviewed(quality = false)` without a remote agent job still bounds
    // its event-delta fallback to the latest attempt (`task.reported`), not the 20h task age.
    let twenty_hours = 20 * 3_600_000_i64;
    let t_rev = assign_task(&store, &mut client, m, "long reviewed task", None);
    set_task_created(&mut client, t_rev, t0 + 1_000);
    record_control_at(
        &mut client,
        &json!({"type": "task.reported", "id": t_rev, "report": "draft"}),
        t0 + twenty_hours,
    );
    record_control_at(
        &mut client,
        &json!({
            "type": "task.reviewed", "id": t_rev, "accepted": false,
            "quality": false, "refusal_kind": "handoff_schema", "note": "invalid"
        }),
        t0 + twenty_hours + 25_000,
    );
    let rev_facts = reader
        .delivery_outcome_tasks(since_ms, until_ms, Some(m))
        .unwrap();
    let rev = rev_facts.iter().find(|f| f["task_id"] == t_rev).unwrap();
    assert_eq!(rev["system_wasted_ms"], 25_000);
}

fn insert_remote_job(
    client: &mut Client,
    job_id: &str,
    kind: &str,
    mission_id: i64,
    task_id: i64,
    leased_at_ms: i64,
    finished_at_ms: i64,
) {
    client
        .execute(
            "insert into spawn_remote_jobs (job_id, kind, state, mission_id, task_id, spec, enqueued_at_ms, leased_at_ms, finished_at_ms) \
             values ($1, $2, 'completed', $3, $4, '{}'::jsonb, $5, $6, $7)",
            &[
                &job_id,
                &kind,
                &mission_id,
                &task_id,
                &(leased_at_ms - 1_000),
                &leased_at_ms,
                &finished_at_ms,
            ],
        )
        .unwrap();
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

fn seed_task_1796_shape(store: &PostgresStore, client: &mut Client, m: i64, t0: i64) -> i64 {
    let task = assign_task(store, client, m, "task 1796 shape", Some(1));
    set_task_created(client, task, t0 + 1_000);
    record_control_at(
        client,
        &json!({"type": "task.delivered", "id": task, "remote_job": "agent-1796-01"}),
        t0 + 2_000,
    );
    insert_remote_job(
        client,
        "agent-1796-01",
        "agent",
        m,
        task,
        t0 + 5_000,
        t0 + 5_000 + 2_700_000,
    );
    record_control_at(
        client,
        &json!({"type": "task.reported", "id": task, "report": "ready", "commit": BASE_SHA}),
        t0 + 2_710_000,
    );
    for i in 0..10_i64 {
        record_control_at(
            client,
            &json!({
                "type": "task.gated", "id": task, "verdict": "aborted",
                "reason": "not queued for a node: controller pack carries no gate binary"
            }),
            t0 + 2_740_000 + i * 30_000,
        );
    }
    insert_remote_job(
        client,
        "gate-1796-01",
        "gate",
        m,
        task,
        t0 + 3_012_000,
        t0 + 3_612_000,
    );
    record_control_at(
        client,
        &json!({
            "type": "task.gated", "id": task, "verdict": "host_fault",
            "reason": "remote gate node died"
        }),
        t0 + 3_613_000,
    );
    record_control_at(
        client,
        &json!({
            "type": "task.gated", "id": task, "verdict": "aborted",
            "reason": "not queued for a node: trailing abort"
        }),
        t0 + 3_643_000,
    );
    record_control_at(
        client,
        &json!({
            "type": "task.gated", "id": task, "verdict": "aborted",
            "gate_ms": 0, "log": "  | stage gate full 42000ms total\n",
            "reason": "explicit zero gate_ms must win over stage log"
        }),
        t0 + 3_650_000,
    );
    task
}

fn seed_double_review_task(store: &PostgresStore, client: &mut Client, m: i64, t0: i64) -> i64 {
    let rev_task = assign_task(store, client, m, "double review refusal", Some(2));
    set_task_created(client, rev_task, t0 + 4_000_000);
    record_control_at(
        client,
        &json!({"type": "task.delivered", "id": rev_task, "remote_job": "agent-rev-01"}),
        t0 + 4_001_000,
    );
    insert_remote_job(
        client,
        "agent-rev-01",
        "agent",
        m,
        rev_task,
        t0 + 4_002_000,
        t0 + 4_122_000,
    );
    for (offset, note) in [(4_125_000, "first refusal"), (4_130_000, "second refusal")] {
        record_control_at(
            client,
            &json!({
                "type": "task.reviewed", "id": rev_task, "accepted": false,
                "quality": false, "refusal_kind": "handoff_schema", "note": note
            }),
            t0 + offset,
        );
    }
    rev_task
}

#[test]
fn delivery_outcome_does_not_multiply_agent_runtime_on_local_gate_aborts_and_matches_grading() {
    let (store, schema) = store("delivery_outcome_no_agent_mult");
    let mut client = admin(&schema);
    let t0 = 1_797_000_000_000_i64;
    let since_ms = t0;
    let until_ms = t0 + 7 * 86_400_000;

    let m = store
        .mission_add("Gated fleet mission", &json!(["/tmp/repo.git"]), "owner")
        .unwrap();
    store
        .mission_configure(m, Some("/tmp/rsi/scenarios"), "gate", None, None, &[])
        .unwrap();

    let task = seed_task_1796_shape(&store, &mut client, m, t0);
    let rev_task = seed_double_review_task(&store, &mut client, m, t0);

    let reader = login_store(&schema, "spawn_reader");
    let facts = reader
        .delivery_outcome_tasks(since_ms, until_ms, Some(m))
        .unwrap();
    let report = reader
        .delivery_outcome_report(since_ms, until_ms, Some(m))
        .unwrap();
    let frictions = reader.grading_frictions(since_ms).unwrap();

    let by_id = |id: i64| facts.iter().find(|f| f["task_id"] == id).unwrap();
    let grading_sum = |id: i64| -> u64 {
        frictions
            .iter()
            .filter(|r| r.task_id == id)
            .map(|r| r.incident.wasted_secs)
            .sum()
    };
    assert_eq!(by_id(task)["system_wasted_ms"], 600_000);
    assert_eq!(grading_sum(task), 600);
    assert_eq!(by_id(rev_task)["system_wasted_ms"], 125_000);
    assert_eq!(grading_sum(rev_task), 125);
    assert_eq!(report["overall"]["system_wasted_secs"], 725);
    assert_eq!(
        report["overall"]["system_wasted_by_bucket_secs"]["controller_host_fault"],
        600
    );
    assert_eq!(
        report["overall"]["system_wasted_by_bucket_secs"]["handoff_schema_reject"],
        125
    );
}
