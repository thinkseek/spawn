//! Scorecard store contract matrix (`scorecard_facts`, `database_now_ms`, `first_deploy_finished_ms`,
//! `scorecard_undeployed_missions`, incremental kept-facts overlap & in-place restore invalidation,
//! reader RBAC, and O(new) buffer-count scaling guard).

use postgres::Client;
use serde_json::{Value, json};
use spawn_postgres::testing::SCORECARD_FACTS_SINCE;
use spawn_postgres::{ConnectOptions, PostgresStore, role_url_with_passfile};

mod common;
use common::{admin, schema_url, store};

fn record(client: &mut Client, at: i64, rec: &Value) {
    client.execute(
        "insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id, kind, session_seq, recorded_at_ms) \
         values ('agent_control','session_control',null,'control',null,jsonb_build_object('name','control.recorded','detail',jsonb_build_object('record',$1::jsonb)), \
                 (select coalesce(max(session_seq),0)+1 from spawn_events where session_id='session_control'), $2)",
        &[rec, &at],
    ).unwrap();
}

fn cmd(
    client: &mut Client,
    principal: &str,
    key: &str,
    action: &Value,
    ok: Option<bool>,
    err: Option<&str>,
    created: i64,
) {
    let state = if ok.is_some() { "finished" } else { "pending" };
    let fin = ok.map(|_| created + 50);
    client.execute(
        "insert into spawn_commands (principal,idempotency_key,agent_id,session_id,action,state,succeeded,error,created_at_ms,finished_at_ms) \
         values ($1,$2,'agent_resident_r1','session_resident_r1',$3,$4,$5,$6,$7,$8)",
        &[&principal, &key, action, &state, &ok, &err, &created, &fin],
    ).unwrap();
}

fn by_type<'a>(facts: &'a Value, kind: &str) -> Vec<&'a Value> {
    facts["control"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["type"] == kind)
        .collect()
}

fn seed_scorecard_control_and_commands(client: &mut Client) {
    let log = "| stage gate passed 120ms build\n  | stage gate accepted 600000ms total  \n! note";
    for (at, rec) in [
        (
            1000,
            json!({"type": "mission.added", "id": 1, "text": "m", "origin": "human", "sources": []}),
        ),
        (
            1000,
            json!({"type": "mission.configured", "id": 1, "gate": "/g", "accept": "gate", "budget": null, "objectives": null}),
        ),
        (
            2000,
            json!({"type": "task.assigned", "id": 4, "mission_id": 1, "kind": "resident", "agent_id": "agent_resident_r1", "session_id": "session_resident_r1", "brief": "Objective 11", "created_by": "spawn-integrate", "objective": 11, "model": "default"}),
        ),
        (
            3000,
            json!({"type": "task.reported", "id": 4, "report": "long", "commit": null}),
        ),
        (
            4000,
            json!({"type": "task.gated", "id": 4, "verdict": "accepted", "log": log}),
        ),
        (
            5000,
            json!({"type": "task.gated", "id": 4, "verdict": "accepted", "gate_ms": 1234, "log": "| stage gate accepted 5ms total"}),
        ),
        (
            6000,
            json!({"type": "task.cancelled", "id": 4, "by": "human"}),
        ),
        (
            7000,
            json!({"type": "deploy.finished", "ok": false, "head": "a".repeat(40), "by": "landing", "reason": "fail"}),
        ),
        (
            8000,
            json!({"type": "task.landed", "id": 4, "from": "a", "to": "b"}),
        ),
    ] {
        record(client, at, &rec);
    }
    let start = json!({"type": "start", "engine": "claude", "prompt": "Task #6"});
    let digest = json!({"type": "input", "text": "stalled", "tags": ["session_resident_r1 stall-9-activity-1", "s report-12-0"]});
    cmd(
        client,
        "human",
        "board-1",
        &json!({"type": "input", "text": "x"}),
        Some(true),
        None,
        100,
    );
    cmd(
        client,
        "spawn-dispatch",
        "deliver-6-0",
        &start,
        Some(false),
        Some("too long"),
        300,
    );
    cmd(
        client,
        "spawn-dispatch",
        "digest-a",
        &digest,
        Some(true),
        None,
        700,
    );
    cmd(
        client,
        "spawn-dispatch",
        "deliver-7-0",
        &start,
        None,
        None,
        950,
    );
}

#[test]
fn scorecard_projects_control_commands_fixed_window_deploys_and_rbac() {
    let (store, schema) = store("scorecard_projection");
    let mut client = admin(&schema);
    seed_scorecard_control_and_commands(&mut client);

    let facts = store.scorecard_facts(8000).unwrap();
    let md5: String = client
        .query_one("select md5('Objective 11')", &[])
        .unwrap()
        .get(0);
    assert_eq!(by_type(&facts, "task.assigned")[0]["brief"], md5);
    assert_eq!(
        (
            &by_type(&facts, "task.gated")[0]["stage_ms"],
            by_type(&facts, "task.gated")[0].get("log")
        ),
        (&json!(600_000), None)
    );
    assert_eq!(by_type(&facts, "task.gated")[1]["gate_ms"], 1234);
    assert_eq!(by_type(&facts, "task.cancelled")[0]["by"], "human");
    assert_eq!(by_type(&facts, "task.landed").len(), 0);
    assert_eq!(
        by_type(&store.scorecard_facts(8001).unwrap(), "task.landed").len(),
        1
    );
    assert_eq!(store.first_deploy_finished_ms().unwrap(), Some(7000));

    let cmds = facts["commands"].as_array().unwrap();
    let find = |k: &str| cmds.iter().find(|c| c["key"] == k).unwrap();
    assert_eq!(find("deliver-6-0")["error"], "too long");
    assert_eq!(
        find("digest-a")["stalls"],
        json!(["session_resident_r1 stall-9-activity-1"])
    );
    assert_eq!(find("deliver-7-0").get("succeeded"), None);

    // Finishing a command after window end leaves fixed window unchanged.
    client.execute("update spawn_commands set state='finished', succeeded=true, finished_at_ms=9000 where idempotency_key='deliver-7-0'", &[]).unwrap();
    let fixed = store.scorecard_facts(8000).unwrap();
    assert_eq!(
        fixed["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["key"] == "deliver-7-0")
            .unwrap()
            .get("succeeded"),
        None
    );

    // Reader login reads scorecard facts & database clock.
    let rurl = role_url_with_passfile(&schema_url(&schema), "spawn_reader", None).unwrap();
    let reader = PostgresStore::connect_with_options(&rurl, &ConnectOptions::default()).unwrap();
    assert_eq!(reader.scorecard_facts(8000).unwrap(), fixed);
    assert!(reader.database_now_ms().unwrap() > 0);
}

#[test]
fn scorecard_kept_facts_restore_invalidation_and_undeployed_missions() {
    let (store, schema) = store("scorecard_kept_restore");
    let mut client = admin(&schema);
    for n in 1..=5_i64 {
        record(
            &mut client,
            n * 100,
            &json!({"type": "task.landed", "id": n}),
        );
    }
    let init = store.scorecard_facts_with_overlap(1_000, 0).unwrap();
    assert_eq!(by_type(&init, "task.landed").len(), 5);

    // Command creation & finish each write an event; in-place restore drops stale kept facts.
    let ev0: i64 = client
        .query_one("select coalesce(max(id),0) from spawn_events", &[])
        .unwrap()
        .get(0);
    let cid: i64 = client.query_one("select out_id from spawn_submit('human','k1','agent_resident_r1','session_resident_r1','{\"type\":\"stop\"}')", &[]).unwrap().get(0);
    let ev1: i64 = client
        .query_one("select max(id) from spawn_events", &[])
        .unwrap()
        .get(0);
    assert!(ev1 > ev0);
    let done: String = client
        .query_one("select spawn_finish($1,0,false,'no')", &[&cid])
        .unwrap()
        .get(0);
    assert_eq!(done, "done");
    let ev2: i64 = client
        .query_one("select max(id) from spawn_events", &[])
        .unwrap()
        .get(0);
    assert!(ev2 > ev1);

    let now: i64 = client
        .query_one("select spawn_now_ms()", &[])
        .unwrap()
        .get(0);
    let with_cmd = store.scorecard_facts_with_overlap(now + 1000, 0).unwrap();
    assert_eq!(with_cmd["commands"].as_array().unwrap().len(), 1);

    // Simulate in-place restore rolling back control seq >= 4 and command finish.
    client
        .execute("delete from spawn_events where id > $1", &[&ev1])
        .unwrap();
    client.execute("update spawn_commands set state='pending', succeeded=null, error=null, finished_at_ms=null where id=$1", &[&cid]).unwrap();
    client
        .execute(
            "delete from spawn_events where session_id='session_control' and session_seq >= 4",
            &[],
        )
        .unwrap();
    record(&mut client, 450, &json!({"type": "task.landed", "id": 44}));
    let after = store.scorecard_facts_with_overlap(now + 2000, 0).unwrap();
    assert!(
        by_type(&after, "task.landed")
            .iter()
            .all(|f| f["id"] != 4 && f["id"] != 5)
    );
    assert!(by_type(&after, "task.landed").iter().any(|f| f["id"] == 44));
    assert_eq!(after["commands"][0].get("succeeded"), None);

    // Undeployed missions: non-spawn.git sources only.
    for (id, st, srcs) in [
        (4_i64, "active", json!(["/srv/live/missions/spawn.git"])),
        (5, "active", json!([])),
        (
            6,
            "open",
            json!(["/srv/live/missions/spawn.git.bak", "/spawn.git"]),
        ),
        (
            7,
            "done",
            json!([
                "/srv/live/missions/other.git",
                "/srv/live/missions/spawn.git"
            ]),
        ),
        (8, "done", json!(["/srv/live/missions/other.git"])),
    ] {
        client.execute("insert into mission_missions (id,text,origin,sources,state,created_at_ms,updated_at_ms) values ($1,'m','human',$2,$3,1,1)", &[&id, &srcs, &st]).unwrap();
    }
    assert_eq!(
        store.scorecard_undeployed_missions().unwrap(),
        json!([6, 8])
    );
}

#[test]
fn scorecard_incremental_query_scales_with_new_rows_not_log_size() {
    let mut buffers = Vec::new();
    for records in [2_000_i64, 8_000] {
        let (_store, schema) = store(&format!("scorecard_scale_{records}"));
        let mut client = admin(&schema);
        client.execute(
            "insert into spawn_events (agent_id,session_id,execution_id,source,source_event_id,kind,session_seq,recorded_at_ms) \
             select 'agent_control','session_control',null,'control',null, \
                    jsonb_build_object('name','control.recorded','detail',jsonb_build_object('record',jsonb_build_object('type','task.gated','id',n,'verdict','rejected','log',repeat('| line\n',40)))), \
                    n, n*10 from generate_series(1,$1::bigint) n",
            &[&records],
        ).unwrap();
        client
            .batch_execute("analyze spawn_events; set plan_cache_mode = force_generic_plan")
            .unwrap();
        let end = records * 10;
        let stmt = format!("explain (analyze, buffers, format json) {SCORECARD_FACTS_SINCE}");
        let plan: Value = client
            .query_one(
                &stmt,
                &[
                    &(end + 1),
                    &(end - 2_000),
                    &(records - 256),
                    &0_i64,
                    &records,
                    &end,
                    &"session_control",
                    &records,
                ],
            )
            .unwrap()
            .get(0);
        let root = &plan[0]["Plan"];
        buffers.push(
            root["Shared Hit Blocks"].as_i64().unwrap_or(0)
                + root["Shared Read Blocks"].as_i64().unwrap_or(0),
        );
    }
    assert!(
        buffers[1] <= buffers[0] + buffers[0] / 10,
        "4x log read {} vs {} buffers",
        buffers[1],
        buffers[0]
    );
}

#[test]
fn scorecard_kept_mutex_not_held_across_sql_and_survives_transient_error() {
    let (store_a, schema_a) = store("scorecard_kept_lock_a");
    let (store_b, schema_b) = store("scorecard_kept_lock_b");
    let pid_a = store_a.backend_pid().unwrap();

    // Hold ACCESS EXCLUSIVE on schema_a.spawn_events so store_a.scorecard_facts() blocks inside PG SQL.
    let mut blocker = admin(&schema_a);
    let mut tx = blocker.transaction().unwrap();
    tx.batch_execute("lock table spawn_events in access exclusive mode")
        .unwrap();

    let handle = std::thread::spawn(move || store_a.scorecard_facts(10_000));

    let mut observer = admin(&schema_a);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut is_waiting = false;
    while std::time::Instant::now() < deadline {
        let waiting: bool = observer
            .query_one(
                "select exists (select 1 from pg_stat_activity where pid = $1 and wait_event_type = 'Lock')",
                &[&pid_a],
            )
            .unwrap()
            .get(0);
        if waiting {
            is_waiting = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    assert!(
        is_waiting,
        "store_a.scorecard_facts never blocked on PG lock"
    );

    // While store_a is blocked inside PG SQL, store_b must NOT stall on the global KEPT mutex.
    let mut client_b = admin(&schema_b);
    record(&mut client_b, 100, &json!({"type": "task.landed", "id": 1}));
    record(&mut client_b, 200, &json!({"type": "task.landed", "id": 2}));
    let init = store_b.scorecard_facts_with_overlap(1_000, 0).unwrap();
    assert_eq!(by_type(&init, "task.landed").len(), 2);

    tx.rollback().unwrap();
    handle.join().unwrap().unwrap();

    // Transient SQL error inside FACTS_SINCE on a second store sharing the same cache key must NOT wipe KEPT.
    client_b
        .execute(
            "delete from spawn_events where session_id = 'session_control' and session_seq = 1",
            &[],
        )
        .unwrap();
    let store_b2 = PostgresStore::connect_with_options(
        &schema_url(&schema_b),
        &ConnectOptions {
            passfile: None,
            statement_timeout: Some(std::time::Duration::from_millis(50)),
        },
    )
    .unwrap();
    {
        let mut tx_b = client_b.transaction().unwrap();
        tx_b.batch_execute("lock table spawn_events in access exclusive mode")
            .unwrap();
        assert!(store_b2.scorecard_facts_with_overlap(2_000, 0).is_err());
        tx_b.rollback().unwrap();
    }

    // Because KEPT was preserved across the transient FACTS_SINCE error, incremental read retains id=1 alongside id=2.
    let after = store_b.scorecard_facts_with_overlap(2_000, 0).unwrap();
    let landed = by_type(&after, "task.landed");
    assert!(
        landed.iter().any(|r| r["id"] == 1) && landed.iter().any(|r| r["id"] == 2),
        "KEPT was wiped on transient SQL error: {landed:?}"
    );

    // Extreme overlap values must saturate cleanly without underflow/panic.
    let huge_overlap = store_b
        .scorecard_facts_with_overlap(3_000, i64::MAX)
        .unwrap();
    assert!(
        by_type(&huge_overlap, "task.landed")
            .iter()
            .any(|r| r["id"] == 2)
    );
}
