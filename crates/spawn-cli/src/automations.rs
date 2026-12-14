//! Runtime scheduler, event ingestion, long-running progress checks, and
//! verify-before-retry outbound delivery for automations (Issue #740).

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spawn_core::automation::{
    AutomationState, BoundaryVerdict, CronExpr, DEFAULT_ON_TIME_GRACE_MS, DeliveryTarget,
    OutboundDecision, OutboundState, OutboundVerifyOutcome, RunStatus, TimeZoneSpec, TriggerSpec,
    UsageBillingMode, decide_outbound_step, evaluate_boundary_and_paid_auth, evaluate_cron,
    evaluate_interval, evaluate_long_run_guardrails, event_dedup_key, long_run_dedup_key,
    schedule_dedup_key, summarize_overnight_timeline, validate_timezone_name,
};
use spawn_postgres::{
    AdmitRunOutcome, AdmitRunRequest, AutomationRecord, AutomationRunRecord, CompleteRunRequest,
    PostgresStore, RunDispatchMode,
};

/// Result of attempting a real or simulated outbound delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboundSendAttempt {
    /// Channel confirmed delivery and returned a receipt identifier.
    Delivered { receipt_id: String },
    /// Transport/timeout left delivery status unknown (MUST verify before retry).
    UnknownOutcome { detail: String },
    /// Channel definitively rejected the send before delivery.
    DefinitiveFailure { detail: String },
}

/// Pluggable outbound channel interface (tests inject a controlled sandbox sink
/// so zero messages ever reach real external recipients).
pub trait OutboundChannelAdapter {
    /// Attempt to deliver `draft_ref` to `channel:recipient` with `idempotency_key`.
    fn send(
        &mut self,
        channel: &str,
        recipient: &str,
        idempotency_key: &str,
        draft_ref: &str,
    ) -> OutboundSendAttempt;

    /// Query the channel to verify whether `idempotency_key` was already delivered.
    fn verify(
        &mut self,
        channel: &str,
        recipient: &str,
        idempotency_key: &str,
    ) -> OutboundVerifyOutcome;
}

/// Incoming event trigger payload deduplicated by `(source, event_id)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventIngestRequest {
    /// Event producer source identifier.
    pub source: String,
    /// Unique event identifier within `source`.
    pub event_id: String,
    /// Event type name matched against `TriggerSpec::Event::event_type`.
    pub event_type: String,
    /// Event summary or JSON payload included in the dispatched task brief.
    pub summary: String,
    /// Billing mode requested for this event run.
    pub estimated_paid_usd_micros: Option<i64>,
    /// Event arrival timestamp in epoch ms.
    pub now_ms: i64,
}

/// Per-automation outcome of [`ingest_event`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventIngestResult {
    /// Matched automation identifier.
    pub automation_id: i64,
    /// Outcome label (`admitted`, `duplicate`, `blocked`, `in_flight`, `stale`).
    pub outcome: String,
    /// Run identifier, if created or matched.
    pub run_id: Option<i64>,
    /// Linked mission task identifier, if dispatched.
    pub task_id: Option<i64>,
    /// Optional reason when blocked or stale.
    pub reason: Option<String>,
}

/// Load a [`TimeZoneSpec`], reading `/usr/share/zoneinfo/<name>` when available
/// and falling back to built-in POSIX/fixed-offset rules.
pub(crate) fn load_timezone(name: &str) -> Result<TimeZoneSpec, String> {
    validate_timezone_name(name)?;
    let zoneinfo = Path::new("/usr/share/zoneinfo").join(name);
    if let Ok(bytes) = std::fs::read(&zoneinfo)
        && let Ok(spec) = TimeZoneSpec::from_tzif(name, &bytes)
    {
        return Ok(spec);
    }
    TimeZoneSpec::resolve(name, None)
}

/// Compute initial `next_due_ms` for a newly created trigger specification.
pub(crate) fn initial_next_due_ms(spec: &TriggerSpec, now_ms: i64) -> Result<Option<i64>, String> {
    match spec {
        TriggerSpec::Schedule { cron, timezone, .. } => {
            let expr = CronExpr::parse(cron)?;
            let tz = load_timezone(timezone)?;
            Ok(expr.next_after(&tz, now_ms))
        }
        TriggerSpec::Interval {
            every_secs,
            anchor_ms,
            ..
        } => {
            let eval = evaluate_interval(
                *every_secs,
                *anchor_ms,
                now_ms,
                now_ms,
                spawn_core::automation::MisfirePolicy::Skip {},
                DEFAULT_ON_TIME_GRACE_MS,
            )?;
            Ok(eval.next_due_ms)
        }
        TriggerSpec::Event { .. } => Ok(None),
        TriggerSpec::LongRunning { limits } => {
            limits.validate()?;
            Ok(Some(now_ms))
        }
    }
}

/// Run one deterministic scheduler & reconciliation pass at `now_ms`.
///
/// Returns `(log_lines, next_due_ms)` for `spawn loop` wake-on-record.
pub(crate) fn tick(
    store: &PostgresStore,
    now_ms: i64,
) -> Result<(Vec<String>, Option<i64>), String> {
    let mut lines = Vec::new();
    let snapshot = store.automation_tick().map_err(|error| error.to_string())?;
    let mut automations = snapshot.automations;
    if automations.is_empty() {
        return Ok((lines, None));
    }
    let mut changed =
        reconcile_running_tasks(store, &automations, snapshot.running, now_ms, &mut lines)?;
    if changed {
        automations = store
            .list_automations(None)
            .map_err(|error| error.to_string())?;
    }
    for auto in &automations {
        if !matches!(auto.state, AutomationState::Active {}) {
            continue;
        }
        match &auto.trigger_spec {
            TriggerSpec::Schedule { .. } | TriggerSpec::Interval { .. } => {
                changed |= tick_scheduled(store, auto, now_ms, &mut lines)?;
            }
            TriggerSpec::LongRunning { .. } => {
                changed |= tick_long_running(store, auto, now_ms, &mut lines)?;
            }
            TriggerSpec::Event { .. } => {}
        }
    }
    let next_due = if changed {
        store
            .automation_next_due_ms()
            .map_err(|error| error.to_string())?
    } else {
        snapshot.next_due_ms
    };
    Ok((lines, next_due))
}

fn reconcile_running_tasks(
    store: &PostgresStore,
    autos: &[AutomationRecord],
    running: Vec<(AutomationRunRecord, Option<String>)>,
    now_ms: i64,
    lines: &mut Vec<String>,
) -> Result<bool, String> {
    let mut reconciled = false;
    for (run, task_state) in running {
        let Some(state) = task_state.as_deref() else {
            continue;
        };
        let Some(auto) = autos.iter().find(|a| a.id == run.automation_id) else {
            continue;
        };
        let terminal = match state {
            "accepted" | "landed" | "reported" => Some(RunStatus::Completed),
            "cancelled" => Some(RunStatus::Cancelled),
            _ => None,
        };
        let Some(status) = terminal else {
            continue;
        };
        let deliverable_ref = run
            .task_id
            .map(|tid| format!("mission:{}/task:{tid}", run.mission_id));
        let (outbound_state, decision_needed) = match (&auto.delivery_target, status) {
            (DeliveryTarget::OutboundChannel { channel, recipient }, RunStatus::Completed) => {
                let dref = deliverable_ref
                    .clone()
                    .unwrap_or_else(|| format!("automation:{}/run:{}", run.automation_id, run.id));
                let note = format!(
                    "draft ready ({dref}) for {channel}:{recipient}; explicit publish authorization required"
                );
                (
                    OutboundState::DraftReady {
                        draft_ref: dref,
                        created_at_ms: now_ms,
                    },
                    Some(note),
                )
            }
            _ => (OutboundState::NotRequired {}, None),
        };
        store
            .complete_automation_run(&CompleteRunRequest {
                run_id: run.id,
                status,
                cost_usd_micros: run.cost_usd_micros,
                deliverable_ref,
                outbound_state,
                decision_needed,
                finished_at_ms: now_ms,
            })
            .map_err(|error| error.to_string())?;
        reconciled = true;
        lines.push(format!(
            "automation {} run {} reconciled as {}",
            run.automation_id,
            run.id,
            status.as_str()
        ));
    }
    Ok(reconciled)
}

fn tick_scheduled(
    store: &PostgresStore,
    auto: &AutomationRecord,
    now_ms: i64,
    lines: &mut Vec<String>,
) -> Result<bool, String> {
    let watermark = auto.last_slot_ms.unwrap_or(auto.started_at_ms);
    let eval = match &auto.trigger_spec {
        TriggerSpec::Schedule {
            cron,
            timezone,
            misfire,
        } => {
            let expr = CronExpr::parse(cron)?;
            let tz = load_timezone(timezone)?;
            evaluate_cron(
                &expr,
                &tz,
                watermark,
                now_ms,
                *misfire,
                DEFAULT_ON_TIME_GRACE_MS,
            )
        }
        TriggerSpec::Interval {
            every_secs,
            anchor_ms,
            misfire,
        } => evaluate_interval(
            *every_secs,
            *anchor_ms,
            watermark,
            now_ms,
            *misfire,
            DEFAULT_ON_TIME_GRACE_MS,
        )?,
        _ => return Ok(false),
    };
    if eval.to_fire.is_empty() {
        if !eval.skipped_slots.is_empty() || eval.next_due_ms != auto.next_due_ms {
            let _ = store
                .advance_automation_watermark(
                    auto.id,
                    auto.generation,
                    eval.new_watermark_ms,
                    eval.next_due_ms,
                    now_ms,
                )
                .map_err(|error| error.to_string())?;
            if !eval.skipped_slots.is_empty() {
                lines.push(format!(
                    "automation {} skipped {} missed slot(s) under {}",
                    auto.id,
                    eval.skipped_slots.len(),
                    auto.misfire_policy.as_str()
                ));
            }
            return Ok(true);
        }
        return Ok(false);
    }
    let slot = &eval.to_fire[0];
    let dedup_key = schedule_dedup_key(auto.id, &slot.slot_key);
    let mode = build_dispatch_mode(
        store,
        auto,
        UsageBillingMode::Subscription,
        &format!(
            "[automation:{} slot:{}] {}",
            auto.name, slot.slot_key, auto.brief
        ),
        now_ms,
    )?;
    let outcome = store
        .admit_automation_run(&AdmitRunRequest {
            automation_id: auto.id,
            expected_generation: auto.generation,
            expected_auth_epoch: auto.auth_epoch,
            dedup_key,
            slot_label: Some(slot.slot_key.clone()),
            event_source: None,
            event_id: None,
            new_last_slot_ms: Some(eval.new_watermark_ms),
            new_next_due_ms: eval.next_due_ms,
            now_ms,
            mode,
        })
        .map_err(|error| error.to_string())?;
    if let AdmitRunOutcome::Admitted { run_id, task_id } = outcome {
        lines.push(format!(
            "automation {} fired slot {} -> run {} (task {:?})",
            auto.id, slot.slot_key, run_id, task_id
        ));
    }
    Ok(true)
}

fn tick_long_running(
    store: &PostgresStore,
    auto: &AutomationRecord,
    now_ms: i64,
    lines: &mut Vec<String>,
) -> Result<bool, String> {
    let TriggerSpec::LongRunning { limits } = &auto.trigger_spec else {
        return Ok(false);
    };
    if let Some(stop_reason) = evaluate_long_run_guardrails(
        limits,
        auto.rounds_completed,
        auto.spent_usd_micros,
        auto.started_at_ms,
        now_ms,
    ) {
        if store
            .stop_automation_guardrail(auto.id, auto.generation, stop_reason.as_str(), now_ms)
            .map_err(|error| error.to_string())?
        {
            lines.push(format!(
                "automation {} stopped by guardrail: {}",
                auto.id,
                stop_reason.as_str()
            ));
        }
        return Ok(true);
    }
    if let Some(due) = auto.next_due_ms
        && now_ms < due
    {
        return Ok(false);
    }
    let next_round = auto.rounds_completed.saturating_add(1);
    let dedup_key = long_run_dedup_key(auto.id, next_round);
    let next_due = now_ms.saturating_add(limits.progress_check_every_ms);
    let mode = build_dispatch_mode(
        store,
        auto,
        UsageBillingMode::Subscription,
        &format!(
            "[automation:{} round:{}/{}] {}",
            auto.name, next_round, limits.max_rounds, auto.brief
        ),
        now_ms,
    )?;
    let outcome = store
        .admit_automation_run(&AdmitRunRequest {
            automation_id: auto.id,
            expected_generation: auto.generation,
            expected_auth_epoch: auto.auth_epoch,
            dedup_key,
            slot_label: Some(format!("round:{next_round}/{}", limits.max_rounds)),
            event_source: None,
            event_id: None,
            new_last_slot_ms: Some(now_ms),
            new_next_due_ms: Some(next_due),
            now_ms,
            mode,
        })
        .map_err(|error| error.to_string())?;
    if let AdmitRunOutcome::Admitted { run_id, task_id } = outcome {
        lines.push(format!(
            "automation {} started long-run round {} -> run {} (task {:?})",
            auto.id, next_round, run_id, task_id
        ));
    }
    Ok(true)
}

/// Ingest an event trigger, deduplicating strictly by `(source, event_id)` and
/// re-checking project boundary + paid authorization on every matched automation.
pub(crate) fn ingest_event(
    store: &PostgresStore,
    req: &EventIngestRequest,
) -> Result<Vec<EventIngestResult>, String> {
    if req.source.trim().is_empty() || req.event_id.trim().is_empty() {
        return Err("event source and event_id must be non-empty".to_string());
    }
    let autos = store
        .list_automations(None)
        .map_err(|error| error.to_string())?;
    let billing = match req.estimated_paid_usd_micros {
        Some(usd) if usd > 0 => UsageBillingMode::Paid {
            estimated_usd_micros: usd,
        },
        _ => UsageBillingMode::Subscription,
    };
    let mut results = Vec::new();
    for auto in &autos {
        let TriggerSpec::Event { source, event_type } = &auto.trigger_spec else {
            continue;
        };
        if source != &req.source || (event_type != "*" && event_type != &req.event_type) {
            continue;
        }
        let dedup_key = event_dedup_key(&req.source, &req.event_id);
        let brief = format!(
            "[automation:{} event:{}/{}:{}] {} — {}",
            auto.name, req.source, req.event_type, req.event_id, auto.brief, req.summary
        );
        let mode = build_dispatch_mode(store, auto, billing, &brief, req.now_ms)?;
        let is_blocked = matches!(mode, RunDispatchMode::Blocked { .. });
        let outcome = store
            .admit_automation_run(&AdmitRunRequest {
                automation_id: auto.id,
                expected_generation: auto.generation,
                expected_auth_epoch: auto.auth_epoch,
                dedup_key,
                slot_label: Some(format!("{}:{}", req.source, req.event_id)),
                event_source: Some(req.source.clone()),
                event_id: Some(req.event_id.clone()),
                new_last_slot_ms: Some(req.now_ms),
                new_next_due_ms: None,
                now_ms: req.now_ms,
                mode,
            })
            .map_err(|error| error.to_string())?;
        results.push(match outcome {
            AdmitRunOutcome::Admitted { run_id, task_id } => EventIngestResult {
                automation_id: auto.id,
                outcome: if is_blocked {
                    "blocked".to_string()
                } else {
                    "admitted".to_string()
                },
                run_id: Some(run_id),
                task_id,
                reason: None,
            },
            AdmitRunOutcome::Duplicate { existing_run_id } => EventIngestResult {
                automation_id: auto.id,
                outcome: "duplicate".to_string(),
                run_id: Some(existing_run_id),
                task_id: None,
                reason: Some("duplicate (source, event_id)".to_string()),
            },
            AdmitRunOutcome::AlreadyInFlight { run_id } => EventIngestResult {
                automation_id: auto.id,
                outcome: "in_flight".to_string(),
                run_id: Some(run_id),
                task_id: None,
                reason: Some("previous run still in flight".to_string()),
            },
            AdmitRunOutcome::StaleOrInactive { state, .. } => EventIngestResult {
                automation_id: auto.id,
                outcome: "stale".to_string(),
                run_id: None,
                task_id: None,
                reason: Some(format!("automation state is {state}")),
            },
        });
    }
    Ok(results)
}

/// Safe built-in local sandbox adapter for CLI `spawn automation deliver`:
/// never sends to real external recipients and reports unknown outcomes for
/// unverified external channels so callers verify before retrying.
pub(crate) struct LocalSandboxAdapter {
    delivered: std::collections::BTreeMap<String, String>,
}

impl LocalSandboxAdapter {
    /// Create a local sandbox adapter with no pre-recorded receipts.
    pub(crate) fn new() -> Self {
        Self {
            delivered: std::collections::BTreeMap::new(),
        }
    }
}

impl OutboundChannelAdapter for LocalSandboxAdapter {
    fn send(
        &mut self,
        channel: &str,
        recipient: &str,
        idempotency_key: &str,
        draft_ref: &str,
    ) -> OutboundSendAttempt {
        if recipient.trim().is_empty() || draft_ref.trim().is_empty() {
            return OutboundSendAttempt::DefinitiveFailure {
                detail: "recipient and draft_ref must be non-empty".to_string(),
            };
        }
        if channel == "sandbox_sink" || recipient.ends_with(".invalid") {
            let receipt_id = format!("sandbox:{idempotency_key}:{draft_ref}");
            self.delivered
                .insert(idempotency_key.to_string(), receipt_id.clone());
            OutboundSendAttempt::Delivered { receipt_id }
        } else {
            OutboundSendAttempt::UnknownOutcome {
                detail: format!("external channel '{channel}' requires verification probe"),
            }
        }
    }

    fn verify(
        &mut self,
        _channel: &str,
        _recipient: &str,
        idempotency_key: &str,
    ) -> OutboundVerifyOutcome {
        match self.delivered.get(idempotency_key) {
            Some(receipt_id) => OutboundVerifyOutcome::ConfirmedDelivered {
                receipt_id: receipt_id.clone(),
            },
            None => OutboundVerifyOutcome::StillUnknown {
                detail: "no verified external receipt recorded".to_string(),
            },
        }
    }
}

/// Drive one safe step of outbound delivery for `run` using `adapter`.
///
/// Enforces:
/// - Draft deliverables are NEVER published without explicit `OutboundAuth::PublishAuthorized`.
/// - When an outbound send ends with `UnknownOutcome`, it persists `OutcomeUnknown`
///   and verifies via `adapter.verify` BEFORE retrying (never double-sending!).
pub(crate) fn step_outbound_delivery<A: OutboundChannelAdapter>(
    store: &PostgresStore,
    auto: &AutomationRecord,
    run: &AutomationRunRecord,
    adapter: &mut A,
    now_ms: i64,
) -> Result<OutboundState, String> {
    let verify_probe = match &run.outbound_state {
        OutboundState::OutcomeUnknown {
            idempotency_key,
            channel,
            recipient,
            ..
        } => Some(adapter.verify(channel, recipient, idempotency_key)),
        _ => None,
    };
    let decision = decide_outbound_step(
        &auto.outbound_auth,
        &auto.delivery_target,
        &run.outbound_state,
        verify_probe.as_ref(),
        now_ms,
    );
    let (next_state, decision_note) =
        apply_outbound_decision(decision, &run.outbound_state, adapter, now_ms);
    let updated = store
        .update_run_outbound_state(
            run.id,
            auto.auth_epoch,
            &next_state,
            decision_note.as_deref(),
        )
        .map_err(|error| error.to_string())?;
    if !updated {
        return Err("automation auth_epoch changed during outbound step".to_string());
    }
    Ok(next_state)
}

fn apply_outbound_decision<A: OutboundChannelAdapter>(
    decision: OutboundDecision,
    current: &OutboundState,
    adapter: &mut A,
    now_ms: i64,
) -> (OutboundState, Option<String>) {
    match decision {
        OutboundDecision::KeepDraftOnly { draft_ref, reason } => (
            if draft_ref.is_empty() {
                current.clone()
            } else {
                OutboundState::PublishBlocked {
                    reason: reason.clone(),
                    draft_ref,
                }
            },
            Some(reason),
        ),
        OutboundDecision::AlreadyDelivered { receipt_id } => match current {
            OutboundState::OutcomeUnknown {
                idempotency_key,
                channel,
                recipient,
                ..
            } => (
                OutboundState::VerifiedPublished {
                    idempotency_key: idempotency_key.clone(),
                    channel: channel.clone(),
                    recipient: recipient.clone(),
                    receipt_id,
                    verified_at_ms: now_ms,
                },
                None,
            ),
            other => (other.clone(), None),
        },
        OutboundDecision::VerifyBeforeRetry { .. } => (
            current.clone(),
            Some(
                "outbound delivery outcome unknown; verification required before retry".to_string(),
            ),
        ),
        OutboundDecision::NeedsDecision { reason } => (bump_verify_attempts(current), Some(reason)),
        OutboundDecision::SendAuthorized {
            idempotency_key,
            channel,
            recipient,
            draft_ref,
        } => match adapter.send(&channel, &recipient, &idempotency_key, &draft_ref) {
            OutboundSendAttempt::Delivered { receipt_id } => (
                OutboundState::VerifiedPublished {
                    idempotency_key,
                    channel,
                    recipient,
                    receipt_id,
                    verified_at_ms: now_ms,
                },
                None,
            ),
            OutboundSendAttempt::UnknownOutcome { detail } => (
                OutboundState::OutcomeUnknown {
                    idempotency_key,
                    channel,
                    recipient,
                    draft_ref,
                    attempted_at_ms: now_ms,
                    verify_attempts: 0,
                },
                Some(format!(
                    "outbound result unknown ({detail}); verify before retrying"
                )),
            ),
            OutboundSendAttempt::DefinitiveFailure { detail } => (
                OutboundState::PublishBlocked {
                    reason: detail.clone(),
                    draft_ref,
                },
                Some(format!("outbound delivery failed: {detail}")),
            ),
        },
    }
}

fn bump_verify_attempts(state: &OutboundState) -> OutboundState {
    match state {
        OutboundState::OutcomeUnknown {
            idempotency_key,
            channel,
            recipient,
            draft_ref,
            attempted_at_ms,
            verify_attempts,
        } => OutboundState::OutcomeUnknown {
            idempotency_key: idempotency_key.clone(),
            channel: channel.clone(),
            recipient: recipient.clone(),
            draft_ref: draft_ref.clone(),
            attempted_at_ms: *attempted_at_ms,
            verify_attempts: verify_attempts.saturating_add(1),
        },
        other => other.clone(),
    }
}

/// Build the unified automations + timeline + overnight summary JSON payload
/// shared by `GET /api/automations` and `spawn automation timeline --json`.
pub(crate) fn timeline_json(
    store: &PostgresStore,
    automation_id: Option<i64>,
    mission_id: Option<i64>,
    limit: i64,
) -> Result<Value, String> {
    let automations = store
        .list_automations(mission_id)
        .map_err(|error| error.to_string())?;
    let filtered_autos: Vec<_> = match automation_id {
        Some(id) => automations.into_iter().filter(|a| a.id == id).collect(),
        None => automations,
    };
    let timeline = store
        .list_automation_timeline(automation_id, mission_id, limit)
        .map_err(|error| error.to_string())?;
    let summary = summarize_overnight_timeline(&timeline);
    Ok(json!({
        "automations": filtered_autos,
        "timeline": timeline,
        "summary": summary,
    }))
}

#[cfg(test)]
mod tests;

fn build_dispatch_mode(
    store: &PostgresStore,
    auto: &AutomationRecord,
    billing: UsageBillingMode,
    task_brief: &str,
    now_ms: i64,
) -> Result<RunDispatchMode, String> {
    let Some(snapshot) = store
        .mission_boundary_snapshot(auto.mission_id, &auto.project_boundary)
        .map_err(|error| error.to_string())?
    else {
        return Ok(RunDispatchMode::Blocked {
            reason: format!("mission {} missing", auto.mission_id),
            decision_needed: Some(format!(
                "parent mission {} no longer exists",
                auto.mission_id
            )),
        });
    };
    match evaluate_boundary_and_paid_auth(
        &auto.state,
        &snapshot,
        &auto.paid_auth,
        auto.spent_usd_micros,
        billing,
        now_ms,
    ) {
        BoundaryVerdict::Allowed {} => {
            let billing_str = match billing {
                UsageBillingMode::Subscription => "subscription",
                UsageBillingMode::Paid { .. } => "paid",
            };
            Ok(RunDispatchMode::DispatchTask {
                worker_label: format!("auto-{}", auto.id),
                task_brief: task_brief.to_string(),
                billing: billing_str.to_string(),
            })
        }
        BoundaryVerdict::Denied { code, reason } => Ok(RunDispatchMode::Blocked {
            reason: format!("{code}: {reason}"),
            decision_needed: Some(format!("[{code}] {reason}")),
        }),
    }
}
