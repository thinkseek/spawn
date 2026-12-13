//! Checkpoint corruption-fallback selection and authorized cross-model handoff
//! validation for `spawn remote-agent recover` (`#736`).

use std::path::Path;

use serde_json::{Value, json};
use spawn_cas::Store;
use spawn_core::node_proto::handoff::{
    CrossModelHandoff, DataBoundary, DataClassification, HandoffAttribution, HandoffEvidence,
    HandoffProgress, NativeResumeEligibility, NativeSessionCompatInput,
    evaluate_native_session_compat, json_string_array, resolve_authorized_models,
    validate_cross_model_handoff,
};
use spawn_host::{
    CheckpointCandidate, CheckpointSelection, DamagedCheckpoint, select_valid_checkpoint,
};
use spawn_postgres::{NodeV1, PostgresStore, RemoteCheckpointRow, RemoteJob};

/// Selected confirmed checkpoint along with any corruption-fallback metadata.
#[derive(Debug, Clone)]
pub(super) struct SelectedCheckpoint {
    pub(super) row: RemoteCheckpointRow,
    pub(super) fallback_used: bool,
    pub(super) skipped_damaged: Vec<DamagedCheckpoint>,
}

/// Convert a PostgreSQL confirmed checkpoint row into a CAS verification candidate.
pub(super) fn row_to_candidate(row: &RemoteCheckpointRow) -> CheckpointCandidate {
    CheckpointCandidate {
        turn_seq: u64::try_from(row.turn_seq).ok(),
        lease_epoch: u64::try_from(row.lease_epoch).ok(),
        snapshot_digest: row.snapshot_digest.clone(),
        tree_digest: row.tree_digest.clone(),
        context_bundle_digest: row.context_bundle_digest.clone(),
        transcript_tail_digest: row.transcript_tail_digest.clone(),
        recorded_at_ms: row.recorded_at_ms,
    }
}

/// Select the target confirmed checkpoint for `old_job_id`.
///
/// When `cas_dir` is supplied, every candidate checkpoint is verified by SHA-256
/// against the CAS store in newest-to-oldest order; if the newest checkpoint is
/// damaged or missing objects, safely falls back to the previous valid
/// checkpoint and records the skipped entries.
pub(super) fn select_recoverable_checkpoint(
    store: &PostgresStore,
    old_job_id: &str,
    requested_turn: Option<u64>,
    cas_dir: Option<&Path>,
) -> Result<Option<SelectedCheckpoint>, String> {
    let mut rows = store
        .remote_job_checkpoints(old_job_id)
        .map_err(|error| error.to_string())?;
    if let Some(turn) = requested_turn {
        rows.retain(|row| u64::try_from(row.turn_seq).ok() == Some(turn));
    }
    if rows.is_empty() {
        return Ok(None);
    }

    let Some(cas_root) = cas_dir else {
        return Ok(Some(SelectedCheckpoint {
            row: rows.remove(0),
            fallback_used: false,
            skipped_damaged: Vec::new(),
        }));
    };

    let cas = Store::open(cas_root)
        .map_err(|error| format!("open CAS root {}: {error}", cas_root.display()))?;
    let candidates: Vec<CheckpointCandidate> = rows.iter().map(row_to_candidate).collect();

    let (chosen, fallback_used, skipped_damaged) = match select_valid_checkpoint(&cas, &candidates)
    {
        CheckpointSelection::LatestValid { candidate, .. } => (candidate, false, Vec::new()),
        CheckpointSelection::FallbackToPreviousValid {
            chosen,
            skipped_damaged,
            ..
        } => (chosen, true, skipped_damaged),
        CheckpointSelection::NoneValid { damaged } => {
            return Err(format!(
                "no valid confirmed checkpoint in CAS for job {old_job_id} ({} damaged candidate(s))",
                damaged.len()
            ));
        }
    };
    let row = rows
        .into_iter()
        .find(|r| {
            r.snapshot_digest == chosen.snapshot_digest
                && u64::try_from(r.turn_seq).ok() == chosen.turn_seq
        })
        .ok_or_else(|| "selected checkpoint vanished from candidate list".to_string())?;
    Ok(Some(SelectedCheckpoint {
        row,
        fallback_used,
        skipped_damaged,
    }))
}

/// Build and strictly validate a portable [`CrossModelHandoff`] envelope for
/// recovering `old_job` onto `destination` with `(target_engine, target_model)`.
pub(super) fn build_and_validate_handoff(
    old_job: &RemoteJob,
    ckpt: &RemoteCheckpointRow,
    destination: &NodeV1,
    target_engine: &str,
    target_model: &str,
) -> Result<CrossModelHandoff, String> {
    let inputs = old_job.spec.get("inputs").unwrap_or(&Value::Null);
    let source_engine = inputs
        .get("engine")
        .and_then(Value::as_str)
        .unwrap_or("claude");
    let source_model = inputs
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("default");
    let project = inputs
        .get("workspace")
        .and_then(|ws| ws.get("repo"))
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_string();
    let goal = inputs
        .get("prompt")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| ckpt.summary.as_deref().filter(|s| !s.trim().is_empty()))
        .unwrap_or("Continue verified task from confirmed workspace checkpoint")
        .to_string();

    let required_labels = json_string_array(old_job.requires.get("labels"));
    let mut constraints: Vec<String> = required_labels
        .iter()
        .map(|label| format!("required_label:{label}"))
        .collect();
    if let Some(base) = old_job.base_commit.as_deref() {
        constraints.push(format!("base_commit:{base}"));
    }

    let target_node_id = destination.node_id.as_deref().unwrap_or_default();
    let native_session = evaluate_native_session_compat(&NativeSessionCompatInput {
        source_node_id: &ckpt.node_id,
        target_node_id,
        source_engine,
        target_engine,
        source_model,
        target_model,
        resume_eligibility: if old_job.attended_on.is_some() {
            NativeResumeEligibility::Attended {
                archive_verified: false,
            }
        } else {
            NativeResumeEligibility::Unattended {}
        },
        native_session_id: ckpt.native_session_id.as_deref(),
    });

    let evidence = build_handoff_evidence(ckpt);
    let progress = build_handoff_progress(ckpt);
    let boundary = DataBoundary {
        cell_id: old_job.cell_id.clone(),
        project: project.clone(),
        classification: DataClassification::Internal {},
        required_labels: required_labels.clone(),
    };
    let handoff = CrossModelHandoff {
        version: 1,
        goal,
        constraints,
        data_boundary: boundary,
        progress,
        evidence,
        native_session,
        attribution: HandoffAttribution {
            task_id: old_job.task_id,
            mission_id: old_job.mission_id.map(|m| m.to_string()),
            lineage_root_job_id: old_job
                .spec
                .get("recovered_from_job_id")
                .and_then(Value::as_str)
                .unwrap_or(&old_job.job_id)
                .to_string(),
            predecessor_job_id: old_job.job_id.clone(),
            source_engine: source_engine.to_string(),
            source_model: source_model.to_string(),
            target_engine: target_engine.to_string(),
            target_model: target_model.to_string(),
        },
    };

    let target_auth = build_target_auth(
        destination,
        source_engine,
        source_model,
        target_engine,
        target_model,
        project,
        required_labels,
    );

    validate_cross_model_handoff(&handoff, &target_auth)
        .map_err(|refusal| format!("cross-model handoff refused: {refusal}"))?;
    Ok(handoff)
}

fn build_handoff_evidence(ckpt: &RemoteCheckpointRow) -> Vec<HandoffEvidence> {
    let mut evidence = vec![HandoffEvidence::Check {
        name: "checkpoint_digest_confirmed".to_string(),
        passed: true,
        summary: format!(
            "turn {} snapshot {} confirmed at {}",
            ckpt.turn_seq, ckpt.snapshot_digest, ckpt.recorded_at_ms
        ),
    }];
    if let Some(ctx) = ckpt.context_bundle_digest.as_deref() {
        evidence.push(HandoffEvidence::Blob {
            path: ".spawn/checkpoint-context.json".to_string(),
            digest: ctx.to_string(),
        });
    }
    evidence
}

fn build_handoff_progress(ckpt: &RemoteCheckpointRow) -> HandoffProgress {
    HandoffProgress {
        checkpoint_turn_seq: u64::try_from(ckpt.turn_seq).unwrap_or(1),
        checkpoint_lease_epoch: u64::try_from(ckpt.lease_epoch).unwrap_or(1),
        snapshot_digest: ckpt.snapshot_digest.clone(),
        tree_digest: ckpt.tree_digest.clone(),
        context_bundle_digest: ckpt.context_bundle_digest.clone(),
        summary: ckpt
            .summary
            .clone()
            .unwrap_or_else(|| format!("Confirmed checkpoint turn {}", ckpt.turn_seq)),
        completed_items: Vec::new(),
        pending_items: Vec::new(),
    }
}

fn build_target_auth(
    destination: &NodeV1,
    source_engine: &str,
    source_model: &str,
    target_engine: &str,
    target_model: &str,
    project: String,
    required_labels: Vec<String>,
) -> spawn_core::node_proto::handoff::TargetExecutionAuth {
    let dest_spec = destination.spec.as_ref().unwrap_or(&Value::Null);
    let advertised_models = json_string_array(
        dest_spec
            .get("engine_models")
            .and_then(|em| em.get(target_engine)),
    );
    let authorized_models = resolve_authorized_models(
        advertised_models,
        source_engine,
        source_model,
        target_engine,
        target_model,
    );
    let node_labels = json_string_array(dest_spec.get("labels"));

    spawn_core::node_proto::handoff::TargetExecutionAuth {
        engine: target_engine.to_string(),
        model: target_model.to_string(),
        authorized_models,
        boundary: DataBoundary {
            cell_id: destination.cell_id.clone(),
            project,
            classification: DataClassification::Internal {},
            required_labels,
        },
        node_labels,
    }
}

/// Apply validated cross-model overrides and selected checkpoint coordinates to
/// a recovery spec JSON payload prior to `spawn_remote_job_recover`.
pub(super) fn attach_checkpoint_and_handoff(
    rec_spec: &mut Value,
    selected: &SelectedCheckpoint,
    handoff: Option<&CrossModelHandoff>,
    target_engine: Option<&str>,
    target_model: Option<&str>,
) {
    rec_spec["checkpoint_turn_seq"] = json!(selected.row.turn_seq);
    rec_spec["checkpoint_lease_epoch"] = json!(selected.row.lease_epoch);
    if let Some(inputs) = rec_spec.get_mut("inputs").and_then(Value::as_object_mut) {
        if let Some(engine) = target_engine {
            inputs.insert("engine".to_string(), json!(engine));
        }
        if let Some(model) = target_model {
            inputs.insert("model".to_string(), json!(model));
        }
    }
    if let Some(envelope) = handoff {
        rec_spec["handoff"] = json!(envelope);
    }
    if selected.fallback_used {
        rec_spec["checkpoint_fallback"] = json!({
            "fallback_used": true,
            "skipped_damaged_count": selected.skipped_damaged.len(),
        });
    }
}
