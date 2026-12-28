//! PostgreSQL integration tests for the 6-axis delivery outcome report:
//! wall clock, compute/queue, cost, events, actors, and activity-window views,
//! plus the two conservation laws and `spawn_reader` RBAC.

use postgres::Client;
use serde_json::{Value, json};
use spawn_core::command::{CommandAction, Submission};
use spawn_core::id::{AgentId, IdempotencyKey, Principal, SessionId};
use spawn_core::port::CommandQueue;
use spawn_postgres::{Assignment, PostgresStore};

mod common;
use common::{admin, login_store, store};

const BASE_SHA: &str = "0000000000000000000000000000000000000000";
const WALL_BUCKETS: [&str; 10] = [
    "dispatch_setup_ms",
    "agent_active_and_queue_ms",
    "reported_to_gated_ms",
    "gate_fault_backoff_ms",
    "post_accept_regate_ms",
    "drift_and_recovery_ms",
    "post_reject_rework_ms",
    "reported_to_cancel_ms",
    "accept_to_land_ms",
    "other_stage_ms",
];
const EVENT_DOMAINS: [&str; 5] = [
    "agent_quality",
    "landing_and_verify_infra",
    "controller_and_node_infra",
    "drift_and_stall",
    "unclassified",
];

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
    client
        .execute(
            "update mission_task_stage_facts set recorded_at_ms = $1
              where task_id = $2 and event_type = 'task.assigned'",
            &[&at_ms, &task_id],
        )
        .unwrap();
}

fn set_control_event_time(client: &mut Client, task_id: i64, rec_type: &str, at_ms: i64) {
    let tid = task_id.to_string();
    client
        .execute(
            "update spawn_events set recorded_at_ms = $1
              where session_id = 'session_control' and event_name = 'control.recorded'
                and kind -> 'detail' -> 'record' ->> 'type' = $2
                and coalesce(kind -> 'detail' -> 'record' ->> 'id',
                             kind -> 'detail' -> 'record' ->> 'task') = $3",
            &[&at_ms, &rec_type, &tid],
        )
        .unwrap();
    client
        .execute(
            "update mission_task_stage_facts f set recorded_at_ms = $1
               from spawn_events e
              where e.session_id = 'session_control' and e.event_name = 'control.recorded'
                and e.kind -> 'detail' -> 'record' ->> 'type' = $2
                and coalesce(e.kind -> 'detail' -> 'record' ->> 'id',
                             e.kind -> 'detail' -> 'record' ->> 'task') = $3
                and f.session_seq = e.session_seq and f.task_id = $4",
            &[&at_ms, &rec_type, &tid, &task_id],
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
    client
        .execute(
            "update mission_task_stage_facts f set recorded_at_ms = $1
               from spawn_events e where e.id = $2 and f.session_seq = e.session_seq",
            &[&at_ms, &event_id],
        )
        .unwrap();
}

fn record_host_at(store: &PostgresStore, client: &mut Client, rec: &Value, at_ms: i64) -> i64 {
    let event_id = store.host_record(rec).unwrap();
    let updated = client
        .execute(
            "update spawn_events set recorded_at_ms = $1 where id = $2",
            &[&at_ms, &event_id],
        )
        .unwrap();
    assert_eq!(updated, 1);
    event_id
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

fn submit_command(
    store: &PostgresStore,
    client: &mut Client,
    task_id: i64,
    key: &str,
    principal: &str,
    at_ms: i64,
) {
    let (agent, sess) = task_session(client, task_id);
    let cmd = store
        .submit(
            &Principal::new(principal).unwrap(),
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

fn insert_job(
    client: &mut Client,
    job_id: &str,
    kind_state: &str,
    task_id: i64,
    enqueued_at_ms: i64,
    leased_at_ms: Option<i64>,
    finished_at_ms: Option<i64>,
) {
    client.execute(
        "insert into spawn_remote_jobs (job_id, kind, state, mission_id, task_id, spec, enqueued_at_ms, leased_at_ms, finished_at_ms) select $1, split_part($2,':',1), split_part($2,':',2), k.mission_id, k.id, '{}'::jsonb, $3, $4, $5 from mission_tasks k where k.id=$6",
        &[&job_id, &kind_state, &enqueued_at_ms, &leased_at_ms, &finished_at_ms, &task_id],
    ).unwrap();
}

fn insert_cost(
    client: &mut Client,
    message_id: &str,
    mission_id: i64,
    task_id: i64,
    at_ms: i64,
    tokens: [i64; 4],
    usd: f64,
) {
    let (agent, sess) = task_session(client, task_id);
    client
        .execute(
            "insert into spawn_cost_messages (message_id, execution_id, agent_id, session_id, task_id, mission_id, model, at_ms, input_tokens, output_tokens, cache_write_tokens, cache_read_tokens, usd, event_id, event_at_ms, recorded_at_ms) \
             values ($1, 'exec_test', $2, $3, $4, $5, 'test-model', $6, $7, $8, $9, $10, $11::float8::numeric, $12, $6, $6)",
            &[
                &message_id,
                &agent,
                &sess,
                &task_id,
                &mission_id,
                &at_ms,
                &tokens[0],
                &tokens[1],
                &tokens[2],
                &tokens[3],
                &usd,
                &at_ms,
            ],
        )
        .unwrap();
}

fn insert_turn_failed(client: &mut Client, task_id: i64, execution_id: &str, at_ms: i64) {
    let (agent, sess) = task_session(client, task_id);
    client
        .execute(
            "insert into spawn_events (agent_id, session_id, execution_id, source, kind, session_seq, recorded_at_ms) \
             values ($1, $2, $3, 'claude', $4, coalesce((select max(session_seq) + 1 from spawn_events where session_id = $2), 1), $5)",
            &[
                &agent,
                &sess,
                &execution_id,
                &json!({"name": "turn.failed", "detail": {"status": 1, "error_kind": "test", "error": "boom"}}),
                &at_ms,
            ],
        )
        .unwrap();
}

fn record_mission_resume(client: &mut Client, mission: i64, by: Option<&str>, at_ms: i64) {
    let mut rec = json!({"type": "mission.resumed", "id": mission});
    if let Some(by) = by {
        rec["by"] = json!(by);
    }
    record_control_at(client, &rec, at_ms);
}

fn sum_map(val: &Value) -> u64 {
    val.as_object()
        .into_iter()
        .flatten()
        .filter_map(|(_, v)| v.as_u64())
        .sum()
}

fn assert_wall_conserved(w: &Value) {
    let total = w["total_ms"].as_u64().unwrap();
    let sum: u64 = WALL_BUCKETS
        .iter()
        .map(|k| w[*k].as_u64().unwrap())
        .sum::<u64>()
        + w["unaccounted_ms"].as_u64().unwrap();
    assert_eq!(total, sum, "wall conservation failed: {w}");
}

fn assert_events_conserved(ev: &Value) {
    let total = ev["total"].as_u64().unwrap();
    let sum: u64 = EVENT_DOMAINS.iter().map(|d| sum_map(&ev[*d])).sum::<u64>();
    assert_eq!(total, sum, "event conservation failed: {ev}");
}

fn assert_scope_conserved(ov: &Value) {
    assert_eq!(ov["wall_gap_ms"], 0);
    assert_wall_conserved(&ov["wall_clock_ms"]);
    assert_events_conserved(&ov["events"]);
    assert_eq!(
        ov["unclassified_events"],
        sum_map(&ov["events"]["unclassified"])
    );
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
    submit_command(
        store,
        client,
        t_landed_rescued,
        "owner-steer-t2",
        "human",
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
    set_task_created(client, t_gated_accepted, t0 + 750_000);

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

fn assert_matrix_tasks(facts: &[Value], ids: &MatrixIds) {
    let by_id = |id: i64| facts.iter().find(|f| f["task_id"] == id).unwrap();

    assert_eq!(
        by_id(ids.t_landed_auto)["outcome"],
        json!({"outcome": "accepted", "delivery_ms": 10_000})
    );
    assert_eq!(
        by_id(ids.t_landed_auto)["actors"],
        json!({"human": 0, "system": 0, "ambiguous": 0})
    );

    let rescued = by_id(ids.t_landed_rescued);
    assert_eq!(
        rescued["outcome"],
        json!({"outcome": "accepted", "delivery_ms": 60_000})
    );
    assert_eq!(rescued["actors"]["human"], 2);
    assert_eq!(rescued["actors"]["system"], 0);
    assert_eq!(rescued["actors"]["ambiguous"], 0);
    assert_eq!(
        rescued["events"]["landing_and_verify_infra"]["gate_conflict"],
        1
    );
    assert_eq!(rescued["events"]["drift_and_stall"]["task_restarted"], 1);

    assert_eq!(
        by_id(ids.t_review_ok)["outcome"],
        json!({"outcome": "accepted", "delivery_ms": 30_000})
    );
    assert_eq!(by_id(ids.t_review_ok)["task_type"], "review_adhoc");

    assert_eq!(
        by_id(ids.t_reassigned_old)["outcome"],
        json!({"outcome": "failed", "reason": "reassigned"})
    );
    assert_eq!(by_id(ids.t_reassigned_old)["actors"]["human"], 1);
    assert_eq!(
        by_id(ids.t_reassigned_new)["outcome"],
        json!({"outcome": "accepted", "delivery_ms": 100_000})
    );
    assert_eq!(by_id(ids.t_reassigned_new)["actors"]["human"], 1);

    assert_eq!(
        by_id(ids.t_quality_fail)["outcome"],
        json!({"outcome": "failed", "reason": "quality_rejected"})
    );
    assert_eq!(
        by_id(ids.t_quality_fail)["events"]["agent_quality"]["gate_rejected_quality"],
        1
    );
    assert_eq!(
        by_id(ids.t_manual_cancel)["outcome"],
        json!({"outcome": "failed", "reason": "manual_cancel"})
    );
    assert_eq!(by_id(ids.t_manual_cancel)["actors"]["human"], 1);
    assert_eq!(
        by_id(ids.t_dropped)["outcome"],
        json!({"outcome": "failed", "reason": "mission_dropped"})
    );
    assert_eq!(by_id(ids.t_dropped)["actors"]["human"], 1);
    assert_eq!(
        by_id(ids.t_reissued_old)["outcome"],
        json!({"outcome": "failed", "reason": "delivery_reissued"})
    );
    assert_eq!(by_id(ids.t_reissued_old)["actors"]["system"], 1);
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
    for f in facts {
        assert_wall_conserved(&f["wall_clock_ms"]);
        assert_events_conserved(&f["events"]);
    }
}

#[test]
fn delivery_outcome_matrix_keeps_outcomes_coverage_rbac_and_new_axes() {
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
    assert_eq!(report["window_mode"], "cohort_created");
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
    assert_eq!(report["coverage"]["gaps"]["in_flight"], 2);
    assert_eq!(report["coverage"]["gaps"]["unknown_failure_reason"], 1);
    assert_eq!(report["coverage"]["gaps"]["missing_accepted_timestamp"], 1);
    assert_eq!(report["coverage"]["meets_target"], false);
    assert_scope_conserved(&report["overall"]);
    assert_eq!(report["overall"]["actors"]["human"], 7);
    assert!(report["overall"].get("system_wasted_ms").is_none());
    assert!(
        report["overall"]
            .get("system_wasted_by_bucket_secs")
            .is_none()
    );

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
    assert_scope_conserved(&gate_only["overall"]);
    assert!(gate_only["activity_window"]["window_mode"] == "activity_events");
}

#[test]
fn delivery_outcome_actors_and_review_events_keep_auto_and_null_out_of_human() {
    let (store, schema) = store("delivery_outcome_actors_reviews");
    let mut client = admin(&schema);
    let t0 = 1_795_000_000_000_i64;
    let since_ms = t0;
    let until_ms = t0 + 7 * 86_400_000;

    let m = store
        .mission_add("Review mission with actors", &json!([]), "owner")
        .unwrap();

    let t_infra = assign_task(&store, &mut client, m, "bad handoff", None);
    set_task_created(&mut client, t_infra, t0 + 1_000);
    record_control_at(
        &mut client,
        &json!({"type": "task.reviewed", "id": t_infra, "accepted": false, "quality": false, "refusal_kind": "handoff_schema", "note": "bad"}),
        t0 + 16_000,
    );
    record_control_at(
        &mut client,
        &json!({"type": "task.reviewed", "id": t_infra, "accepted": false, "quality": false, "refusal_kind": "classifier_trip", "note": "unsafe"}),
        t0 + 17_000,
    );
    record_control_at(
        &mut client,
        &json!({"type": "task.cancelled", "id": t_infra, "by": "human"}),
        t0 + 18_000,
    );

    let t_auto_res = assign_task(&store, &mut client, m, "auto recovered", None);
    set_task_created(&mut client, t_auto_res, t0 + 100_000);
    record_control_at(
        &mut client,
        &json!({"type": "task.reviewed", "id": t_auto_res, "accepted": true, "note": "ok"}),
        t0 + 140_000,
    );
    record_mission_resume(&mut client, m, Some("auto-recovery"), t0 + 120_000);

    let t_human_res = assign_task(&store, &mut client, m, "human resumed", None);
    set_task_created(&mut client, t_human_res, t0 + 200_000);
    record_control_at(
        &mut client,
        &json!({"type": "task.reviewed", "id": t_human_res, "accepted": true, "note": "ok"}),
        t0 + 250_000,
    );
    record_mission_resume(&mut client, m, Some("human"), t0 + 220_000);

    let t_null_res = assign_task(&store, &mut client, m, "null resumed", None);
    set_task_created(&mut client, t_null_res, t0 + 300_000);
    record_control_at(
        &mut client,
        &json!({"type": "task.reviewed", "id": t_null_res, "accepted": true, "note": "ok"}),
        t0 + 350_000,
    );
    record_mission_resume(&mut client, m, None, t0 + 320_000);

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
    assert_eq!(
        by_id(t_infra)["events"]["drift_and_stall"]["review_schema_reject"],
        1
    );
    assert_eq!(
        by_id(t_infra)["events"]["drift_and_stall"]["review_safety_trip"],
        1
    );
    assert_eq!(by_id(t_auto_res)["actors"]["system"], 1);
    assert_eq!(by_id(t_auto_res)["actors"]["human"], 0);
    assert_eq!(by_id(t_human_res)["actors"]["human"], 1);
    assert_eq!(by_id(t_null_res)["actors"]["ambiguous"], 1);
    assert_eq!(by_id(t_null_res)["actors"]["human"], 0);
    assert_eq!(report["coverage"]["coverage_rate"], 1.0);
    assert_eq!(report["overall"]["intervened_tasks"], 2);
    assert_eq!(report["overall"]["human_intervention_events"], 2);
    assert_eq!(report["overall"]["ambiguous_intervened_tasks"], 1);
    assert_eq!(report["overall"]["human_intervention_rate"], 0.5);
    assert_eq!(report["overall"]["ambiguous_intervention_rate"], 0.25);
    assert_eq!(report["overall"]["actors"]["human"], 2);
    assert_eq!(report["overall"]["actors"]["system"], 1);
    assert_eq!(report["overall"]["actors"]["ambiguous"], 1);
    assert_scope_conserved(&report["overall"]);
}

#[rustfmt::skip]
fn seed_life_task(store: &PostgresStore, client: &mut Client, m: i64, t0: i64) -> i64 {
    let t = assign_task(store, client, m, "lifecycle task", Some(1));
    let (agent, sess) = task_session(client, t);
    set_task_created(client, t, t0 + 1_000);
    record_control_at(client, &json!({"type":"task.delivered","id":t,"command_id":1}), t0 + 2_000);
    record_control_at(client, &json!({"type":"task.reported","id":t,"report":"attempt 1"}), t0 + 12_000);
    record_control_at(client, &json!({"type":"task.gated","id":t,"verdict":"conflict","revision":0,"base":BASE_SHA}), t0 + 15_000);
    record_control_at(client, &json!({"type":"task.delivered","id":t,"command_id":2}), t0 + 20_000);
    record_control_at(client, &json!({"type":"task.reported","id":t,"report":"attempt 2"}), t0 + 30_000);
    record_control_at(client, &json!({"type":"task.gated","id":t,"verdict":"accepted","revision":1,"base":BASE_SHA}), t0 + 33_000);
    record_control_at(client, &json!({"type":"task.landed","id":t,"base":BASE_SHA,"head":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}), t0 + 40_000);
    record_control_at(client, &json!({"type":"task.restarted","task":t,"by":"auto-recovery","reason":"test"}), t0 + 5_000);
    record_control_at(client, &json!({"type":"mission.halted","id":m,"reason":"test halt"}), t0 + 35_000);
    submit_command(store, client, t, "life-human", "human", t0 + 8_000);
    submit_command(store, client, t, "life-spawn", "spawn", t0 + 9_000);
    insert_job(client, "agent-life-01", "agent:completed", t, t0 + 1_000, Some(t0 + 2_000), Some(t0 + 12_000));
    insert_job(client, "agent-life-02", "agent:cancelled", t, t0 + 1_000, Some(t0 + 1_500), Some(t0 + 5_000));
    insert_job(client, "agent-life-03", "agent:dead_letter", t, t0 + 15_000, Some(t0 + 16_000), Some(t0 + 19_000));
    insert_job(client, "gate-life-01", "gate:completed", t, t0 + 30_000, Some(t0 + 31_000), Some(t0 + 33_000));
    insert_job(client, "gate-life-02", "gate:fallback_local", t, t0 + 13_000, Some(t0 + 14_000), Some(t0 + 15_000));
    insert_cost(client, "cost-life-1", m, t, t0 + 10_000, [100, 50, 5, 10], 0.1234);
    insert_cost(client, "cost-life-2", m, t, t0 + 25_000, [200, 100, 10, 20], 0.2);
    insert_turn_failed(client, t, "exec_agent-life-01", t0 + 26_000);
    record_host_at(store, client, &json!({"type":"execution.interrupted","agent_id":agent,"session_id":sess,"execution_id":"exec_agent-life-01","cause":"crashed","path":"final","attempt":1,"evidence":{}}), t0 + 25_000);
    record_host_at(store, client, &json!({"type":"self_heal.triggered","fingerprint":"test-fp","kind":"test","action":"test","at_ms":t0 + 27_000}), t0 + 27_000);
    t
}

#[rustfmt::skip]
fn seed_infra_task(store: &PostgresStore, client: &mut Client, m: i64, t0: i64) -> i64 {
    let t = assign_task(store, client, m, "verify infra task", Some(2));
    set_task_created(client, t, t0 + 50_000);
    record_control_at(client, &json!({"type":"task.delivered","id":t,"command_id":3}), t0 + 51_000);
    record_control_at(client, &json!({"type":"task.reported","id":t,"report":"ready"}), t0 + 52_000);
    record_control_at(client, &json!({"type":"task.gated","id":t,"verdict":"rejected","revision":0,"reason":"verify_chain refused task #1: bad signature"}), t0 + 53_000);
    record_control_at(client, &json!({"type":"task.gated","id":t,"verdict":"rejected","revision":0,"refusal_kind":"landing_infra","reason":"graft quarantine rejected"}), t0 + 53_500);
    record_control_at(client, &json!({"type":"task.cancelled","id":t,"by":"human"}), t0 + 54_000);
    insert_cost(client, "cost-infra-1", m, t, t0 + 52_500, [1000, 500, 0, 0], 0.5);
    t
}

#[rustfmt::skip]
fn seed_drift_tasks(store: &PostgresStore, client: &mut Client, m: i64, t0: i64) -> (i64, i64, i64) {
    let t = assign_task(store, client, m, "drift task", Some(3));
    set_task_created(client, t, t0 + 60_000);
    record_control_at(client, &json!({"type":"task.delivered","id":t,"command_id":4}), t0 + 61_000);
    record_control_at(client, &json!({"type":"task.reported","id":t,"report":"ready"}), t0 + 62_000);
    record_control_at(client, &json!({"type":"task.reviewed","id":t,"accepted":false,"quality":true,"note":"bad"}), t0 + 63_000);
    record_control_at(client, &json!({"type":"task.drifted","id":t,"cause":"test"}), t0 + 64_000);
    record_control_at(client, &json!({"type":"task.gated","id":t,"verdict":"mystery","revision":0}), t0 + 65_000);
    record_control_at(client, &json!({"type":"task.cancelled","id":t,"by":"human"}), t0 + 66_000);
    let aborted = assign_task(store, client, m, "aborted task", Some(4));
    set_task_created(client, aborted, t0 + 70_000);
    record_control_at(client, &json!({"type":"task.aborted","id":aborted,"reason":"test abort"}), t0 + 71_000);
    let budget = assign_task(store, client, m, "budget task", Some(5));
    set_task_created(client, budget, t0 + 80_000);
    record_control_at(client, &json!({"type":"task.over_budget","id":budget,"reason":"test budget"}), t0 + 81_000);
    (t, aborted, budget)
}

#[test]
#[rustfmt::skip]
fn delivery_outcome_six_axes_conservation_and_activity_window() {
    let (store, schema) = store("delivery_outcome_six_axes");
    let mut client = admin(&schema);
    let t0 = 1_797_000_000_000_i64;
    let (since_ms, until_ms) = (t0, t0 + 7 * 86_400_000);
    let m = store.mission_add("Six axis mission", &json!(["/tmp/repo.git"]), "owner").unwrap();
    store.mission_configure(m, Some("/tmp/rsi/scenarios"), "gate", None, None, &[]).unwrap();
    let t_life = seed_life_task(&store, &mut client, m, t0);
    let t_infra = seed_infra_task(&store, &mut client, m, t0);
    let (t_drift, t_aborted, t_budget) = seed_drift_tasks(&store, &mut client, m, t0);
    let reader = login_store(&schema, "spawn_reader");
    let facts = reader.delivery_outcome_tasks(since_ms, until_ms, Some(m)).unwrap();
    let report = reader.delivery_outcome_report(since_ms, until_ms, Some(m)).unwrap();
    let by_id = |id: i64| facts.iter().find(|f| f["task_id"] == id).unwrap();

    let life = by_id(t_life);
    assert_eq!(life["outcome"], json!({"outcome": "accepted", "delivery_ms": 39_000}));
    assert_eq!(life["wall_clock_ms"], json!({"total_ms": 39_000, "dispatch_setup_ms": 1_000, "agent_active_and_queue_ms": 20_000, "reported_to_gated_ms": 6_000, "gate_fault_backoff_ms": 5_000, "post_accept_regate_ms": 0, "drift_and_recovery_ms": 0, "post_reject_rework_ms": 0, "reported_to_cancel_ms": 0, "accept_to_land_ms": 7_000, "other_stage_ms": 0, "unaccounted_ms": 0}));
    assert_eq!(life["compute_ms"], json!({"agent_completed_exec_ms": 10_000, "agent_dead_letter_exec_ms": 3_000, "agent_cancelled_lease_dangle_ms": 3_500, "gate_completed_exec_ms": 2_000, "gate_fallback_local_exec_ms": 1_000}));
    assert_eq!(life["queue_ms"], json!({"agent_queue_ms": 2_500, "gate_queue_ms": 2_000}));
    assert_eq!(life["job_counts"], json!({"agent_jobs": 3, "agent_dead_letter_jobs": 1, "agent_cancelled_jobs": 1, "gate_jobs": 2, "gate_fallback_local_jobs": 1}));
    assert_eq!(life["cost"]["covered"], true);
    assert_eq!((life["cost"]["input_tokens"].as_u64(), life["cost"]["output_tokens"].as_u64(), life["cost"]["cache_read_tokens"].as_u64(), life["cost"]["cache_write_tokens"].as_u64(), life["cost"]["total_tokens"].as_u64()), (Some(300), Some(150), Some(30), Some(15), Some(495)));
    assert!((life["cost"]["total_usd"].as_f64().unwrap() - 0.3234).abs() < 1e-9);
    assert_eq!(life["actors"], json!({"human": 1, "system": 1, "ambiguous": 1}));
    assert_eq!(life["events"]["landing_and_verify_infra"]["gate_conflict"], 1);
    let ctl = &life["events"]["controller_and_node_infra"];
    assert_eq!((ctl["gate_fallback_local"].as_u64(), ctl["agent_dead_letter"].as_u64(), ctl["mission_halted"].as_u64(), ctl["execution_interrupted"].as_u64(), ctl["turn_failed"].as_u64(), ctl["self_heal_triggered"].as_u64()), (Some(1), Some(1), Some(1), Some(1), Some(1), Some(0)));
    assert_eq!(life["events"]["drift_and_stall"]["task_restarted"], 1);

    let infra = by_id(t_infra);
    assert_eq!(infra["outcome"], json!({"outcome": "failed", "reason": "infra_friction"}));
    assert_eq!(infra["actors"]["human"], 1);
    assert_eq!(infra["events"]["landing_and_verify_infra"]["gate_rejected_landing_infra"], 2);
    assert_eq!(infra["events"]["agent_quality"]["gate_rejected_quality"], 0);
    assert_eq!((infra["cost"]["covered"].as_bool(), infra["cost"]["total_usd"].as_f64()), (Some(true), Some(0.5)));

    let drift = by_id(t_drift);
    assert_eq!(drift["events"]["agent_quality"]["review_rejected_quality"], 1);
    assert_eq!(drift["events"]["drift_and_stall"]["task_drifted"], 1);
    assert_eq!(drift["events"]["unclassified"]["task.gated:mystery"], 1);
    assert_eq!(drift["actors"]["human"], 1);
    assert_eq!(by_id(t_aborted)["events"]["unclassified"]["task.aborted"], 1);
    assert_eq!(by_id(t_budget)["events"]["unclassified"]["task.over_budget"], 1);

    for f in &facts { assert_wall_conserved(&f["wall_clock_ms"]); assert_events_conserved(&f["events"]); }
    assert_scope_conserved(&report["overall"]);
    let ov = &report["overall"];
    assert_eq!(ov["cost"]["covered_tasks"], 2);
    assert_eq!(ov["cost"]["total_tokens"], 495 + 1500);
    assert!((ov["cost"]["total_usd"].as_f64().unwrap() - 0.8234).abs() < 1e-9);
    assert!((ov["cost"]["landed_usd"].as_f64().unwrap() - 0.3234).abs() < 1e-9);
    assert_eq!((ov["cost"]["cancelled_sunk_usd"].as_f64(), ov["cost"]["in_flight_usd"].as_f64(), ov["cost"]["rework_tasks_usd"].as_f64()), (Some(0.5), Some(0.0), Some(0.0)));
    assert_eq!(ov["actors"], json!({"human": 3, "system": 1, "ambiguous": 1}));
    assert_eq!(ov["unclassified_events"], 3);
    assert_eq!((ov["events"]["unclassified"]["task.gated:mystery"].as_u64(), ov["events"]["unclassified"]["task.aborted"].as_u64(), ov["events"]["unclassified"]["task.over_budget"].as_u64()), (Some(1), Some(1), Some(1)));

    let act = &report["activity_window"];
    assert_eq!(act["window_mode"], "activity_events");
    assert_eq!((act["events"]["controller_and_node_infra"]["self_heal_triggered"].as_u64(), act["events"]["controller_and_node_infra"]["gate_aborted"].as_u64()), (Some(1), Some(0)));
    assert_eq!((act["events"]["unclassified"]["task.aborted"].as_u64(), act["events"]["unclassified"]["task.over_budget"].as_u64()), (Some(1), Some(1)));
    assert_events_conserved(&act["events"]);
    assert_eq!(act["cost"]["total_tokens"], 495 + 1500);
    assert!((act["cost"]["total_usd"].as_f64().unwrap() - 0.8234).abs() < 1e-9);
}

#[rustfmt::skip]
fn seed_old_active_task(store: &PostgresStore, client: &mut Client, m: i64, t0: i64) -> i64 {
    let t = assign_task(store, client, m, "created before window", None);
    let (agent, sess) = task_session(client, t);
    set_task_created(client, t, t0);
    record_control_at(client, &json!({"type":"task.delivered","id":t,"command_id":1}), t0 + 110_000);
    record_control_at(client, &json!({"type":"task.reported","id":t,"report":"ready"}), t0 + 120_000);
    record_control_at(client, &json!({"type":"task.gated","id":t,"verdict":"rejected","revision":0,"reason":"graft quarantine rejected: test"}), t0 + 130_000);
    record_control_at(client, &json!({"type":"task.drifted","id":t,"cause":"test"}), t0 + 139_000);
    record_control_at(client, &json!({"type":"task.cancelled","id":t,"by":"human"}), t0 + 140_000);
    insert_job(client, "agent-old-01", "agent:completed", t, t0 + 111_000, Some(t0 + 112_000), Some(t0 + 122_000));
    insert_job(client, "gate-old-01", "gate:fallback_local", t, t0 + 123_000, Some(t0 + 124_000), Some(t0 + 134_000));
    insert_cost(client, "cost-old-in", m, t, t0 + 125_000, [10, 20, 3, 4], 0.25);
    insert_cost(client, "cost-old-out", m, t, t0 + 50_000, [99, 99, 99, 99], 0.75);
    record_control_at(client, &json!({"type":"mission.halted","id":m,"reason":"test halt"}), t0 + 135_000);
    record_host_at(store, client, &json!({"type":"self_heal.triggered","fingerprint":"dual-fp","kind":"test","action":"test","at_ms":t0 + 136_000}), t0 + 136_000);
    record_host_at(store, client, &json!({"type":"execution.interrupted","agent_id":agent,"session_id":sess,"execution_id":"exec_agent-old-01","cause":"crashed","path":"final","attempt":1,"evidence":{}}), t0 + 137_000);
    insert_turn_failed(client, t, "exec_agent-old-01", t0 + 138_000);
    t
}

#[rustfmt::skip]
fn seed_old_aborted_task(store: &PostgresStore, client: &mut Client, m: i64, t0: i64) -> i64 {
    let t = assign_task(store, client, m, "aborted before window", None);
    set_task_created(client, t, t0 + 1_000);
    record_control_at(client, &json!({"type":"task.aborted","id":t,"reason":"test abort"}), t0 + 150_000);
    insert_job(client, "agent-old-02", "agent:dead_letter", t, t0 + 150_000, Some(t0 + 150_500), Some(t0 + 151_000));
    t
}

#[test]
#[rustfmt::skip]
fn delivery_outcome_activity_window_is_independent_of_cohort_window() {
    let (store, schema) = store("delivery_outcome_activity_dual");
    let mut client = admin(&schema);
    let t0 = 1_797_100_000_000_i64;
    let (since_ms, until_ms) = (t0 + 100_000, t0 + 500_000);
    let m = store.mission_add("Activity dual window", &json!([]), "owner").unwrap();
    seed_old_active_task(&store, &mut client, m, t0);
    seed_old_aborted_task(&store, &mut client, m, t0);
    let t_new = assign_task(&store, &mut client, m, "created inside window", None);
    set_task_created(&mut client, t_new, t0 + 200_000);
    let reader = login_store(&schema, "spawn_reader");
    let report = reader.delivery_outcome_report(since_ms, until_ms, None).unwrap();
    assert_eq!(report["window_mode"], "cohort_created");
    assert_eq!(report["coverage"]["window_tasks"], 1);
    assert_eq!(report["overall"]["window_tasks"], 1);
    assert_eq!(report["overall"]["events"]["total"], 0);
    assert_eq!(report["overall"]["cost"]["covered_tasks"], 0);
    assert_scope_conserved(&report["overall"]);

    let act = &report["activity_window"];
    assert_eq!(act["window_mode"], "activity_events");
    assert_eq!((act["since_ms"].as_i64(), act["until_ms"].as_i64()), (Some(since_ms), Some(until_ms)));
    assert_eq!(act["events"]["landing_and_verify_infra"]["gate_rejected_landing_infra"], 1);
    assert_eq!(act["events"]["drift_and_stall"]["task_drifted"], 1);
    let ctl = &act["events"]["controller_and_node_infra"];
    assert_eq!((ctl["mission_halted"].as_u64(), ctl["execution_interrupted"].as_u64(), ctl["turn_failed"].as_u64(), ctl["self_heal_triggered"].as_u64(), ctl["gate_fallback_local"].as_u64(), ctl["agent_dead_letter"].as_u64()), (Some(1), Some(1), Some(1), Some(1), Some(1), Some(1)));
    assert_eq!(act["events"]["unclassified"]["task.aborted"], 1);
    assert_eq!(act["events"]["total"], 9);
    assert_events_conserved(&act["events"]);
    assert_eq!(act["compute_ms"], json!({"agent_completed_exec_ms": 10_000, "agent_dead_letter_exec_ms": 500, "agent_cancelled_lease_dangle_ms": 0, "gate_completed_exec_ms": 0, "gate_fallback_local_exec_ms": 10_000}));
    assert_eq!(act["queue_ms"], json!({"agent_queue_ms": 1_500, "gate_queue_ms": 1_000}));
    assert_eq!(act["job_counts"], json!({"agent_jobs": 2, "agent_dead_letter_jobs": 1, "agent_cancelled_jobs": 0, "gate_jobs": 1, "gate_fallback_local_jobs": 1}));
    assert_eq!((act["cost"]["messages"].as_u64(), act["cost"]["covered_tasks"].as_u64(), act["cost"]["total_tokens"].as_u64(), act["cost"]["total_usd"].as_f64()), (Some(1), Some(1), Some(37), Some(0.25)));
}

fn seed_task_1796_shape(store: &PostgresStore, client: &mut Client, m: i64, t0: i64) -> i64 {
    let task = assign_task(store, client, m, "task 1796 shape", Some(1));
    set_task_created(client, task, t0 + 1_000);
    record_control_at(
        client,
        &json!({"type": "task.delivered", "id": task, "remote_job": "agent-1796-01"}),
        t0 + 2_000,
    );
    insert_job(
        client,
        "agent-1796-01",
        "agent:completed",
        task,
        t0 + 2_000,
        Some(t0 + 5_000),
        Some(t0 + 5_000 + 2_700_000),
    );
    record_control_at(
        client,
        &json!({"type": "task.reported", "id": task, "report": "ready", "commit": BASE_SHA}),
        t0 + 2_710_000,
    );
    for i in 0..10_i64 {
        record_control_at(
            client,
            &json!({"type": "task.gated", "id": task, "verdict": "aborted", "reason": "not queued for a node: controller pack carries no gate binary"}),
            t0 + 2_740_000 + i * 30_000,
        );
    }
    insert_job(
        client,
        "gate-1796-01",
        "gate:completed",
        task,
        t0 + 3_011_000,
        Some(t0 + 3_012_000),
        Some(t0 + 3_612_000),
    );
    record_control_at(
        client,
        &json!({"type": "task.gated", "id": task, "verdict": "host_fault", "reason": "remote gate node died"}),
        t0 + 3_613_000,
    );
    record_control_at(
        client,
        &json!({"type": "task.gated", "id": task, "verdict": "aborted", "reason": "not queued for a node: trailing abort"}),
        t0 + 3_643_000,
    );
    record_control_at(
        client,
        &json!({"type": "task.gated", "id": task, "verdict": "aborted", "gate_ms": 0, "reason": "explicit zero gate_ms"}),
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
    insert_job(
        client,
        "agent-rev-01",
        "agent:completed",
        rev_task,
        t0 + 4_001_000,
        Some(t0 + 4_002_000),
        Some(t0 + 4_122_000),
    );
    for (offset, note) in [(4_125_000, "first refusal"), (4_130_000, "second refusal")] {
        record_control_at(
            client,
            &json!({"type": "task.reviewed", "id": rev_task, "accepted": false, "quality": false, "refusal_kind": "handoff_schema", "note": note}),
            t0 + offset,
        );
    }
    rev_task
}

#[test]
fn delivery_outcome_compute_axis_does_not_multiply_agent_runtime_on_gate_aborts() {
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
    let by_id = |id: i64| facts.iter().find(|f| f["task_id"] == id).unwrap();

    assert_eq!(
        by_id(task)["compute_ms"]["agent_completed_exec_ms"],
        2_700_000
    );
    assert_eq!(by_id(task)["compute_ms"]["gate_completed_exec_ms"], 600_000);
    assert_eq!(
        by_id(task)["events"]["controller_and_node_infra"]["gate_aborted"],
        12
    );
    assert_eq!(
        by_id(task)["events"]["controller_and_node_infra"]["gate_host_fault"],
        1
    );
    assert_eq!(
        by_id(rev_task)["compute_ms"]["agent_completed_exec_ms"],
        120_000
    );
    assert_eq!(
        by_id(rev_task)["events"]["drift_and_stall"]["review_schema_reject"],
        2
    );
    assert_eq!(report["overall"]["system_wasted_secs"], 600);
    assert_scope_conserved(&report["overall"]);
    for f in &facts {
        assert_wall_conserved(&f["wall_clock_ms"]);
        assert_events_conserved(&f["events"]);
    }
}

#[test]
fn delivery_outcome_routes_note_infra_and_omitted_quality_remote_refusal_out_of_quality() {
    let (store, schema) = store("delivery_outcome_obs_parity");
    let mut client = admin(&schema);
    let t0 = 1_797_200_000_000_i64;
    let m = store
        .mission_add("Obs parity mission", &json!(["/tmp/repo.git"]), "owner")
        .unwrap();
    store
        .mission_configure(m, Some("/tmp/rsi/scenarios"), "gate", None, None, &[])
        .unwrap();

    let t_gate = assign_task(&store, &mut client, m, "note infra gate", Some(1));
    set_task_created(&mut client, t_gate, t0 + 1_000);
    record_control_at(
        &mut client,
        &json!({"type": "task.delivered", "id": t_gate, "command_id": 1}),
        t0 + 2_000,
    );
    record_control_at(
        &mut client,
        &json!({"type": "task.reported", "id": t_gate, "report": "ok"}),
        t0 + 3_000,
    );
    record_control_at(
        &mut client,
        &json!({"type": "task.gated", "id": t_gate, "verdict": "rejected", "revision": 0, "reason": "gate stopped", "note": "\tbase does not build"}),
        t0 + 4_000,
    );
    record_control_at(
        &mut client,
        &json!({"type": "task.cancelled", "id": t_gate, "by": "human"}),
        t0 + 5_000,
    );

    let t_rev = assign_task(
        &store,
        &mut client,
        m,
        "omitted quality remote refusal",
        Some(2),
    );
    set_task_created(&mut client, t_rev, t0 + 10_000);
    record_control_at(
        &mut client,
        &json!({"type": "task.delivered", "id": t_rev, "command_id": 2}),
        t0 + 11_000,
    );
    record_control_at(
        &mut client,
        &json!({"type": "task.reviewed", "id": t_rev, "accepted": false, "revision": 0, "by": "remote-report-refused", "note": "handoff too large"}),
        t0 + 12_000,
    );
    record_control_at(
        &mut client,
        &json!({"type": "task.cancelled", "id": t_rev, "by": "human"}),
        t0 + 13_000,
    );

    let reader = login_store(&schema, "spawn_reader");
    let facts = reader
        .delivery_outcome_tasks(t0, t0 + 86_400_000, Some(m))
        .unwrap();
    let by_id = |id: i64| facts.iter().find(|f| f["task_id"] == id).unwrap();
    let fg = by_id(t_gate);
    assert_eq!(
        fg["outcome"],
        json!({"outcome": "failed", "reason": "infra_friction"})
    );
    assert_eq!(
        fg["events"]["landing_and_verify_infra"]["gate_rejected_landing_infra"],
        1
    );
    assert_eq!(fg["events"]["agent_quality"]["gate_rejected_quality"], 0);
    let fr = by_id(t_rev);
    assert_eq!(
        fr["outcome"],
        json!({"outcome": "failed", "reason": "infra_friction"})
    );
    assert_eq!(fr["events"]["drift_and_stall"]["review_schema_reject"], 1);
    assert_eq!(fr["events"]["agent_quality"]["review_rejected_quality"], 0);
    for f in &facts {
        assert_wall_conserved(&f["wall_clock_ms"]);
        assert_events_conserved(&f["events"]);
    }
}

#[test]
fn delivery_outcome_keeps_omitted_quality_and_by_review_in_quality() {
    let (store, schema) = store("obs_omitted_fields");
    let mut client = admin(&schema);
    let t0 = 1_797_300_000_000_i64;
    let m = store
        .mission_add("Omitted review fields mission", &json!([]), "owner")
        .unwrap();
    let t_human_omitted = assign_task(&store, &mut client, m, "omitted quality and by", Some(1));
    set_task_created(&mut client, t_human_omitted, t0 + 1_000);
    record_control_at(
        &mut client,
        &json!({"type": "task.delivered", "id": t_human_omitted, "command_id": 1}),
        t0 + 2_000,
    );
    record_control_at(
        &mut client,
        &json!({"type": "task.reviewed", "id": t_human_omitted, "accepted": false, "revision": 0, "note": "fix logic"}),
        t0 + 3_000,
    );
    record_control_at(
        &mut client,
        &json!({"type": "task.cancelled", "id": t_human_omitted, "by": "human"}),
        t0 + 4_000,
    );

    let reader = login_store(&schema, "spawn_reader");
    let facts = reader
        .delivery_outcome_tasks(t0, t0 + 86_400_000, Some(m))
        .unwrap();
    assert_eq!(facts.len(), 1);
    let f = &facts[0];
    assert_eq!(
        f["outcome"],
        json!({"outcome": "failed", "reason": "quality_rejected"})
    );
    assert_eq!(f["events"]["agent_quality"]["review_rejected_quality"], 1);
    assert_eq!(f["events"]["drift_and_stall"]["review_schema_reject"], 0);
    assert_wall_conserved(&f["wall_clock_ms"]);
    assert_events_conserved(&f["events"]);
}

#[test]
fn delivery_outcome_mission_scoped_conservation_ignores_other_mission_activity() {
    let (store, schema) = store("delivery_outcome_mission_scope");
    let mut client = admin(&schema);
    let t0 = 1_797_300_000_000_i64;
    let (since_ms, until_ms) = (t0, t0 + 7 * 86_400_000);
    let m_a = store.mission_add("Mission A", &json!([]), "owner").unwrap();
    let m_b = store.mission_add("Mission B", &json!([]), "owner").unwrap();
    let t_b = assign_task(&store, &mut client, m_b, "mission B aborted", Some(1));
    set_task_created(&mut client, t_b, t0 + 1_000);
    record_control_at(
        &mut client,
        &json!({"type": "task.aborted", "id": t_b, "reason": "mission B abort"}),
        t0 + 2_000,
    );

    let reader = login_store(&schema, "spawn_reader");
    let a = reader
        .delivery_outcome_report(since_ms, until_ms, Some(m_a))
        .unwrap();
    assert_eq!(a["mission_id"], m_a);
    assert_eq!(a["overall"]["events"]["unclassified"], json!({}));
    assert_eq!(a["overall"]["unclassified_events"], 0);
    // The activity window remains fleet-wide and independent of the mission scope.
    assert_eq!(
        a["activity_window"]["events"]["unclassified"]["task.aborted"],
        1
    );
    let metrics = spawn_core::coord::delivery_conservation_metrics(&a);
    assert_eq!(metrics.get("unclassified_events").copied(), Some(0));
    let drifts = spawn_core::coord::evaluate_conservation_witnesses(
        &spawn_core::coord::default_delivery_conservation_chain(),
        &metrics,
    );
    assert!(
        drifts
            .iter()
            .all(|d| d.metric.as_str() != "unclassified_events"),
        "mission A must not drift on mission B's unclassified event: {drifts:?}"
    );

    let fleet = reader
        .delivery_outcome_report(since_ms, until_ms, None)
        .unwrap();
    assert!(fleet["mission_id"].is_null());
    assert_eq!(
        spawn_core::coord::delivery_conservation_metrics(&fleet)
            .get("unclassified_events")
            .copied(),
        Some(1)
    );
}
