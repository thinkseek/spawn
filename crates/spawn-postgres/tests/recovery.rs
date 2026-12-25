//! Consolidated recovery, durable task-recovery, follow-ups, legacy follow-up read contract,
//! and objective-retirement matrix (objectives 028/210/223, #417, #735).

use std::collections::BTreeMap;

use postgres::error::SqlState;
use serde_json::{Value, json};
use spawn_core::follow_up::{KeyError, Refusal, Request};
use spawn_core::id::{CommandId, SessionId};
use spawn_core::task_recovery::{
    AttemptOutcome, PoolAdmission, PoolTracker, PoolWaitReason, QuotaPoolEvent,
    RecoveryAttemptRecord, RemoteFaultKind, TaskRecoveryEvent,
};
use spawn_core::time::Timestamp;
use spawn_postgres::{RemoteJobKind, RemoteJobSpec};
mod common;
use common::{admin, as_login, login_store, store};

#[test]
fn host_recovery_records_validation_owner_rbac_and_facts() {
    let (store, schema) = store("recovery_host_matrix");
    let mut db = admin(&schema);

    let intr = |cause: &str, path: &str, due: Value| {
        json!({
            "type": "execution.interrupted", "agent_id": "agent_worker_rec", "session_id": "session_worker_rec",
            "execution_id": "exec_1", "cause": cause, "evidence": {"exit_code": 0}, "path": path, "attempt": 1, "due_ms": due, "fact_event_id": 7
        })
    };
    for (c, p, d) in [
        ("crashed", "resume", json!(1000)),
        ("model_unavailable", "wait", json!(2000)),
        ("stopped", "final", Value::Null),
    ] {
        assert!(
            db.query_one("select spawn_host_record($1)", &[&intr(c, p, d)])
                .unwrap()
                .get::<_, i64>(0)
                > 0
        );
    }
    assert!(
        db.query_one(
            "select spawn_host_record($1)",
            &[&intr("unknown_cause", "resume", json!(1))]
        )
        .is_err()
    );
    assert!(
        as_login(&schema, "spawn_supervisor")
            .query_one(
                "select spawn_host_record($1)",
                &[&intr("crashed", "resume", json!(1))]
            )
            .is_err()
    );

    assert!(
        store
            .recovery_facts(&SessionId::new("session_worker_rec").unwrap())
            .unwrap()
            .is_object()
    );
    assert!(store.model_finals().unwrap().is_array());
}

#[test]
fn task_recovery_durability_idempotent_wake_and_reader_visibility() {
    let (owner, schema) = store("task_recovery_matrix");
    let reader = login_store(&schema, "spawn_reader");
    let m = owner.mission_add("TR", &json!([]), "human").unwrap();
    let t = owner
        .task_assign(m, "ephemeral", "w", "brief", "default")
        .unwrap();
    let now = 1_800_000_000_000_i64;
    let retry_at = now + 45_000;

    let ev = TaskRecoveryEvent::RetryScheduled {
        task_id: t,
        record: RecoveryAttemptRecord {
            attempt: 1,
            job_id: "agent-00000001".into(),
            at_ms: now,
            engine: Some("claude".into()),
            model: Some("sonnet".into()),
            preset_id: Some("p-primary".into()),
            quota_pool: Some("pool-a".into()),
            outcome: AttemptOutcome::RateLimited {},
            reason: "429".into(),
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
    assert!(owner.append_task_recovery_event("tr-1", &ev).unwrap());
    assert!(
        !owner.append_task_recovery_event("tr-1", &ev).unwrap(),
        "single-fire idempotent"
    );

    let due = owner.scheduled_recovery_tasks().unwrap();
    assert_eq!((due.len(), due[0].task_id), (1, t));
    assert!(!reader.task_recovery_views().unwrap().is_empty());
}

fn pool_agent_job(job_id: &str, mission: i64, task: i64) -> RemoteJobSpec {
    let base = "d".repeat(40);
    RemoteJobSpec {
        job_id: job_id.into(),
        kind: RemoteJobKind::Agent,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: Some(mission),
        task_id: Some(task),
        spec: json!({"timeout_s": 14_400, "inputs": {"engine": "claude", "terminal": job_id,
            "workspace": {"repo": "spawn", "base": base}, "prompt_mode": "oneshot"}}),
        requires: BTreeMap::new(),
        cost: BTreeMap::from([
            ("agent_claude".to_string(), 1),
            ("tmpfs_mb".to_string(), 32_768),
        ]),
        base_commit: Some(base),
        max_attempts: None,
        queue_wait_ms: None,
        attended_on: None,
        required_labels: Vec::new(),
    }
}

#[test]
fn pool_admission_reads_active_dispatch_jobs_and_durable_aimd_state() {
    let (owner, schema) = store("pool_aimd_dispatch");
    let mut db = admin(&schema);
    let mission = owner.mission_add("POOL-AIMD", &json!([]), "human").unwrap();
    let t1 = owner
        .task_assign(mission, "ephemeral", "w1", "one", "default")
        .unwrap();
    let t2 = owner
        .task_assign(mission, "ephemeral", "w2", "two", "default")
        .unwrap();
    for task in [t1, t2] {
        db.execute(
            "update mission_tasks set preset_id = 'p-aimd' where id = $1",
            &[&task],
        )
        .unwrap();
    }
    owner
        .remote_job_enqueue(&pool_agent_job("agent-aimd-01", mission, t1))
        .unwrap();
    owner
        .remote_job_enqueue(&pool_agent_job("agent-aimd-02", mission, t2))
        .unwrap();
    let active = owner.active_agent_jobs_by_preset().unwrap();
    assert_eq!(active.get("p-aimd"), Some(&2));

    let now = 1_800_000_100_000_i64;
    let until = now + 30_000;
    let cooled = QuotaPoolEvent::Cooled {
        pool_id: "pool-a".into(),
        cooling_until_ms: until,
        reason: "rate_limited".into(),
    };
    assert!(
        owner
            .append_quota_pool_event("aimd-cool-1", &cooled)
            .unwrap()
    );
    let events = owner.quota_pool_events().unwrap();
    let tracker = PoolTracker::fold_with_cap(&events, 4);
    assert_eq!(tracker.get("pool-a").expect("pool").admitted, 2);
    assert!(matches!(
        tracker.admission("pool-a", until, 2),
        PoolAdmission::Wait {
            reason: PoolWaitReason::Concurrency {},
            ..
        }
    ));

    db.execute(
        "update spawn_remote_jobs set state = 'cancelled', finished_at_ms = $1 \
         where job_id in ('agent-aimd-01', 'agent-aimd-02')",
        &[&now],
    )
    .unwrap();
    assert!(owner.active_agent_jobs_by_preset().unwrap().is_empty());
    assert!(matches!(
        tracker.admission("pool-a", until, 0),
        PoolAdmission::Admit {
            admitted: 2,
            cap: 4
        }
    ));

    let admitted = QuotaPoolEvent::Admitted {
        pool_id: "pool-a".into(),
        job_id: "agent-aimd-03".into(),
        at_ms: until,
    };
    assert!(
        owner
            .append_quota_pool_event("aimd-admit-1", &admitted)
            .unwrap()
    );
    let events = owner.quota_pool_events().unwrap();
    let tracker = PoolTracker::fold_with_cap(&events, 4);
    assert!(matches!(
        tracker.admission("pool-a", until + 1, 0),
        PoolAdmission::Wait {
            reason: PoolWaitReason::Spacing {},
            until_ms: Some(next)
        } if next == until + 10_000
    ));
}

#[test]
fn follow_ups_lifecycle_rbac_and_legacy_u0080_read_contract() {
    let (owner, schema) = store("follow_ups_matrix");
    let mut db = admin(&schema);
    let reader = login_store(&schema, "spawn_reader");
    let sup = login_store(&schema, "spawn_supervisor");
    let sess = SessionId::new("session_fu_test").unwrap();
    let now = Timestamp(owner.database_now_ms().unwrap());

    let parse = |key: &str, due: i64, note: &str| {
        let req: Request =
            serde_json::from_value(json!({"when": {"at": due}, "note": note, "key": key})).unwrap();
        req.validate(now, 0).unwrap()
    };
    let r1 = parse("k1", now.0 + 120_000, "check PR");
    let id1 = owner.follow_up_set(&sess, &r1).unwrap();
    assert_eq!(reader.open_follow_ups().unwrap().1.len(), 1);
    assert!(sup.follow_up_set(&sess, &r1).is_err());
    owner.follow_up_told(id1, CommandId(77)).unwrap();
    assert!(
        owner
            .list_follow_ups(Some(&sess))
            .unwrap()
            .1
            .iter()
            .any(|f| f.id == id1)
    );

    let r2 = parse("k2", now.0 + 130_000, "cancel me");
    let id2 = owner.follow_up_set(&sess, &r2).unwrap();
    owner.follow_up_cancel(id2).unwrap();
    db.batch_execute("select spawn_control_refold()").unwrap();
    assert!(owner.open_follow_ups().unwrap().1.is_empty());

    // Legacy U+0080 key read contract: open_follow_ups survives poison row while write validation rejects it.
    let poison = format!(
        "insert into spawn_follow_ups (id,session_id,key,due_ms,note,set_by,set_at_ms,status) values (9801,'{}',convert_from(decode('6bc2806331','hex'),'UTF8'),{},'poison','contract',{},'open')",
        sess.as_str(),
        now.0,
        now.0
    );
    if let Err(e) = db.batch_execute(&poison) {
        assert_eq!(e.code(), Some(&SqlState::CHECK_VIOLATION));
        let cons: Vec<String> = db.query("select quote_ident(conname) from pg_constraint where conrelid='spawn_follow_ups'::regclass and contype='c' and pg_get_constraintdef(oid) like '%[[:cntrl:]]%'", &[]).unwrap().iter().map(|r| r.get(0)).collect();
        for c in cons {
            db.batch_execute(&format!("alter table spawn_follow_ups drop constraint {c}"))
                .unwrap();
        }
        db.batch_execute(&poison).unwrap();
    }
    let (_, rows) = owner.open_follow_ups().unwrap();
    assert!(rows.iter().any(|r| r.id().as_i64() == 9801));
    let bad: Request =
        serde_json::from_value(json!({"when": {"at": now.0}, "note": "n", "key": "k\u{80}c1"}))
            .unwrap();
    assert!(matches!(
        bad.validate_with_open_replay(now, 0, &sess, &rows),
        Err(Refusal::Key(KeyError::ControlChar))
    ));
}

#[test]
fn objective_retire_records_validates_and_filters_reads() {
    let (store, schema) = store("retire_matrix");
    let mut db = admin(&schema);
    let ctrl = |c: &mut postgres::Client, v: &Value| {
        c.query_one("select spawn_control_record($1)", &[v])
            .unwrap()
            .get::<_, i64>(0)
    };
    ctrl(
        &mut db,
        &json!({"type": "mission.added", "id": 1, "text": "M1", "origin": "human", "sources": []}),
    );
    ctrl(
        &mut db,
        &json!({"type": "mission.configured", "id": 1, "gate": "/g", "accept": "gate", "objectives": {"backlog": "/b", "resident": "r_1"}}),
    );

    store.objective_retire(&json!({"type": "objective.retired", "id": 1, "objective": 42, "kind": "obsolete", "by": "human", "reason": "no longer needed"})).unwrap();
    assert!(store.objective_retire(&json!({"type": "objective.retired", "id": 1, "objective": 42, "kind": "obsolete", "by": "human", "reason": "dup"})).is_err());
    assert!(store.objective_retire(&json!({"type": "objective.retired", "id": 1, "objective": 43, "kind": "invalid", "by": "human", "reason": "x"})).is_err());
    assert!(
        store.objective_missions().unwrap()[0]["retired"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["objective"] == 42)
    );
    assert_eq!(
        store.mission_board(50).unwrap()["missions"][0]["retired"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    db.batch_execute("select spawn_control_refold()").unwrap();
    assert!(
        store.objective_missions().unwrap()[0]["retired"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["objective"] == 42)
    );
}

#[test]
fn task_trace_aggregates_jobs_sessions_cost_recovery_and_gate_edges() {
    let (owner, schema) = store("task_trace_causal");
    let mut db = admin(&schema);
    let reader = login_store(&schema, "spawn_reader");
    let mission = owner.mission_add("TRACE", &json!([]), "human").unwrap();
    let task = owner
        .task_assign(mission, "ephemeral", "worker-trace", "trace me", "default")
        .unwrap();

    for sql in [
        format!(
            "insert into spawn_remote_jobs (job_id, kind, state, mission_id, task_id, spec, \
             enqueued_at_ms, leased_at_ms, finished_at_ms, exit_code) values \
             ('agent-trace-01', 'agent', 'dead_letter', {mission}, {task}, \
             '{{\"inputs\":{{\"engine\":\"claude\",\"model\":\"model-a\"}}}}', 1000, 2000, 5000, 1)"
        ),
        format!(
            "insert into spawn_remote_jobs (job_id, kind, state, mission_id, task_id, spec, \
             enqueued_at_ms, leased_at_ms, finished_at_ms, exit_code) values \
             ('gate-trace-01', 'gate', 'completed', {mission}, {task}, '{{}}', 2000, 3000, 7000, 0)"
        ),
        format!(
            "insert into spawn_remote_jobs (job_id, kind, state, mission_id, task_id, spec, \
             enqueued_at_ms) values \
             ('agent-trace-02', 'agent', 'queued', {mission}, {task}, '{{}}', 8000)"
        ),
    ] {
        db.execute(&sql, &[]).unwrap();
    }
    db.execute(
        "insert into spawn_cost_messages (message_id, execution_id, agent_id, session_id, \
         task_id, mission_id, model, at_ms, input_tokens, output_tokens, cache_write_tokens, \
         cache_read_tokens, usd, event_id, event_at_ms, recorded_at_ms) values \
         ('m-trace-1', 'exec_agent-trace-01', 'worker-trace', 'session-trace-cost', null, $1, \
         'model-a', 4000, 100, 20, 0, 0, null, 1, 4000, 4000)",
        &[&mission],
    )
    .unwrap();
    owner
        .append_task_recovery_event(
            "trace-wake-1",
            &TaskRecoveryEvent::WakeConsumed {
                task_id: task,
                wake_seq: 1,
                new_job_id: "agent-trace-01".into(),
                at_ms: 4500,
                preset_id: Some("p-a".into()),
                quota_pool: Some("pool-a".into()),
            },
        )
        .unwrap();
    db.execute(
        "insert into mission_task_stage_facts \
         (task_id, session_seq, event_type, recorded_at_ms, verdict) values \
         ($1, 990001, 'task.gated', 6000, 'fail'), \
         ($1, 990002, 'task.reviewed', 7000, 'rejected')",
        &[&task],
    )
    .unwrap();

    let trace = reader.task_trace(task).unwrap().expect("trace");
    assert_eq!(trace["task"]["id"], task);
    assert_eq!(trace["jobs"].as_array().unwrap().len(), 3);
    assert_eq!(trace["time"]["model_ms"], 3000);
    assert_eq!(trace["time"]["gate_ms"], 4000);
    assert_eq!(trace["time"]["queue_ms"], 2000);
    assert!(trace["cost"]["usd"].is_null());
    assert_eq!(trace["cost"]["unpriced_tokens"], 120);
    assert_eq!(trace["cost"]["messages"], 1);
    assert_eq!(trace["cost"]["unpriced_messages"], 1);
    assert_eq!(trace["missing"]["jobs_without_lease"], 1);
    assert_eq!(trace["missing"]["terminal_jobs_without_finish"], 0);
    assert_eq!(trace["missing"]["jobs_without_usage"], 1);
    assert_eq!(trace["missing"]["cost_rows_linked_by_execution"], 1);
    assert_eq!(trace["missing"]["recovery_events_unparsed"], 0);
    assert!(
        trace["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["session_id"] == "session-trace-cost")
    );
    assert_eq!(trace["recovery"].as_array().unwrap().len(), 1);
    assert_eq!(trace["recovery"][0]["kind"], "wake_consumed");
    let stages = trace["stages"].as_array().unwrap();
    assert!(stages.iter().any(|s| s["stage"] == "gated"));
    assert!(stages.iter().any(|s| s["stage"] == "reviewed"));
    assert!(owner.task_trace(task + 999_999).unwrap().is_none());
}
