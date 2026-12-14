//! Control-stream PostgreSQL contract matrix: event-sourced folding & refold
//! stability, mission/resident/task lifecycle, gate verdicts/landings/halts,
//! host faults & parking, objective workers, integrator lock, source pushes,
//! and owner-only host facts.

use postgres::Client;
use serde_json::{Value, json};

mod common;
use common::{admin, store, url};
use spawn_postgres::{PostgresStore, PushRequest};

fn tables(client: &mut Client) -> Value {
    client
        .query_one(
            "select jsonb_build_object(
               'missions', (select coalesce(jsonb_agg(to_jsonb(m) order by m.id), '[]') from mission_missions m),
               'residents', (select coalesce(jsonb_agg(to_jsonb(r) order by r.name), '[]') from mission_residents r),
               'tasks', (select coalesce(jsonb_agg(to_jsonb(t) order by t.id), '[]') from mission_tasks t))",
            &[],
        )
        .unwrap()
        .get(0)
}

fn fold_stable(client: &mut Client, ctx: &str) {
    let live = tables(client);
    client
        .batch_execute("select spawn_control_refold()")
        .unwrap();
    assert_eq!(tables(client), live, "{ctx}");
}

fn task_state(client: &mut Client, task: i64) -> String {
    client
        .query_one("select state from mission_tasks where id = $1", &[&task])
        .unwrap()
        .get(0)
}

fn cancelled_records(client: &mut Client, task: i64) -> i64 {
    client
        .query_one(
            "select count(*) from spawn_events
              where session_id = 'session_control' and event_name = 'control.recorded'
                and kind -> 'detail' -> 'record' ->> 'type' = 'task.cancelled'
                and kind -> 'detail' -> 'record' ->> 'id' = $1",
            &[&task.to_string()],
        )
        .unwrap()
        .get(0)
}

fn gate_mission(store: &PostgresStore, name: &str, src: &str, accept: &str) -> i64 {
    let m = store.mission_add(name, &json!([src]), "human").unwrap();
    store
        .mission_configure(m, Some("/scenarios"), accept, None, None, &[])
        .unwrap();
    m
}

fn deliver_and_report(store: &PostgresStore, mission: i64, worker: &str) -> i64 {
    let t = store
        .task_assign(mission, "ephemeral", worker, "brief", "default")
        .unwrap();
    store.task_delivered(t, 1).unwrap();
    assert!(store.task_reported(t, "done").unwrap());
    t
}

fn assert_unfinished_report_close_host_disk_and_lock(
    store: &PostgresStore,
    schema: &spawn_postgres::testing::TestSchema,
    client: &mut postgres::Client,
    mission: i64,
) {
    let t_open = store
        .task_assign(mission, "ephemeral", "w_open", "brief", "default")
        .unwrap();
    store.task_delivered(t_open, 1).unwrap();
    let markers = json!(["TODO"]);
    assert!(!store.report_unfinished_recorded(t_open, "d1").unwrap());
    assert!(
        store
            .task_report_unfinished(t_open, "d1", &markers, "report-unfinished-d1", 7)
            .unwrap()
    );
    assert!(store.report_unfinished_recorded(t_open, "d1").unwrap());
    assert!(
        !store
            .task_report_unfinished(t_open, "d1", &markers, "report-unfinished-d1", 7)
            .unwrap()
    );
    assert_eq!(task_state(client, t_open), "delivered");

    store.mission_close(mission, "dropped", "done").unwrap();
    assert_eq!(task_state(client, t_open), "cancelled");
    assert_eq!(cancelled_records(client, t_open), 1);
    let stages = store.task_stages(t_open).unwrap();
    assert_eq!(
        stages.as_array().unwrap().last().unwrap()["stage"],
        "cancelled"
    );

    assert_eq!(store.host_disk().unwrap(), json!([]));
    store
        .host_record(&json!({
            "type": "host.disk", "label": "workspace", "path": "/ws",
            "state": "low", "free_bytes": 10, "warn_bytes": 20, "floor_bytes": 2
        }))
        .unwrap();
    assert_eq!(store.host_disk().unwrap().as_array().unwrap().len(), 1);

    let second = PostgresStore::connect_in_schema_with_options(
        &url(),
        schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .unwrap();
    assert!(store.integrator_lock("int-a").unwrap());
    assert!(!second.integrator_lock("int-b").unwrap());
}

#[test]
fn control_fold_reconfigure_residents_cancel_and_lock_contract() {
    let (store, schema) = store("ctrl_fold");
    let mut client = admin(&schema);

    // Mission add, canonical node labels, partial reconfigure & null clear, refused change writes nothing.
    let m = store
        .mission_add("core", &json!(["/srv/a.git"]), "human")
        .unwrap();
    // Reject non-canonical label, accept & deduplicate canonical labels.
    assert!(
        store
            .mission_configure(
                m,
                Some("/scenarios"),
                "review",
                None,
                None,
                &["  GPU:A100 ".into()]
            )
            .is_err()
    );
    store
        .mission_configure(
            m,
            Some("/scenarios"),
            "review",
            Some(&json!({"minutes": 90, "tool_calls": 400})),
            None,
            &["os:linux".into(), "gpu:a100".into(), "os:linux".into()],
        )
        .unwrap();
    let reconf = store
        .mission_reconfigure(m, &json!({"budget": {"tool_calls": 600}}))
        .unwrap();
    assert_eq!(
        reconf["after"]["budget"],
        json!({"minutes": 90, "tool_calls": 600})
    );
    let cleared = store
        .mission_reconfigure(m, &json!({"budget": null}))
        .unwrap();
    assert!(cleared["after"]["budget"].is_null());

    // Gate needs a local source that receives branches (remote URLs are refused without recording).
    let remote = store
        .mission_add("remote", &json!(["https://example.com/repo.git"]), "human")
        .unwrap();
    let count_before: i64 = client
        .query_one("select count(*) from spawn_events", &[])
        .unwrap()
        .get(0);
    assert!(
        store
            .mission_configure(remote, Some("/scenarios"), "gate", None, None, &[])
            .is_err()
    );
    let count_after: i64 = client
        .query_one("select count(*) from spawn_events", &[])
        .unwrap()
        .get(0);
    assert_eq!(count_before, count_after, "refused change records nothing");

    // Resident lifecycle & retirement cancels unlanded work and records task.cancelled once.
    store.resident_propose("alpha", "owns alpha").unwrap();
    store.resident_approve("alpha").unwrap();
    let t_res = store
        .task_assign(m, "resident", "alpha", "resident brief", "default")
        .unwrap();
    store.task_delivered(t_res, 1).unwrap();
    store.resident_retire("alpha").unwrap();
    assert_eq!(task_state(&mut client, t_res), "cancelled");
    assert_eq!(cancelled_records(&mut client, t_res), 1);

    assert_unfinished_report_close_host_disk_and_lock(&store, &schema, &mut client, m);
    fold_stable(&mut client, "after fold/resident/close/host_disk");
}

fn assert_close_landing_and_push_requests(store: &PostgresStore, client: &mut postgres::Client) {
    let m_done = gate_mission(store, "done_m", "/srv/done.git", "review");
    let t_done = deliver_and_report(store, m_done, "wd");
    store.task_review(t_done, true, "", None).unwrap();
    store
        .integrator_record(&json!({
            "type": "task.gated", "id": t_done, "revision": 0, "verdict": "accepted",
            "base": "b1", "candidate": "c1", "scenarios": 1
        }))
        .unwrap();
    store.mission_close(m_done, "done", "complete").unwrap();
    assert_eq!(task_state(client, t_done), "landing");
    for _ in 0..3 {
        store
            .integrator_record(&json!({
                "type": "task.gated", "id": t_done, "revision": 0, "verdict": "stale",
                "base": "b1", "candidate": "c1", "reason": "moved"
            }))
            .unwrap();
    }
    assert_eq!(task_state(client, t_done), "cancelled");

    let m_drop = gate_mission(store, "drop_m", "/srv/drop.git", "review");
    let t_drop = deliver_and_report(store, m_drop, "wdr");
    store.task_review(t_drop, true, "", None).unwrap();
    store
        .integrator_record(&json!({
            "type": "task.gated", "id": t_drop, "revision": 0, "verdict": "accepted",
            "base": "b1", "candidate": "c1", "scenarios": 1
        }))
        .unwrap();
    store.mission_close(m_drop, "dropped", "drop").unwrap();
    assert_eq!(task_state(client, t_drop), "cancelled");
    assert!(store.landing_hold(t_drop).unwrap().is_none());
    assert!(
        store
            .integrator_record(
                &json!({"type": "task.landed", "id": t_drop, "from": "b1", "to": "c1"})
            )
            .is_err()
    );

    let req = store
        .source_push_request(
            "/srv/shared.git",
            &"e".repeat(40),
            &format!("refs/spawn-owner/{}", "e".repeat(40)),
            &PushRequest::default(),
        )
        .unwrap();
    assert_eq!(
        store
            .source_pushes_pending()
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        1
    );
    store
        .integrator_record(&json!({
            "type": "source.moved", "source": "/srv/shared.git",
            "from": "c2", "to": "e".repeat(40), "request": req
        }))
        .unwrap();
    assert!(
        store
            .source_pushes_pending()
            .unwrap()
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn control_gate_verdicts_landings_halts_and_faults_contract() {
    let (store, schema) = store("ctrl_gate");
    let mut client = admin(&schema);

    let m1 = gate_mission(&store, "m1", "/srv/shared.git", "gate");
    let m2 = gate_mission(&store, "m2", "/srv/shared.git", "gate");
    client
        .execute(
            "update mission_missions set baseline = 'b1' where id in ($1, $2)",
            &[&m1, &m2],
        )
        .unwrap();

    // Metric-only rejection and incompatible verdict do not increment gate_rejections toward halt.
    let t1 = deliver_and_report(&store, m1, "w1");
    store
        .integrator_record(&json!({
            "type": "task.gated", "id": t1, "revision": 0, "verdict": "rejected",
            "base": "b1", "candidate": "c1", "reason": "slower", "metric_only": true
        }))
        .unwrap();
    assert_eq!(task_state(&mut client, t1), "revise");
    let rejs: i32 = client
        .query_one(
            "select gate_rejections from mission_missions where id = $1",
            &[&m1],
        )
        .unwrap()
        .get(0);
    assert_eq!(rejs, 0);

    // Host fault & base_disagrees keep counts separate and never increment gate_rejections.
    store.task_delivered(t1, 2).unwrap();
    store.task_reported(t1, "rev1").unwrap();
    store
        .integrator_record(&json!({
            "type": "task.gated", "id": t1, "revision": 1, "verdict": "host_fault",
            "base": "b1", "candidate": "c2", "scenarios": 7, "reason": "conn refused",
            "log": "err", "evidence": "failures",
            "failures": [{"test": "a", "message": "refused", "class": "connection"}],
            "host_faults": 1, "backoff_ms": 60_000, "escalate": false
        }))
        .unwrap();
    store
        .integrator_record(&json!({
            "type": "task.gated", "id": t1, "revision": 1, "verdict": "host_fault",
            "base": "b1", "candidate": "c2", "scenarios": 7, "reason": "base disagrees",
            "log": "err", "evidence": "base_disagrees", "scenario": "011.sh",
            "exits": [1, 0], "setup_s": 10, "host_faults": 1, "backoff_ms": 300_000,
            "escalate": false, "base_disagrees": 1, "alert": true
        }))
        .unwrap();
    assert_eq!(task_state(&mut client, t1), "reported");

    // Gate acceptance -> landing -> moves baseline of every mission on matching `from`.
    store
        .integrator_record(&json!({
            "type": "task.gated", "id": t1, "revision": 1, "verdict": "accepted",
            "base": "b1", "candidate": "c2", "scenarios": 7
        }))
        .unwrap();
    assert_eq!(task_state(&mut client, t1), "landing");
    store
        .integrator_record(&json!({
            "type": "task.landed", "id": t1, "from": "b1", "to": "c2"
        }))
        .unwrap();
    assert_eq!(task_state(&mut client, t1), "landed");
    for mid in [m1, m2] {
        let base: Option<String> = client
            .query_one(
                "select baseline from mission_missions where id = $1",
                &[&mid],
            )
            .unwrap()
            .get(0);
        assert_eq!(base.as_deref(), Some("c2"));
    }

    assert_close_landing_and_push_requests(&store, &mut client);
    fold_stable(&mut client, "after gate/landing/close/push");
}

#[test]
fn control_objective_workers_and_history_contract() {
    let (store, schema) = store("ctrl_obj");
    let mut client = admin(&schema);

    store.resident_propose("rsi", "objectives").unwrap();
    store.resident_approve("rsi").unwrap();
    let m = store
        .mission_add("rsi-obj", &json!(["/srv/obj.git"]), "human")
        .unwrap();
    // Workers must be 1..=128.
    for bad in [0, 129] {
        assert!(
            store
                .mission_configure(
                    m,
                    Some("/scenarios"),
                    "gate",
                    None,
                    Some(&json!({"backlog": "/obj/backlog.md", "resident": "rsi", "workers": bad})),
                    &[]
                )
                .is_err()
        );
    }
    store
        .mission_configure(
            m,
            Some("/scenarios"),
            "gate",
            None,
            Some(&json!({"backlog": "/obj/backlog.md", "resident": "rsi", "workers": 2})),
            &[],
        )
        .unwrap();

    let t1 = store
        .objective_assign(m, 10, Some("/s/010.sh"), "Obj 10")
        .unwrap();
    let t2 = store
        .objective_assign(m, 11, Some("/s/011.sh"), "Obj 11")
        .unwrap();
    assert_ne!(t1, t2);
    // Third in-flight task exceeds workers=2.
    assert!(
        store
            .objective_assign(m, 12, Some("/s/012.sh"), "Obj 12")
            .is_err()
    );
    store.task_delivered(t1, 1).unwrap();
    store.task_reported(t1, "done").unwrap();
    store
        .integrator_record(&json!({
            "type": "task.gated", "id": t1, "revision": 0, "verdict": "rejected",
            "base": "b1", "candidate": "c1", "reason": "scenario failed"
        }))
        .unwrap();
    assert_eq!(
        store
            .objective_missions()
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let hist = store.objective_history(m, 10, 20).unwrap();
    assert_eq!(hist[0]["task"], t1);
    assert_eq!(hist[0]["verdict"], "rejected");
    fold_stable(&mut client, "after objective workers");
}
