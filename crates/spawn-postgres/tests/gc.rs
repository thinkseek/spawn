//! Integration tests for Layer 1 systemic auto-GC (`spawn_gc_sweep` & `host.gc`).

mod common;

use std::sync::Barrier;

use common::{LOGIN_BASES, admin, as_login, login, store};
use postgres::error::SqlState;
use serde_json::{Value, json};
use spawn_core::port::{CommandQueue, StoreError};
use spawn_postgres::{GcPolicy, PostgresStore};

fn ms_ago(client: &mut postgres::Client, delta_ms: i64) -> i64 {
    client
        .query_one("select spawn_now_ms() - $1::bigint", &[&delta_ms])
        .expect("spawn_now_ms")
        .get(0)
}

fn seed_execution(
    client: &mut postgres::Client,
    agent_id: &str,
    session_id: &str,
    execution_id: &str,
    started_at_ms: i64,
    last_event_at_ms: i64,
) {
    client
        .execute(
            "insert into spawn_agent_sessions (agent_id, session_id) values ($1, $2)
             on conflict do nothing",
            &[&agent_id, &session_id],
        )
        .expect("insert spawn_agent_sessions");
    let kind = json!({
        "name": "execution.started",
        "detail": {
            "engine": "claude",
            "workspace": "/tmp/gc-ws",
            "command_id": 1
        }
    });
    let ev_id: i64 = client
        .query_one(
            "insert into spawn_events
                (agent_id, session_id, execution_id, source, source_event_id, kind, session_seq, recorded_at_ms, commit_xid)
             values ($1, $2, $3, 'bridge', $4, $5, 1, $6, pg_current_xact_id())
             returning id",
            &[
                &agent_id,
                &session_id,
                &execution_id,
                &format!("{execution_id}:started"),
                &kind,
                &started_at_ms,
            ],
        )
        .expect("insert execution.started")
        .get(0);
    client
        .execute(
            "insert into spawn_session_state
                (session_id, agent_id, last_session_seq, last_event_id, last_event_at_ms, event_count)
             values ($1, $2, 1, $3, $4, 1)",
            &[&session_id, &agent_id, &ev_id, &last_event_at_ms],
        )
        .expect("insert spawn_session_state");
}

struct QueueSeed<'a> {
    terminal_address: &'a str,
    session_id: &'a str,
    idempotency_key: &'a str,
    status: &'a str,
    updated_at_ms: i64,
    claimed_at_ms: Option<i64>,
    lease_ms: i64,
}

fn insert_queue_row(client: &mut postgres::Client, seed: &QueueSeed<'_>) -> i64 {
    let sha = "a".repeat(64);
    client
        .query_one(
            "insert into spawn_agent_queue
                (terminal_address, agent_id, session_id, principal, idempotency_key,
                 mode, body, position, status, created_at_ms, updated_at_ms,
                 initial_mode, initial_body_sha256, claimed_at_ms, lease_ms)
             values ($1, 'agent_term_gc', $2, 'human', $3,
                     'queue', 'hello', 1024, $4, $5, $5,
                     'queue', $6, $7, $8)
             returning id",
            &[
                &seed.terminal_address,
                &seed.session_id,
                &seed.idempotency_key,
                &seed.status,
                &seed.updated_at_ms,
                &sha,
                &seed.claimed_at_ms,
                &seed.lease_ms,
            ],
        )
        .expect("insert spawn_agent_queue")
        .get(0)
}

fn insert_remote_job(
    client: &mut postgres::Client,
    job_id: &str,
    state: &str,
    enqueued_at_ms: i64,
    finished_at_ms: Option<i64>,
) {
    client
        .execute(
            "insert into spawn_remote_jobs
                (job_id, cell_id, kind, state, spec, requires, cost, enqueued_at_ms, finished_at_ms)
             values ($1, 'c0', 'gate', $2, '{\"inputs\":{}}'::jsonb, '{}'::jsonb, '{}'::jsonb, $3, $4)",
            &[&job_id, &state, &enqueued_at_ms, &finished_at_ms],
        )
        .expect("insert spawn_remote_jobs");
}

fn assert_gc_role_denials(schema: &common::Schema, owner: &mut postgres::Client) {
    for base in LOGIN_BASES {
        let role = login(schema, base);
        let allowed_sweep: bool = owner
            .query_one(
                "select has_function_privilege($1::text, 'spawn_gc_sweep(jsonb)', 'execute')",
                &[&role],
            )
            .expect("has_function_privilege sweep")
            .get(0);
        assert!(
            !allowed_sweep,
            "{role} must NOT have EXECUTE on spawn_gc_sweep"
        );

        let allowed_expire: bool = owner
            .query_one(
                "select has_function_privilege($1::text, 'spawn_agent_queue_expire_leases(text, bigint, bigint)', 'execute')",
                &[&role],
            )
            .expect("has_function_privilege expire")
            .get(0);
        assert!(
            !allowed_expire,
            "{role} must NOT have EXECUTE on spawn_agent_queue_expire_leases"
        );

        let mut conn = as_login(schema, base);
        let Err(err) = conn.query_one("select spawn_gc_sweep('{}'::jsonb)", &[]) else {
            panic!("{base} unexpectedly succeeded calling spawn_gc_sweep");
        };
        assert_eq!(
            err.code(),
            Some(&SqlState::INSUFFICIENT_PRIVILEGE),
            "unexpected SQLSTATE for {base}: {err}"
        );
        let Err(exp_err) = conn.query_one(
            "select spawn_agent_queue_expire_leases('term-x', 1, 1000)",
            &[],
        ) else {
            panic!("{base} unexpectedly succeeded calling spawn_agent_queue_expire_leases");
        };
        assert_eq!(
            exp_err.code(),
            Some(&SqlState::INSUFFICIENT_PRIVILEGE),
            "unexpected expire SQLSTATE for {base}: {exp_err}"
        );
    }
}

#[test]
fn gc_sweep_denies_all_four_restricted_roles_and_validates_policy() {
    let (pg, schema) = store("gc_roles_policy");
    let mut owner = admin(&schema);
    assert_gc_role_denials(&schema, &mut owner);

    // Even if EXECUTE were granted inside the schema, the body gate still rejects non-owner.
    let supervisor_role = login(&schema, "spawn_supervisor");
    owner
        .batch_execute(&format!(
            "grant execute on function spawn_gc_sweep(jsonb) to \"{supervisor_role}\""
        ))
        .expect("temporary grant");
    let mut sup = as_login(&schema, "spawn_supervisor");
    let err = sup
        .query_one("select spawn_gc_sweep('{}'::jsonb)", &[])
        .expect_err("body gate must reject spawn_supervisor");
    assert_eq!(err.code(), Some(&SqlState::INSUFFICIENT_PRIVILEGE));
    drop(sup);
    owner
        .batch_execute(&format!(
            "revoke execute on function spawn_gc_sweep(jsonb) from \"{supervisor_role}\""
        ))
        .expect("revoke temporary grant");

    // SQL-level strict p_policy type, key, and range validation (SQLSTATE 22023).
    for bad_sql in [
        "select spawn_gc_sweep(null::jsonb)",
        "select spawn_gc_sweep('[]'::jsonb)",
        "select spawn_gc_sweep('42'::jsonb)",
        "select spawn_gc_sweep('{\"unknown\": 1}'::jsonb)",
        "select spawn_gc_sweep('{\"stale_exec_ms\": 3600000}'::jsonb)",
        "select spawn_gc_sweep('{\"max_exec_reaps\": 10}'::jsonb)",
        "select spawn_gc_sweep('{\"apply\": \"true\"}'::jsonb)",
        "select spawn_gc_sweep('{\"queue_retention_ms\": 3599999}'::jsonb)",
        "select spawn_gc_sweep('{\"queue_retention_ms\": 31536000001}'::jsonb)",
        "select spawn_gc_sweep('{\"jobs_retention_ms\": 3599999}'::jsonb)",
        "select spawn_gc_sweep('{\"jobs_retention_ms\": 31536000001}'::jsonb)",
        "select spawn_gc_sweep('{\"max_row_deletes\": 0}'::jsonb)",
        "select spawn_gc_sweep('{\"max_row_deletes\": 100001}'::jsonb)",
    ] {
        let Err(err) = owner.query_one(bad_sql, &[]) else {
            panic!("expected 22023 on {bad_sql}");
        };
        assert_eq!(
            err.code(),
            Some(&SqlState::INVALID_PARAMETER_VALUE),
            "{bad_sql}: {err}"
        );
    }

    // Invalid host.gc payloads refused by spawn_host_record.
    let bad_host_gc = owner
        .query_one(
            "select spawn_host_record('{\"type\":\"host.gc\",\"dry_run\":\"false\"}'::jsonb)",
            &[],
        )
        .expect_err("invalid host.gc must be rejected");
    assert_eq!(bad_host_gc.code(), Some(&SqlState::INVALID_PARAMETER_VALUE));

    assert!(matches!(
        pg.gc_sweep(&GcPolicy {
            max_row_deletes: 0,
            ..GcPolicy::default()
        }),
        Err(StoreError::Rejected(_))
    ));
}

struct GcSeedIds {
    two_hours_ago: i64,
    expired_q: i64,
    fresh_delivering_q: i64,
    old_done_q: i64,
}

fn seed_stale_jobs_and_node(
    owner: &mut postgres::Client,
    two_hours_ago: i64,
    ten_minutes_ago: i64,
) {
    let forty_days_ago = ms_ago(owner, 40 * 86_400_000);
    insert_remote_job(
        owner,
        "job-old-dead-001",
        "dead_letter",
        forty_days_ago,
        Some(forty_days_ago),
    );
    insert_remote_job(
        owner,
        "job-recent-ok-001",
        "completed",
        ten_minutes_ago,
        Some(ten_minutes_ago),
    );
    insert_remote_job(owner, "job-active-q-001", "queued", forty_days_ago, None);

    owner
        .execute(
            "insert into spawn_node_state
                (node_id, name, cell_id, pubkey, boot_id, enrolled_at_ms, last_beat_ms,
                 status, spec, spec_sha256, lost_recorded)
             values ($1, 'n-stale', 'c0', $2, $3, $4, $4,
                     'active', '{}'::jsonb, $5, false)",
            &[
                &"a".repeat(64),
                &vec![7u8; 32],
                &"c".repeat(32),
                &two_hours_ago,
                &"b".repeat(64),
            ],
        )
        .expect("insert stale node");
}

fn seed_gc_fixture(owner: &mut postgres::Client) -> GcSeedIds {
    let two_hours_ago = ms_ago(owner, 7_200_000);
    let twenty_days_ago = ms_ago(owner, 20 * 86_400_000);
    let ten_minutes_ago = ms_ago(owner, 600_000);
    let five_secs_ago = ms_ago(owner, 5_000);

    owner
        .execute(
            "insert into spawn_bridge_shards (worker, shard_index, shard_total, lock_key, registered_ms)
             values ('dead-bridge-1', 0, 1, 99112233, $1)",
            &[&two_hours_ago],
        )
        .expect("insert dead shard");

    seed_execution(
        owner,
        "agent_orphan",
        "session_orphan",
        "exec_orphan_1",
        two_hours_ago,
        two_hours_ago,
    );
    seed_execution(
        owner,
        "agent_with_cmd",
        "session_with_cmd",
        "exec_with_cmd_1",
        two_hours_ago,
        two_hours_ago,
    );
    owner
        .execute(
            "insert into spawn_commands (agent_id, session_id, principal, idempotency_key, action, state, created_at_ms)
             values ('agent_with_cmd', 'session_with_cmd', 'human', 'open-cmd-1', '{\"type\":\"stop\"}'::jsonb, 'queued', $1)",
            &[&ten_minutes_ago],
        )
        .expect("insert open command");

    let expired_q = insert_queue_row(
        owner,
        &QueueSeed {
            terminal_address: "term-gc-1",
            session_id: "session_term_gc1",
            idempotency_key: "k-expired",
            status: "delivering",
            updated_at_ms: ten_minutes_ago,
            claimed_at_ms: Some(ten_minutes_ago),
            lease_ms: 60_000,
        },
    );
    let fresh_delivering_q = insert_queue_row(
        owner,
        &QueueSeed {
            terminal_address: "term-gc-2",
            session_id: "session_term_gc2",
            idempotency_key: "k-fresh-deliv",
            status: "delivering",
            updated_at_ms: five_secs_ago,
            claimed_at_ms: Some(five_secs_ago),
            lease_ms: 300_000,
        },
    );
    let old_done_q = insert_queue_row(
        owner,
        &QueueSeed {
            terminal_address: "term-gc-3",
            session_id: "session_term_gc3",
            idempotency_key: "k-old-done",
            status: "delivered",
            updated_at_ms: twenty_days_ago,
            claimed_at_ms: None,
            lease_ms: 60_000,
        },
    );

    seed_stale_jobs_and_node(owner, two_hours_ago, ten_minutes_ago);

    GcSeedIds {
        two_hours_ago,
        expired_q,
        fresh_delivering_q,
        old_done_q,
    }
}

fn assert_expired_queue_lease_and_event(owner: &mut postgres::Client, expired_q: i64) {
    let q_row = owner
        .query_one(
            "select status, revision, error, claimed_at_ms from spawn_agent_queue where id = $1",
            &[&expired_q],
        )
        .expect("expired queue row");
    assert_eq!(q_row.get::<_, String>(0), "failed");
    assert_eq!(q_row.get::<_, i32>(1), 2);
    assert_eq!(
        q_row.get::<_, Option<String>>(2).as_deref(),
        Some("delivery_lease_expired")
    );
    assert_eq!(q_row.get::<_, Option<i64>>(3), None);

    let queue_events = owner
        .query(
            "select source, source_event_id, kind
               from spawn_events
              where session_id = 'session_term_gc1'
                and event_name = 'agent.queue_updated'
              order by id",
            &[],
        )
        .expect("queue lease_expired events");
    assert_eq!(queue_events.len(), 1);
    assert_eq!(queue_events[0].get::<_, String>(0), "gateway");
    assert_eq!(
        queue_events[0].get::<_, Option<String>>(1).as_deref(),
        Some(format!("ar4c:q:{expired_q}:r2:lease_expired").as_str())
    );
    let ev_kind: Value = queue_events[0].get(2);
    assert_eq!(ev_kind["name"], "agent.queue_updated");
    assert_eq!(ev_kind["detail"]["action"], "lease_expired");
    assert_eq!(ev_kind["detail"]["status"], "failed");
    assert_eq!(ev_kind["detail"]["error"], "delivery_lease_expired");
    assert_eq!(ev_kind["detail"]["terminal_address"], "term-gc-1");
    assert_eq!(ev_kind["detail"]["queue_id"], expired_q);
    assert!(ev_kind["detail"].get("body").is_none());
    assert!(ev_kind["detail"].get("text").is_none());
}

fn assert_apply_with_live_bridge(
    pg: &PostgresStore,
    owner: &mut postgres::Client,
    seeds: &GcSeedIds,
) -> i64 {
    let (ownership, _) = pg
        .recover_worker("live-bridge-gc")
        .expect("acquire live bridge ownership");
    owner
        .execute(
            "insert into spawn_bridge_shards (worker, shard_index, shard_total, lock_key, registered_ms)
             values ('dead-bridge-2', 0, 1, 99112234, $1)",
            &[&seeds.two_hours_ago],
        )
        .expect("insert second dead shard");

    let apply = pg
        .gc_sweep(&GcPolicy {
            apply: true,
            ..GcPolicy::default()
        })
        .expect("apply sweep with live bridge");
    assert!(!apply.dry_run);
    assert_eq!(apply.active_bridges, 1);
    assert_eq!(apply.stale_shards, 1);
    assert_eq!(apply.expired_queue_leases, 1);
    assert_eq!(apply.deleted_queue_rows, 1);
    assert_eq!(apply.deleted_remote_jobs, 1);
    assert_eq!(
        apply.node_sweep.map(|n| n.lost),
        Some(1),
        "node sweep should mark silent node lost"
    );
    let audit_id = apply.audit_event_id.expect("audit event id");

    assert_eq!(
        owner
            .query_one("select count(*) from spawn_bridge_shards", &[])
            .expect("count shards")
            .get::<_, i64>(0),
        1
    );

    assert_expired_queue_lease_and_event(owner, seeds.expired_q);

    assert_eq!(
        owner
            .query_one(
                "select status from spawn_agent_queue where id = $1",
                &[&seeds.fresh_delivering_q],
            )
            .expect("fresh delivering")
            .get::<_, String>(0),
        "delivering"
    );
    assert_eq!(
        owner
            .query_one(
                "select count(*) from spawn_agent_queue where id = $1",
                &[&seeds.old_done_q],
            )
            .expect("old done gone")
            .get::<_, i64>(0),
        0
    );
    let remaining_jobs: Vec<String> = owner
        .query("select job_id from spawn_remote_jobs order by job_id", &[])
        .expect("remaining jobs")
        .into_iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(
        remaining_jobs,
        vec![
            "job-active-q-001".to_string(),
            "job-recent-ok-001".to_string()
        ]
    );
    drop(ownership);
    audit_id
}

#[test]
fn gc_sweep_dry_run_is_readonly_and_records_queue_lease_and_audit_events() {
    let (pg, schema) = store("gc_dry_run_queue_audit");
    let mut owner = admin(&schema);
    let seeds = seed_gc_fixture(&mut owner);

    let events_before: i64 = owner
        .query_one("select count(*) from spawn_events", &[])
        .expect("count spawn_events")
        .get(0);

    let dry = pg.gc_sweep(&GcPolicy::default()).expect("dry-run sweep");
    assert!(dry.dry_run);
    assert_eq!(dry.active_bridges, 0);
    assert_eq!(dry.stale_shards, 1);
    assert_eq!(dry.expired_queue_leases, 1);
    assert_eq!(dry.deleted_queue_rows, 1);
    assert_eq!(dry.deleted_remote_jobs, 1);
    assert_eq!(dry.node_sweep, None);
    assert_eq!(dry.audit_event_id, None);
    assert_eq!(
        owner
            .query_one("select count(*) from spawn_events", &[])
            .expect("count spawn_events")
            .get::<_, i64>(0),
        events_before
    );
    assert_eq!(
        owner
            .query_one(
                "select count(*) from spawn_events where session_id = 'session_term_gc1'",
                &[],
            )
            .expect("dry-run writes 0 queue events")
            .get::<_, i64>(0),
        0
    );

    let audit_id_1 = assert_apply_with_live_bridge(&pg, &mut owner, &seeds);

    let apply_no_bridge = pg
        .gc_sweep(&GcPolicy {
            apply: true,
            ..GcPolicy::default()
        })
        .expect("apply sweep without bridge");
    assert_eq!(apply_no_bridge.active_bridges, 0);
    assert_eq!(apply_no_bridge.stale_shards, 0);

    let audit_rows = owner
        .query(
            "select id, kind -> 'detail' -> 'record'
               from spawn_events
              where session_id = 'session_control'
                and event_name = 'control.recorded'
                and kind -> 'detail' -> 'record' ->> 'type' = 'host.gc'
              order by id",
            &[],
        )
        .expect("host.gc rows");
    assert_eq!(audit_rows.len(), 2);
    assert_eq!(audit_rows[0].get::<_, i64>(0), audit_id_1);
    assert_eq!(
        audit_rows[1].get::<_, i64>(0),
        apply_no_bridge.audit_event_id.expect("audit id 2")
    );
    let rec: Value = audit_rows[1].get(1);
    assert_eq!(rec["type"], "host.gc");
    assert_eq!(rec["dry_run"], false);
    assert_eq!(rec["active_bridges"], 0);
    assert!(rec["node_sweep"].is_object());

    // Re-running is idempotent: 0 stale shards, 0 leases, 0 deletes.
    let idemp = pg
        .gc_sweep(&GcPolicy {
            apply: true,
            ..GcPolicy::default()
        })
        .expect("idempotent sweep");
    assert_eq!(idemp.stale_shards, 0);
    assert_eq!(idemp.expired_queue_leases, 0);
    assert_eq!(idemp.deleted_queue_rows, 0);
    assert_eq!(idemp.deleted_remote_jobs, 0);
}

#[test]
fn gc_sweep_never_forges_execution_ended_without_bridge_or_commands() {
    let (pg, schema) = store("gc_no_reap_idle_exec");
    let mut owner = admin(&schema);
    let two_hours_ago = ms_ago(&mut owner, 7_200_000);

    seed_execution(
        &mut owner,
        "agent_idle_gc",
        "session_idle_gc",
        "exec_idle_1",
        two_hours_ago,
        two_hours_ago,
    );

    let apply = pg
        .gc_sweep(&GcPolicy {
            apply: true,
            ..GcPolicy::default()
        })
        .expect("apply gc sweep");
    assert_eq!(apply.active_bridges, 0);

    // 1. Execution remains open in agent_executions.
    assert_eq!(
        owner
            .query_one(
                "select ended_at_ms from agent_executions where execution_id = 'exec_idle_1'",
                &[],
            )
            .expect("ended_at_ms")
            .get::<_, Option<i64>>(0),
        None
    );

    // 2. Zero execution.ended events exist for that session.
    assert_eq!(
        owner
            .query_one(
                "select count(*) from spawn_events
                  where session_id = 'session_idle_gc'
                    and event_name = 'execution.ended'",
                &[],
            )
            .expect("count execution.ended")
            .get::<_, i64>(0),
        0
    );

    // 3. One-active-execution guard still rejects a second start (23P01).
    let start_kind = json!({
        "name": "execution.started",
        "detail": {
            "engine": "claude",
            "workspace": "/tmp/gc-ws",
            "command_id": 2
        }
    });
    let second_start = owner
        .query_one(
            "select out_id from spawn_append('agent_idle_gc', 'session_idle_gc', 'exec_idle_2', 'bridge', 'exec_idle_2:started', $1)",
            &[&start_kind],
        )
        .expect_err("second active execution must still be refused");
    assert_eq!(second_start.code(), Some(&SqlState::EXCLUSION_VIOLATION));

    // 4. Bridge's real end still inserts (not pre-empted by GC).
    let end_kind = json!({
        "name": "execution.ended",
        "detail": {
            "cause": "lost",
            "exit_code": null,
            "evidence": "runner gone on real bridge tick"
        }
    });
    let real_end_inserted: bool = owner
        .query_one(
            "select out_inserted from spawn_append('agent_idle_gc', 'session_idle_gc', 'exec_idle_1', 'bridge', 'exec_idle_1:ended', $1)",
            &[&end_kind],
        )
        .expect("real bridge end must succeed")
        .get(0);
    assert!(real_end_inserted);
}

fn assert_bounded_prune_and_immutable_counts(pg: &PostgresStore, owner: &mut postgres::Client) {
    let forty_days_ago = ms_ago(owner, 40 * 86_400_000);
    let two_hours_ago = ms_ago(owner, 7_200_000);

    let mission_id = pg
        .mission_add("Immutable GC check", &json!([]), "human")
        .expect("mission_add");
    seed_execution(
        owner,
        "agent_bound_1",
        "session_bound_1",
        "exec_bound_1",
        two_hours_ago,
        two_hours_ago,
    );
    seed_execution(
        owner,
        "agent_bound_2",
        "session_bound_2",
        "exec_bound_2",
        two_hours_ago + 1,
        two_hours_ago + 1,
    );
    for idx in 0..5 {
        insert_queue_row(
            owner,
            &QueueSeed {
                terminal_address: &format!("term-b-{idx}"),
                session_id: &format!("session_b_{idx}"),
                idempotency_key: &format!("key-b-{idx}"),
                status: "failed",
                updated_at_ms: forty_days_ago + i64::from(idx),
                claimed_at_ms: None,
                lease_ms: 60_000,
            },
        );
        insert_remote_job(
            owner,
            &format!("job-b-00000{idx}"),
            "completed",
            forty_days_ago + i64::from(idx),
            Some(forty_days_ago + i64::from(idx)),
        );
    }

    let events_before: i64 = owner
        .query_one("select count(*) from spawn_events", &[])
        .expect("events")
        .get(0);
    let sessions_before: i64 = owner
        .query_one("select count(*) from spawn_session_state", &[])
        .expect("sessions")
        .get(0);
    let missions_before: i64 = owner
        .query_one(
            "select count(*) from mission_missions where id = $1",
            &[&mission_id],
        )
        .expect("missions")
        .get(0);

    let bounded = pg
        .gc_sweep(&GcPolicy {
            apply: true,
            max_row_deletes: 2,
            ..GcPolicy::default()
        })
        .expect("bounded apply");
    assert_eq!(bounded.deleted_queue_rows, 2);
    assert_eq!(bounded.deleted_remote_jobs, 2);

    assert_eq!(
        owner
            .query_one("select count(*) from spawn_events", &[])
            .expect("events after")
            .get::<_, i64>(0),
        events_before + 1
    );
    assert_eq!(
        owner
            .query_one("select count(*) from spawn_session_state", &[])
            .expect("sessions after")
            .get::<_, i64>(0),
        sessions_before
    );
    assert_eq!(
        owner
            .query_one(
                "select count(*) from mission_missions where id = $1",
                &[&mission_id],
            )
            .expect("missions after")
            .get::<_, i64>(0),
        missions_before
    );
}

fn assert_active_refs_and_concurrency(
    pg: &PostgresStore,
    owner: &mut postgres::Client,
    schema: &str,
) {
    let two_hours_ago = ms_ago(owner, 7_200_000);
    let lease_expires_ms = two_hours_ago + 3_600_000;
    owner
        .execute(
            "insert into spawn_remote_jobs
                (job_id, cell_id, kind, state, spec, requires, cost, node_id, lease_expires_ms, enqueued_at_ms)
             values (
                'job-active-ref-01',
                'c0',
                'gate',
                'leased',
                '{\"artifact_urls\":[{\"role\":\"delta\",\"url\":\"/node/v1/artifacts/sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\"}]}'::jsonb,
                '{\"registry\":\"blake3:1111111111111111111111111111111111111111111111111111111111111111\"}'::jsonb,
                '{}'::jsonb,
                $1,
                $2,
                $3
             )",
            &[&"a".repeat(64), &lease_expires_ms, &two_hours_ago],
        )
        .expect("insert leased remote job");
    let refs = pg.active_remote_job_refs().expect("active refs");
    assert!(refs.job_ids.contains("job-active-ref-01"));
    assert!(
        refs.artifact_digests
            .contains("sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
    );
    assert!(
        refs.artifact_digests
            .contains("blake3:1111111111111111111111111111111111111111111111111111111111111111")
    );

    let barrier = Barrier::new(4);
    let url = common::schema_url(schema);
    std::thread::scope(|scope| {
        for idx in 0..4 {
            let b = &barrier;
            let u = &url;
            scope.spawn(move || {
                let mut client = postgres::Client::connect(u, postgres::NoTls).expect("connect");
                b.wait();
                if idx % 2 == 0 {
                    client
                        .query_one("select spawn_gc_sweep('{\"apply\":true}'::jsonb)", &[])
                        .expect("concurrent gc_sweep");
                } else {
                    client
                        .query_one(
                            "select spawn_host_record('{\"type\":\"host.disk\",\"path\":\"/tmp\",\"state\":\"recovered\",\"free_bytes\":100}'::jsonb)",
                            &[],
                        )
                        .expect("concurrent host_record");
                }
            });
        }
    });
}

#[test]
fn gc_sweep_respects_bounds_and_never_deletes_immutable_ledgers_and_no_deadlock() {
    let (pg, schema) = store("gc_bounds_immutable");
    let mut owner = admin(&schema);
    assert_bounded_prune_and_immutable_counts(&pg, &mut owner);
    assert_active_refs_and_concurrency(&pg, &mut owner, &schema);
}
