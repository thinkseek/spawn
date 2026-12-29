//! Runtime scheduler, event ingestion, long-running progress checks, and
//! verify-before-retry outbound delivery for automations (Issue #740).

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spawn_core::automation::{
    AutomationState, CronExpr, DEFAULT_ON_TIME_GRACE_MS, DeliveryTarget, MisfirePolicy,
    OUTBOUND_SEND_LEASE_MS, OutboundDecision, OutboundState, OutboundVerifyOutcome, RunStatus,
    SlotEvaluation, TimeZoneSpec, TriggerSpec, UsageBillingMode, decide_outbound_step,
    evaluate_cron, evaluate_interval, evaluate_long_run_guardrails, event_dedup_key,
    long_run_dedup_key, schedule_dedup_key, summarize_overnight_timeline, validate_timezone_name,
};
use spawn_postgres::{
    AdmitRunOutcome, AdmitRunRequest, AutomationRecord, AutomationRunRecord, CompleteRunRequest,
    PostgresStore, RunDispatchMode,
};

const IN_FLIGHT_RETRY_MS: i64 = 60_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboundSendAttempt {
    Delivered { receipt_id: String },
    UnknownOutcome { detail: String },
    DefinitiveFailure { detail: String },
}

pub trait OutboundChannelAdapter {
    fn send(
        &mut self,
        channel: &str,
        recipient: &str,
        idempotency_key: &str,
        draft_ref: &str,
    ) -> OutboundSendAttempt;

    fn verify(
        &mut self,
        channel: &str,
        recipient: &str,
        idempotency_key: &str,
    ) -> OutboundVerifyOutcome;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventIngestRequest {
    pub source: String,
    pub event_id: String,
    pub event_type: String,
    pub summary: String,
    pub estimated_paid_usd_micros: Option<i64>,
    pub now_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventIngestResult {
    pub automation_id: i64,
    pub outcome: String,
    pub run_id: Option<i64>,
    pub task_id: Option<i64>,
    pub reason: Option<String>,
}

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

pub(crate) fn initial_next_due_ms(spec: &TriggerSpec, now_ms: i64) -> Result<Option<i64>, String> {
    match spec {
        TriggerSpec::Schedule { cron, timezone, .. } => {
            Ok(CronExpr::parse(cron)?.next_after(&load_timezone(timezone)?, now_ms))
        }
        TriggerSpec::Interval {
            every_secs,
            anchor_ms,
            ..
        } => Ok(evaluate_interval(
            *every_secs,
            *anchor_ms,
            now_ms,
            now_ms,
            spawn_core::automation::MisfirePolicy::Skip {},
            DEFAULT_ON_TIME_GRACE_MS,
        )?
        .next_due_ms),
        TriggerSpec::Event { .. } => Ok(None),
        TriggerSpec::LongRunning { limits } => {
            limits.validate()?;
            Ok(Some(now_ms))
        }
    }
}

pub(crate) fn tick(
    store: &PostgresStore,
    now_ms: i64,
) -> Result<(Vec<String>, Option<i64>), String> {
    let mut lines = Vec::new();
    let snapshot = store.automation_tick().map_err(|e| e.to_string())?;
    let mut automations = snapshot.automations;
    if automations.is_empty() {
        return Ok((lines, None));
    }
    let mut changed =
        reconcile_running_tasks(store, &automations, snapshot.running, now_ms, &mut lines)?;
    if changed {
        automations = store.list_automations(None).map_err(|e| e.to_string())?;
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
        store.automation_next_due_ms().map_err(|e| e.to_string())?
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
        let status = match state {
            "accepted" | "landed" | "reported" => RunStatus::Completed,
            "cancelled" => RunStatus::Cancelled,
            _ => continue,
        };
        let deliverable_ref = run
            .task_id
            .map(|tid| format!("mission:{}/task:{tid}", run.mission_id));
        let (outbound_state, decision_needed) = match (&auto.delivery_target, status) {
            (DeliveryTarget::OutboundChannel { channel, recipient }, RunStatus::Completed) => {
                let dref = deliverable_ref
                    .clone()
                    .unwrap_or_else(|| format!("automation:{}/run:{}", run.automation_id, run.id));
                (
                    OutboundState::DraftReady {
                        draft_ref: dref.clone(),
                        created_at_ms: now_ms,
                    },
                    Some(format!(
                        "draft ready ({dref}) for {channel}:{recipient}; explicit publish authorization required"
                    )),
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
            .map_err(|e| e.to_string())?;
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

fn admit_run(
    store: &PostgresStore,
    auto: &AutomationRecord,
    dedup_key: String,
    slot_label: String,
    event: Option<(String, String)>,
    (new_last_slot_ms, new_next_due_ms, now_ms): (Option<i64>, Option<i64>, i64),
    mode: RunDispatchMode,
) -> Result<AdmitRunOutcome, String> {
    let (event_source, event_id) = match event {
        Some((s, i)) => (Some(s), Some(i)),
        None => (None, None),
    };
    store
        .admit_automation_run(&AdmitRunRequest {
            automation_id: auto.id,
            expected_generation: auto.generation,
            expected_auth_epoch: auto.auth_epoch,
            dedup_key,
            slot_label: Some(slot_label),
            event_source,
            event_id,
            new_last_slot_ms,
            new_next_due_ms,
            now_ms,
            mode,
        })
        .map_err(|e| e.to_string())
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
        } => evaluate_cron(
            &CronExpr::parse(cron)?,
            &load_timezone(timezone)?,
            watermark,
            now_ms,
            *misfire,
            DEFAULT_ON_TIME_GRACE_MS,
        ),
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
        if eval.skipped_slots.is_empty() && eval.next_due_ms == auto.next_due_ms {
            return Ok(false);
        }
        let _ = store
            .advance_automation_watermark(
                auto.id,
                auto.generation,
                eval.new_watermark_ms,
                eval.next_due_ms,
                now_ms,
            )
            .map_err(|e| e.to_string())?;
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
    let slot = &eval.to_fire[0];
    let mode = build_dispatch_mode(
        auto,
        UsageBillingMode::Subscription,
        &format!(
            "[automation:{} slot:{}] {}",
            auto.name, slot.slot_key, auto.brief
        ),
    );
    let outcome = admit_run(
        store,
        auto,
        schedule_dedup_key(auto.id, &slot.slot_key),
        slot.slot_key.clone(),
        None,
        (Some(eval.new_watermark_ms), eval.next_due_ms, now_ms),
        mode,
    )?;
    apply_scheduled_outcome(store, auto, &eval, &outcome, now_ms, lines)
}

fn apply_scheduled_outcome(
    store: &PostgresStore,
    auto: &AutomationRecord,
    eval: &SlotEvaluation,
    outcome: &AdmitRunOutcome,
    now_ms: i64,
    lines: &mut Vec<String>,
) -> Result<bool, String> {
    let slot_key = &eval.to_fire[0].slot_key;
    match outcome {
        AdmitRunOutcome::Admitted { run_id, task_id } => {
            lines.push(format!(
                "automation {} fired slot {} -> run {} (task {:?})",
                auto.id, slot_key, run_id, task_id
            ));
            Ok(true)
        }
        AdmitRunOutcome::Blocked { block_reason, .. } => {
            lines.push(format!(
                "automation {} slot {} blocked: {}",
                auto.id, slot_key, block_reason
            ));
            Ok(true)
        }
        AdmitRunOutcome::AlreadyInFlight { run_id } => {
            let misfire = match &auto.trigger_spec {
                TriggerSpec::Schedule { misfire, .. } | TriggerSpec::Interval { misfire, .. } => {
                    *misfire
                }
                _ => return Ok(false),
            };
            let (watermark, next_due) = match misfire {
                MisfirePolicy::Skip {} => (eval.new_watermark_ms, eval.next_due_ms),
                MisfirePolicy::CatchUpOnce {} => {
                    let retry = now_ms.saturating_add(IN_FLIGHT_RETRY_MS);
                    let due = eval
                        .next_due_ms
                        .map_or(retry, |next| next.min(retry))
                        .max(now_ms.saturating_add(1));
                    (auto.last_slot_ms.unwrap_or(auto.started_at_ms), Some(due))
                }
            };
            let changed = store
                .advance_automation_watermark(auto.id, auto.generation, watermark, next_due, now_ms)
                .map_err(|e| e.to_string())?;
            lines.push(format!(
                "automation {} deferred in-flight slot {} (run {}) until {:?}",
                auto.id, slot_key, run_id, next_due
            ));
            Ok(changed)
        }
        AdmitRunOutcome::Duplicate { existing_run_id } => {
            let changed = store
                .advance_automation_watermark(
                    auto.id,
                    auto.generation,
                    eval.new_watermark_ms,
                    eval.next_due_ms,
                    now_ms,
                )
                .map_err(|e| e.to_string())?;
            lines.push(format!(
                "automation {} slot {} already recorded by run {}",
                auto.id, slot_key, existing_run_id
            ));
            Ok(changed)
        }
        AdmitRunOutcome::StaleOrInactive { .. } => Ok(false),
    }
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
            .map_err(|e| e.to_string())?
        {
            lines.push(format!(
                "automation {} stopped by guardrail: {}",
                auto.id,
                stop_reason.as_str()
            ));
        }
        return Ok(true);
    }
    if auto.next_due_ms.is_some_and(|due| now_ms < due) {
        return Ok(false);
    }
    let next_round = auto.rounds_completed.saturating_add(1);
    let existing_runs = store
        .automation_run_count(auto.id)
        .map_err(|e| e.to_string())?;
    let attempt = u32::try_from(existing_runs.max(0).saturating_add(1)).unwrap_or(u32::MAX);
    let mode = build_dispatch_mode(
        auto,
        UsageBillingMode::Subscription,
        &format!(
            "[automation:{} round:{}/{}] {}",
            auto.name, next_round, limits.max_rounds, auto.brief
        ),
    );
    let retry_due = now_ms
        .saturating_add(limits.progress_check_every_ms)
        .max(now_ms.saturating_add(1));
    let outcome = admit_run(
        store,
        auto,
        long_run_dedup_key(auto.id, attempt),
        format!("round:{next_round}/{}", limits.max_rounds),
        None,
        (Some(now_ms), Some(retry_due), now_ms),
        mode,
    )?;
    match outcome {
        AdmitRunOutcome::Admitted { run_id, task_id } => {
            lines.push(format!(
                "automation {} started long-run round {} -> run {} (task {:?})",
                auto.id, next_round, run_id, task_id
            ));
            Ok(true)
        }
        AdmitRunOutcome::Blocked { block_reason, .. } => {
            lines.push(format!(
                "automation {} round {} blocked: {}",
                auto.id, next_round, block_reason
            ));
            Ok(true)
        }
        AdmitRunOutcome::AlreadyInFlight { run_id }
        | AdmitRunOutcome::Duplicate {
            existing_run_id: run_id,
        } => {
            let changed = store
                .advance_automation_watermark(
                    auto.id,
                    auto.generation,
                    auto.last_slot_ms.unwrap_or(auto.started_at_ms),
                    Some(retry_due),
                    now_ms,
                )
                .map_err(|e| e.to_string())?;
            lines.push(format!(
                "automation {} deferred long-run round {} (run {}) until {}",
                auto.id, next_round, run_id, retry_due
            ));
            Ok(changed)
        }
        AdmitRunOutcome::StaleOrInactive { .. } => Ok(false),
    }
}

pub(crate) fn ingest_event(
    store: &PostgresStore,
    req: &EventIngestRequest,
) -> Result<Vec<EventIngestResult>, String> {
    if req.source.trim().is_empty() || req.event_id.trim().is_empty() {
        return Err("event source and event_id must be non-empty".to_string());
    }
    let autos = store.list_automations(None).map_err(|e| e.to_string())?;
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
        let brief = format!(
            "[automation:{} event:{}/{}:{}] {} — {}",
            auto.name, req.source, req.event_type, req.event_id, auto.brief, req.summary
        );
        let mode = build_dispatch_mode(auto, billing, &brief);
        let outcome = admit_run(
            store,
            auto,
            event_dedup_key(&req.source, &req.event_id),
            format!("{}:{}", req.source, req.event_id),
            Some((req.source.clone(), req.event_id.clone())),
            (Some(req.now_ms), None, req.now_ms),
            mode,
        )?;
        let (label, run_id, task_id, reason) = match outcome {
            AdmitRunOutcome::Admitted { run_id, task_id } => {
                ("admitted", Some(run_id), task_id, None)
            }
            AdmitRunOutcome::Blocked {
                run_id,
                block_reason,
            } => ("blocked", Some(run_id), None, Some(block_reason)),
            AdmitRunOutcome::Duplicate { existing_run_id } => (
                "duplicate",
                Some(existing_run_id),
                None,
                Some("duplicate (source, event_id)".to_string()),
            ),
            AdmitRunOutcome::AlreadyInFlight { run_id } => (
                "in_flight",
                Some(run_id),
                None,
                Some("previous run still in flight".to_string()),
            ),
            AdmitRunOutcome::StaleOrInactive { state, .. } => (
                "stale",
                None,
                None,
                Some(format!("automation state is {state}")),
            ),
        };
        results.push(EventIngestResult {
            automation_id: auto.id,
            outcome: label.to_string(),
            run_id,
            task_id,
            reason,
        });
    }
    Ok(results)
}

pub(crate) struct LocalSandboxAdapter {
    delivered: std::collections::BTreeMap<String, String>,
}

impl LocalSandboxAdapter {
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

pub(crate) fn step_outbound_delivery<A: OutboundChannelAdapter>(
    store: &PostgresStore,
    auto: &AutomationRecord,
    run: &AutomationRunRecord,
    adapter: &mut A,
    now_ms: i64,
) -> Result<OutboundState, String> {
    let transition = |prev: &OutboundState, next: &OutboundState, note: Option<&str>| {
        store
            .update_run_outbound_state(run.id, auto.auth_epoch, auto.generation, prev, next, note)
            .map_err(|e| e.to_string())
    };
    if let OutboundState::Sending {
        idempotency_key,
        channel,
        recipient,
        draft_ref,
        attempted_at_ms,
        verify_attempts,
    } = &run.outbound_state
    {
        if now_ms.saturating_sub(*attempted_at_ms) < OUTBOUND_SEND_LEASE_MS {
            return Ok(run.outbound_state.clone());
        }
        let stale = OutboundState::OutcomeUnknown {
            idempotency_key: idempotency_key.clone(),
            channel: channel.clone(),
            recipient: recipient.clone(),
            draft_ref: draft_ref.clone(),
            attempted_at_ms: *attempted_at_ms,
            verify_attempts: verify_attempts.saturating_add(1),
        };
        let note = "outbound send claim lease expired; verifying outcome before retry";
        if !transition(&run.outbound_state, &stale, Some(note))? {
            return Err("automation outbound send lease recovery refused".to_string());
        }
        return Ok(stale);
    }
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
    let (next_state, decision_note) = match decision {
        OutboundDecision::SendAuthorized {
            idempotency_key,
            channel,
            recipient,
            draft_ref,
        } => {
            let attempts = prior_attempts(&run.outbound_state);
            let claim = OutboundState::Sending {
                idempotency_key: idempotency_key.clone(),
                channel: channel.clone(),
                recipient: recipient.clone(),
                draft_ref: draft_ref.clone(),
                attempted_at_ms: now_ms,
                verify_attempts: attempts,
            };
            if !transition(&run.outbound_state, &claim, None)? {
                return Err("automation outbound send claim refused".to_string());
            }
            let (state, note) = send_outcome(
                adapter.send(&channel, &recipient, &idempotency_key, &draft_ref),
                &idempotency_key,
                &channel,
                &recipient,
                &draft_ref,
                attempts,
                now_ms,
            );
            if !transition(&claim, &state, note.as_deref())? {
                return Err("automation outbound send outcome refused".to_string());
            }
            return Ok(state);
        }
        other => apply_outbound_decision(other, &run.outbound_state, now_ms),
    };
    if !transition(&run.outbound_state, &next_state, decision_note.as_deref())? {
        return Err("automation auth_epoch changed during outbound step".to_string());
    }
    Ok(next_state)
}

fn prior_attempts(state: &OutboundState) -> u32 {
    match state {
        OutboundState::OutcomeUnknown {
            verify_attempts, ..
        }
        | OutboundState::Sending {
            verify_attempts, ..
        } => *verify_attempts,
        _ => 0,
    }
}

fn send_outcome(
    attempt: OutboundSendAttempt,
    idempotency_key: &str,
    channel: &str,
    recipient: &str,
    draft_ref: &str,
    attempts: u32,
    now_ms: i64,
) -> (OutboundState, Option<String>) {
    match attempt {
        OutboundSendAttempt::Delivered { receipt_id } => (
            OutboundState::VerifiedPublished {
                idempotency_key: idempotency_key.into(),
                channel: channel.into(),
                recipient: recipient.into(),
                receipt_id,
                verified_at_ms: now_ms,
            },
            None,
        ),
        OutboundSendAttempt::UnknownOutcome { detail } => (
            OutboundState::OutcomeUnknown {
                idempotency_key: idempotency_key.into(),
                channel: channel.into(),
                recipient: recipient.into(),
                draft_ref: draft_ref.into(),
                attempted_at_ms: now_ms,
                verify_attempts: attempts.saturating_add(1),
            },
            Some(format!(
                "outbound result unknown ({detail}); verify before retrying"
            )),
        ),
        OutboundSendAttempt::DefinitiveFailure { detail } => (
            OutboundState::PublishBlocked {
                reason: detail.clone(),
                draft_ref: draft_ref.into(),
            },
            Some(format!("outbound delivery failed: {detail}")),
        ),
    }
}

fn apply_outbound_decision(
    decision: OutboundDecision,
    current: &OutboundState,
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
            }
            | OutboundState::Sending {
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
        OutboundDecision::SendInFlight {
            idempotency_key,
            channel,
            recipient,
            attempted_at_ms,
        } => (
            current.clone(),
            Some(format!(
                "outbound send for {channel}:{recipient} ({idempotency_key}) is in flight since \
                 {attempted_at_ms}; waiting for the claim lease"
            )),
        ),
        OutboundDecision::SendAuthorized { .. } => {
            unreachable!("SendAuthorized is claimed in step_outbound_delivery")
        }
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
        }
        | OutboundState::Sending {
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

pub(crate) fn timeline_json(
    store: &PostgresStore,
    automation_id: Option<i64>,
    mission_id: Option<i64>,
    limit: i64,
) -> Result<Value, String> {
    let automations = store
        .list_automations(mission_id)
        .map_err(|e| e.to_string())?;
    let filtered: Vec<_> = match automation_id {
        Some(id) => automations.into_iter().filter(|a| a.id == id).collect(),
        None => automations,
    };
    let timeline = store
        .list_automation_timeline(automation_id, mission_id, limit)
        .map_err(|e| e.to_string())?;
    let summary = summarize_overnight_timeline(&timeline);
    Ok(json!({ "automations": filtered, "timeline": timeline, "summary": summary }))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod redteam_tests;

fn build_dispatch_mode(
    auto: &AutomationRecord,
    billing: UsageBillingMode,
    task_brief: &str,
) -> RunDispatchMode {
    let (billing_kind, estimated_cost_usd_micros) = match billing {
        UsageBillingMode::Subscription => ("subscription", 0),
        UsageBillingMode::Paid {
            estimated_usd_micros,
        } => ("paid", estimated_usd_micros.max(0)),
    };
    RunDispatchMode::DispatchTask {
        worker_label: format!("auto-{}", auto.id),
        task_brief: task_brief.to_string(),
        billing: billing_kind.to_string(),
        estimated_cost_usd_micros,
    }
}
