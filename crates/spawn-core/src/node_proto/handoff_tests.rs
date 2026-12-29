use super::*;

const SNAP: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const TREE: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";
const SECRET: &str = "ghp_1234567890abcdef1234567890abcdef1234";

fn boundary() -> DataBoundary {
    DataBoundary {
        cell_id: "c0".to_string(),
        project: "spawn".to_string(),
        classification: DataClassification::Internal {},
        required_labels: Vec::new(),
    }
}

fn handoff() -> CrossModelHandoff {
    CrossModelHandoff {
        version: 1,
        goal: "complete work".to_string(),
        constraints: vec![],
        data_boundary: boundary(),
        progress: HandoffProgress {
            checkpoint_turn_seq: 1,
            checkpoint_lease_epoch: 1,
            snapshot_digest: SNAP.to_string(),
            tree_digest: TREE.to_string(),
            context_bundle_digest: None,
            summary: "done".to_string(),
            completed_items: vec![],
            pending_items: vec![],
        },
        evidence: vec![],
        native_session: NativeSessionDisposition::PortableHandoffRequired {
            reason: NativeIncompatReason::HostChanged {},
        },
        attribution: HandoffAttribution {
            task_id: Some(1),
            mission_id: Some("42".to_string()),
            lineage_root_job_id: "root".to_string(),
            predecessor_job_id: "prev".to_string(),
            source_engine: "claude".to_string(),
            source_model: "model-a".to_string(),
            target_engine: "codex".to_string(),
            target_model: "model-b".to_string(),
        },
    }
}

fn target() -> TargetExecutionAuth {
    TargetExecutionAuth {
        engine: "codex".to_string(),
        model: "model-b".to_string(),
        authorized_models: vec!["model-b".to_string()],
        boundary: boundary(),
        node_labels: Vec::new(),
    }
}

fn assert_leak(handoff: &CrossModelHandoff, field_prefix: &str) {
    let error = validate_cross_model_handoff(handoff, &target())
        .expect_err("credential leak must be rejected");
    assert!(
        matches!(
            error,
            HandoffRefusal::CredentialLeakDetected { ref field }
                if field.starts_with(field_prefix)
        ),
        "unexpected error: {error:?}"
    );
}

#[test]
fn credential_check_covers_progress_items_evidence_and_attribution() {
    let mut h = handoff();
    h.progress.completed_items = vec![format!("token {SECRET}")];
    assert_leak(&h, "progress.completed_items[0]");

    let mut h = handoff();
    h.progress.pending_items = vec![format!("token {SECRET}")];
    assert_leak(&h, "progress.pending_items[0]");

    let mut h = handoff();
    h.evidence = vec![HandoffEvidence::Check {
        name: "clippy".to_string(),
        passed: true,
        summary: format!("leaked {SECRET}"),
    }];
    assert_leak(&h, "evidence[0].summary");

    let mut h = handoff();
    h.evidence = vec![HandoffEvidence::Blob {
        path: format!("docs/{SECRET}.md"),
        digest: SNAP.to_string(),
    }];
    assert_leak(&h, "evidence[0].path");

    let mut h = handoff();
    h.attribution.source_model = format!("model {SECRET}");
    assert_leak(&h, "attribution.source_model");

    assert!(validate_cross_model_handoff(&handoff(), &target()).is_ok());
}

#[test]
fn credential_check_covers_data_boundary_and_native_session_id() {
    let mut h = handoff();
    h.data_boundary.cell_id = format!("c0 {SECRET}");
    let err = validate_handoff_text_and_digests(&h).expect_err("cell leak");
    assert!(
        matches!(err, HandoffRefusal::CredentialLeakDetected { ref field } if field == "data_boundary.cell_id"),
        "unexpected error: {err:?}"
    );

    let mut h = handoff();
    h.data_boundary.project = format!("spawn {SECRET}");
    let err = validate_handoff_text_and_digests(&h).expect_err("project leak");
    assert!(
        matches!(err, HandoffRefusal::CredentialLeakDetected { ref field } if field == "data_boundary.project"),
        "unexpected error: {err:?}"
    );

    let mut h = handoff();
    h.data_boundary.required_labels = vec![format!("label {SECRET}")];
    let err = validate_handoff_text_and_digests(&h).expect_err("label leak");
    assert!(
        matches!(err, HandoffRefusal::CredentialLeakDetected { ref field } if field == "data_boundary.required_labels[0]"),
        "unexpected error: {err:?}"
    );

    let mut h = handoff();
    h.native_session = NativeSessionDisposition::CompatibleSameHostResume {
        session_id: format!("session {SECRET}"),
    };
    let err = validate_handoff_text_and_digests(&h).expect_err("session leak");
    assert!(
        matches!(err, HandoffRefusal::CredentialLeakDetected { ref field } if field == "native_session.session_id"),
        "unexpected error: {err:?}"
    );
}

#[test]
fn rejects_unsupported_handoff_versions() {
    for version in [0, 2] {
        let mut h = handoff();
        h.version = version;
        assert_eq!(
            validate_cross_model_handoff(&h, &target()),
            Err(HandoffRefusal::UnsupportedVersion { version })
        );
    }
}
