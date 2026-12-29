//! PG16 regressions for Track S-PG: advisory-lock fast paths, `spawn_is_gate_infra_reason`,
//! index plans for hot reads, `database_size` `log_bytes`, and `spawn_cost_backfill_unpriced`.

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use postgres::Client;
use serde_json::{Value, json};
use spawn_postgres::NodeEnroll;

mod common;
use common::{admin, as_login, store};

const SPEC_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const BOOT_ID: &str = "00000000000000018796a5b4c3d2e1f0";

fn explain_text(
    tx: &mut postgres::Transaction<'_>,
    sql: &str,
    params: &[&(dyn postgres::types::ToSql + Sync)],
) -> String {
    let plan: Value = tx
        .query_one(&format!("explain (format json, costs off) {sql}"), params)
        .unwrap()
        .get(0);
    plan.to_string()
}

fn enroll_node(store: &spawn_postgres::PostgresStore, name: &str, seed: u8) -> String {
    let (tok, pubkey) = ([seed; 32], [seed.wrapping_add(100); 32]);
    store.node_enroll_token(name, None, &tok, 600_000).unwrap();
    let spec = json!({
        "v": 1, "name": name, "cell_id": "c0", "labels": ["linux", "sandbox:namespace"],
        "resources_total": {"cores": 8, "mem_mb": 16_000, "disk_mb": 100_000},
        "capacities_total": {"gate_sandbox": 4, "agent_claude": 8},
        "tmpfs_budget_mb": 1_000_000, "holds": {"pg": "16"},
        "versions": {"spawn-hc": "0.1.0", "agent-runtime": "2", "agent-jail": "bwrap 0.11", "structured-driver": "1"},
    });
    let req = NodeEnroll {
        token_sha256: &tok,
        pubkey: &pubkey,
        boot_id: BOOT_ID,
        spec_sha256: SPEC_SHA,
        spec: &spec,
    };
    let res = store.node_gw_enroll(&req, |a| a["ok"] == true).unwrap();
    assert!(res.committed, "enroll failed: {}", res.answer);
    res.answer["node_id"].as_str().unwrap().to_string()
}

fn idle_beat() -> Value {
    json!({
        "v": 1, "cell_id": "c0", "state": "idle", "spec_sha256": SPEC_SHA,
        "capacities": {"gate_sandbox": {"free": 4, "total": 4}, "agent_claude": {"free": 8, "total": 8}},
        "tmpfs_budget_mb": {"free": 1_000_000, "total": 1_000_000},
        "scratch_budget_mb": {"free": 0, "total": 1},
        "leases": [], "lease_results_pending": [], "warm_bases": [], "edge": "timer",
        "load1_milli": 1000, "cpu_pct_tenths": 10,
    })
}

fn run_with_timeout<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static, label: &str) -> T {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(3))
        .unwrap_or_else(|_| panic!("{label} blocked past 3s"))
}

#[test]
fn gate_infra_reason_helper_handles_nulls_whitespace_and_reader_search_path() {
    let (_store, schema) = store("hp_gate_infra");
    let mut reader = as_login(&schema, "spawn_reader");
    let check = |c: &mut Client, r: Option<&str>, n: Option<&str>| -> bool {
        c.query_one("select spawn_is_gate_infra_reason($1, $2)", &[&r, &n])
            .unwrap()
            .get(0)
    };
    assert!(!check(&mut reader, None, None));
    assert!(!check(
        &mut reader,
        Some("cargo test failed"),
        Some("wrong output")
    ));
    for prefix in [
        "verify_chain refused task #1: bad sig",
        "  \tverify_chain: untrusted_verifier_digest",
        "\ngraft quarantine rejected: policy",
        " \rbase does not build",
    ] {
        assert!(check(&mut reader, Some(prefix), None), "reason={prefix:?}");
        assert!(check(&mut reader, None, Some(prefix)), "note={prefix:?}");
    }
    let cfg: Vec<String> = reader
        .query_one(
            "select coalesce(p.proconfig, '{}'::text[]) from pg_proc p \
              join pg_namespace n on n.oid = p.pronamespace \
             where n.nspname = current_schema() and p.proname = 'spawn_is_gate_infra_reason'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(cfg, vec!["search_path=\"\""]);
}

#[test]
fn hot_query_index_plans_database_size_and_backfill_skip_priced() {
    let (store, schema) = store("hp_plans");
    let mut db = admin(&schema);

    // Empty spawn_events => log_bytes == 0.
    assert_eq!(store.database_size().unwrap()["log_bytes"], json!(0));

    let m = store
        .mission_add("HP", &json!(["/tmp/hp.git"]), "human")
        .unwrap();
    let t = store
        .task_assign(m, "ephemeral", "w1", "brief", "default")
        .unwrap();
    store.task_delivered(t, 1).unwrap();
    assert!(
        store.database_size().unwrap()["log_bytes"]
            .as_i64()
            .unwrap()
            > 0
    );
    db.query_one(
        "select spawn_control_record($1)",
        &[&json!({"type": "task.restarted", "task": t, "by": "auto-recovery", "reason": "r"})],
    )
    .unwrap();
    let node = enroll_node(&store, "hp-node", 41);
    db.execute(
        "insert into spawn_remote_jobs (job_id, kind, state, node_id, enqueued_at_ms, finished_at_ms, spec, result) \
         select 'gate-hp-' || lpad(g::text, 4, '0'), 'gate', 'completed', $1, 1, spawn_now_ms() - g * 1000, '{}'::jsonb, \
                '{\"verdict_raw\":\"{\\\"v\\\":1,\\\"verdict\\\":\\\"accepted\\\"}\"}'::jsonb \
           from generate_series(1, 50) g",
        &[&node],
    )
    .unwrap();
    db.execute(
        "insert into spawn_commands (principal, idempotency_key, agent_id, session_id, action, state, created_at_ms) \
         select 'spawn-dispatch', 'deliver-' || (g + 100) || '-0', 'agent_w', 'session_w', '{\"type\":\"input\",\"text\":\"x\"}', 'finished', g \
           from generate_series(1, 100) g",
        &[],
    )
    .unwrap();
    db.batch_execute(
        "analyze spawn_events; analyze mission_task_stage_facts; \
         analyze spawn_remote_jobs; analyze spawn_commands; analyze mission_tasks",
    )
    .unwrap();

    assert_hot_index_plans(&mut db, t, &node);

    // spawn_cost_backfill_unpriced skips already-priced rows (0 updates) and reprices changed rates.
    let now_ms: i64 = db.query_one("select spawn_now_ms()", &[]).unwrap().get(0);
    let hour = now_ms - (now_ms % 3_600_000);
    let p1 = json!({"m-hp": {"input": 1.0, "output": 2.0, "cache_write": 1.0, "cache_read": 0.1}});
    let p2 = json!({"m-hp": {"input": 3.0, "output": 6.0, "cache_write": 3.0, "cache_read": 0.3}});
    store.node_gw_usage(&node, BOOT_ID, &json!([{
        "source": "claude", "model": "m-hp", "bucket_ms": hour, "messages": 1,
        "input_tokens": 1_000_000, "output_tokens": 0, "cache_write_tokens": 0, "cache_read_tokens": 0,
        "observed_at_ms": hour + 1000
    }]), &json!({}), |a| a["ok"] == true).unwrap();
    assert_eq!(store.cost_backfill_unpriced(&p1).unwrap(), 1);
    assert_eq!(store.cost_backfill_unpriced(&p1).unwrap(), 0);
    assert_eq!(store.cost_backfill_unpriced(&p2).unwrap(), 1);
    assert_eq!(store.cost_backfill_unpriced(&p2).unwrap(), 0);
}

fn assert_hot_index_plans(db: &mut Client, t: i64, node: &str) {
    let mut tx = db.transaction().unwrap();
    tx.batch_execute(
        "set local enable_seqscan = off; set local plan_cache_mode = force_generic_plan",
    )
    .unwrap();
    let tid_s = t.to_string();
    assert!(explain_text(
        &mut tx,
        "select e.id from spawn_events e where e.session_id = 'session_control' and e.event_name = 'control.recorded' \
           and (e.kind->'detail'->'record'->>'type') like 'task.%' and (e.kind->'detail'->'record'->>'id') = $1",
        &[&tid_s],
    ).contains("spawn_events_control_record"));
    assert!(explain_text(
        &mut tx,
        "select e.id from spawn_events e where e.session_id = 'session_control' and e.event_name = 'control.recorded' \
           and (e.kind->'detail'->'record'->>'type') like 'task.%' \
           and (e.kind->'detail'->'record'->>'id') is null and (e.kind->'detail'->'record'->>'task') = $1",
        &[&tid_s],
    ).contains("spawn_events_control_record_task"));
    assert!(explain_text(
        &mut tx,
        "select f.session_seq from mission_task_stage_facts f where f.task_id = $1 and f.session_seq < 1000",
        &[&t],
    ).contains("mission_task_stage_facts_pkey"));
    assert!(explain_text(
        &mut tx,
        "select j.job_id from spawn_remote_jobs j where j.node_id = $1 and j.kind in ('gate', 'gate_shadow') \
           and j.node_id is not null and j.finished_at_ms is not null order by j.finished_at_ms desc, j.job_id desc limit 1",
        &[&node],
    ).contains("spawn_remote_jobs_gate_node_finished"));
    assert!(
        explain_text(
            &mut tx,
            "select 1 from spawn_commands where principal = 'spawn-dispatch' \
           and idempotency_key ~>=~ ('deliver-' || $1::bigint || '-') \
           and idempotency_key ~<~ ('deliver-' || $1::bigint || '.') \
           and idempotency_key like 'deliver-' || $1::bigint || '-%'",
            &[&t],
        )
        .contains("spawn_commands_principal_idem_pattern")
    );
    assert!(
        explain_text(
            &mut tx,
            "select 1 from spawn_commands c join mission_tasks k on k.id = $1 \
          where c.principal = 'spawn-dispatch' \
            and c.idempotency_key ~>=~ ('deliver-' || $1::bigint || '-' || k.revisions) \
            and c.idempotency_key ~<~ ('deliver-' || $1::bigint || '-' || k.revisions || '.')",
            &[&t],
        )
        .contains("spawn_commands_principal_idem_pattern")
    );
    assert!(!explain_text(
        &mut tx,
        "select case when exists (select 1 from spawn_events) then pg_table_size('spawn_events'::regclass) else 0 end",
        &[],
    ).contains("Aggregate"));
    tx.commit().unwrap();
}

#[test]
fn steady_state_claim_runtime_and_beat_do_not_block_on_contended_locks() {
    // Dedicated database so database-scoped L2/L3 advisory locks never contend with sibling shards.
    let test_db = spawn_postgres::testing::TestDatabase::new("hp_locks");
    let store = test_db.store();
    let url = test_db.url().to_string();
    let mut db = Client::connect(&url, postgres::NoTls).unwrap();
    let m = store
        .mission_add("Locks", &json!(["/tmp/l.git"]), "human")
        .unwrap();
    let t = store
        .task_assign(m, "ephemeral", "w1", "work", "default")
        .unwrap();
    store.task_delivered(t, 1).unwrap();
    db.execute(
        "insert into spawn_shard_topology (singleton, shard_total, updated_at_ms) values (true, 1, spawn_now_ms())",
        &[],
    )
    .unwrap();
    let node = enroll_node(&store, "lock-n1", 55);
    assert_eq!(
        store
            .node_gw_beat(&node, BOOT_ID, 1, &idle_beat(), |a| a["ok"] == true)
            .unwrap()
            .answer["ok"],
        json!(true)
    );
    let sid: String = db
        .query_one("select session_id from mission_tasks where id = $1", &[&t])
        .unwrap()
        .get(0);
    db.execute(
        "insert into spawn_remote_jobs (job_id, kind, state, mission_id, task_id, node_id, boot_id, lease_epoch, lease_expires_ms, spec, enqueued_at_ms, leased_at_ms, runtime_phase, runtime_turn) \
         values ('agent-lock-rt1', 'agent', 'leased', $1, $2, $3, $4, 1, spawn_now_ms() + 600000, '{}'::jsonb, spawn_now_ms(), spawn_now_ms(), 'active', 't1')",
        &[&m, &t, &node, &BOOT_ID],
    )
    .unwrap();
    let mut beat_with_lease = idle_beat();
    beat_with_lease["leases"] = json!([{"job_id": "agent-lock-rt1", "lease_epoch": 1}]);
    assert_eq!(
        store
            .node_gw_beat(&node, BOOT_ID, 2, &beat_with_lease, |a| a["ok"] == true)
            .unwrap()
            .answer["ok"],
        json!(true)
    );

    assert_non_blocking_under_locks(&url, node, sid, beat_with_lease);
}

fn assert_non_blocking_under_locks(url: &str, node: String, sid: String, beat_with_lease: Value) {
    // 1. Steady-state spawn_claim_core succeeds while another tx holds SHARED topology lock 1399957405.
    let mut holder_topo = Client::connect(url, postgres::NoTls).unwrap();
    let mut tx_topo = holder_topo.transaction().unwrap();
    tx_topo
        .batch_execute(
            "select pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()))",
        )
        .unwrap();
    let claim_url = url.to_string();
    let claim_cnt = run_with_timeout(
        move || {
            let mut c = Client::connect(&claim_url, postgres::NoTls).unwrap();
            c.query_one(
                "select count(*) from spawn_claim_core('w-fast', 30000, null, null, 0)",
                &[],
            )
            .unwrap()
            .get::<_, i64>(0)
        },
        "steady-state spawn_claim_core under shared TOPO lock",
    );
    assert_eq!(claim_cnt, 0);
    tx_topo.rollback().unwrap();

    // 2. Non-delegate spawn_node_gw_runtime and steady-state spawn_node_gw_beat succeed while session_control L3 is held.
    let mut holder_l3 = Client::connect(url, postgres::NoTls).unwrap();
    let mut tx_l3 = holder_l3.transaction().unwrap();
    tx_l3
        .batch_execute("select pg_advisory_xact_lock(1399957401, hashtext('session_control'))")
        .unwrap();
    let (runtime_url, runtime_node) = (url.to_string(), node.clone());
    let rt_ok = run_with_timeout(
        move || {
            let mut c = Client::connect(&runtime_url, postgres::NoTls).unwrap();
            let ans: Value = c
                .query_one(
                    "select spawn_node_gw_runtime($1, $2, $3)",
                    &[
                        &runtime_node,
                        &BOOT_ID,
                        &json!({
                            "type": "turn.item", "session_id": sid, "turn_id": "t1", "seq": 1,
                            "ts_ms": 1_700_000_000_000_i64, "item": {"kind": "text", "text": "hello"}
                        }),
                    ],
                )
                .unwrap()
                .get(0);
            ans == json!({})
        },
        "non-delegate spawn_node_gw_runtime under held session_control L3",
    );
    assert!(rt_ok);

    let (beat_url, beat_node) = (url.to_string(), node);
    let beat_ok = run_with_timeout(
        move || {
            let mut c = Client::connect(&beat_url, postgres::NoTls).unwrap();
            let ans: Value = c
                .query_one(
                    "select spawn_node_gw_beat($1, $2, 3, $3)",
                    &[&beat_node, &BOOT_ID, &beat_with_lease],
                )
                .unwrap()
                .get(0);
            ans["ok"] == json!(true)
        },
        "steady-state spawn_node_gw_beat under held session_control L3",
    );
    assert!(beat_ok);
    tx_l3.rollback().unwrap();
}
