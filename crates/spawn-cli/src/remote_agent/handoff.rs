//! Checkpoint corruption-fallback selection and authorized cross-model handoff validation.

use std::path::Path;

use serde::Deserialize;
use serde_json::{Value, json};
use spawn_cas::Store;
use spawn_core::node_proto::handoff::{
    CrossModelHandoff, DataBoundary, DataClassification, HandoffAttribution, HandoffEvidence,
    HandoffProgress, NativeResumeEligibility, NativeSessionCompatInput, TargetExecutionAuth,
    evaluate_native_session_compat, json_string_array, resolve_authorized_models,
    validate_cross_model_handoff,
};
use spawn_host::{
    CheckpointCandidate, CheckpointSelection, DamagedCheckpoint, select_valid_checkpoint,
};
use spawn_postgres::{NodeV1, PostgresStore, RemoteCheckpointRow, RemoteJob};

#[derive(Debug, Clone)]
pub(super) struct SelectedCheckpoint {
    pub(super) row: RemoteCheckpointRow,
    pub(super) fallback_used: bool,
    pub(super) skipped_damaged: Vec<DamagedCheckpoint>,
}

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

pub(super) fn select_recoverable_checkpoint(
    store: &PostgresStore,
    old_job_id: &str,
    requested_turn: Option<u64>,
    cas_dir: Option<&Path>,
) -> Result<Option<SelectedCheckpoint>, String> {
    let mut rows = store
        .remote_job_checkpoints(old_job_id)
        .map_err(|e| e.to_string())?;
    if let Some(turn) = requested_turn {
        rows.retain(|r| u64::try_from(r.turn_seq).ok() == Some(turn));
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
    let cas =
        Store::open(cas_root).map_err(|e| format!("open CAS root {}: {e}", cas_root.display()))?;
    select_checkpoint_from_cas(rows, &cas, old_job_id).map(Some)
}

pub(super) fn select_checkpoint_from_cas(
    rows: Vec<RemoteCheckpointRow>,
    cas: &Store,
    old_job_id: &str,
) -> Result<SelectedCheckpoint, String> {
    let candidates: Vec<_> = rows.iter().map(row_to_candidate).collect();
    let (chosen, fallback_used, skipped_damaged) = match select_valid_checkpoint(cas, &candidates) {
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
        .find(|r| row_to_candidate(r) == chosen)
        .ok_or("selected checkpoint vanished from candidate list")?;
    Ok(SelectedCheckpoint {
        row,
        fallback_used,
        skipped_damaged,
    })
}

fn handoff_goal(inputs: &Value, summary: Option<&str>) -> String {
    inputs["initial_prompt"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| inputs["prompt"].as_str().filter(|s| !s.trim().is_empty()))
        .or_else(|| summary.filter(|s| !s.trim().is_empty()))
        .unwrap_or("Continue verified task from confirmed workspace checkpoint")
        .to_string()
}

pub(super) fn build_and_validate_handoff(
    old_job: &RemoteJob,
    approved_event: Option<&Value>,
    ckpt: &RemoteCheckpointRow,
    destination: &NodeV1,
    target_engine: &str,
    target_model: &str,
) -> Result<CrossModelHandoff, String> {
    let inputs = old_job.spec.get("inputs").unwrap_or(&Value::Null);
    let source_engine = inputs["engine"].as_str().unwrap_or("claude");
    let source_model = inputs["model"].as_str().unwrap_or("default");
    let project = inputs["workspace"]["repo"]
        .as_str()
        .unwrap_or("default")
        .to_string();
    let goal = handoff_goal(inputs, ckpt.summary.as_deref());
    let required_labels = json_string_array(old_job.requires.get("labels"));
    let mut constraints: Vec<String> = required_labels
        .iter()
        .map(|l| format!("required_label:{l}"))
        .collect();
    if let Some(base) = old_job.base_commit.as_deref() {
        constraints.push(format!("base_commit:{base}"));
    }
    let native_session = evaluate_native_session_compat(&NativeSessionCompatInput {
        source_node_id: &ckpt.node_id,
        target_node_id: destination.node_id.as_deref().unwrap_or_default(),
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
    if ckpt.job_id != old_job.job_id {
        return Err("selected checkpoint belongs to a different job".into());
    }
    let (progress, evidence) =
        ckpt_progress_and_evidence(ckpt, approved_event, old_job.spec.get("handoff"))?;
    let handoff = CrossModelHandoff {
        version: 1,
        goal,
        constraints,
        data_boundary: DataBoundary {
            cell_id: old_job.cell_id.clone(),
            project: project.clone(),
            classification: DataClassification::Internal {},
            required_labels: required_labels.clone(),
        },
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
        (source_engine, source_model, target_engine, target_model),
        project,
        required_labels,
    );
    validate_cross_model_handoff(&handoff, &target_auth)
        .map_err(|r| format!("cross-model handoff refused: {r}"))?;
    Ok(handoff)
}

fn ckpt_progress_and_evidence(
    ckpt: &RemoteCheckpointRow,
    event: Option<&Value>,
    spec_handoff: Option<&Value>,
) -> Result<(HandoffProgress, Vec<HandoffEvidence>), String> {
    let matches_source = |h: &Value| {
        h["progress"]["snapshot_digest"].as_str() == Some(&ckpt.snapshot_digest)
            && h["attribution"]["predecessor_job_id"].as_str() == Some(&ckpt.job_id)
    };
    if event.is_some_and(|h| !matches_source(h)) {
        return Err("approved handoff does not match the selected job and snapshot".into());
    }
    // A predecessor spec can describe an earlier hop; it is not approval for this one.
    let approved = event.or_else(|| spec_handoff.filter(|h| matches_source(h)));
    let (completed_items, pending_items, mut evidence) = if let Some(approved) = approved {
        let h = CrossModelHandoff::deserialize(approved)
            .map_err(|e| format!("invalid approved handoff: {e}"))?;
        (
            h.progress.completed_items,
            h.progress.pending_items,
            h.evidence,
        )
    } else {
        Default::default()
    };
    let confirmed = HandoffEvidence::Check {
        name: "checkpoint_digest_confirmed".to_string(),
        passed: true,
        summary: format!(
            "turn {} snapshot {} confirmed at {}",
            ckpt.turn_seq, ckpt.snapshot_digest, ckpt.recorded_at_ms
        ),
    };
    if !evidence.contains(&confirmed) {
        evidence.push(confirmed);
    }
    if let Some(ctx) = ckpt.context_bundle_digest.as_deref() {
        let blob = HandoffEvidence::Blob {
            path: ".spawn/checkpoint-context.json".to_string(),
            digest: ctx.to_string(),
        };
        if !evidence.contains(&blob) {
            evidence.push(blob);
        }
    }
    let progress = HandoffProgress {
        checkpoint_turn_seq: u64::try_from(ckpt.turn_seq).unwrap_or(1),
        checkpoint_lease_epoch: u64::try_from(ckpt.lease_epoch).unwrap_or(1),
        snapshot_digest: ckpt.snapshot_digest.clone(),
        tree_digest: ckpt.tree_digest.clone(),
        context_bundle_digest: ckpt.context_bundle_digest.clone(),
        summary: ckpt
            .summary
            .clone()
            .unwrap_or_else(|| format!("Confirmed checkpoint turn {}", ckpt.turn_seq)),
        completed_items,
        pending_items,
    };
    Ok((progress, evidence))
}

fn build_target_auth(
    destination: &NodeV1,
    (source_engine, source_model, target_engine, target_model): (&str, &str, &str, &str),
    project: String,
    required_labels: Vec<String>,
) -> TargetExecutionAuth {
    let dest_spec = destination.spec.as_ref().unwrap_or(&Value::Null);
    TargetExecutionAuth {
        engine: target_engine.to_string(),
        model: target_model.to_string(),
        authorized_models: resolve_authorized_models(
            json_string_array(
                dest_spec
                    .get("engine_models")
                    .and_then(|em| em.get(target_engine)),
            ),
            source_engine,
            source_model,
            target_engine,
            target_model,
        ),
        boundary: DataBoundary {
            cell_id: destination.cell_id.clone(),
            project,
            classification: DataClassification::Internal {},
            required_labels,
        },
        node_labels: json_string_array(dest_spec.get("labels")),
    }
}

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

#[cfg(test)]
#[path = "handoff_tests.rs"]
mod tests;
