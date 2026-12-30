//! Control-stream PostgreSQL contract matrix: event-sourced folding & refold
//! stability, mission/resident/task lifecycle, gate verdicts/landings/halts,
//! host faults & parking, objective workers, integrator lock, source pushes,
//! and owner-only host facts.

use postgres::Client;
use serde_json::{Value, json};

mod common;
use common::{admin, store};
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
            "select count(*) from spawn_events where session_id = 'session_control' and event_name = 'control.recorded' \
             and kind -> 'detail' -> 'record' ->> 'type' = 'task.cancelled' and kind -> 'detail' -> 'record' ->> 'id' = $1",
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

fn accept_gated(store: &PostgresStore, task: i64, rev: i64, cand: &str, scens: i64) {
    let rec = json!({"type": "task.gated", "id": task, "revision": rev, "verdict": "accepted", "base": "b1", "candidate": cand, "scenarios": scens});
    store.integrator_record(&rec).unwrap();
}

#[test]
fn control_fold_reconfigure_residents_cancel_and_lock_contract() {
    // Dedicated database so database-scoped L1 (1399957337) never contends with sibling tests
    // when `mission_close(..., "dropped", ...)` acquires L1.
    let db = spawn_postgres::testing::TestDatabase::new("ctrl_fold");
    let store = db.store();
    let mut client = postgres::Client::connect(db.url(), postgres::NoTls).unwrap();

    let m = store
        .mission_add("core", &json!(["/srv/a.git"]), "human")
        .unwrap();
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
    let labels = ["os:linux".into(), "gpu:a100".into(), "os:linux".into()];
    store
        .mission_configure(
            m,
            Some("/scenarios"),
            "review",
            Some(&json!({"minutes": 90, "tool_calls": 400})),
            None,
            &labels,
        )
        .unwrap();
    assert_eq!(
        store
            .mission_reconfigure(m, &json!({"budget": {"tool_calls": 600}}))
            .unwrap()["after"]["budget"],
        json!({"minutes": 90, "tool_calls": 600})
    );
    assert!(
        store
            .mission_reconfigure(m, &json!({"budget": null}))
            .unwrap()["after"]["budget"]
            .is_null()
    );

    // Gate needs a local source (remote URLs refused without recording).
    let remote = store
        .mission_add("remote", &json!(["https://example.com/repo.git"]), "human")
        .unwrap();
    let ev_cnt = |c: &mut Client| -> i64 {
        c.query_one("select count(*) from spawn_events", &[])
            .unwrap()
            .get(0)
    };
    let before = ev_cnt(&mut client);
    assert!(
        store
            .mission_configure(remote, Some("/scenarios"), "gate", None, None, &[])
            .is_err()
    );
    assert_eq!(before, ev_cnt(&mut client));

    // Resident lifecycle & retirement cancels unlanded work once.
    store.resident_propose("alpha", "owns alpha").unwrap();
    store.resident_approve("alpha").unwrap();
    let t_res = store
        .task_assign(m, "resident", "alpha", "resident brief", "default")
        .unwrap();
    store.task_delivered(t_res, 1).unwrap();
    store.resident_retire("alpha").unwrap();
    assert_eq!(
        (
            task_state(&mut client, t_res).as_str(),
            cancelled_records(&mut client, t_res)
        ),
        ("cancelled", 1)
    );

    assert_unfinished_close_disk_and_lock(&store, db.url(), &mut client, m);
    fold_stable(&mut client, "after fold/resident/close/host_disk");
}

fn assert_unfinished_close_disk_and_lock(
    store: &PostgresStore,
    db_url: &str,
    client: &mut Client,
    m: i64,
) {
    let t_open = store
        .task_assign(m, "ephemeral", "w_open", "brief", "default")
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

    store.mission_close(m, "dropped", "done").unwrap();
    assert_eq!(
        (
            task_state(client, t_open).as_str(),
            cancelled_records(client, t_open)
        ),
        ("cancelled", 1)
    );
    assert_eq!(
        store
            .task_stages(t_open)
            .unwrap()
            .as_array()
            .unwrap()
            .last()
            .unwrap()["stage"],
        "cancelled"
    );

    assert_eq!(store.host_disk().unwrap(), json!([]));
    let disk = json!({"type": "host.disk", "label": "workspace", "path": "/ws", "state": "low", "free_bytes": 10, "warn_bytes": 20, "floor_bytes": 2});
    store.host_record(&disk).unwrap();
    assert_eq!(store.host_disk().unwrap().as_array().unwrap().len(), 1);

    let second = PostgresStore::connect_with_options(
        db_url,
        &spawn_postgres::testing::test_connect_options(),
    )
    .unwrap();
    assert!(store.integrator_lock("int-a").unwrap() && !second.integrator_lock("int-b").unwrap());
}

#[test]
fn control_gate_verdicts_landings_halts_and_faults_contract() {
    // Dedicated database so database-scoped L1 (1399957337) never contends with sibling tests
    // during `landing_hold` and `mission_close(..., "dropped", ...)`.
    let db = spawn_postgres::testing::TestDatabase::new("ctrl_gate");
    let store = db.store();
    let mut client = postgres::Client::connect(db.url(), postgres::NoTls).unwrap();

    let m1 = gate_mission(&store, "m1", "/srv/shared.git", "gate");
    let m2 = gate_mission(&store, "m2", "/srv/shared.git", "gate");
    client
        .execute(
            "update mission_missions set baseline = 'b1' where id in ($1, $2)",
            &[&m1, &m2],
        )
        .unwrap();

    // Metric-only rejection does not increment gate_rejections toward halt.
    let t1 = deliver_and_report(&store, m1, "w1");
    store.integrator_record(&json!({"type": "task.gated", "id": t1, "revision": 0, "verdict": "rejected", "base": "b1", "candidate": "c1", "reason": "slower", "metric_only": true})).unwrap();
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
    for rec in [
        json!({"type": "task.gated", "id": t1, "revision": 1, "verdict": "host_fault", "base": "b1", "candidate": "c2",
            "scenarios": 7, "reason": "conn refused", "log": "err", "evidence": "failures",
            "failures": [{"test": "a", "message": "refused", "class": "connection"}], "host_faults": 1, "backoff_ms": 60_000, "escalate": false}),
        json!({"type": "task.gated", "id": t1, "revision": 1, "verdict": "host_fault", "base": "b1", "candidate": "c2",
            "scenarios": 7, "reason": "base disagrees", "log": "err", "evidence": "base_disagrees", "scenario": "011.sh",
            "exits": [1, 0], "setup_s": 10, "host_faults": 1, "backoff_ms": 300_000, "escalate": false, "base_disagrees": 1, "alert": true}),
    ] {
        store.integrator_record(&rec).unwrap();
    }
    assert_eq!(task_state(&mut client, t1), "reported");

    // Gate acceptance -> landing -> moves baseline of every mission on matching `from`.
    accept_gated(&store, t1, 1, "c2", 7);
    assert_eq!(task_state(&mut client, t1), "landing");
    store
        .integrator_record(&json!({"type": "task.landed", "id": t1, "from": "b1", "to": "c2"}))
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

    assert_close_landing_and_push(&store, &mut client);
    fold_stable(&mut client, "after gate/landing/close/push");
}

fn assert_close_landing_and_push(store: &PostgresStore, client: &mut Client) {
    let m_done = gate_mission(store, "done_m", "/srv/done.git", "review");
    let t_done = deliver_and_report(store, m_done, "wd");
    store.task_review(t_done, true, "", None).unwrap();
    accept_gated(store, t_done, 0, "c1", 1);
    store.mission_close(m_done, "done", "complete").unwrap();
    assert_eq!(task_state(client, t_done), "landing");
    for i in 0..3 {
        let _hold = (i == 0).then(|| store.landing_hold(t_done).unwrap().expect("landing hold"));
        store.integrator_record(&json!({"type": "task.gated", "id": t_done, "revision": 0, "verdict": "stale", "base": "b1", "candidate": "c1", "reason": "moved"})).unwrap();
    }
    assert_eq!(task_state(client, t_done), "cancelled");

    let m_drop = gate_mission(store, "drop_m", "/srv/drop.git", "review");
    let t_drop = deliver_and_report(store, m_drop, "wdr");
    store.task_review(t_drop, true, "", None).unwrap();
    accept_gated(store, t_drop, 0, "c1", 1);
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

    let head = "e".repeat(40);
    let req = store
        .source_push_request(
            "/srv/shared.git",
            &head,
            &format!("refs/spawn-owner/{head}"),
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
    store.integrator_record(&json!({"type": "source.moved", "source": "/srv/shared.git", "from": "c2", "to": head, "request": req})).unwrap();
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
fn control_objective_workers_and_history_contract() {
    let (store, schema) = store("ctrl_obj");
    let mut client = admin(&schema);

    store.resident_propose("rsi", "objectives").unwrap();
    store.resident_approve("rsi").unwrap();
    let m = store
        .mission_add("rsi-obj", &json!(["/srv/obj.git"]), "human")
        .unwrap();
    let cfg = |w: i32| json!({"backlog": "/obj/backlog.md", "resident": "rsi", "workers": w});
    for bad in [0, 129] {
        assert!(
            store
                .mission_configure(m, Some("/scenarios"), "gate", None, Some(&cfg(bad)), &[])
                .is_err()
        );
    }
    store
        .mission_configure(m, Some("/scenarios"), "gate", None, Some(&cfg(2)), &[])
        .unwrap();

    let t1 = store
        .objective_assign(m, 10, Some("/s/010.sh"), "Obj 10")
        .unwrap();
    let t2 = store
        .objective_assign(m, 11, Some("/s/011.sh"), "Obj 11")
        .unwrap();
    assert_ne!(t1, t2);
    assert!(
        store
            .objective_assign(m, 12, Some("/s/012.sh"), "Obj 12")
            .is_err()
    );
    store.task_delivered(t1, 1).unwrap();
    store.task_reported(t1, "done").unwrap();
    store.integrator_record(&json!({"type": "task.gated", "id": t1, "revision": 0, "verdict": "rejected", "base": "b1", "candidate": "c1", "reason": "scenario failed"})).unwrap();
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
    assert_eq!(
        (&hist[0]["task"], &hist[0]["verdict"]),
        (&json!(t1), &json!("rejected"))
    );
    fold_stable(&mut client, "after objective workers");
}

#[test]
fn landing_late_gated_without_l1_cannot_escape_or_enable_cancel() {
    // Dedicated database so database-scoped L1 (1399957337) never contends with sibling tests.
    let db = spawn_postgres::testing::TestDatabase::new("ctrl_land_race");
    let store = db.store();
    let mut client = postgres::Client::connect(db.url(), postgres::NoTls).unwrap();
    let lander = PostgresStore::connect_with_options(
        db.url(),
        &spawn_postgres::testing::test_connect_options(),
    )
    .unwrap();

    let m = gate_mission(&store, "land_race", "/srv/land_race.git", "gate");
    let t = deliver_and_report(&store, m, "w_land");
    let acc_ev = store
        .integrator_record(&json!({
            "type": "task.gated", "id": t, "revision": 0, "verdict": "accepted",
            "base": "b1", "candidate": "c1", "scenarios": 1,
        }))
        .unwrap();
    assert_eq!(task_state(&mut client, t), "landing");

    // Step 3: lander acquires L1 (`spawn_landing_hold`) and pushes.
    let hold = lander
        .landing_hold(t)
        .unwrap()
        .expect("lander must acquire L1 for landing task");

    let gated_count = |c: &mut Client| -> i64 {
        c.query_one(
            "select count(*) from spawn_events where session_id = 'session_control' \
             and event_name = 'control.recorded' and kind -> 'detail' -> 'record' ->> 'type' = 'task.gated' \
             and kind -> 'detail' -> 'record' ->> 'id' = $1",
            &[&t.to_string()],
        )
        .unwrap()
        .get(0)
    };
    assert_eq!(gated_count(&mut client), 1);

    // Step 4: late/duplicate `task.gated` without L1 must be idempotently ignored,
    // never moving `landing -> revise` (or `reported`) behind the active lander.
    for late in [
        json!({"type": "task.gated", "id": t, "revision": 0, "verdict": "rejected", "base": "b1", "candidate": "c1", "reason": "late reject"}),
        json!({"type": "task.gated", "id": t, "revision": 0, "verdict": "conflict", "base": "b1", "reason": "late conflict"}),
        json!({"type": "task.gated", "id": t, "revision": 0, "verdict": "stale", "base": "b1", "candidate": "c1", "reason": "late stale"}),
        json!({"type": "task.gated", "id": t, "revision": 99, "verdict": "rejected", "base": "b1", "reason": "wrong rev"}),
    ] {
        let returned = store.integrator_record(&late).unwrap();
        assert_eq!(
            returned, acc_ev,
            "late gated without L1 must idempotently return accepted event: {late}"
        );
        assert_eq!(
            task_state(&mut client, t),
            "landing",
            "task must stay landing after {late}"
        );
    }
    // Even with L1, a stale-revision verdict on a landing task is idempotently ignored.
    let wrong_rev = lander
        .integrator_record(&json!({
            "type": "task.gated", "id": t, "revision": 99, "verdict": "stale",
            "base": "b1", "candidate": "c1", "reason": "stale rev",
        }))
        .unwrap();
    assert_eq!(wrong_rev, acc_ev);
    assert_eq!(
        (
            task_state(&mut client, t).as_str(),
            gated_count(&mut client)
        ),
        ("landing", 1)
    );

    // Step 5: normal cancel and L1-blocked abort-landing both fail while lander holds L1.
    assert!(
        store.task_cancel(t).is_err(),
        "normal cancel must not cancel a landing task"
    );
    assert!(
        store.task_abort_landing(t, Some("op")).is_err(),
        "abort-landing must fail with 55P03 while lander holds L1"
    );
    assert_eq!(task_state(&mut client, t), "landing");

    // Step 6: lander holding L1 CAN leave landing at current revision (stale -> reported,
    // or upstream/Graft rejected -> revise), and abort-landing succeeds once L1 is released.
    lander
        .integrator_record(&json!({
            "type": "task.gated", "id": t, "revision": 0, "verdict": "stale",
            "base": "b1", "candidate": "c1", "reason": "main moved",
        }))
        .unwrap();
    assert_eq!(task_state(&mut client, t), "reported");
    drop(hold);

    accept_gated(&store, t, 0, "c2", 1);
    assert_eq!(task_state(&mut client, t), "landing");
    let hold2 = lander.landing_hold(t).unwrap().expect("re-acquire L1");
    lander
        .integrator_record(&json!({
            "type": "task.gated", "id": t, "revision": 0, "verdict": "rejected",
            "base": "b1", "candidate": "c2", "reason": "upstream PR checks failed", "note": "ci red",
        }))
        .unwrap();
    assert_eq!(task_state(&mut client, t), "revise");
    drop(hold2);

    store.task_delivered(t, 2).unwrap();
    assert!(store.task_reported(t, "rev1").unwrap());
    accept_gated(&store, t, 1, "c3", 1);
    assert_eq!(task_state(&mut client, t), "landing");
    store.task_abort_landing(t, Some("op")).unwrap();
    assert_eq!(task_state(&mut client, t), "cancelled");
    fold_stable(&mut client, "after landing late gated race");
}

#[test]
fn landing_hold_releases_l1_when_sql_fails_after_acquire() {
    // Dedicated database so database-scoped L1 (1399957337) never contends with sibling tests.
    let db = spawn_postgres::testing::TestDatabase::new("l1_leak");
    let store = db.store();
    let connect_client = || postgres::Client::connect(db.url(), postgres::NoTls).unwrap();
    let mut inspect = connect_client();
    let mut blocker = connect_client();
    let mut lock_client = connect_client();

    let m = gate_mission(&store, "l1_leak", "/srv/l1_leak.git", "gate");
    let t_reported = deliver_and_report(&store, m, "w_reported");
    let t_landing = deliver_and_report(&store, m, "w_landing");
    accept_gated(&store, t_landing, 0, "c1", 1);
    assert_eq!(task_state(&mut inspect, t_landing), "landing");

    let l1_holders = |c: &mut Client| -> i64 {
        c.query_one(
            "select count(*) from pg_locks \
             where database = (select oid from pg_database where datname = current_database()) \
               and locktype = 'advisory' and granted \
               and classid = 0 and objid = 1399957337 and objsubid = 1",
            &[],
        )
        .unwrap()
        .get(0)
    };

    // Hold the mission's L2 lock on `blocker` so `spawn_landing_hold(t_reported)` acquires L1
    // first and then fails inside the false-branch `pg_advisory_xact_lock(1399957402, ...)`.
    blocker.batch_execute("begin").unwrap();
    blocker
        .execute(
            "select pg_advisory_xact_lock(1399957402, spawn_mission_lock_key($1))",
            &[&m],
        )
        .unwrap();

    // Case 1: SQLSTATE 55P03 (lock_timeout) inside `spawn_landing_hold` after acquiring L1.
    lock_client
        .batch_execute("set lock_timeout = '80ms'")
        .unwrap();
    let err = lock_client
        .query_one("select spawn_landing_hold($1)", &[&t_reported])
        .expect_err("lock_timeout must fail spawn_landing_hold");
    assert_eq!(
        err.code().map(postgres::error::SqlState::code),
        Some("55P03"),
        "expected 55P03 lock_timeout, got {err}"
    );
    assert_eq!(
        l1_holders(&mut inspect),
        0,
        "L1 advisory lock must not leak after 55P03 inside spawn_landing_hold"
    );

    // Case 2: SQLSTATE 57014 (statement_timeout / query_canceled) through `PostgresStore::landing_hold`.
    let lander = PostgresStore::connect_with_options(
        db.url(),
        &spawn_postgres::ConnectOptions {
            statement_timeout: Some(std::time::Duration::from_millis(80)),
            ..spawn_postgres::testing::test_connect_options()
        },
    )
    .unwrap();
    let store_err = lander
        .landing_hold(t_reported)
        .expect_err("statement_timeout must fail landing_hold");
    assert!(
        store_err.to_string().contains("statement timeout")
            || store_err.to_string().contains("57014"),
        "expected statement_timeout error, got {store_err}"
    );
    assert_eq!(
        l1_holders(&mut inspect),
        0,
        "L1 advisory lock must not leak after statement_timeout inside landing_hold"
    );

    blocker.batch_execute("rollback").unwrap();

    // Another connection must immediately acquire L1 without hitting 55P03.
    let other = PostgresStore::connect_with_options(
        db.url(),
        &spawn_postgres::testing::test_connect_options(),
    )
    .unwrap();
    let hold = other
        .landing_hold(t_landing)
        .unwrap()
        .expect("other connection must acquire L1 immediately after failed hold");
    assert_eq!(l1_holders(&mut inspect), 1);
    drop(hold);
    assert_eq!(l1_holders(&mut inspect), 0);

    // `task_abort_landing` (which uses non-blocking `pg_try_advisory_xact_lock(1399957337)`)
    // also succeeds immediately once L1 is free.
    store
        .task_abort_landing(t_landing, Some("op"))
        .expect("abort-landing must not fail with 55P03 when L1 is free");
    assert_eq!(task_state(&mut inspect, t_landing), "cancelled");
}

#[test]
fn task_release_takes_topo_mission_and_session_locks_before_row_lock() {
    let (store, schema) = store("ctrl_task_release_lock_order");
    let mission = store
        .mission_add("release", &json!(["/srv/a.git"]), "human")
        .unwrap();
    let task = deliver_and_report(&store, mission, "agent_w");
    let mut client = admin(&schema);
    client
        .execute(
            "update mission_tasks set gate_parked_pushed = $2, gate_load_sensitive_pushed = $2,
                    gate_load_sensitive_scenarios = '[\"099.sh\", \"046.sh\"]'::jsonb where id = $1",
            &[&task, &"a1"],
        )
        .unwrap();

    let release_store = schema.store();

    // Hold the schema's shared-topology lock exclusively. task_release must
    // queue on TOPO before it takes the task row lock (and before L2/L3).
    client.batch_execute("begin").unwrap();
    client
        .execute(
            "select pg_advisory_xact_lock(1399957405, hashtext(current_schema()))",
            &[],
        )
        .unwrap();

    let handle = std::thread::spawn(move || release_store.task_release(task, "human", "release"));
    let mut waiting = false;
    for _ in 0..200 {
        let count: i64 = client
            .query_one(
                "select count(*) from pg_locks l
                  where l.locktype = 'advisory' and not l.granted
                    and l.classid::bigint = 1399957405
                    and l.objid::bigint = (hashtext(current_schema())::bigint & 4294967295)",
                &[],
            )
            .unwrap()
            .get(0);
        if count > 0 {
            waiting = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        waiting,
        "task_release must wait on the TOPO lock before taking the row lock"
    );

    // The task row is still free while task_release is blocked on TOPO.
    client
        .batch_execute("set local lock_timeout = '500ms'")
        .unwrap();
    client
        .execute(
            "update mission_tasks set updated_at_ms = updated_at_ms where id = $1",
            &[&task],
        )
        .unwrap();
    client.batch_execute("commit").unwrap();

    let released = handle
        .join()
        .expect("task_release thread")
        .expect("task_release succeeds after TOPO is released");
    assert_eq!(released["task"], json!(task));
    assert_eq!(released["pushed"], json!("a1"));
    assert_eq!(released["scenarios"], json!(["099.sh", "046.sh"]));
    assert!(released["event"].as_i64().expect("event id") > 0);
    let cleared: Value = client
        .query_one(
            "select jsonb_build_object('parked', gate_parked_pushed,
                    'sensitive', gate_load_sensitive_pushed,
                    'scenarios', gate_load_sensitive_scenarios)
               from mission_tasks where id = $1",
            &[&task],
        )
        .unwrap()
        .get(0);
    assert_eq!(
        cleared,
        json!({"parked": null, "sensitive": null, "scenarios": null})
    );
}
