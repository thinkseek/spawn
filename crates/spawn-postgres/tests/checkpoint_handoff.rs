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
