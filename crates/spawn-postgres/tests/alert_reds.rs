//! Consolidated alert-reds & message-acks contract matrix (objectives 046/541):
//! `source_main_red` ledger & multi-scenario reaping, `host_fault_streak` trailing-run reset &
//! mission partitioning, mission close/ungated/gate-clearing reaping + refold parity, and
//! `record_ack` / `record_report_answer` once-only & open-alert guardrails.

use postgres::Client;
use serde_json::{Value, json};
use spawn_postgres::{AckRecord, PostgresStore};

mod common;
use common::{admin, store};

const SRC: &str = "/data01/spawn-alert-reds-probe";
const MAIN_A: &str = "6d8e10cbc0000000000000000000000000000000";
const MAIN_B: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn reported(store: &PostgresStore, m: i64, w: &str) -> i64 {
    let t = store
        .task_assign(m, "ephemeral", w, "brief", "default")
        .unwrap();
    store.task_delivered(t, 1).unwrap();
    assert!(store.task_reported(t, "done").unwrap());
    t
}

fn failures(n: usize) -> Value {
    json!((0..n).map(|i| json!({"test": format!("t::case_{i:02}"), "message": "long", "class": "Class::Work"})).collect::<Vec<_>>())
}

fn main_red(
    store: &PostgresStore,
    src: &str,
    main: &str,
    scen: &str,
    n: usize,
    task: i64,
    m: i64,
) -> i64 {
    store.integrator_record(&json!({"type": "source.main_red", "source": src, "main": main, "scenario": scen, "runs": "1", "failures": failures(n), "task": task, "mission": m})).unwrap()
}

fn host_fault(store: &PostgresStore, task: i64, ev: &str) {
    let mut r = json!({"type": "task.gated", "id": task, "revision": 0, "verdict": "host_fault", "base": "b1", "scenario": "check-s.sh", "evidence": ev, "reason": "fault", "backoff_ms": 0, "escalate": false});
    if ev == "main_red" {
        r["fact"] = json!({"on": "main", "scenario": "check-s.sh", "failures": [{"test": "t::0", "class": "Class::Work"}]});
    }
    store.integrator_record(&r).unwrap();
}

#[test]
fn source_reds_multi_scenario_green_reap_and_mission_lifecycle_reaping() {
    let (store, schema) = store("alert_reds_lifecycle");
    let mut client = admin(&schema);
    let m1 = store.mission_add("red1", &json!([SRC]), "human").unwrap();
    store
        .mission_configure(m1, Some("/s"), "gate", None, None, &[])
        .unwrap();
    let t1 = store
        .task_assign(m1, "ephemeral", "w1", "b", "default")
        .unwrap();

    // 21 failures bounded to 10 names; two scenarios on one source keep both rows; green deletes only one.
    let ev1 = main_red(&store, SRC, MAIN_A, "check-a.sh", 21, t1, m1);
    main_red(&store, SRC, MAIN_A, "check-b.sh", 2, t1, m1);
    let reds = store.alert_source_reds().unwrap()["reds"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(reds.len(), 2);
    assert_eq!(
        (&reds[0]["event"], &reds[0]["failure_count"]),
        (&json!(ev1), &json!(21))
    );
    assert_eq!(reds[0]["failure_names"].as_array().unwrap().len(), 5);

    // Green on check-a.sh keeps check-b.sh; green on check-b.sh clears the source.
    store.integrator_record(&json!({"type": "source.main_green", "source": SRC, "main": MAIN_A, "scenario": "check-a.sh", "runs": "1"})).unwrap();
    assert_eq!(
        store.alert_source_reds().unwrap()["reds"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    store.integrator_record(&json!({"type": "source.main_green", "source": SRC, "main": MAIN_A, "scenario": "check-b.sh", "runs": "1"})).unwrap();
    assert!(
        store.alert_source_reds().unwrap()["reds"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // Two gated missions sharing SRC: closing one keeps red, closing the last reaps it and survives refold.
    let m2 = store.mission_add("red2", &json!([SRC]), "human").unwrap();
    store
        .mission_configure(m2, Some("/s"), "gate", None, None, &[])
        .unwrap();
    main_red(&store, SRC, MAIN_B, "check-a.sh", 1, t1, m1);
    store.mission_close(m2, "done", "ok").unwrap();
    assert_eq!(
        store.alert_source_reds().unwrap()["reds"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Clearing the gate on m1 reaps the red ledger even while mission stays active.
    store
        .mission_configure(m1, None, "review", None, None, &[])
        .unwrap();
    assert!(
        store.alert_source_reds().unwrap()["reds"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .mission_blockers()
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["main_red"].is_null())
    );
    client
        .batch_execute("select spawn_control_refold()")
        .unwrap();
    assert!(
        store.alert_source_reds().unwrap()["reds"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // Continuing reported task on a closed mission keeps red until task lands.
    let m3 = store.mission_add("red3", &json!([SRC]), "human").unwrap();
    store
        .mission_configure(m3, Some("/s"), "gate", None, None, &[])
        .unwrap();
    let t3 = reported(&store, m3, "w3");
    main_red(&store, SRC, MAIN_B, "check-c.sh", 1, t3, m3);
    store.mission_close(m3, "done", "closing").unwrap();
    assert_eq!(
        store.alert_source_reds().unwrap()["reds"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    store.integrator_record(&json!({"type": "task.gated", "id": t3, "revision": 0, "verdict": "accepted", "base": MAIN_A, "candidate": MAIN_B})).unwrap();
    store
        .integrator_record(&json!({"type": "task.landed", "id": t3, "from": MAIN_A, "to": MAIN_B}))
        .unwrap();
    assert!(
        store.alert_source_reds().unwrap()["reds"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn host_fault_streaks_reconstruct_trailing_run_partition_and_exclude_closed() {
    let (store, schema) = store("alert_reds_streaks");
    let mut db = admin(&schema);
    let legacy_sql = r"
with gated as (
  select e.id as event_id, e.recorded_at_ms as at_ms, k.mission_id as mission,
         e.kind -> 'detail' -> 'record' ->> 'id' as task_id,
         e.kind -> 'detail' -> 'record' ->> 'verdict' as verdict,
         e.kind -> 'detail' -> 'record' ->> 'evidence' as evidence
    from spawn_events e join mission_tasks k on k.id::text = e.kind -> 'detail' -> 'record' ->> 'id'
    join mission_missions m on m.id = k.mission_id
   where e.session_id = 'session_control' and e.event_name = 'control.recorded'
     and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.gated' and m.state in ('open', 'active')
), numbered as (
  select g.*, sum(case when g.verdict is distinct from 'host_fault' then 1 else 0 end)
                over (partition by g.mission order by g.event_id rows between unbounded preceding and current row) as segment
    from gated g
), runs as (
  select mission, segment, count(*) as count, min(event_id) as first_event, max(event_id) as last_event,
         min(at_ms) as first_ms, max(at_ms) as last_ms,
         count(*) filter (where evidence = 'main_red') as main_reds,
         count(*) filter (where evidence is distinct from 'main_red') as other_host_faults,
         jsonb_agg(distinct task_id order by task_id) as task_ids
    from numbered where verdict = 'host_fault' group by mission, segment
)
select jsonb_build_object('streaks', coalesce((
  select jsonb_agg(jsonb_build_object(
           'mission', r.mission, 'count', r.count, 'first_event', r.first_event, 'last_event', r.last_event,
           'first_ms', r.first_ms, 'last_ms', r.last_ms, 'main_reds', r.main_reds,
           'other_host_faults', r.other_host_faults, 'task_ids', r.task_ids) order by r.mission)
    from runs r where r.last_event = (select max(g.event_id) from gated g where g.mission = r.mission)), '[]'::jsonb))";
    let assert_legacy_eq = |db: &mut Client| -> Value {
        let got = store.alert_host_fault_streaks().unwrap();
        let legacy: Value = db.query_one(legacy_sql, &[]).unwrap().get(0);
        assert_eq!(got, legacy, "HOST_FAULT_STREAKS matches legacy SQL");
        got
    };

    assert_eq!(assert_legacy_eq(&mut db), json!({"streaks": []}));

    let m1 = store.mission_add("m1", &json!([SRC]), "human").unwrap();
    store
        .mission_configure(m1, Some("/s"), "gate", None, None, &[])
        .unwrap();
    let m2 = store
        .mission_add("m2", &json!(["/data01/other"]), "human")
        .unwrap();
    store
        .mission_configure(m2, Some("/s"), "gate", None, None, &[])
        .unwrap();

    let (t1, t1c, t2) = (
        reported(&store, m1, "w1"),
        reported(&store, m1, "w1c"),
        reported(&store, m2, "w2"),
    );
    host_fault(&store, t1, "cannot_judge");
    host_fault(&store, t1c, "main_red");
    host_fault(&store, t2, "cannot_judge");
    let rows = assert_legacy_eq(&mut db);
    let by_m = |id: i64| {
        rows["streaks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["mission"] == id)
            .cloned()
    };
    let s1 = by_m(m1).unwrap();
    assert_eq!(
        (&s1["count"], &s1["main_reds"], &s1["other_host_faults"]),
        (&json!(2), &json!(1), &json!(1))
    );
    let mut expected_tasks = [t1.to_string(), t1c.to_string()];
    expected_tasks.sort();
    assert_eq!(s1["task_ids"], json!(expected_tasks));
    assert_eq!(by_m(m2).unwrap()["count"], 1);

    // Real verdict resets m1's trailing run (0 active streak on m1); closing m2 excludes it.
    store.integrator_record(&json!({"type": "task.gated", "id": t1, "revision": 0, "verdict": "rejected", "base": "b1", "note": "fix"})).unwrap();
    assert_eq!(
        assert_legacy_eq(&mut db)["streaks"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let t1b = reported(&store, m1, "w1b");
    host_fault(&store, t1b, "cannot_judge");
    store.mission_close(m2, "done", "closed").unwrap();

    let after = assert_legacy_eq(&mut db);
    let arr = after["streaks"].as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(
        (&arr[0]["mission"], &arr[0]["count"]),
        (&json!(m1), &json!(1))
    );
}

#[test]
fn acks_and_report_answers_record_once_and_refuse_open_operational_alerts() {
    let (store, schema) = store("acks_matrix");
    let mut client = admin(&schema);
    let mk_cmd = |c: &mut Client, agent: &str, key: &str, action: &Value| -> i64 {
        let sess = agent.replacen("agent_", "session_", 1);
        c.query_one("insert into spawn_commands (principal,idempotency_key,agent_id,session_id,action,state,succeeded,error,created_at_ms,finished_at_ms) values ('bb',$1,$2,$3,$4,'finished',true,null,spawn_now_ms(),spawn_now_ms()) returning id", &[&key, &agent, &sess, action]).unwrap().get(0)
    };
    let input = json!({"type": "input", "text": "please"});
    let mine = mk_cmd(&mut client, "agent_worker_a_1", "bb-1", &input);
    let theirs = mk_cmd(&mut client, "agent_worker_b_2", "bb-2", &input);
    let key_cmd = mk_cmd(
        &mut client,
        "agent_worker_a_1",
        "bb-3",
        &json!({"type": "key", "key": "enter"}),
    );
    let delivery = mk_cmd(
        &mut client,
        "agent_worker_a_1",
        "deliver-9-0",
        &json!({"type": "start", "prompt": "Task 9"}),
    );

    assert_eq!(
        store
            .record_ack("agent_worker_a_1", mine, "done", None)
            .unwrap(),
        AckRecord::Recorded {
            session_id: "session_worker_a_1".into()
        }
    );
    assert_eq!(
        store
            .record_ack("agent_worker_a_1", mine, "declined", Some("late"))
            .unwrap(),
        AckRecord::Answered
    );
    for (id, why) in [
        (theirs, "not this pane's session"),
        (999_999, "no message"),
        (key_cmd, "types nothing"),
        (delivery, "report answers it"),
    ] {
        assert!(
            matches!(store.record_ack("agent_worker_a_1", id, "done", None).unwrap(), AckRecord::Refused(m) if m.contains(why))
        );
    }

    // Report answer records once on typed delivery.
    client.execute("insert into spawn_events (agent_id,session_id,execution_id,source,source_event_id,kind,session_seq,recorded_at_ms) values ('agent_worker_a_1','session_worker_a_1',null,'bridge','cmd_'||$1::bigint||':message',jsonb_build_object('name','message.typed','detail',jsonb_build_object('command_id',$1::bigint)),(select coalesce(max(session_seq),0)+1 from spawn_events where session_id='session_worker_a_1'),spawn_now_ms())", &[&delivery]).unwrap();
    assert!(matches!(
        store.record_report_answer(delivery, "done", None).unwrap(),
        AckRecord::Recorded { .. }
    ));
    assert_eq!(
        store.record_report_answer(delivery, "done", None).unwrap(),
        AckRecord::Answered
    );

    // Open operational alert blocks ack 'done' naming that alert until cleared.
    let fired_id: i64 = client.query_one("select spawn_alert_record($1)", &[&json!({"type": "alert.fired", "key": "task_stalled:77", "kind": "task_stalled", "subject": "task #77", "evidence": {"task": 77}, "text": "stalled", "notice": false})]).unwrap().get(0);
    let alert_cmd = mk_cmd(
        &mut client,
        "agent_worker_a_1",
        "alert-77",
        &json!({"type": "input", "text": "[task_stalled] task #77", "tags": [format!("host op-alert-{fired_id}-deadbeef")]}),
    );
    assert!(matches!(
        store
            .record_ack("agent_worker_a_1", alert_cmd, "done", None)
            .unwrap(),
        AckRecord::Refused(_)
    ));
    client.query_one("select spawn_alert_record($1)", &[&json!({"type": "alert.cleared", "key": "task_stalled:77", "kind": "task_stalled", "subject": "task #77"})]).unwrap();
    assert!(matches!(
        store
            .record_ack("agent_worker_a_1", alert_cmd, "done", None)
            .unwrap(),
        AckRecord::Recorded { .. }
    ));
}
