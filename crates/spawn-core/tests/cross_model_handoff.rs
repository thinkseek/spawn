//! Acceptance tests for cross-model portable handoff, data-boundary enforcement,
//! native-session compatibility, and sync-risk assessment.

use spawn_core::node_proto::handoff::{
    CheckpointAttachments, CrossModelHandoff, DataBoundary, DataClassification, HandoffAttribution,
    HandoffEvidence, HandoffProgress, HandoffRefusal, LatestConfirmedCheckpoint,
    NativeIncompatReason, NativeResumeEligibility, NativeSessionCompatInput,
    NativeSessionDisposition, RecoverableScope, TargetExecutionAuth, TaskSyncInput, UnsyncedRisk,
    assess_task_sync, evaluate_native_session_compat, validate_cross_model_handoff,
};

const SNAP: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const TREE: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";
const CTX: &str = "sha256:3333333333333333333333333333333333333333333333333333333333333333";

fn boundary() -> DataBoundary {
    DataBoundary {
        cell_id: "c0".to_string(),
        project: "spawn".to_string(),
        classification: DataClassification::Confidential {},
        required_labels: vec!["sandbox:namespace".to_string(), "tier:secure".to_string()],
    }
}

fn sample_handoff() -> CrossModelHandoff {
    CrossModelHandoff {
        version: 1,
        goal: "Complete verifiable checkpoint recovery for issue #736".to_string(),
        constraints: vec![
            "Never overwrite newer commits".to_string(),
            "Stay inside cell c0".to_string(),
        ],
        data_boundary: boundary(),
        progress: HandoffProgress {
            checkpoint_turn_seq: 4,
            checkpoint_lease_epoch: 2,
            snapshot_digest: SNAP.to_string(),
            tree_digest: TREE.to_string(),
            context_bundle_digest: Some(CTX.to_string()),
            summary: "Implemented CAS verifier; pending failover tests".to_string(),
            completed_items: vec!["CAS digest verifier".to_string()],
            pending_items: vec!["Overnight disconnect drill".to_string()],
        },
        evidence: vec![
            HandoffEvidence::Blob {
                path: "crates/spawn-host/src/checkpoint_policy.rs".to_string(),
                digest: SNAP.to_string(),
            },
            HandoffEvidence::Test {
                name: "verifiable_checkpoints".to_string(),
                passed: true,
                digest: Some(CTX.to_string()),
            },
            HandoffEvidence::Check {
                name: "clippy".to_string(),
                passed: true,
                summary: "zero warnings".to_string(),
            },
        ],
        native_session: NativeSessionDisposition::PortableHandoffRequired {
            reason: NativeIncompatReason::ModelChanged {},
        },
        attribution: HandoffAttribution {
            task_id: Some(736),
            mission_id: Some("42".to_string()),
            lineage_root_job_id: "agent-root-001".to_string(),
            predecessor_job_id: "agent-prev-002".to_string(),
            source_engine: "claude".to_string(),
            source_model: "claude-sonnet-4-6".to_string(),
            target_engine: "codex".to_string(),
            target_model: "gpt-5.4".to_string(),
        },
    }
}

fn authorized_target() -> TargetExecutionAuth {
    TargetExecutionAuth {
        engine: "codex".to_string(),
        model: "gpt-5.4".to_string(),
        authorized_models: vec!["gpt-5.4".to_string(), "o3".to_string()],
        boundary: boundary(),
        node_labels: vec![
            "sandbox:namespace".to_string(),
            "tier:secure".to_string(),
            "arch:x86_64".to_string(),
        ],
    }
}

#[test]
fn authorized_cross_model_handoff_passes_even_when_native_session_incompatible() {
    let compat = |target_node, target_engine, target_model| {
        evaluate_native_session_compat(&NativeSessionCompatInput {
            source_node_id: "node-a",
            target_node_id: target_node,
            source_engine: "claude",
            target_engine,
            source_model: "claude-sonnet-4-6",
            target_model,
            resume_eligibility: NativeResumeEligibility::Attended {
                archive_verified: true,
            },
            native_session_id: Some("sess-native-1"),
        })
    };
    assert_eq!(
        compat("node-b", "codex", "gpt-5.4"),
        NativeSessionDisposition::PortableHandoffRequired {
            reason: NativeIncompatReason::HostChanged {}
        }
    );
    assert_eq!(
        compat("node-a", "claude", "claude-opus-4-6"),
        NativeSessionDisposition::PortableHandoffRequired {
            reason: NativeIncompatReason::ModelChanged {}
        }
    );
    assert_eq!(
        compat("node-a", "claude", "claude-sonnet-4-6"),
        NativeSessionDisposition::CompatibleSameHostResume {
            session_id: "sess-native-1".to_string()
        }
    );
    assert!(validate_cross_model_handoff(&sample_handoff(), &authorized_target()).is_ok());
}

#[test]
fn cross_data_boundary_and_unauthorized_model_handoffs_are_strictly_rejected() {
    let handoff = sample_handoff();
    let check = |mutate: fn(&mut TargetExecutionAuth)| {
        let mut t = authorized_target();
        mutate(&mut t);
        validate_cross_model_handoff(&handoff, &t)
    };
    assert!(matches!(
        check(|t| t.authorized_models = vec!["claude-sonnet-4-6".into()]),
        Err(HandoffRefusal::UnauthorizedModel { .. })
    ));
    assert!(matches!(
        check(|t| t.boundary.cell_id = "c1-external".into()),
        Err(HandoffRefusal::CrossCellBoundary { .. })
    ));
    assert!(matches!(
        check(|t| t.boundary.project = "other-repo".into()),
        Err(HandoffRefusal::CrossProjectBoundary { .. })
    ));
    assert!(matches!(
        check(|t| t.boundary.classification = DataClassification::Internal {}),
        Err(HandoffRefusal::ClassificationDowngrade { .. })
    ));
    assert!(matches!(
        check(|t| t.node_labels = vec!["sandbox:namespace".into()]),
        Err(HandoffRefusal::MissingBoundaryLabel { label }) if label == "tier:secure"
    ));

    let mut leaky = sample_handoff();
    leaky.goal = "use ghp_1234567890abcdef1234567890abcdef1234 to push".to_string();
    assert!(matches!(
        validate_cross_model_handoff(&leaky, &authorized_target()),
        Err(HandoffRefusal::CredentialLeakDetected { .. })
    ));
}

#[test]
fn sync_assessment_distinguishes_pre_confirm_and_post_confirm_disconnect() {
    let base = |last_activity_at_ms, checkpoint_count, latest_checkpoint| {
        assess_task_sync(&TaskSyncInput {
            now_ms: 1_700_050_000_000,
            task_state: "delivered".to_string(),
            job_state: Some("dead_letter".to_string()),
            node_online: false,
            base_commit: Some("a".repeat(40)),
            last_activity_at_ms: Some(last_activity_at_ms),
            checkpoint_count,
            latest_checkpoint,
        })
    };
    let pre = base(1_700_000_050_000, 0, None);
    assert_eq!(pre.unsynced_risk, UnsyncedRisk::Unrecoverable {});
    assert_eq!(pre.last_sync_at_ms, None);
    assert!(matches!(
        pre.recoverable_scope,
        RecoverableScope::BaseCommitOnly {
            unconfirmed_edits_lost: true,
            ..
        }
    ));

    let post = base(
        1_700_000_090_000,
        2,
        Some(LatestConfirmedCheckpoint {
            turn_seq: 2,
            snapshot_digest: SNAP.to_string(),
            tree_digest: TREE.to_string(),
            recorded_at_ms: 1_700_000_060_000,
            attachments: CheckpointAttachments::ContextOnly {},
        }),
    );
    assert_eq!(post.unsynced_risk, UnsyncedRisk::High {});
    assert_eq!(post.last_sync_at_ms, Some(1_700_000_060_000));
    assert!(matches!(
        post.recoverable_scope,
        RecoverableScope::ConfirmedCheckpoint {
            turn_seq: 2,
            unconfirmed_edits_at_risk: true,
            has_context_bundle: true,
            ..
        }
    ));
}
