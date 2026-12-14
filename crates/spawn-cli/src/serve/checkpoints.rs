//! Task checkpoint API handlers (`GET /api/tasks/<n>/checkpoints`, `POST /api/tasks/<n>/checkpoints/action`) and `/api/missions` sync enrichment.

use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};
use spawn_cas::Store;
use spawn_core::node_proto::handoff::{
    CrossModelHandoff, DataBoundary, HandoffRefusal, TargetExecutionAuth,
    resolve_authorized_models, validate_cross_model_handoff,
};
use spawn_core::port::StoreError;
use spawn_host::{CheckpointCandidate, CheckpointSelection, select_valid_checkpoint};
use spawn_postgres::PostgresStore;
use tiny_http::Request;

use super::ipc::RoleConnPool;
use super::{
    AuthPrincipal, BAD_REQUEST, Shared, checkout_human, err, now_ms, open_store, respond_post,
    write_body,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ActionKind {
    Fork,
    Rollback,
    Handoff,
}

impl ActionKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Fork => "fork",
            Self::Rollback => "rollback",
            Self::Handoff => "handoff",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckpointActionBody {
    action: ActionKind,
    job_id: String,
    #[serde(default)]
    turn_seq: Option<u64>,
    #[serde(default)]
    lease_epoch: Option<u64>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    target_engine: Option<String>,
    #[serde(default)]
    target_model: Option<String>,
    #[serde(default)]
    target_node_id: Option<String>,
    #[serde(default)]
    handoff: Option<CrossModelHandoff>,
    #[serde(default)]
    idempotency_key: Option<String>,
}

fn parse_task_id(raw: &str) -> Result<i64, String> {
    raw.parse::<i64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| format!("{BAD_REQUEST}task id must be a positive integer, not {raw:?}"))
}

pub(super) fn with_task_sync_state(store: &PostgresStore, board: &mut Value, now: i64) {
    let mut ids = Vec::new();
    super::for_each_board_task(board, |t| {
        if let Some(id) = t["id"].as_i64().filter(|id| *id > 0) {
            ids.push(id);
        }
    });
    if ids.is_empty() {
        return;
    }
    let Ok(sync_map) = store.task_sync_board(&ids, now) else {
        return;
    };
    super::for_each_board_task(board, |task| {
        if let Some(id) = task["id"].as_i64()
            && let Some(assessment) = sync_map.get(&id)
            && let Ok(val) = serde_json::to_value(assessment)
        {
            super::set_field(task, "sync", val);
        }
    });
}

pub(super) fn task_checkpoints(id: &str) -> Result<Value, String> {
    let task_id = parse_task_id(id)?;
    let store = open_store()?;
    let view = store
        .task_checkpoint_view(task_id, now_ms())
        .map_err(err)?
        .ok_or_else(|| format!("task {task_id} does not exist"))?;
    serde_json::to_value(view).map_err(|e| format!("encode task checkpoints: {e}"))
}

fn validate_handoff_against_ledger(
    reader: &PostgresStore,
    task_id: i64,
    parsed: &CheckpointActionBody,
) -> Result<(String, String, String), (u16, String)> {
    let handoff = parsed.handoff.as_ref().ok_or_else(|| {
        (
            400,
            format!("{BAD_REQUEST}handoff action requires a handoff envelope"),
        )
    })?;
    let lost = |field: &str| {
        (
            403,
            HandoffRefusal::AttributionLost {
                field: field.to_string(),
            }
            .to_string(),
        )
    };
    if handoff.attribution.task_id != Some(task_id) {
        return Err(lost("task_id"));
    }
    if handoff.attribution.predecessor_job_id != parsed.job_id {
        return Err(lost("predecessor_job_id"));
    }
    let target_engine = parsed
        .target_engine
        .clone()
        .unwrap_or_else(|| handoff.attribution.target_engine.clone());
    let target_model = parsed
        .target_model
        .clone()
        .unwrap_or_else(|| handoff.attribution.target_model.clone());
    let facts = reader
        .handoff_auth_facts(
            task_id,
            &parsed.job_id,
            parsed.target_node_id.as_deref(),
            &target_engine,
        )
        .map_err(|e| (500, e.to_string()))?
        .ok_or_else(|| {
            (
                404,
                format!("job {} does not belong to task {task_id}", parsed.job_id),
            )
        })?;
    verify_handoff_target_auth(handoff, facts, target_engine, target_model)
}

fn verify_handoff_target_auth(
    handoff: &CrossModelHandoff,
    facts: spawn_postgres::HandoffAuthFacts,
    target_engine: String,
    target_model: String,
) -> Result<(String, String, String), (u16, String)> {
    if handoff.data_boundary.cell_id != facts.job_cell_id {
        return Err((
            403,
            HandoffRefusal::CrossCellBoundary {
                source_cell: facts.job_cell_id,
                target_cell: handoff.data_boundary.cell_id.clone(),
            }
            .to_string(),
        ));
    }
    if handoff.data_boundary.project != facts.job_project {
        return Err((
            403,
            HandoffRefusal::CrossProjectBoundary {
                source_project: facts.job_project,
                target_project: handoff.data_boundary.project.clone(),
            }
            .to_string(),
        ));
    }
    let node = facts.target_node.ok_or_else(|| {
        (
            422,
            "ineligible_target: destination node not found".to_string(),
        )
    })?;
    if !node.eligible {
        return Err((
            422,
            format!(
                "ineligible_target: destination node {} is not active and eligible",
                node.node_id
            ),
        ));
    }
    let mut effective_handoff = handoff.clone();
    for label in &facts.required_labels {
        if !effective_handoff
            .data_boundary
            .required_labels
            .contains(label)
        {
            effective_handoff
                .data_boundary
                .required_labels
                .push(label.clone());
        }
    }
    let auth = TargetExecutionAuth {
        engine: target_engine.clone(),
        model: target_model.clone(),
        authorized_models: resolve_authorized_models(
            node.authorized_models,
            &facts.source_engine,
            &facts.source_model,
            &target_engine,
            &target_model,
        ),
        boundary: DataBoundary {
            cell_id: node.cell_id,
            project: facts.job_project,
            classification: node.classification,
            required_labels: facts.required_labels,
        },
        node_labels: node.labels,
    };
    validate_cross_model_handoff(&effective_handoff, &auth)
        .map_err(|refusal| (403, refusal.to_string()))?;
    Ok((target_engine, target_model, node.node_id))
}

struct CasFallbackSelection {
    turn_seq: u64,
    lease_epoch: u64,
    fallback_used: bool,
    skipped_damaged_count: usize,
}

fn select_cas_fallback(
    reader: &PostgresStore,
    task_id: i64,
    parsed: &CheckpointActionBody,
) -> Result<Option<CasFallbackSelection>, (u16, String)> {
    let Some(cas_path) = parsed
        .turn_seq
        .is_none()
        .then(crate::config::checkpoint_cas_dir)
        .flatten()
        .filter(|p| p.exists())
    else {
        return Ok(None);
    };
    let cas = Store::open(&cas_path).map_err(|e| {
        (
            500,
            format!("open SPAWN_CAS_DIR {}: {e}", cas_path.display()),
        )
    })?;
    let Some(view) = reader
        .task_checkpoint_view(task_id, now_ms())
        .map_err(|e| (500, e.to_string()))?
    else {
        return Ok(None);
    };
    let candidates: Vec<CheckpointCandidate> = view
        .checkpoints
        .into_iter()
        .filter(|c| {
            c.job_id == parsed.job_id
                && c.snapshot_live
                && parsed
                    .lease_epoch
                    .is_none_or(|ep| u64::try_from(c.lease_epoch).ok() == Some(ep))
        })
        .map(|c| CheckpointCandidate {
            turn_seq: u64::try_from(c.turn_seq).ok(),
            lease_epoch: u64::try_from(c.lease_epoch).ok(),
            snapshot_digest: c.snapshot_digest,
            tree_digest: c.tree_digest,
            context_bundle_digest: c.context_bundle_digest,
            transcript_tail_digest: c.transcript_tail_digest,
            recorded_at_ms: c.recorded_at_ms,
        })
        .collect();
    if candidates.is_empty() {
        return Ok(None);
    }
    let (candidate, fallback_used, skipped_damaged_count) =
        match select_valid_checkpoint(&cas, &candidates) {
            CheckpointSelection::LatestValid { candidate, .. } => (candidate, false, 0),
            CheckpointSelection::FallbackToPreviousValid {
                chosen,
                skipped_damaged,
                ..
            } => (chosen, true, skipped_damaged.len()),
            CheckpointSelection::NoneValid { damaged } => {
                return Err((
                    409,
                    format!(
                        "no valid confirmed checkpoint in CAS ({} damaged candidate(s))",
                        damaged.len()
                    ),
                ));
            }
        };
    Ok(candidate
        .turn_seq
        .zip(candidate.lease_epoch)
        .map(|(turn_seq, lease_epoch)| CasFallbackSelection {
            turn_seq,
            lease_epoch,
            fallback_used,
            skipped_damaged_count,
        }))
}

fn validate_and_build_payload(
    reader: &PostgresStore,
    task_id: i64,
    body: &[u8],
    header_key: Option<&str>,
) -> Result<Value, (u16, String)> {
    let bad = |why: String| (400, format!("{BAD_REQUEST}{why}"));
    let parsed: CheckpointActionBody =
        serde_json::from_slice(body).map_err(|e| bad(format!("checkpoint action: {e}")))?;
    if parsed.job_id.trim().is_empty() || parsed.job_id.len() > 64 {
        return Err(bad("job_id must be 1..=64 bytes".to_string()));
    }
    let idem = header_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            parsed
                .idempotency_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .ok_or_else(|| {
            bad("Idempotency-Key header or idempotency_key field is required".to_string())
        })?;
    if idem.len() > 128 {
        return Err(bad("idempotency_key exceeds 128 bytes".to_string()));
    }
    let validated_handoff = (parsed.action == ActionKind::Handoff)
        .then(|| validate_handoff_against_ledger(reader, task_id, &parsed))
        .transpose()?;
    let cas_fallback = select_cas_fallback(reader, task_id, &parsed)?;

    let mut payload = json!({
        "action": parsed.action.as_str(),
        "job_id": parsed.job_id,
        "idempotency_key": idem,
    });
    if let Some(fb) = cas_fallback {
        payload["turn_seq"] = json!(fb.turn_seq);
        payload["lease_epoch"] = json!(fb.lease_epoch);
        if fb.fallback_used {
            payload["fallback_used"] = json!(true);
            payload["skipped_damaged_count"] = json!(fb.skipped_damaged_count);
        }
    } else {
        if let Some(v) = parsed.turn_seq {
            payload["turn_seq"] = json!(v);
        }
        if let Some(v) = parsed.lease_epoch {
            payload["lease_epoch"] = json!(v);
        }
    }
    if let Some(v) = parsed.branch {
        payload["branch"] = json!(v);
    }
    if let Some((engine, model, node_id)) = validated_handoff {
        payload["target_engine"] = json!(engine);
        payload["target_model"] = json!(model);
        payload["target_node_id"] = json!(node_id);
    } else if let Some(v) = parsed.target_node_id {
        payload["target_node_id"] = json!(v);
    }
    if let Some(v) = parsed.handoff {
        payload["handoff"] = json!(v);
    }
    Ok(payload)
}

fn map_action_response(res: Value) -> (u16, Value) {
    if res["ok"].as_bool() == Some(true) {
        return (200, res);
    }
    let status = match res["error"].as_str().unwrap_or("bad_request") {
        "unknown_task" | "unknown_job" | "no_checkpoint" => 404,
        "branch_exists" | "already_succeeded" | "lease_still_live" | "snapshot_not_live" => 409,
        "ineligible_target" => 422,
        _ => 400,
    };
    (status, res)
}

fn run_checked_action(
    conn: &super::ipc::CheckedOutConn,
    task_id: i64,
    payload: &Value,
) -> (u16, Value) {
    match conn.human_task_checkpoint_action(task_id, payload) {
        Ok(res) => map_action_response(res),
        Err(error) => {
            if matches!(error, StoreError::Backend(_) | StoreError::Unreachable(_)) {
                conn.mark_broken();
            }
            (500, json!({ "error": error.to_string() }))
        }
    }
}

pub(super) fn apply_action_body(
    body: &[u8],
    id: &str,
    header_key: Option<&str>,
    reader: &Arc<RoleConnPool>,
    human: &Arc<RoleConnPool>,
) -> (u16, Value) {
    let run = || -> Result<(u16, Value), (u16, String)> {
        let task_id = parse_task_id(id).map_err(|msg| (400, msg))?;
        let payload = {
            let conn = reader
                .checkout()
                .map_err(super::ipc::PoolError::status_and_message)?;
            validate_and_build_payload(&conn, task_id, body, header_key)?
        };
        let conn = human
            .checkout()
            .map_err(super::ipc::PoolError::status_and_message)?;
        Ok(run_checked_action(&conn, task_id, &payload))
    };
    run().unwrap_or_else(|(status, msg)| (status, json!({ "error": msg })))
}

pub(super) fn respond(
    request: Request,
    id: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    respond_post(request, |req| {
        let (body, header_key) = write_body(req, access, shared, "a checkpoint action")?;
        let task_id = parse_task_id(id).map_err(|msg| (400, msg))?;
        let payload = {
            let reader = open_store().map_err(|msg| (500, msg))?;
            validate_and_build_payload(&reader, task_id, &body, header_key.as_deref())?
        };
        Ok(run_checked_action(
            &checkout_human(shared)?,
            task_id,
            &payload,
        ))
    })
}
