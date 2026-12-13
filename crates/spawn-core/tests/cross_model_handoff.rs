//! Acceptance tests for Issue #736 cross-model portable handoff,
//! data-boundary enforcement, native-session incompatibility fallback,
//! and honest sync-risk / recoverable-scope assessment.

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

fn sample_handoff() -> CrossModelHandoff {
    CrossModelHandoff {
        version: 1,
        goal: "Complete verifiable checkpoint recovery for issue #736".to_string(),
        constraints: vec![
            "Never overwrite newer commits".to_string(),
            "Stay inside cell c0".to_string(),
        ],
        data_boundary: DataBoundary {
            cell_id: "c0".to_string(),
            project: "spawn".to_string(),
            classification: DataClassification::Confidential {},
            required_labels: vec!["sandbox:namespace".to_string(), "tier:secure".to_string()],
        },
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
        boundary: DataBoundary {
            cell_id: "c0".to_string(),
            project: "spawn".to_string(),
            classification: DataClassification::Confidential {},
            required_labels: vec!["sandbox:namespace".to_string(), "tier:secure".to_string()],
        },
        node_labels: vec![
            "sandbox:namespace".to_string(),
            "tier:secure".to_string(),
            "arch:x86_64".to_string(),
        ],
    }
}

#[test]
fn authorized_cross_model_handoff_passes_even_when_native_session_incompatible() {
    let compat = evaluate_native_session_compat(&NativeSessionCompatInput {
        source_node_id: "node-a",
        target_node_id: "node-b",
        source_engine: "claude",
        target_engine: "codex",
        source_model: "claude-sonnet-4-6",
        target_model: "gpt-5.4",
        resume_eligibility: NativeResumeEligibility::Attended {
            archive_verified: true,
        },
        native_session_id: Some("sess-native-1"),
    });
    assert_eq!(
        compat,
        NativeSessionDisposition::PortableHandoffRequired {
            reason: NativeIncompatReason::HostChanged {}
        }
    );

    let same_host_model_switch = evaluate_native_session_compat(&NativeSessionCompatInput {
        source_node_id: "node-a",
        target_node_id: "node-a",
        source_engine: "claude",
        target_engine: "claude",
        source_model: "claude-sonnet-4-6",
        target_model: "claude-opus-4-6",
        resume_eligibility: NativeResumeEligibility::Attended {
            archive_verified: true,
        },
        native_session_id: Some("sess-native-1"),
    });
    assert_eq!(
        same_host_model_switch,
        NativeSessionDisposition::PortableHandoffRequired {
            reason: NativeIncompatReason::ModelChanged {}
        }
    );

    let same_everything = evaluate_native_session_compat(&NativeSessionCompatInput {
        source_node_id: "node-a",
        target_node_id: "node-a",
        source_engine: "claude",
        target_engine: "claude",
        source_model: "claude-sonnet-4-6",
        target_model: "claude-sonnet-4-6",
        resume_eligibility: NativeResumeEligibility::Attended {
            archive_verified: true,
        },
        native_session_id: Some("sess-native-1"),
    });
    assert_eq!(
        same_everything,
        NativeSessionDisposition::CompatibleSameHostResume {
            session_id: "sess-native-1".to_string()
        }
    );

    let handoff = sample_handoff();
    assert!(validate_cross_model_handoff(&handoff, &authorized_target()).is_ok());
}

#[test]
fn cross_data_boundary_and_unauthorized_model_handoffs_are_strictly_rejected() {
    let handoff = sample_handoff();

    // 1. Unauthorized model
    let mut bad_model = authorized_target();
    bad_model.authorized_models = vec!["claude-sonnet-4-6".to_string()];
    assert!(matches!(
        validate_cross_model_handoff(&handoff, &bad_model),
        Err(HandoffRefusal::UnauthorizedModel { .. })
    ));

    // 2. Cross-cell data boundary
    let mut bad_cell = authorized_target();
    bad_cell.boundary.cell_id = "c1-external".to_string();
    assert!(matches!(
        validate_cross_model_handoff(&handoff, &bad_cell),
        Err(HandoffRefusal::CrossCellBoundary { .. })
    ));

    // 3. Cross-project data boundary
    let mut bad_project = authorized_target();
    bad_project.boundary.project = "other-repo".to_string();
    assert!(matches!(
        validate_cross_model_handoff(&handoff, &bad_project),
        Err(HandoffRefusal::CrossProjectBoundary { .. })
    ));

    // 4. Data classification downgrade
    let mut bad_class = authorized_target();
    bad_class.boundary.classification = DataClassification::Internal {};
    assert!(matches!(
        validate_cross_model_handoff(&handoff, &bad_class),
        Err(HandoffRefusal::ClassificationDowngrade { .. })
    ));

    // 5. Missing mandatory boundary label on target node
    let mut bad_labels = authorized_target();
    bad_labels.node_labels = vec!["sandbox:namespace".to_string()];
    assert!(matches!(
        validate_cross_model_handoff(&handoff, &bad_labels),
        Err(HandoffRefusal::MissingBoundaryLabel { label }) if label == "tier:secure"
    ));

    // 6. Credential leakage in handoff text
    let mut leaky = sample_handoff();
    leaky.goal = "use ghp_1234567890abcdef1234567890abcdef1234 to push".to_string();
    assert!(matches!(
        validate_cross_model_handoff(&leaky, &authorized_target()),
        Err(HandoffRefusal::CredentialLeakDetected { .. })
    ));
}

#[test]
fn sync_assessment_distinguishes_pre_confirm_and_post_confirm_disconnect() {
    // Pre-confirmation disconnect: zero confirmed checkpoints, node went offline overnight.
    let pre_confirm = assess_task_sync(&TaskSyncInput {
        now_ms: 1_700_050_000_000,
        task_state: "delivered".to_string(),
        job_state: Some("dead_letter".to_string()),
        node_online: false,
        base_commit: Some("a".repeat(40)),
        last_activity_at_ms: Some(1_700_000_050_000),
        checkpoint_count: 0,
        latest_checkpoint: None,
    });
    assert_eq!(pre_confirm.unsynced_risk, UnsyncedRisk::Unrecoverable {});
    assert_eq!(pre_confirm.last_sync_at_ms, None);
    assert!(matches!(
        pre_confirm.recoverable_scope,
        RecoverableScope::BaseCommitOnly {
            unconfirmed_edits_lost: true,
            ..
        }
    ));

    // Post-confirmation disconnect with later unconfirmed activity: honest High risk + confirmed scope only.
    let post_confirm = assess_task_sync(&TaskSyncInput {
        now_ms: 1_700_050_000_000,
        task_state: "delivered".to_string(),
        job_state: Some("dead_letter".to_string()),
        node_online: false,
        base_commit: Some("a".repeat(40)),
        last_activity_at_ms: Some(1_700_000_090_000),
        checkpoint_count: 2,
        latest_checkpoint: Some(LatestConfirmedCheckpoint {
            turn_seq: 2,
            snapshot_digest: SNAP.to_string(),
            tree_digest: TREE.to_string(),
            recorded_at_ms: 1_700_000_060_000,
            attachments: CheckpointAttachments::ContextOnly {},
        }),
    });
    assert_eq!(post_confirm.unsynced_risk, UnsyncedRisk::High {});
    assert_eq!(post_confirm.last_sync_at_ms, Some(1_700_000_060_000));
    assert!(matches!(
        post_confirm.recoverable_scope,
        RecoverableScope::ConfirmedCheckpoint {
            turn_seq: 2,
            unconfirmed_edits_at_risk: true,
            has_context_bundle: true,
            ..
        }
    ));
}
