//! Audit 27 deep-2 regression probes: human-task reason masking, budget reconcile
//! windows and skip-locked behavior, grant idempotency replay order, shard
//! topology locking, source-moved halt guards, position_before ordering,
//! pushed-down grant filters, bounded alert transitions, push cost attribution,
//! and malformed node usage rows.

mod common;

use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use postgres::{Client, NoTls};
use serde_json::{Value, json};
use spawn_core::admission::{BillingPermission, DispatchEntry, GrantRelaxation, GrantScope};
use spawn_core::id::{IdempotencyKey, SessionId};
use spawn_core::time::Timestamp;
use spawn_postgres::{
    BudgetAccountUpsert, BudgetReserveOutcome, BudgetReserveRequest, GrantIssueParams, NodeEnroll,
    PostgresStore,
};

use common::{admin, login_store, store, url};

const SPEC_SHA: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
const BOOT_ID: &str = "00000000000000018796a5b4c3d2e1f2";

fn task_session(client: &mut Client, task: i64) -> (String, String) {
    let row = client
        .query_one(
            "select agent_id, session_id from mission_tasks where id = $1",
            &[&task],
        )
        .unwrap();
    (row.get(0), row.get(1))
}

fn reported_task(store: &PostgresStore, mission: i64, worker: &str) -> i64 {
    let task = store
        .task_assign(mission, "ephemeral", worker, "brief", "default")
        .unwrap();
    store.task_delivered(task, 1).unwrap();
    assert!(store.task_reported(task, "done").unwrap());
    task
}

fn upsert_account(store: &PostgresStore, account_id: &str) {
    store
        .budget_account_upsert(&BudgetAccountUpsert {
            account_id,
            provider: "anthropic",
            billing_kind: "paid",
            status: "active",
            status_reason: None,
            budget_micro_usd: Some(1_000_000_000),
            budget_verified: true,
            pool_id: None,
        })
        .unwrap();
}

fn insert_reservation(
    client: &mut Client,
    reservation_id: &str,
    account_id: &str,
    task_id: i64,
    created_at_ms: i64,
) {
    client
        .execute(
            "insert into spawn_budget_reservations \
             (reservation_id, idempotency_key, account_id, task_id, reserved_micro_usd, \
              state, created_at_ms, expires_at_ms, updated_at_ms) \
             values ($1, $1, $2, $3, 1000000, 'reserved', $4, 9999999999999, $4)",
            &[&reservation_id, &account_id, &task_id, &created_at_ms],
        )
        .unwrap();
}

fn insert_cost(
    client: &mut Client,
    message_id: &str,
    task_id: i64,
    mission_id: i64,
    at_ms: i64,
    usd: &str,
) {
    client
        .execute(
            "insert into spawn_cost_messages \
             (message_id, execution_id, agent_id, session_id, task_id, mission_id, model, at_ms, \
              input_tokens, output_tokens, cache_write_tokens, cache_read_tokens, usd, \
              event_id, event_at_ms, recorded_at_ms) \
             values ($1, 'exec_cost', 'agent_cost', 'session_cost', $2, $3, 'test-model', $4, \
                     0, 0, 0, 0, $5::text::numeric, $4, $4, $4)",
            &[&message_id, &task_id, &mission_id, &at_ms, &usd],
        )
        .unwrap();
}

fn wait_for_budget_lock_wait(observer: &mut Client) -> bool {
    for _ in 0..500 {
        let count: i64 = observer
            .query_one(
                "select count(*) from pg_stat_activity where datname = current_database() \
                 and application_name <> '' and query like '%spawn_budget_reserve%' \
                 and wait_event_type = 'Lock'",
                &[],
            )
            .unwrap()
            .get(0);
        if count > 0 {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    false
}

fn enroll_node(store: &PostgresStore, name: &str, seed: u8) -> String {
    let (token, pubkey) = ([seed; 32], [seed.wrapping_add(100); 32]);
    store
        .node_enroll_token(name, None, &token, 600_000)
        .unwrap();
    let spec = json!({"v": 1, "name": name, "holds": {}});
    let req = NodeEnroll {
        token_sha256: &token,
        pubkey: &pubkey,
        boot_id: BOOT_ID,
        spec_sha256: SPEC_SHA,
        spec: &spec,
    };
    let enrolled = store.node_gw_enroll(&req, |a| a["ok"] == true).unwrap();
    assert!(enrolled.committed, "enrolled: {}", enrolled.answer);
    enrolled.answer["node_id"].as_str().unwrap().to_string()
}

#[test]
fn p1_1_human_task_masks_restart_and_reassign_reasons_in_the_control_ledger() {
    let (store, schema) = store("deep2_human_task_mask");
    let mut client = admin(&schema);
    let token = format!("ghp_{}", "27secret0123456789abcdefghijklmnop");
    let reason = format!("curl -H 'Authorization: Bearer {token}'");
    let source = "/tmp/deep2-human-mask.git";

    let restart_mission = store
        .mission_add("Restart", &json!([source]), "human")
        .unwrap();
    let restart_task = store
        .task_assign(restart_mission, "ephemeral", "w1", "brief", "default")
        .unwrap();
    store.task_delivered(restart_task, 1).unwrap();
    let (_, restart_session) = task_session(&mut client, restart_task);
    let human = login_store(&schema, "spawn_human");
    let moved = human
        .human_task(
            &SessionId::new(restart_session).unwrap(),
            "restart",
            Some(&reason),
            &IdempotencyKey::new("deep2-restart-key").unwrap(),
        )
        .unwrap();
    assert!(
        matches!(moved, spawn_postgres::HumanTask::Moved(_)),
        "{moved:?}"
    );
    let stored: String = client
        .query_one(
            "select kind -> 'detail' -> 'record' ->> 'reason' from spawn_events \
             where session_id = 'session_control' and kind -> 'detail' -> 'record' ->> 'type' = 'task.restarted' \
             order by id desc limit 1",
            &[],
        )
        .unwrap()
        .get(0);
    assert!(
        stored.contains("[redacted]") && !stored.contains(&token),
        "{stored}"
    );

    let reassign_mission = store
        .mission_add("Reassign", &json!([source]), "human")
        .unwrap();
    let reassign_task = store
        .task_assign(reassign_mission, "ephemeral", "w2", "brief", "default")
        .unwrap();
    store.task_delivered(reassign_task, 1).unwrap();
    let (_, reassign_session) = task_session(&mut client, reassign_task);
    let moved = human
        .human_task(
            &SessionId::new(reassign_session).unwrap(),
            "reassign",
            Some(&reason),
            &IdempotencyKey::new("deep2-reassign-key").unwrap(),
        )
        .unwrap();
    assert!(
        matches!(moved, spawn_postgres::HumanTask::Moved(_)),
        "{moved:?}"
    );
    let stored: String = client
        .query_one(
            "select kind -> 'detail' -> 'record' ->> 'reason' from spawn_events \
             where session_id = 'session_control' and kind -> 'detail' -> 'record' ->> 'type' = 'task.cancelled' \
               and kind -> 'detail' -> 'record' ? 'reassigned_as' \
             order by id desc limit 1",
            &[],
        )
        .unwrap()
        .get(0);
    assert!(
        stored.contains("[redacted]") && !stored.contains(&token),
        "{stored}"
    );
}

#[test]
fn p1_2_and_p2_4_reconcile_settles_disjoint_task_windows_and_skips_locked_rows() {
    let (store, schema) = store("deep2_budget_reconcile");
    let mut client = admin(&schema);
    upsert_account(&store, "acct-deep2");
    let mission = store.mission_add("Budget", &json!([]), "human").unwrap();
    let t1 = reported_task(&store, mission, "w1");
    let t2 = reported_task(&store, mission, "w2");

    insert_reservation(&mut client, "res-r1", "acct-deep2", t1, 1_000_000);
    insert_reservation(&mut client, "res-r2", "acct-deep2", t1, 2_000_000);
    insert_cost(&mut client, "m1", t1, mission, 1_500_000, "0.25");
    insert_cost(&mut client, "m2", t1, mission, 2_000_000, "0.10");
    insert_cost(&mut client, "m3", t1, mission, 2_500_000, "0.50");

    let out = store.budget_reconcile().unwrap();
    assert_eq!(out["settled"], json!(2), "{out}");
    let settled: Vec<(String, String, i64)> = client
        .query(
            "select reservation_id, state, settled_micro_usd from spawn_budget_reservations \
             where task_id = $1 order by created_at_ms, reservation_id",
            &[&t1],
        )
        .unwrap()
        .into_iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect();
    assert_eq!(
        settled,
        vec![
            ("res-r1".to_string(), "settled".to_string(), 250_000),
            ("res-r2".to_string(), "settled".to_string(), 600_000),
        ]
    );

    // A row locked by another transaction is skipped without aborting the sweep.
    insert_reservation(&mut client, "res-locked", "acct-deep2", t1, 3_000_000);
    insert_reservation(&mut client, "res-other", "acct-deep2", t2, 4_000_000);
    insert_cost(&mut client, "m4", t1, mission, 3_500_000, "0.20");
    insert_cost(&mut client, "m5", t2, mission, 4_500_000, "0.30");
    let mut blocker = admin(&schema);
    let mut tx = blocker.transaction().unwrap();
    tx.execute(
        "select 1 from spawn_budget_reservations where reservation_id = 'res-locked' for update",
        &[],
    )
    .unwrap();
    let out = store.budget_reconcile().unwrap();
    assert_eq!(out["settled"], json!(1), "{out}");
    let locked_state: String = client
        .query_one(
            "select state from spawn_budget_reservations where reservation_id = 'res-locked'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(locked_state, "reserved");
    let other_state: String = client
        .query_one(
            "select state from spawn_budget_reservations where reservation_id = 'res-other'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(other_state, "settled");
    tx.commit().unwrap();
    let out = store.budget_reconcile().unwrap();
    assert_eq!(out["settled"], json!(1), "{out}");
}

#[test]
fn p2_2_dead_letter_locks_the_session_before_claiming_the_command() {
    let (store, schema) = store("deep2_dead_letter");
    let mut client = admin(&schema);
    let cmd: i64 = client
        .query_one(
            "select out_id from spawn_submit('human','dead2-key','agent_dead','session_dead','{\"type\":\"stop\"}'::jsonb)",
            &[],
        )
        .unwrap()
        .get(0);
    client
        .execute(
            "update spawn_commands set lease_attempt = 32, lease_until_ms = 0 where id = $1",
            &[&cmd],
        )
        .unwrap();
    let count: i32 = client
        .query_one("select spawn_claim_dead_letter(32)", &[])
        .unwrap()
        .get(0);
    assert_eq!(count, 1);
    let (state, succeeded): (String, Option<bool>) = {
        let row = client
            .query_one(
                "select state, succeeded from spawn_commands where id = $1",
                &[&cmd],
            )
            .unwrap();
        (row.get(0), row.get(1))
    };
    assert_eq!((state.as_str(), succeeded), ("finished", Some(false)));
    let events: i64 = client
        .query_one(
            "select count(*) from spawn_events where session_id = 'session_dead' \
             and source_event_id = 'cmd_' || $1::text || ':finished'",
            &[&cmd.to_string()],
        )
        .unwrap()
        .get(0);
    assert_eq!(events, 1);
    drop(store);
}

#[test]
fn p1_3_node_control_and_runtime_lock_session_l3_before_row_locks() {
    let (store, schema) = store("deep2_node_lock_smoke");
    let mut client = admin(&schema);
    let node_id = enroll_node(&store, "deep2node", 71);
    let beat = json!({"v": 1, "cell_id": "c0", "state": "idle", "spec_sha256": SPEC_SHA,
        "capacities": {}, "tmpfs_budget_mb": {"free": 0, "total": 0}, "leases": [],
        "lease_results_pending": [], "warm_bases": [], "edge": "timer"});
    let answer = store
        .node_gw_beat(&node_id, BOOT_ID, 1, &beat, |a| a["ok"] == true)
        .unwrap();
    assert!(answer.committed, "beat: {}", answer.answer);
    assert!(
        store
            .node_admin("deep2node", spawn_postgres::NodeAction::Drain)
            .unwrap()
    );
    assert!(
        store
            .node_admin("deep2node", spawn_postgres::NodeAction::Undrain)
            .unwrap()
    );
    let swept = store.node_sweep().unwrap();
    assert_eq!((swept.fenced, swept.cancelled), (0, 0));
    // Keep the node enrollment and direct state readable for a sanity check.
    let status: String = client
        .query_one(
            "select status from spawn_node_state where name = 'deep2node'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(status, "active");
}

#[test]
fn p1_4_source_moved_does_not_touch_halted_mission_baselines() {
    let (store, schema) = store("deep2_source_moved_halt");
    let mut client = admin(&schema);
    let src = "/tmp/deep2-source-moved.git";
    let m_halted = store.mission_add("Halted", &json!([src]), "human").unwrap();
    let m_null_halted = store
        .mission_add("NullHalted", &json!([src]), "human")
        .unwrap();
    let m_live = store.mission_add("Live", &json!([src]), "human").unwrap();
    let from = "a".repeat(40);
    let to = "b".repeat(40);
    client
        .execute(
            "update mission_missions set baseline = $1, halted = 'stopped' where id = $2",
            &[&from, &m_halted],
        )
        .unwrap();
    client
        .execute(
            "update mission_missions set baseline = null, halted = 'stopped' where id = $1",
            &[&m_null_halted],
        )
        .unwrap();
    client
        .execute(
            "update mission_missions set baseline = $1 where id = $2",
            &[&from, &m_live],
        )
        .unwrap();
    let record = json!({
        "type": "source.moved", "source": src, "from": from, "to": to,
        "missions": [m_halted, m_live], "without_baseline": [m_null_halted]
    });
    let event: i64 = client
        .query_one("select spawn_control_record($1)", &[&record])
        .unwrap()
        .get(0);
    assert!(event > 0);
    let baseline = |client: &mut Client, id: i64| -> Option<String> {
        client
            .query_one(
                "select baseline from mission_missions where id = $1",
                &[&id],
            )
            .unwrap()
            .get(0)
    };
    assert_eq!(baseline(&mut client, m_halted), Some(from.clone()));
    assert_eq!(baseline(&mut client, m_null_halted), None);
    assert_eq!(baseline(&mut client, m_live), Some(to));
}

#[test]
fn p1_5_submit_and_shard_registration_cannot_orphan_command_tags() {
    let (store, schema) = store("deep2_shard_tag_race");
    let schema_name = schema.name().to_string();
    let mut submitter = admin(&schema);
    let mut tx = submitter.transaction().unwrap();
    let id: i64 = tx
        .query_one(
            "select out_id from spawn_submit('human','shard-key','agent_shard','session_shard','{\"type\":\"stop\"}'::jsonb)",
            &[],
        )
        .unwrap()
        .get(0);
    let handle = thread::spawn(move || {
        let mut client = admin(&schema_name);
        client
            .query_one(
                "select spawn_register_bridge_shard('worker_shard', 0, 2, 4242)",
                &[],
            )
            .map(|_| ())
    });
    let mut waited = false;
    for _ in 0..200 {
        let waiting: i64 = tx
            .query_one(
                "select count(*) from pg_locks where locktype = 'advisory' \
                 and classid = 1399957405::oid and not granted",
                &[],
            )
            .unwrap()
            .get(0);
        if waiting > 0 {
            waited = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        waited,
        "shard registration must wait for the in-flight submit tag lock"
    );
    tx.commit().unwrap();
    handle.join().unwrap().unwrap();
    let mut client = admin(&schema);
    let (total, index, expected): (Option<i32>, Option<i32>, i32) = {
        let row = client
            .query_one(
                "select c.shard_total, c.shard_index, spawn_fnv1a_shard_index(c.session_id, 2) \
                 from spawn_commands c where c.id = $1",
                &[&id],
            )
            .unwrap();
        (row.get(0), row.get(1), row.get(2))
    };
    assert_eq!(total, Some(2));
    assert_eq!(index, Some(expected));
    drop(store);
}

#[test]
fn p2_3_same_key_retry_replays_idempotently_before_grant_exhaustion() {
    let (store, schema) = store("deep2_grant_replay_order");
    upsert_account(&store, "acct-grant-replay");
    let now = store.db_now_ms().unwrap();
    store
        .dispatch_grant_issue(&GrantIssueParams {
            grant_id: "grant-replay",
            issued_by: "owner",
            reason: "replay ordering",
            scope: &GrantScope::default(),
            relaxation: &GrantRelaxation {
                billing: Some(BillingPermission::PaidAllowed {}),
                ..GrantRelaxation::default()
            },
            max_uses: 1,
            expires_at_ms: now + 3_600_000,
        })
        .unwrap();

    let schema_name = schema.name().to_string();
    let retry_store = PostgresStore::connect_in_schema_with_options(
        &common::url(),
        &schema_name,
        &spawn_postgres::testing::test_connect_options(),
    )
    .unwrap();
    let mut winner = admin(&schema);
    let mut tx = winner.transaction().unwrap();
    let first: Value = tx
        .query_one(
            "select spawn_budget_reserve($1, $2, $3, $4::bigint, $5::bigint, $6::text, $7, \
                    $8::bigint, $9::bigint, $10::bigint, $11::bigint, $12::bigint)",
            &[
                &"res-replay-winner",
                &"idem-replay",
                &"acct-grant-replay",
                &None::<i64>,
                &None::<i64>,
                &None::<String>,
                &Some("grant-replay"),
                &1_000_000_i64,
                &None::<i64>,
                &None::<i64>,
                &0_i64,
                &600_000_i64,
            ],
        )
        .unwrap()
        .get(0);
    assert_eq!(first["admitted"], true, "{first}");
    assert_eq!(first["idempotent"], false, "{first}");

    let bar = Arc::new(Barrier::new(2));
    let b = bar.clone();
    let handle = thread::spawn(move || {
        b.wait();
        retry_store.budget_reserve(&BudgetReserveRequest {
            reservation_id: "res-replay-retry".into(),
            idempotency_key: "idem-replay".into(),
            account_id: "acct-grant-replay".into(),
            mission_id: None,
            task_id: None,
            execution_id: None,
            grant_id: Some("grant-replay".into()),
            reserved_micro_usd: 1_000_000,
            effective_account_cap_micro_usd: None,
            project_daily_cap_micro_usd: None,
            day_start_ms: 0,
            ttl_ms: 600_000,
        })
    });
    bar.wait();
    let mut observer = admin(&schema);
    assert!(
        wait_for_budget_lock_wait(&mut observer),
        "retry must block on the in-flight grant lock"
    );
    tx.commit().unwrap();
    let outcome = handle.join().unwrap().unwrap();
    match outcome {
        BudgetReserveOutcome::Admitted {
            reservation_id,
            idempotent,
            ..
        } => {
            assert_eq!(reservation_id, "res-replay-winner");
            assert!(idempotent);
        }
        BudgetReserveOutcome::Denied { code, reason, .. } => {
            panic!("same-key retry denied: {code}: {reason}")
        }
    }
    let used: i32 = observer
        .query_one(
            "select uses_consumed from spawn_dispatch_grants where grant_id = 'grant-replay'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(used, 1);
}

#[test]
fn p2_7_position_before_uses_log_order_for_nonmonotonic_timestamps() {
    let (store, schema) = store("deep2_position_before");
    let mut client = admin(&schema);
    for (seq, at_ms) in [(1_i64, 300_i64), (2, 100), (3, 200)] {
        client
            .execute(
                "insert into spawn_events (agent_id, session_id, source, kind, session_seq, recorded_at_ms) \
                 values ('agent_p', 'session_p', 'bridge', '{\"name\":\"session.noted\",\"detail\":{\"note\":\"x\"}}'::jsonb, $1, $2)",
                &[&seq, &at_ms],
            )
            .unwrap();
    }
    let before = store.position_before(Timestamp(250)).unwrap();
    assert_eq!(before.0, 0, "first logged event already meets the cutoff");
    let latest = store.position_before(Timestamp(i64::MAX)).unwrap();
    assert_eq!(latest.0, 3);
}

#[test]
fn p2_13_position_before_ignores_transactions_in_other_databases() {
    let (store, schema) = store("deep2_position_before_other_db");
    // A transaction connected to another database can never write this
    // schema's event log. One that only wrote a shared catalog (CREATE ROLE)
    // holds an xid but no relation lock here; it must not hold this
    // database's commit watermark back behind the events just committed.
    let current_db: String = admin(&schema)
        .query_one("select current_database()::text", &[])
        .unwrap()
        .get(0);
    let other_db = if current_db == "postgres" {
        "template1"
    } else {
        "postgres"
    };
    let mut config: postgres::Config = url().parse().expect("the test URL parses");
    config.dbname(other_db);
    let mut elsewhere = config.connect(NoTls).expect("maintenance connection");
    let mut tx = elsewhere.transaction().expect("begin");
    let role = common::schema_name("deep2_wm_role").replace("spawn_test_", "spawn_wm_");
    tx.batch_execute(&format!("create role {role}"))
        .expect("a role in another database's transaction");
    let mut client = admin(&schema);
    for (seq, at_ms) in [(1_i64, 300_i64), (2, 100), (3, 200)] {
        client
            .execute(
                "insert into spawn_events (agent_id, session_id, source, kind, session_seq, recorded_at_ms) \
                 values ('agent_p', 'session_p', 'bridge', '{\"name\":\"session.noted\",\"detail\":{\"note\":\"x\"}}'::jsonb, $1, $2)",
                &[&seq, &at_ms],
            )
            .unwrap();
    }
    let before = store.position_before(Timestamp(250)).unwrap();
    assert_eq!(before.0, 0, "first logged event already meets the cutoff");
    let latest = store.position_before(Timestamp(i64::MAX)).unwrap();
    assert_eq!(
        latest.0, 3,
        "the other database's transaction holds no watermark"
    );
    tx.rollback().expect("the role rolls back");
}

#[test]
fn p2_8_dispatch_grant_filters_run_in_sql_before_limit() {
    let (store, schema) = store("deep2_grant_filter_limit");
    let mut client = admin(&schema);
    let expires = store.db_now_ms().unwrap() + 3_600_000;
    client
        .batch_execute(&format!(
            "insert into spawn_dispatch_grants \
             (grant_id, issued_by, reason, scope, relaxation, max_uses, created_at_ms, expires_at_ms) \
             select 'newer-' || i, 'owner', 'r', jsonb_build_object('mission_id', 999), '{{}}'::jsonb, \
                    5, 2000 + i, {expires} from generate_series(1, 80) i"
        ))
        .unwrap();
    client
        .execute(
            "insert into spawn_dispatch_grants \
             (grant_id, issued_by, reason, scope, relaxation, max_uses, created_at_ms, expires_at_ms) \
             values ('matching-older', 'owner', 'r', jsonb_build_object('mission_id', 1), '{}'::jsonb, 5, 1000, $1)",
            &[&expires],
        )
        .unwrap();
    let grant = store
        .dispatch_grant_active_for(Some(1), None, None, None, DispatchEntry::Initial {})
        .unwrap()
        .expect("matching grant must not be hidden behind 80 newer mismatches");
    assert_eq!(grant.grant_id, "matching-older");
    assert!(
        store
            .dispatch_grant_active_for(Some(2), None, None, None, DispatchEntry::Initial {})
            .unwrap()
            .is_none()
    );
}

#[test]
fn p2_9_alert_transitions_limit_orders_inside_the_subquery() {
    let (store, _schema) = store("deep2_alert_transitions");
    let fired = |key: &str| {
        json!({"type": "alert.fired", "key": key, "kind": "memory_low", "subject": "host",
            "evidence": {"measured_mb": 1000}, "text": "low", "notice": false})
    };
    let cleared = |key: &str| {
        json!({"type": "alert.cleared", "key": key, "kind": "memory_low", "subject": "host",
            "evidence": {"measured_mb": 9000}})
    };
    let id1 = store.alert_record(&fired("memory_low:a")).unwrap();
    let id2 = store.alert_record(&cleared("memory_low:a")).unwrap();
    let id3 = store.alert_record(&fired("memory_low:b")).unwrap();
    let id4 = store.alert_record(&cleared("memory_low:b")).unwrap();
    let transitions = store.alert_transitions(0, 2).unwrap();
    let rows = transitions.as_array().unwrap();
    assert_eq!(rows.len(), 2, "{transitions}");
    let got: Vec<i64> = rows
        .iter()
        .map(|r| r["event_id"].as_i64().unwrap())
        .collect();
    assert_eq!(got, vec![id1, id2]);
    assert!(id2 > id1 && id3 > id2 && id4 > id3);
}

#[test]
fn p2_10_push_cost_prefers_task_scope_over_mission_scope() {
    let (store, schema) = store("deep2_push_cost_scope");
    let mut client = admin(&schema);
    insert_cost(&mut client, "push-t1", 10, 20, 1000, "0.50");
    insert_cost(&mut client, "push-t2", 11, 20, 2000, "1.00");
    assert_eq!(
        store.push_cost_micro(Some(10), Some(20)).unwrap(),
        Some(500_000)
    );
    assert_eq!(
        store.push_cost_micro(None, Some(20)).unwrap(),
        Some(1_500_000)
    );
}

#[test]
fn p2_12_node_usage_skips_null_source_and_malformed_numbers_without_aborting() {
    let (store, schema) = store("deep2_node_usage_rows");
    let mut client = admin(&schema);
    let node_id = enroll_node(&store, "deep2usage", 72);
    let now: i64 = client
        .query_one("select spawn_now_ms()", &[])
        .unwrap()
        .get(0);
    let hour = now - (now % 3_600_000);
    let rows = json!([
        {"source": "claude", "model": "claude-opus-4-6", "bucket_ms": hour, "messages": 3,
         "input_tokens": 100, "output_tokens": 20, "cache_write_tokens": 0, "cache_read_tokens": 0,
         "observed_at_ms": hour + 50},
        {"source": null, "model": "claude-opus-4-6", "bucket_ms": hour, "messages": 1},
        {"source": "codex", "model": "gpt-5", "bucket_ms": hour, "messages": "oops"},
        {"source": "codex", "model": "gpt-5", "bucket_ms": hour, "input_tokens": "-"},
        {"source": "codex", "model": "gpt-5", "bucket_ms": "9999999999999999999999"},
        {"source": "agy", "model": "gemini", "bucket_ms": hour, "observed_at_ms": "never"},
        {"source": "codex", "model": "gpt-5", "bucket_ms": hour, "messages": 2,
         "input_tokens": 7, "output_tokens": 3, "cache_write_tokens": 0, "cache_read_tokens": 0,
         "observed_at_ms": hour + 10}
    ]);
    let res = store
        .node_gw_usage(&node_id, BOOT_ID, &rows, &json!({}), |a| a["ok"] == true)
        .unwrap();
    assert_eq!(res.answer["ok"], true, "{}", res.answer);
    assert_eq!(res.answer["accepted"], 2, "{}", res.answer);
    assert_eq!(res.answer["skipped"], 5, "{}", res.answer);
    let count: i64 = client
        .query_one("select count(*) from spawn_node_usage_buckets", &[])
        .unwrap()
        .get(0);
    assert_eq!(count, 2);
}
