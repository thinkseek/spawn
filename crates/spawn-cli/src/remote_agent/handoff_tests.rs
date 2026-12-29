use serde_json::{Value, json};
use spawn_postgres::RemoteCheckpointRow;

use super::{ckpt_progress_and_evidence, handoff_goal};

fn source_checkpoint() -> RemoteCheckpointRow {
    serde_json::from_value(json!({
        "job_id": "handoff-source", "lease_epoch": 1, "turn_seq": 2, "node_id": "origin",
        "snapshot_digest": format!("sha256:{}", "a".repeat(64)), "tree_digest": format!("sha256:{}", "b".repeat(64)),
        "context_bundle_digest": format!("sha256:{}", "c".repeat(64)), "summary": "ledger summary",
        "source_event_id": "source", "idempotency_key": "key", "reason": "manual", "recorded_at_ms": 10,
    })).unwrap()
}

fn approved(ckpt: &RemoteCheckpointRow) -> Value {
    let (mut progress, evidence) = ckpt_progress_and_evidence(ckpt, None, None).unwrap();
    progress
        .completed_items
        .push("wrote regression test".into());
    progress.pending_items.push("ship patch".into());
    progress.summary = "not the authoritative summary".into();
    let mut envelope = json!({
        "version": 1, "goal": "approved goal",
        "attribution": {"predecessor_job_id": ckpt.job_id, "lineage_root_job_id": ckpt.job_id,
            "source_engine": "claude", "source_model": "first", "target_engine": "codex", "target_model": "second"},
        "data_boundary": {"cell_id": "c0", "project": "test", "classification": {"level": "internal"}},
        "native_session": {"kind": "portable_handoff_required", "reason": {"reason": "model_changed"}},
        "progress": progress, "evidence": evidence,
    });
    envelope["evidence"]
        .as_array_mut()
        .unwrap()
        .push(json!({"kind": "test", "name": "regression", "passed": true}));
    envelope
}

#[test]
fn handoff_preserves_work_and_evidence_without_duplicating_ledger_facts() {
    let ckpt = source_checkpoint();
    let mut event = approved(&ckpt);
    let mut fallback = event.clone();
    fallback["progress"]["completed_items"] = json!(["older approval"]);
    let (progress, evidence) =
        ckpt_progress_and_evidence(&ckpt, Some(&event), Some(&fallback)).unwrap();
    assert_eq!(progress.completed_items, ["wrote regression test"]);
    assert_eq!(progress.pending_items, ["ship patch"]);
    assert_eq!(progress.summary, "ledger summary");
    assert_eq!(json!(evidence), event["evidence"]);

    event["evidence"].as_array_mut().unwrap().drain(..2);
    let (from_spec, appended) = ckpt_progress_and_evidence(&ckpt, None, Some(&event)).unwrap();
    assert_eq!(from_spec, progress);
    assert_eq!(
        appended,
        [
            evidence[2].clone(),
            evidence[0].clone(),
            evidence[1].clone()
        ]
    );
}

#[test]
fn handoff_mismatched_sources_never_merge_and_no_event_keeps_ledger_defaults() {
    let ckpt = source_checkpoint();
    let defaults = ckpt_progress_and_evidence(&ckpt, None, None).unwrap();
    assert!(defaults.0.completed_items.is_empty() && defaults.0.pending_items.is_empty());
    assert_eq!(defaults.1.len(), 2);
    let valid = approved(&ckpt);
    for path in [
        "/progress/snapshot_digest",
        "/attribution/predecessor_job_id",
    ] {
        let mut wrong = valid.clone();
        *wrong.pointer_mut(path).unwrap() = json!("different source");
        assert_eq!(
            ckpt_progress_and_evidence(&ckpt, None, Some(&wrong)).unwrap(),
            defaults
        );
        assert!(ckpt_progress_and_evidence(&ckpt, Some(&wrong), Some(&valid)).is_err());
    }
}

#[test]
fn handoff_goal_preserves_initial_prompt_with_legacy_prompt_fallback() {
    assert_eq!(
        handoff_goal(
            &json!({"initial_prompt": "Fix the flaky test", "prompt": "stale legacy text"}),
            Some("checkpoint summary"),
        ),
        "Fix the flaky test"
    );
    assert_eq!(
        handoff_goal(
            &json!({"initial_prompt": "  ", "prompt": "Legacy prompt"}),
            Some("checkpoint summary"),
        ),
        "Legacy prompt"
    );
    assert_eq!(
        handoff_goal(&json!({"prompt": ""}), Some("checkpoint summary")),
        "checkpoint summary"
    );
    assert_eq!(
        handoff_goal(&json!({}), None),
        "Continue verified task from confirmed workspace checkpoint"
    );
}
