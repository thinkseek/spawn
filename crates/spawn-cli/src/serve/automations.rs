//! HTTP and IPC handlers for `/api/automations` (GET) and
//! `/api/automations/act` (POST) (Issue #740).

use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};
use spawn_core::automation::{
    DeliveryTarget, LongRunLimits, MisfirePolicy, OutboundAuth, PaidUsageAuth, TriggerSpec,
};
use spawn_core::port::StoreError;
use spawn_core::time::{Clock, SystemClock};
use tiny_http::{Method, Request};

use crate::automations::{initial_next_due_ms, timeline_json};

use super::{
    AuthPrincipal, BAD_REQUEST, Shared, checkout_human, ipc, json_response, not_allowed,
    open_store, query_param, write_body,
};

#[derive(Debug, Deserialize)]
struct CreateAutomationBody {
    mission_id: i64,
    name: String,
    brief: String,
    trigger_spec: TriggerSpec,
    #[serde(default = "default_tz")]
    timezone: String,
    #[serde(default = "default_misfire")]
    misfire_policy: MisfirePolicy,
    delivery_target: DeliveryTarget,
    #[serde(default = "default_paid_auth")]
    paid_auth: PaidUsageAuth,
    #[serde(default = "default_outbound_auth")]
    outbound_auth: OutboundAuth,
    #[serde(default)]
    long_run_limits: Option<LongRunLimits>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum AutomationActBody {
    Create(Box<CreateAutomationBody>),
    Pause {
        id: i64,
        #[serde(default)]
        reason: Option<String>,
    },
    Resume {
        id: i64,
    },
    Cancel {
        id: i64,
        #[serde(default)]
        reason: Option<String>,
    },
    RevokeAuth {
        id: i64,
        #[serde(default)]
        reason: Option<String>,
    },
    UpdateAuth {
        id: i64,
        #[serde(default)]
        paid_auth: Option<PaidUsageAuth>,
        #[serde(default)]
        outbound_auth: Option<OutboundAuth>,
        #[serde(default)]
        reactivate: bool,
    },
    ApprovePublish {
        run_id: i64,
    },
}

fn default_tz() -> String {
    "UTC".to_string()
}

const fn default_misfire() -> MisfirePolicy {
    MisfirePolicy::Skip {}
}

const fn default_paid_auth() -> PaidUsageAuth {
    PaidUsageAuth::SubscriptionOnly {}
}

const fn default_outbound_auth() -> OutboundAuth {
    OutboundAuth::DraftOnly {}
}

/// Answer `GET /api/automations[?mission=N&id=N&limit=N]` as `spawn_reader`.
pub(super) fn list(query: &str) -> Result<Value, String> {
    let mission_id = parse_query_i64(query, "mission")?;
    let automation_id = parse_query_i64(query, "id")?;
    let limit = parse_query_i64(query, "limit")?.unwrap_or(200);
    let store = open_store()?;
    timeline_json(&store, automation_id, mission_id, limit)
}

/// Validate and apply a `POST /api/automations/act` JSON body against the
/// `spawn_human` pool (shared by TCP `serve.rs` and UDS `serve/ipc/routes.rs`).
pub(super) fn apply_act_body(
    body: &[u8],
    human: &Arc<ipc::RoleConnPool>,
) -> Result<(u16, Value), (u16, String)> {
    let parsed: AutomationActBody = serde_json::from_slice(body)
        .map_err(|error| (400, format!("{BAD_REQUEST}automation action: {error}")))?;
    let (op, payload) = validate_and_encode(parsed)?;
    let conn = human
        .checkout_verified()
        .map_err(ipc::PoolError::status_and_message)?;
    let result = conn.human_automation(op, &payload).map_err(|error| {
        if matches!(error, StoreError::Backend(_) | StoreError::Unreachable(_)) {
            conn.mark_broken();
        }
        map_store_error(&error)
    })?;
    Ok((200, result))
}

/// Answer `POST /api/automations/act` over TCP HTTP.
pub(super) fn respond(
    mut request: Request,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    if *request.method() != Method::Post {
        return request
            .respond(not_allowed("POST"))
            .map_err(|error| error.to_string());
    }
    let (status, body) = match handle_post(&mut request, access, shared) {
        Ok((status, answer)) => (status, answer),
        Err((status, error)) => (status, json!({ "error": error })),
    };
    request
        .respond(json_response(status, &body))
        .map_err(|error| error.to_string())
}

fn handle_post(
    request: &mut Request,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(u16, Value), (u16, String)> {
    let (body, _) = write_body(request, access, shared, "an automation action")?;
    let parsed: AutomationActBody = serde_json::from_slice(&body)
        .map_err(|error| (400, format!("{BAD_REQUEST}automation action: {error}")))?;
    let (op, payload) = validate_and_encode(parsed)?;
    let conn = checkout_human(shared)?;
    let result = conn.human_automation(op, &payload).map_err(|error| {
        if matches!(error, StoreError::Backend(_) | StoreError::Unreachable(_)) {
            conn.mark_broken();
        }
        map_store_error(&error)
    })?;
    Ok((200, result))
}

fn validate_and_encode(action: AutomationActBody) -> Result<(&'static str, Value), (u16, String)> {
    let bad = |why: String| (400, format!("{BAD_REQUEST}{why}"));
    match action {
        AutomationActBody::Create(body) => {
            let CreateAutomationBody {
                mission_id,
                name,
                brief,
                trigger_spec,
                timezone,
                misfire_policy,
                delivery_target,
                paid_auth,
                outbound_auth,
                long_run_limits,
            } = *body;
            if name.trim().is_empty() || name.len() > 128 {
                return Err(bad("name must be 1..=128 bytes".to_string()));
            }
            if brief.trim().is_empty() || brief.len() > 8192 {
                return Err(bad("brief must be 1..=8192 bytes".to_string()));
            }
            trigger_spec.validate(None).map_err(bad)?;
            delivery_target.validate().map_err(bad)?;
            paid_auth.validate().map_err(bad)?;
            outbound_auth.validate().map_err(bad)?;
            if let Some(ref limits) = long_run_limits {
                limits.validate().map_err(bad)?;
            }
            let now_ms = SystemClock.now().0;
            let next_due = initial_next_due_ms(&trigger_spec, now_ms).map_err(bad)?;
            Ok((
                "create",
                json!({
                    "mission_id": mission_id,
                    "name": name,
                    "brief": brief,
                    "trigger_kind": trigger_spec.kind_str(),
                    "trigger_spec": trigger_spec,
                    "timezone": timezone,
                    "misfire_policy": misfire_policy.as_str(),
                    "delivery_target": delivery_target,
                    "paid_auth": paid_auth,
                    "outbound_auth": outbound_auth,
                    "long_run_limits": long_run_limits,
                    "started_at_ms": now_ms,
                    "last_slot_ms": now_ms,
                    "next_due_ms": next_due,
                }),
            ))
        }
        AutomationActBody::Pause { id, reason } => {
            Ok(("pause", json!({ "id": id, "reason": reason })))
        }
        AutomationActBody::Resume { id } => Ok(("resume", json!({ "id": id }))),
        AutomationActBody::Cancel { id, reason } => {
            Ok(("cancel", json!({ "id": id, "reason": reason })))
        }
        AutomationActBody::RevokeAuth { id, reason } => {
            Ok(("revoke_auth", json!({ "id": id, "reason": reason })))
        }
        AutomationActBody::UpdateAuth {
            id,
            paid_auth,
            outbound_auth,
            reactivate,
        } => {
            if let Some(ref paid) = paid_auth {
                paid.validate().map_err(bad)?;
            }
            if let Some(ref outbound) = outbound_auth {
                outbound.validate().map_err(bad)?;
            }
            Ok((
                "update_auth",
                json!({
                    "id": id,
                    "paid_auth": paid_auth,
                    "outbound_auth": outbound_auth,
                    "reactivate": reactivate,
                }),
            ))
        }
        AutomationActBody::ApprovePublish { run_id } => {
            Ok(("approve_publish", json!({ "run_id": run_id })))
        }
    }
}

fn parse_query_i64(query: &str, key: &str) -> Result<Option<i64>, String> {
    match query_param(query, key) {
        None => Ok(None),
        Some(raw) => raw
            .parse::<i64>()
            .map(Some)
            .map_err(|_| format!("{BAD_REQUEST}invalid {key} '{raw}'")),
    }
}

fn map_store_error(error: &StoreError) -> (u16, String) {
    match error {
        StoreError::Rejected(msg) => (403, msg.clone()),
        StoreError::Backend(msg) if msg.contains("(22023)") => (400, msg.clone()),
        StoreError::Backend(msg) if msg.contains("(55000)") => (409, msg.clone()),
        _ => (500, error.to_string()),
    }
}
