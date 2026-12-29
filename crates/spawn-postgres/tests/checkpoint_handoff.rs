//! Human checkpoint actions and the owner's source-bound recovery lookup.

mod common;

use serde_json::json;

#[test]
fn latest_approved_checkpoint_handoff_is_scoped_to_the_source() {
    let (store, schema) = common::store("checkpoint_handoff");
    let mission = store.mission_add("handoff", &json!([]), "human").unwrap();
    let task = store
        .task_assign(mission, "ephemeral", "worker", "brief", "default")
        .unwrap();
    let job = "handoff-source";
    let snapshot = format!("sha256:{}", "a".repeat(64));
    let tree = format!("sha256:{}", "b".repeat(64));
    let mut admin = common::admin(&schema);
    admin
        .execute(
            "insert into spawn_remote_jobs(job_id, kind, task_id, spec, enqueued_at_ms)
         values ($1, 'agent', $2, '{}', 0)",
            &[&job, &task],
        )
        .unwrap();
    admin
        .execute(
            "insert into spawn_snapshots(id, git_oid, tree, project, created_at_ms)
         values ($1, repeat('c', 40), $2, 'test', 0)",
            &[&snapshot, &tree],
        )
        .unwrap();
    admin
        .execute(
            "insert into spawn_remote_checkpoints(job_id, lease_epoch, turn_seq, node_id,
             snapshot_digest, tree_digest, source_event_id, idempotency_key, recorded_at_ms)
         values ($1, 1, 1, 'origin', $2, $3, 'source', 'key', 0)",
            &[&job, &snapshot, &tree],
        )
        .unwrap();
    let lookup = |task, job: &str, digest: &str| {
        store
            .latest_approved_checkpoint_handoff(task, job, digest)
            .unwrap()
    };
    assert_eq!(lookup(Some(task), job, &snapshot), None);

    let human = common::login_store(&schema, "spawn_human");
    for item in ["first approval", "second approval"] {
        let handoff = json!({"progress": {"snapshot_digest": snapshot, "completed_items": [item]}, "attribution": {"predecessor_job_id": job}});
        let action = json!({"action": "handoff", "job_id": job, "idempotency_key": item, "handoff": handoff});
        let result = human.human_task_checkpoint_action(task, &action).unwrap();
        assert!(
            result["branch"].is_string(),
            "expected human branch creation: {result}"
        );
        assert_eq!(lookup(Some(task), job, &snapshot), Some(handoff.clone()));
        assert_eq!(lookup(None, job, &snapshot), Some(handoff));
    }
    assert_eq!(lookup(Some(task + 1), job, &snapshot), None);
    assert_eq!(lookup(Some(task), "another-source", &snapshot), None);
    assert_eq!(lookup(Some(task), job, &tree), None);
}

#[test]
fn mismatched_handoff_snapshot_is_rejected_at_write_time() {
    let (store, schema) = common::store("checkpoint_handoff_mismatch");
    let mission = store.mission_add("handoff", &json!([]), "human").unwrap();
    let task = store
        .task_assign(mission, "ephemeral", "worker", "brief", "default")
        .unwrap();
    let job = "handoff-mismatch";
    let snapshot = format!("sha256:{}", "a".repeat(64));
    let other = format!("sha256:{}", "d".repeat(64));
    let tree = format!("sha256:{}", "b".repeat(64));
    let mut admin = common::admin(&schema);
    admin
        .execute(
            "insert into spawn_remote_jobs(job_id, kind, task_id, spec, enqueued_at_ms)
         values ($1, 'agent', $2, '{}', 0)",
            &[&job, &task],
        )
        .unwrap();
    admin
        .execute(
            "insert into spawn_snapshots(id, git_oid, tree, project, created_at_ms)
         values ($1, repeat('c', 40), $2, 'test', 0)",
            &[&snapshot, &tree],
        )
        .unwrap();
    admin
        .execute(
            "insert into spawn_remote_checkpoints(job_id, lease_epoch, turn_seq, node_id,
             snapshot_digest, tree_digest, source_event_id, idempotency_key, recorded_at_ms)
         values ($1, 1, 1, 'origin', $2, $3, 'source', 'key', 0)",
            &[&job, &snapshot, &tree],
        )
        .unwrap();
    let human = common::login_store(&schema, "spawn_human");
    let handoff = json!({
        "progress": {"snapshot_digest": other, "completed_items": ["tampered"]},
        "attribution": {"predecessor_job_id": job},
    });
    let action = json!({
        "action": "handoff",
        "job_id": job,
        "idempotency_key": "mismatch",
        "handoff": handoff,
    });
    let err = human
        .human_task_checkpoint_action(task, &action)
        .expect_err("mismatched handoff snapshot must be rejected");
    assert!(
        err.to_string()
            .contains("does not match confirmed checkpoint snapshot_digest"),
        "unexpected error: {err}"
    );
    assert_eq!(
        store
            .latest_approved_checkpoint_handoff(Some(task), job, &snapshot)
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .latest_approved_checkpoint_handoff(Some(task), job, &other)
            .unwrap(),
        None
    );
    let refs: i64 = admin
        .query_one(
            "select count(*) from spawn_refs where name like $1",
            &[&format!("handoff/task-{task}-%")],
        )
        .unwrap()
        .get(0);
    assert_eq!(refs, 0, "rejected handoff must not create a branch");
}

#[test]
fn mismatched_recovery_spec_handoff_snapshot_is_rejected_at_write_time() {
    let (store, schema) = common::store("checkpoint_handoff_recovery_spec");
    let mission = store.mission_add("handoff", &json!([]), "human").unwrap();
    let task = store
        .task_assign(mission, "ephemeral", "worker", "brief", "default")
        .unwrap();
    let job = "handoff-recovery";
    let snapshot = format!("sha256:{}", "a".repeat(64));
    let other = format!("sha256:{}", "d".repeat(64));
    let tree = format!("sha256:{}", "b".repeat(64));
    let mut admin = common::admin(&schema);
    admin
        .execute(
            "insert into spawn_remote_jobs(job_id, kind, task_id, spec, enqueued_at_ms)
         values ($1, 'agent', $2, '{\"inputs\":{\"engine\":\"claude\"}}', 0)",
            &[&job, &task],
        )
        .unwrap();
    admin
        .execute(
            "insert into spawn_snapshots(id, git_oid, tree, project, created_at_ms)
         values ($1, repeat('c', 40), $2, 'test', 0)",
            &[&snapshot, &tree],
        )
        .unwrap();
    admin
        .execute(
            "insert into spawn_remote_checkpoints(job_id, lease_epoch, turn_seq, node_id,
             snapshot_digest, tree_digest, source_event_id, idempotency_key, recorded_at_ms)
         values ($1, 1, 1, 'origin', $2, $3, 'source', 'key', 0)",
            &[&job, &snapshot, &tree],
        )
        .unwrap();
    let handoff = json!({
        "progress": {"snapshot_digest": other, "completed_items": ["tampered"]},
        "attribution": {"predecessor_job_id": job},
    });
    let action = json!({
        "action": "handoff",
        "job_id": job,
        "idempotency_key": "nested-mismatch",
        "recovery_spec": {"handoff": handoff},
    });
    let err = store
        .human_task_checkpoint_action(task, &action)
        .expect_err("mismatched recovery_spec.handoff snapshot must be rejected");
    let message = err.to_string();
    assert!(
        message.contains("recovery_spec.handoff progress.snapshot_digest")
            && message.contains("does not match confirmed checkpoint snapshot_digest"),
        "unexpected error: {message}"
    );
    let events: i64 = admin
        .query_one(
            "select count(*) from spawn_events where event_name = 'node.recorded'
               and kind #>> '{detail,record,type}' = 'checkpoint.action'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(
        events, 0,
        "rejected handoff must not record an action event"
    );
    let successors: i64 = admin
        .query_one(
            "select count(*) from spawn_remote_jobs where job_id <> $1",
            &[&job],
        )
        .unwrap()
        .get(0);
    assert_eq!(
        successors, 0,
        "rejected handoff must not enqueue a recovery successor"
    );
}
