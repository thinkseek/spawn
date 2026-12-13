//! Real PostgreSQL durability, single-fire wake idempotency, reader-login
//! visibility, and upstream double-charge reconciliation tests for issue #735.

use serde_json::json;
use spawn_core::event::{ENGINE, EventKind, ModelProfile, NewEvent, Source};
use spawn_core::id::{AgentId, CommandId, ExecutionId, SessionId, WorkspaceId};
use spawn_core::port::EventLog;
use spawn_core::task_recovery::{
    AttemptOutcome, AuthFailureCause, HandlerKind, HumanDecisionReason, PoolEventOutcome,
    QuotaPoolEvent, RecoveryAttemptRecord, RecoveryPhase, RemoteFaultKind, TaskRecoveryEvent,
};
use spawn_postgres::{PostgresStore, role_url_with_passfile};

mod common;
use common::{admin, schema_url, store};

fn seed_mission(client: &mut postgres::Client) {
    let m_rec = json!({
        "type": "mission.added", "id": 1, "text": "m-735",
        "origin": "human", "sources": ["/tmp/r"]
    });
    client
        .execute("select spawn_control_record($1)", &[&m_rec])
        .expect("mission");
}

fn seed_task(client: &mut postgres::Client, task_id: i64, delivered: bool) {
    let t_rec = json!({
        "type": "task.assigned", "id": task_id, "mission_id": 1, "kind": "ephemeral",
        "created_by": "human", "agent_id": format!("agent_worker_{task_id}"),
        "session_id": format!("session_worker_{task_id}"), "brief": "fix recovery"
    });
    client
        .execute("select spawn_control_record($1)", &[&t_rec])
        .expect("task");
    if delivered {
        let d_rec = json!({"type": "task.delivered", "id": task_id, "command_id": 1});
        client
            .execute("select spawn_control_record($1)", &[&d_rec])
            .expect("deliver");
    }
}

fn seed_mission_task(client: &mut postgres::Client, task_id: i64, delivered: bool) {
    seed_mission(client);
    seed_task(client, task_id, delivered);
}

fn record_execution_usage(
    owner: &PostgresStore,
    task_id: i64,
    exec_num: u64,
    msg_id: &str,
    at_ms: i64,
) {
    let agent = AgentId::new(format!("agent_worker_{task_id}")).unwrap();
    let session = SessionId::new(format!("session_worker_{task_id}")).unwrap();
    let exec = ExecutionId::for_command(CommandId(exec_num));
    let start = NewEvent {
        agent_id: agent.clone(),
        session_id: session.clone(),
        execution_id: Some(exec.clone()),
        source: Source::Bridge,
        source_event_id: Some(format!("start-{exec_num}")),
        kind: EventKind::ExecutionStarted {
            engine: ENGINE.to_string(),
            workspace: WorkspaceId::new(format!("1:/workspaces/{task_id}")).unwrap(),
            command_id: CommandId(exec_num),
            fork: None,
            model: ModelProfile::Default,
            transcript_from: None,
            launch: None,
        },
    };
    let usage = NewEvent {
        agent_id: agent.clone(),
        session_id: session.clone(),
        execution_id: Some(exec.clone()),
        source: Source::Claude,
        source_event_id: Some(format!("usage-{msg_id}")),
        kind: EventKind::ModelUsage {
            message_id: msg_id.to_string(),
            model: "claude-sonnet-4-6".to_string(),
            at_ms,
            input_tokens: 100_000,
            output_tokens: 0,
            cache_write_tokens: 0,
            cache_read_tokens: 0,
        },
    };
    let end = NewEvent {
        agent_id: agent,
        session_id: session,
        execution_id: Some(exec),
        source: Source::Bridge,
        source_event_id: Some(format!("end-{exec_num}")),
        kind: EventKind::ExecutionEnded {
            cause: spawn_core::event::EndCause::Exited,
            exit_code: Some(0),
            signal: None,
            evidence: None,
        },
    };
    for ev in [start, usage, end] {
        owner.append(ev).expect("append event");
    }
}

#[test]
fn durable_recovery_single_wake_and_restart_survival() {
    let (owner, schema) = store("recovery_wake");
    let mut client = admin(&schema);
    seed_mission_task(&mut client, 10, false);

    let now = 1_800_000_000_000_i64;
    let retry_at = now + 45_000;
    let scheduled = TaskRecoveryEvent::RetryScheduled {
        task_id: 10,
        record: RecoveryAttemptRecord {
            attempt: 1,
            job_id: "agent-00000001".to_string(),
            at_ms: now,
            engine: Some("claude".to_string()),
            model: Some("sonnet".to_string()),
            preset_id: Some("p-primary".to_string()),
            quota_pool: Some("pool-a".to_string()),
            outcome: AttemptOutcome::RateLimited {},
            reason: "429 Retry-After 45s".to_string(),
            fallback_to_preset: None,
            fallback_to_pool: None,
            next_retry_at_ms: Some(retry_at),
        },
        max_attempts: 3,
        next_retry_at_ms: retry_at,
        wake_seq: 1,
        fault: RemoteFaultKind::RateLimited {
            retry_after_ms: Some(45_000),
        },
    };
    let fault_key = "task-recovery:fault:10:agent-00000001:1";
    assert!(
        owner
            .append_task_recovery_event(fault_key, &scheduled)
            .expect("append")
    );
    assert!(
        !owner
            .append_task_recovery_event(fault_key, &scheduled)
            .expect("dedupe")
    );

    let restarted = PostgresStore::connect_with_options(
        &schema_url(&schema),
        &spawn_postgres::ConnectOptions::default(),
    )
    .expect("restarted store");
    let due = restarted.scheduled_recovery_tasks().expect("scheduled");
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].task_id, 10);
    assert_eq!(
        due[0].state.due_wake_seq(
            &due[0].task_state,
            due[0].mission_active_unpaused,
            retry_at - 1
        ),
        None
    );
    assert_eq!(
        due[0]
            .state
            .due_wake_seq(&due[0].task_state, due[0].mission_active_unpaused, retry_at),
        Some(1)
    );

    let wake_evt = TaskRecoveryEvent::WakeConsumed {
        task_id: 10,
        wake_seq: 1,
        new_job_id: "agent-00000002".to_string(),
        at_ms: retry_at,
        preset_id: Some("p-primary".to_string()),
        quota_pool: Some("pool-a".to_string()),
    };
    let wake_key = "task-recovery:wake:10:1";
    assert!(
        restarted
            .append_task_recovery_event(wake_key, &wake_evt)
            .expect("wake 1")
    );
    assert!(
        !restarted
            .append_task_recovery_event(wake_key, &wake_evt)
            .expect("wake 2")
    );

    let session_count: i64 = client
        .query_one(
            "select count(*) from spawn_session_state where session_id = 'session_control'",
            &[],
        )
        .expect("count")
        .get(0);
    assert_eq!(session_count, 0);
}

#[test]
fn quota_pool_reauth_triggers_once_across_restart() {
    let (owner, schema) = store("recovery_pool_reauth");
    for (i, at_ms) in [(1, 1000_i64), (2, 2000), (3, 3000)] {
        let ev = QuotaPoolEvent::AuthFailed {
            pool_id: "pool-x".to_string(),
            cause: AuthFailureCause::Http401 {},
            at_ms,
            reason: format!("401 #{i}"),
        };
        assert!(
            owner
                .append_quota_pool_event(&format!("qp:{i}"), &ev)
                .expect("append")
        );
    }

    let restarted = PostgresStore::connect_with_options(
        &schema_url(&schema),
        &spawn_postgres::ConnectOptions::default(),
    )
    .expect("restarted");
    let mut tracker = restarted.quota_pool_tracker().expect("tracker");
    let pool = tracker.get("pool-x").expect("pool-x");
    assert!(pool.needs_reauth());
    assert_eq!(pool.reauth_triggers, 1);
    let out = tracker.apply(&QuotaPoolEvent::AuthFailed {
        pool_id: "pool-x".to_string(),
        cause: AuthFailureCause::Http401 {},
        at_ms: 4000,
        reason: "401 #4".to_string(),
    });
    assert_eq!(out, PoolEventOutcome::Updated {});
}

#[test]
fn least_privilege_reader_sees_preserved_double_charge_bills() {
    let (owner, schema) = store("recovery_double_bill");
    let mut client = admin(&schema);
    seed_mission_task(&mut client, 22, true);

    let now_db: i64 = client
        .query_one("select spawn_now_ms()", &[])
        .expect("now")
        .get(0);
    record_execution_usage(&owner, 22, 1, "msg_bill_1", now_db + 1_000);
    record_execution_usage(&owner, 22, 2, "msg_bill_2", now_db + 5_000);

    let prices = json!({
        "claude-sonnet-4-6": {
            "input": 3.0,
            "output": 15.0,
            "cache_write": 3.75,
            "cache_read": 0.30
        }
    });
    assert_eq!(owner.cost_record(&prices).expect("cost_record"), 2);

    // A genuine post-recovery chain (failover execution that succeeded) puts
    // task 22 in the recovery-state set; only then may double-billing surface.
    append_successful_recovery(&owner, 22, "task-recovery:success:22:2", now_db + 9_000);

    let reader_url =
        role_url_with_passfile(&schema_url(&schema), "spawn_reader", None).expect("reader url");
    let reader = PostgresStore::connect_with_options(
        &reader_url,
        &spawn_postgres::ConnectOptions::default(),
    )
    .expect("reader store");
    let views = reader.task_recovery_views().expect("reader views");
    let view = views.get(&22).expect("task 22 reconciliation view");
    assert_eq!(view.phase, RecoveryPhase::Clear {});
    assert_eq!(
        view.handler,
        HandlerKind::Human {
            reason: HumanDecisionReason::ReconcileBilling {}
        }
    );
    let recon = view
        .billing_reconciliation
        .as_ref()
        .expect("billing_reconciliation present");
    assert_eq!(recon.bill_count, 2);
    assert_eq!(recon.total_usd, "0.60");
    assert_eq!(recon.preserved_bills.len(), 2);
    assert_eq!(recon.preserved_bills[0].message_id, "msg_bill_1");
    assert_eq!(recon.preserved_bills[1].message_id, "msg_bill_2");
}

fn append_successful_recovery(owner: &PostgresStore, task_id: i64, key: &str, at_ms: i64) {
    let event = TaskRecoveryEvent::AttemptSucceeded {
        task_id,
        record: RecoveryAttemptRecord {
            attempt: 2,
            job_id: format!("agent-{task_id:012}"),
            at_ms,
            engine: Some("claude".to_string()),
            model: Some("claude-sonnet-4-6".to_string()),
            preset_id: Some("p-fallback".to_string()),
            quota_pool: Some("pool-b".to_string()),
            outcome: AttemptOutcome::Succeeded {},
            reason: "failover execution succeeded".to_string(),
            fallback_to_preset: None,
            fallback_to_pool: None,
            next_retry_at_ms: None,
        },
    };
    owner
        .append_task_recovery_event(key, &event)
        .expect("append recovery");
}

#[test]
fn normal_multi_execution_tasks_without_recovery_emit_no_views_or_alerts() {
    // Exact live false-positive shape: tasks with several ordinary executions
    // (revise/restart) but ZERO recovery events must produce no recovery view
    // at all, so /api/missions stays slim and /api/home stays quiet.
    let (owner, schema) = store("recovery_fp_normal_only");
    let mut client = admin(&schema);
    seed_mission(&mut client);
    for task_id in [1, 2, 4] {
        seed_task(&mut client, task_id, true);
        let now_db: i64 = client
            .query_one("select spawn_now_ms()", &[])
            .expect("now")
            .get(0);
        record_execution_usage(
            &owner,
            task_id,
            1,
            &format!("t{task_id}_m1"),
            now_db + 1_000,
        );
        record_execution_usage(
            &owner,
            task_id,
            2,
            &format!("t{task_id}_m2"),
            now_db + 2_000,
        );
    }
    let prices = json!({
        "claude-sonnet-4-6": {"input": 3.0, "output": 15.0, "cache_write": 3.75, "cache_read": 0.30}
    });
    assert_eq!(owner.cost_record(&prices).expect("cost_record"), 6);

    let views = owner.task_recovery_views().expect("views");
    assert!(views.is_empty(), "no recovery state => no views: {views:?}");
}

#[test]
fn recovery_views_scope_charges_to_recovery_tasks_only() {
    // A genuine post-recovery task is flagged; a historical normal task with
    // the same multi-execution shape is never pulled into the projection even
    // though the charge query now runs (states is non-empty).
    let (owner, schema) = store("recovery_fp_scoped");
    let mut client = admin(&schema);
    seed_mission(&mut client);
    seed_task(&mut client, 30, true);
    seed_task(&mut client, 31, true);

    let now_db: i64 = client
        .query_one("select spawn_now_ms()", &[])
        .expect("now")
        .get(0);
    record_execution_usage(&owner, 30, 1, "rec_m1", now_db + 1_000);
    record_execution_usage(&owner, 30, 2, "rec_m2", now_db + 5_000);
    record_execution_usage(&owner, 31, 1, "normal_m1", now_db + 1_000);
    record_execution_usage(&owner, 31, 2, "normal_m2", now_db + 2_000);

    let prices = json!({
        "claude-sonnet-4-6": {"input": 3.0, "output": 15.0, "cache_write": 3.75, "cache_read": 0.30}
    });
    assert_eq!(owner.cost_record(&prices).expect("cost_record"), 4);
    append_successful_recovery(&owner, 30, "task-recovery:success:30:2", now_db + 9_000);

    let views = owner.task_recovery_views().expect("views");
    let recovered = views.get(&30).expect("recovery task 30 view");
    let recon = recovered
        .billing_reconciliation
        .as_ref()
        .expect("genuine double charge flagged");
    assert_eq!(recon.bill_count, 2);
    assert_eq!(recon.total_usd, "0.60");
    assert!(
        !views.contains_key(&31),
        "normal task 31 without recovery must not be projected"
    );
}
