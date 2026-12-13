//! Durable automatic recovery, quota-pool failover, single-fire scheduled wake,
//! unknown-side-effect guard, and audit trail wiring for remote agent jobs
//! (issue #735).

use std::path::Path;

use serde_json::{Value, json};
use spawn_core::grading::GradedPreset;
use spawn_core::node_proto::result::{
    AUTH_FAILURE, AUTH_REVOKED, QUOTA_EXHAUSTED, RATE_LIMITED, ResultMeta,
};
use spawn_core::task_recovery::{
    AttemptOutcome, AuthFailureCause, CandidateAuth, CandidateRequirements,
    DEFAULT_MAX_AUTO_RETRIES, FailoverCandidate, FailoverSelection, FaultHints, PoolEventOutcome,
    PoolTracker, QuotaPoolEvent, RecoveryAttemptRecord, RecoveryPhase, RecoveryStopReason,
    RemoteFaultKind, SideEffectState, TaskRecoveryEvent, TaskRecoveryState, bounded_retry_delay_ms,
    classify_remote_fault, cooldown_until_ms, select_failover_candidate,
};
use spawn_postgres::{FaultNext, PostgresStore, RemoteAgentCompleted, RoutedTask};

use super::{
    Collected, DEFAULT_ENGINE, DEFAULT_TIMEOUT, Dest, DispatchMode, Failure, Remote,
    alert_dead_letter, dispatch, fault,
};
use crate::integrate::AgentResults;

/// Environment variable overriding [`DEFAULT_MAX_AUTO_RETRIES`].
pub(crate) const MAX_RECOVERY_RETRIES_ENV: &str = "SPAWN_REMOTE_RECOVERY_MAX_RETRIES";

/// Parse the bounded automatic recovery retry cap from `lookup`.
pub(crate) fn max_auto_recovery_retries_from(lookup: &dyn Fn(&str) -> Option<String>) -> u32 {
    lookup(MAX_RECOVERY_RETRIES_ENV)
        .and_then(|raw| raw.trim().parse::<u32>().ok())
        .unwrap_or(DEFAULT_MAX_AUTO_RETRIES)
}

/// Derive a redacted quota pool key for a graded preset. Presets sharing the
/// same engine + profile (or explicit `pool_override`) share one quota pool so
/// failover never loops across shared-quota siblings.
pub(crate) fn preset_quota_pool(preset: &GradedPreset, pool_override: Option<&str>) -> String {
    if let Some(explicit) = pool_override.map(str::trim).filter(|s| !s.is_empty()) {
        return explicit.to_string();
    }
    let profile = preset
        .execution_profile
        .as_ref()
        .map_or_else(|| preset.model_profile.as_str(), |p| p.as_str());
    format!("pool:{}:{profile}", preset.engine_label)
}

fn job_meta_env<'a>(meta: &'a ResultMeta, key: &str) -> Option<&'a str> {
    meta.env
        .as_ref()
        .and_then(|env| env.get(key))
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn build_candidates(
    catalog: &[GradedPreset],
    tracker: &PoolTracker,
    prices: &std::collections::BTreeMap<String, u64>,
    current_preset: Option<&str>,
    current_pool_override: Option<&str>,
) -> Vec<FailoverCandidate> {
    catalog
        .iter()
        .filter_map(|preset| {
            let grade = preset.routing_grade()?;
            let override_pool = (current_preset == Some(preset.preset_id.as_str()))
                .then_some(current_pool_override)
                .flatten();
            let quota_pool = preset_quota_pool(preset, override_pool);
            let authorization = if tracker
                .get(&quota_pool)
                .is_some_and(spawn_core::task_recovery::QuotaPoolState::needs_reauth)
            {
                CandidateAuth::Revoked {}
            } else {
                CandidateAuth::Authorized {}
            };
            let price_per_mtok_micros = prices.get(&preset.model_label).copied();
            Some(FailoverCandidate {
                preset_id: preset.preset_id.clone(),
                engine: preset.engine_label.clone(),
                model: preset.model_label.clone(),
                quota_pool,
                grade,
                authorization,
                capabilities: vec!["unattended".to_string()],
                context_window_tokens: None,
                rpm_limit: None,
                price_per_mtok_micros,
                cost_rank: preset.cost_rank,
                cooling_until_ms: preset.cooling_until_ms,
            })
        })
        .collect()
}

fn parse_csv_env(lookup: &dyn Fn(&str) -> Option<String>, key: &str) -> Vec<String> {
    lookup(key)
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_price_cap_micros(lookup: &dyn Fn(&str) -> Option<String>) -> Option<u64> {
    let raw = lookup("SPAWN_FAILOVER_MAX_PRICE_PER_MTOK_USD")?;
    let usd: f64 = raw.trim().parse().ok()?;
    if !usd.is_finite() || usd < 0.0 {
        return None;
    }
    format!("{:.0}", usd * 1_000_000.0).parse::<u64>().ok()
}

/// Emit a single deduped `model_auth` alert for `pool_id` when revocation or
/// consecutive 401s first trigger re-authentication.
fn alert_reauth_once(
    store: &PostgresStore,
    pool_id: &str,
    task: i64,
    cause: AuthFailureCause,
    why: &str,
) {
    let key = format!("reauth_required:{pool_id}");
    let cause_str = match cause {
        AuthFailureCause::Revoked {} => "revoked",
        AuthFailureCause::Http401 {} => "consecutive_401",
    };
    let record = json!({
        "type": "alert.fired",
        "key": key,
        "kind": "model_auth",
        "subject": format!("task #{task}"),
        "evidence": {
            "pool_id": pool_id,
            "task": task,
            "cause": cause_str,
            "reason": why,
        },
        "text": format!(
            "task #{task}: quota pool {pool_id} requires re-authentication ({cause_str}: {why})"
        ),
        "notice": false,
    });
    match store.alert_record(&record) {
        Ok(_) => println!("spawn: task #{task}: re-auth triggered once for pool {pool_id}"),
        Err(error) if error.to_string().contains("was already fired") => {}
        Err(error) => eprintln!("spawn: alert {key}: {error}"),
    }
}

/// Bundled context for handling one completed job's fault.
struct FaultCtx<'a> {
    store: &'a PostgresStore,
    dest: &'a Dest<'a>,
    results: &'a AgentResults,
    job: &'a RemoteAgentCompleted,
    task: i64,
    now_ms: i64,
}

/// Bundled parameters for scheduling a bounded retry or escalating at cap.
struct ScheduleReq<'a> {
    preset_id: Option<&'a str>,
    quota_pool: Option<&'a str>,
    outcome: AttemptOutcome,
    fault_kind: RemoteFaultKind,
    reason: &'a str,
    recheck_at_ms: Option<i64>,
    max_retries: u32,
}

/// Bundled context for peer failover candidate selection and dispatch.
struct FailoverCtx<'a> {
    routed: &'a RoutedTask,
    current_preset: &'a str,
    current_pool: &'a str,
    catalog: &'a [GradedPreset],
    tracker: &'a PoolTracker,
    state: &'a TaskRecoveryState,
    outcome_kind: AttemptOutcome,
    cool_until: Option<i64>,
}

/// Classify and handle a remote agent job fault under issue #735 rules:
/// - `RateLimited` (429): respect `Retry-After`, cool quota pool, failover to independent pool or schedule bounded retry; never strike node.
/// - `QuotaExhausted`: cool entire quota pool, failover to independent pool or schedule bounded retry; never strike node.
/// - `AuthFailure` (401/revoked): trigger re-auth at most once per pool incident, failover to independent authorized pool or wait for re-auth; never strike node.
/// - `UnknownSideEffect`: refuse blind replay and persist `NeedsVerification`.
/// - `ExitNoCommits`: NEVER misclassified as quota exhaustion; never cools any pool; normal node-fault path with bounded retry if dead-lettered.
///
/// Returns `None` for non-#735 wrapper faults (`tmpfs_budget_exceeded`,
/// `agent_drained`, `pane_killed`, etc.) so the caller runs standard `fault()`.
pub(crate) fn handle_result_fault(
    store: &PostgresStore,
    dest: &Dest<'_>,
    results: &AgentResults,
    job: &RemoteAgentCompleted,
    meta: &ResultMeta,
    failure: Failure,
    now_ms: i64,
) -> Option<Collected> {
    let task = job.task_id?;
    let usage_fault = store.job_usage_report_fault(&job.job_id).ok().flatten();
    let uncertain_lock = store.task_has_uncertain_return_lock(task).unwrap_or(false);
    let hints = FaultHints {
        usage_fault: usage_fault.as_ref().map(|u| u.fault.as_str()),
        reset_at_ms: usage_fault.as_ref().and_then(|u| u.quota_reset_at_ms),
        quota_pool: job_meta_env(meta, "quota_pool")
            .or_else(|| usage_fault.as_ref().and_then(|u| u.account.as_deref())),
        side_effect_state: if uncertain_lock {
            SideEffectState::Unknown {}
        } else {
            SideEffectState::Clean {}
        },
    };
    let classified = classify_remote_fault(meta, &hints, now_ms)?;
    let max_retries = max_auto_recovery_retries_from(dest.lookup);
    let ctx = FaultCtx {
        store,
        dest,
        results,
        job,
        task,
        now_ms,
    };

    match classified {
        RemoteFaultKind::UnknownSideEffect { ref why } => {
            Some(handle_unknown_side_effect(&ctx, failure, why))
        }
        RemoteFaultKind::ExitNoCommits { exit_code } => Some(handle_exit_no_commits(
            &ctx,
            failure,
            exit_code,
            max_retries,
        )),
        RemoteFaultKind::AuthFailure { auth_cause } => Some(handle_auth_failure(
            &ctx,
            failure,
            auth_cause,
            hints.quota_pool,
        )),
        RemoteFaultKind::RateLimited { .. } | RemoteFaultKind::QuotaExhausted { .. } => Some(
            handle_quota_or_rate_limit(&ctx, failure, classified, hints.quota_pool, max_retries),
        ),
        RemoteFaultKind::NodeDisconnect {} => None,
    }
}

fn dead_letter_unstruck(ctx: &FaultCtx<'_>, evidence: &str) -> Result<Option<FaultNext>, String> {
    match ctx.store.remote_job_fault(
        &ctx.job.job_id,
        ctx.job.lease_epoch,
        evidence,
        false,
        FaultNext::DeadLetter,
    ) {
        Ok(outcome) => {
            ctx.results.remove(&ctx.job.job_id, ctx.job.lease_epoch);
            Ok(outcome.next())
        }
        Err(error) => Err(format!("judge {}'s fault: {error}", ctx.job.job_id)),
    }
}

fn handle_unknown_side_effect(ctx: &FaultCtx<'_>, failure: Failure, why: &str) -> Collected {
    let next = match dead_letter_unstruck(ctx, "unknown_side_effect") {
        Ok(next) => next,
        Err(err) => return Collected::Later(err),
    };
    let state = load_task_state(ctx.store, ctx.task);
    let record = attempt_record(
        &state,
        &ctx.job.job_id,
        ctx.now_ms,
        None,
        None,
        AttemptOutcome::UnknownSideEffect {},
        why,
    );
    let key = format!(
        "task-recovery:fault:{}:{}:{}",
        ctx.task, ctx.job.job_id, ctx.job.lease_epoch
    );
    let _ = ctx.store.append_task_recovery_event(
        &key,
        &TaskRecoveryEvent::VerificationRequired {
            task_id: ctx.task,
            record,
        },
    );
    alert_dead_letter(ctx.store, &ctx.job.job_id, Some(ctx.task), why);
    Collected::Faulted {
        failure: Failure {
            reason: why.to_string(),
            ..failure
        },
        next,
    }
}

fn handle_exit_no_commits(
    ctx: &FaultCtx<'_>,
    failure: Failure,
    exit_code: Option<i32>,
    max_retries: u32,
) -> Collected {
    // Ordinary non-zero exit with no commits is NEVER misclassified as quota
    // exhaustion and NEVER cools any quota pool.
    let outcome = fault(ctx.store, ctx.results, ctx.job, failure);
    if let Collected::Faulted {
        next: Some(FaultNext::DeadLetter),
        ref failure,
    } = outcome
    {
        let state = load_task_state(ctx.store, ctx.task);
        if !matches!(
            state.phase,
            RecoveryPhase::StoppedByControl { .. } | RecoveryPhase::NeedsVerification { .. }
        ) {
            let req = ScheduleReq {
                preset_id: None,
                quota_pool: None,
                outcome: AttemptOutcome::ExitNoCommits {},
                fault_kind: RemoteFaultKind::ExitNoCommits { exit_code },
                reason: &failure.reason,
                recheck_at_ms: None,
                max_retries,
            };
            let _ = schedule_or_escalate(
                ctx.store,
                ctx.task,
                &ctx.job.job_id,
                ctx.job.lease_epoch,
                &state,
                &req,
                ctx.now_ms,
            );
        }
    }
    outcome
}

fn resolve_pool_id(
    catalog: &[GradedPreset],
    current_preset: Option<&str>,
    pool_hint: Option<&str>,
) -> String {
    current_preset
        .and_then(|id| catalog.iter().find(|p| p.preset_id == id))
        .map_or_else(
            || pool_hint.unwrap_or("pool:default").to_string(),
            |p| preset_quota_pool(p, pool_hint),
        )
}

fn cool_quota_pool(
    ctx: &FaultCtx<'_>,
    catalog: &[GradedPreset],
    current_preset: Option<&str>,
    pool_id: &str,
    pool_hint: Option<&str>,
    cool_until: i64,
    evidence: &str,
) {
    let pool_evt = QuotaPoolEvent::Cooled {
        pool_id: pool_id.to_string(),
        cooling_until_ms: cool_until,
        reason: evidence.to_string(),
    };
    let pool_key = format!(
        "quota-pool:cool:{pool_id}:{}:{}",
        ctx.job.job_id, ctx.job.lease_epoch
    );
    let _ = ctx.store.append_quota_pool_event(&pool_key, &pool_evt);
    for preset in catalog {
        let p_pool = preset_quota_pool(
            preset,
            (current_preset == Some(preset.preset_id.as_str()))
                .then_some(pool_hint)
                .flatten(),
        );
        if p_pool == pool_id {
            let _ = ctx
                .store
                .grading_cool(&preset.preset_id, Some(cool_until), evidence);
        }
    }
}

fn handle_auth_failure(
    ctx: &FaultCtx<'_>,
    failure: Failure,
    auth_cause: AuthFailureCause,
    pool_hint: Option<&str>,
) -> Collected {
    let routed = match ctx.store.routed_task(ctx.task) {
        Ok(routed) => routed,
        Err(error) => return Collected::Later(format!("task {}: {error}", ctx.task)),
    };
    let catalog = match ctx.store.grading_catalog() {
        Ok(catalog) => catalog,
        Err(error) => return Collected::Later(format!("the grading catalog: {error}")),
    };
    let current_preset = routed.as_ref().and_then(|r| r.preset_id.clone());
    let pool_id = resolve_pool_id(&catalog, current_preset.as_deref(), pool_hint);

    let mut tracker = ctx.store.quota_pool_tracker().unwrap_or_default();
    let pool_evt = QuotaPoolEvent::AuthFailed {
        pool_id: pool_id.clone(),
        cause: auth_cause,
        at_ms: ctx.now_ms,
        reason: failure.reason.clone(),
    };
    let pool_key = format!(
        "quota-pool:auth:{pool_id}:{}:{}",
        ctx.job.job_id, ctx.job.lease_epoch
    );
    if ctx
        .store
        .append_quota_pool_event(&pool_key, &pool_evt)
        .unwrap_or(false)
        && let PoolEventOutcome::TriggerReauthOnce {
            pool_id: ref p,
            cause,
        } = tracker.apply(&pool_evt)
    {
        alert_reauth_once(ctx.store, p, ctx.task, cause, &failure.reason);
    }

    let evidence = match auth_cause {
        AuthFailureCause::Revoked {} => AUTH_REVOKED,
        AuthFailureCause::Http401 {} => AUTH_FAILURE,
    };
    let next = match dead_letter_unstruck(ctx, evidence) {
        Ok(next) => next,
        Err(err) => return Collected::Later(err),
    };

    let state = load_task_state(ctx.store, ctx.task);
    if let (Some(routed_row), Some(cur_id)) = (routed.as_ref(), current_preset.as_deref())
        && routed_row.state == "delivered"
        && !matches!(state.phase, RecoveryPhase::StoppedByControl { .. })
    {
        let fctx = FailoverCtx {
            routed: routed_row,
            current_preset: cur_id,
            current_pool: &pool_id,
            catalog: &catalog,
            tracker: &tracker,
            state: &state,
            outcome_kind: AttemptOutcome::AuthFailure {},
            cool_until: None,
        };
        if let Some(collected) = try_peer_failover(ctx, &fctx, &failure) {
            return collected;
        }
    }

    let record = attempt_record(
        &state,
        &ctx.job.job_id,
        ctx.now_ms,
        current_preset.as_deref(),
        Some(&pool_id),
        AttemptOutcome::AuthFailure {},
        &failure.reason,
    );
    let key = format!(
        "task-recovery:fault:{}:{}:{}",
        ctx.task, ctx.job.job_id, ctx.job.lease_epoch
    );
    let _ = ctx.store.append_task_recovery_event(
        &key,
        &TaskRecoveryEvent::ReauthRequired {
            task_id: ctx.task,
            record,
            pool_id,
            cause: auth_cause,
        },
    );
    Collected::Faulted { failure, next }
}

fn handle_quota_or_rate_limit(
    ctx: &FaultCtx<'_>,
    failure: Failure,
    fault_kind: RemoteFaultKind,
    pool_hint: Option<&str>,
    max_retries: u32,
) -> Collected {
    let routed = match ctx.store.routed_task(ctx.task) {
        Ok(routed) => routed,
        Err(error) => return Collected::Later(format!("task {}: {error}", ctx.task)),
    };
    let catalog = match ctx.store.grading_catalog() {
        Ok(catalog) => catalog,
        Err(error) => return Collected::Later(format!("the grading catalog: {error}")),
    };
    let current_preset = routed.as_ref().and_then(|r| r.preset_id.clone());
    let pool_id = resolve_pool_id(&catalog, current_preset.as_deref(), pool_hint);

    let cool_until = cooldown_until_ms(&fault_kind, ctx.now_ms)
        .unwrap_or_else(|| ctx.now_ms.saturating_add(30_000));
    let (evidence, outcome_kind) = match &fault_kind {
        RemoteFaultKind::RateLimited { .. } => (RATE_LIMITED, AttemptOutcome::RateLimited {}),
        _ => (QUOTA_EXHAUSTED, AttemptOutcome::QuotaExhausted {}),
    };

    cool_quota_pool(
        ctx,
        &catalog,
        current_preset.as_deref(),
        &pool_id,
        pool_hint,
        cool_until,
        evidence,
    );

    let next = match dead_letter_unstruck(ctx, evidence) {
        Ok(next) => next,
        Err(err) => return Collected::Later(err),
    };

    let tracker = ctx.store.quota_pool_tracker().unwrap_or_default();
    let state = load_task_state(ctx.store, ctx.task);
    if matches!(state.phase, RecoveryPhase::StoppedByControl { .. }) {
        return Collected::Faulted { failure, next };
    }

    if let (Some(routed_row), Some(cur_id)) = (routed.as_ref(), current_preset.as_deref())
        && routed_row.state == "delivered"
    {
        let fctx = FailoverCtx {
            routed: routed_row,
            current_preset: cur_id,
            current_pool: &pool_id,
            catalog: &catalog,
            tracker: &tracker,
            state: &state,
            outcome_kind,
            cool_until: Some(cool_until),
        };
        if let Some(collected) = try_peer_failover(ctx, &fctx, &failure) {
            return collected;
        }
    }

    // All candidates exhausted: persist recovery/recheck timestamp under bounded retries,
    // or escalate explicitly when max retries are reached.
    let req = ScheduleReq {
        preset_id: current_preset.as_deref(),
        quota_pool: Some(&pool_id),
        outcome: outcome_kind,
        fault_kind,
        reason: &failure.reason,
        recheck_at_ms: Some(cool_until),
        max_retries,
    };
    let escalated = schedule_or_escalate(
        ctx.store,
        ctx.task,
        &ctx.job.job_id,
        ctx.job.lease_epoch,
        &state,
        &req,
        ctx.now_ms,
    );
    let alert_reason = if escalated {
        format!(
            "{}; automatic retry cap ({max_retries}) reached — escalating to human",
            failure.reason
        )
    } else {
        format!(
            "{}; all candidates exhausted — scheduled automatic recheck at {cool_until}",
            failure.reason
        )
    };
    // Quota exhaustion with zero fallback candidates surfaces one alert so the
    // owner sees an account ran out; transient rate-limit (429) retries stay
    // silent until the retry cap escalates.
    if escalated || matches!(outcome_kind, AttemptOutcome::QuotaExhausted {}) {
        alert_dead_letter(ctx.store, &ctx.job.job_id, Some(ctx.task), &alert_reason);
    }
    Collected::Faulted {
        failure: Failure {
            reason: alert_reason,
            ..failure
        },
        next,
    }
}

fn try_peer_failover(
    ctx: &FaultCtx<'_>,
    fctx: &FailoverCtx<'_>,
    failure: &Failure,
) -> Option<Collected> {
    let rejections = u32::try_from(fctx.routed.quality_rejections).unwrap_or(0);
    let required_grade = fctx
        .routed
        .difficulty
        .for_rework(rejections)
        .required_grade();
    let mut exclude_pools = fctx.state.tried_pools.clone();
    if !exclude_pools.iter().any(|p| p == fctx.current_pool) {
        exclude_pools.push(fctx.current_pool.to_string());
    }
    let req = CandidateRequirements {
        required_grade,
        allowed_engines: parse_csv_env(ctx.dest.lookup, "SPAWN_FAILOVER_ALLOWED_ENGINES"),
        allowed_models: parse_csv_env(ctx.dest.lookup, "SPAWN_FAILOVER_ALLOWED_MODELS"),
        required_capabilities: vec!["unattended".to_string()],
        min_context_tokens: None,
        min_rpm: None,
        max_price_per_mtok_micros: parse_price_cap_micros(ctx.dest.lookup),
        exclude_pools,
        exclude_presets: vec![fctx.current_preset.to_string()],
    };
    let prices = ctx.store.model_price_micros().unwrap_or_default();
    let candidates = build_candidates(
        fctx.catalog,
        fctx.tracker,
        &prices,
        Some(fctx.current_preset),
        Some(fctx.current_pool),
    );
    let FailoverSelection::Selected { candidate, .. } =
        select_failover_candidate(&candidates, &req, fctx.tracker, ctx.now_ms)
    else {
        return None;
    };
    commit_peer_failover(ctx, fctx, &candidate, failure)
}

fn commit_peer_failover(
    ctx: &FaultCtx<'_>,
    fctx: &FailoverCtx<'_>,
    candidate: &FailoverCandidate,
    failure: &Failure,
) -> Option<Collected> {
    let cool_ts = fctx
        .cool_until
        .unwrap_or_else(|| ctx.now_ms.saturating_add(60_000));
    if let Err(error) = ctx.store.task_degrade(
        ctx.task,
        &candidate.preset_id,
        fctx.current_preset,
        cool_ts,
        &failure.evidence,
    ) {
        eprintln!(
            "integrate: task {}: peer failover degrade to {} failed: {error}",
            ctx.task, candidate.preset_id
        );
        return None;
    }
    let old = ctx.store.remote_job(&ctx.job.job_id).ok().flatten();
    let remote = Remote {
        task: ctx.task,
        engine: candidate.engine.clone(),
        model: Some(candidate.model.clone()),
        attended_on: old.as_ref().and_then(|o| o.attended_on.clone()),
        timeout_s: old
            .as_ref()
            .and_then(|o| o.spec.get("timeout_s").and_then(Value::as_u64))
            .filter(|s| *s >= 1)
            .unwrap_or(DEFAULT_TIMEOUT.as_secs()),
    };
    let fallback_job_id = match dispatch(
        ctx.store,
        ctx.dest.root,
        &remote,
        &ctx.dest.lookup,
        DispatchMode::Auto,
    ) {
        Ok(val) => {
            if let Some(job_id) = val
                .get("remote_job")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                job_id.to_string()
            } else {
                eprintln!(
                    "integrate: task {}: peer failover dispatch on {} returned no remote_job; falling back to scheduled retry",
                    ctx.task, candidate.preset_id
                );
                return None;
            }
        }
        Err(error) => {
            eprintln!(
                "integrate: task {}: peer failover dispatch on {} failed: {error}; falling back to scheduled retry",
                ctx.task, candidate.preset_id
            );
            return None;
        }
    };
    let mut primary = attempt_record(
        fctx.state,
        &ctx.job.job_id,
        ctx.now_ms,
        Some(fctx.current_preset),
        Some(fctx.current_pool),
        fctx.outcome_kind,
        &failure.reason,
    );
    primary.fallback_to_preset = Some(candidate.preset_id.clone());
    primary.fallback_to_pool = Some(candidate.quota_pool.clone());
    let key = format!(
        "task-recovery:fault:{}:{}:{}",
        ctx.task, ctx.job.job_id, ctx.job.lease_epoch
    );
    let _ = ctx.store.append_task_recovery_event(
        &key,
        &TaskRecoveryEvent::FailoverDispatched {
            task_id: ctx.task,
            primary,
            fallback_job_id,
        },
    );
    Some(Collected::Faulted {
        failure: Failure {
            reason: format!(
                "{}; failed over from pool {} to preset {} (pool {})",
                failure.reason, fctx.current_pool, candidate.preset_id, candidate.quota_pool
            ),
            ..failure.clone()
        },
        next: Some(FaultNext::DeadLetter),
    })
}

/// Schedule a bounded retry or escalate at cap. Returns `true` if escalated.
fn schedule_or_escalate(
    store: &PostgresStore,
    task: i64,
    job_id: &str,
    lease_epoch: i64,
    state: &TaskRecoveryState,
    req: &ScheduleReq<'_>,
    now_ms: i64,
) -> bool {
    let next_attempt = state.auto_retries.saturating_add(1);
    let key = format!("task-recovery:fault:{task}:{job_id}:{lease_epoch}");
    if next_attempt > req.max_retries {
        let mut record = attempt_record(
            state,
            job_id,
            now_ms,
            req.preset_id,
            req.quota_pool,
            AttemptOutcome::Escalated {},
            &format!(
                "{}; automatic retry cap ({}) reached — escalating to human",
                req.reason, req.max_retries
            ),
        );
        record.attempt = next_attempt;
        let _ = store.append_task_recovery_event(
            &key,
            &TaskRecoveryEvent::Escalated {
                task_id: task,
                record,
                max_attempts: req.max_retries,
                fault: req.fault_kind.clone(),
            },
        );
        return true;
    }

    let delay = bounded_retry_delay_ms(
        next_attempt,
        req.recheck_at_ms.map(|ts| ts.saturating_sub(now_ms)),
    );
    let next_retry_at_ms = req
        .recheck_at_ms
        .filter(|ts| *ts > now_ms)
        .unwrap_or_else(|| now_ms.saturating_add(delay));
    let wake_seq = state.next_wake_seq();
    let mut record = attempt_record(
        state,
        job_id,
        now_ms,
        req.preset_id,
        req.quota_pool,
        req.outcome,
        req.reason,
    );
    record.attempt = next_attempt;
    record.next_retry_at_ms = Some(next_retry_at_ms);
    let _ = store.append_task_recovery_event(
        &key,
        &TaskRecoveryEvent::RetryScheduled {
            task_id: task,
            record,
            max_attempts: req.max_retries,
            next_retry_at_ms,
            wake_seq,
            fault: req.fault_kind.clone(),
        },
    );
    false
}

/// Record successful completion of a task delivery in its recovery audit trail
/// (preserving both exhausted primary and successful fallback) and reset
/// consecutive 401 counts for the pool.
pub(crate) fn record_attempt_succeeded(
    store: &PostgresStore,
    task: i64,
    job: &RemoteAgentCompleted,
    now_ms: i64,
) {
    let state = load_task_state(store, task);
    let routed = store.routed_task(task).ok().flatten();
    let preset_id = routed.as_ref().and_then(|r| r.preset_id.clone());
    let catalog = store.grading_catalog().ok().unwrap_or_default();
    let pool_id = preset_id
        .as_deref()
        .and_then(|id| catalog.iter().find(|p| p.preset_id == id))
        .map(|p| preset_quota_pool(p, None));

    if let Some(pool) = &pool_id {
        let _ = store.append_quota_pool_event(
            &format!("quota-pool:ok:{pool}:{}:{}", job.job_id, job.lease_epoch),
            &QuotaPoolEvent::Succeeded {
                pool_id: pool.clone(),
            },
        );
    }
    if !state.attempts.is_empty() || !matches!(state.phase, RecoveryPhase::Clear {}) {
        let mut record = attempt_record(
            &state,
            &job.job_id,
            now_ms,
            preset_id.as_deref(),
            pool_id.as_deref(),
            AttemptOutcome::Succeeded {},
            "delivery succeeded and reported",
        );
        if let Ok(Some(row)) = store.remote_job(&job.job_id) {
            record.engine = row
                .spec
                .pointer("/inputs/engine")
                .and_then(Value::as_str)
                .map(str::to_string);
            record.model = row
                .spec
                .pointer("/inputs/model")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        let key = format!("task-recovery:ok:{task}:{}:{}", job.job_id, job.lease_epoch);
        let _ = store.append_task_recovery_event(
            &key,
            &TaskRecoveryEvent::AttemptSucceeded {
                task_id: task,
                record,
            },
        );
    }
}

/// Whether `task`'s dead-letter job is already covered by a scheduled bounded
/// automatic retry or stopped by human takeover (so `alert_dead_waiting` does
/// not cry wolf).
pub(crate) fn suppresses_dead_letter_alert(store: &PostgresStore, task: i64) -> bool {
    let state = load_task_state(store, task);
    matches!(
        state.phase,
        RecoveryPhase::ScheduledRetry { .. } | RecoveryPhase::StoppedByControl { .. }
    )
}

/// Reconcile dead-lettered remote agent jobs that never uploaded a result
/// (e.g., node disconnect / lease fenced past `max_attempts`):
/// - If an unsettled `ReturnState::Uncertain` lock exists -> `NeedsVerification` (no blind replay!).
/// - Otherwise schedules bounded retry (`NodeDisconnect`) or escalates explicitly at cap.
pub(crate) fn reconcile_dead_letter_recoveries(
    store: &PostgresStore,
    lookup: &dyn Fn(&str) -> Option<String>,
    now_ms: i64,
) {
    let dead = match store.remote_agent_jobs_dead_waiting() {
        Ok(rows) => rows,
        Err(error) => {
            eprintln!("integrate: dead-letter recovery scan: {error}");
            return;
        }
    };
    let max_retries = max_auto_recovery_retries_from(lookup);
    let states = store.task_recovery_states().unwrap_or_default();

    for (job_id, task) in dead {
        let state = states.get(&task).cloned().unwrap_or_default();
        if state.handled_jobs.contains(&job_id) || !matches!(state.phase, RecoveryPhase::Clear {}) {
            continue;
        }
        if store.task_has_uncertain_return_lock(task).unwrap_or(false) {
            let why =
                "node disconnected with an uncertain return publication; verify before replay";
            let record = attempt_record(
                &state,
                &job_id,
                now_ms,
                None,
                None,
                AttemptOutcome::UnknownSideEffect {},
                why,
            );
            let _ = store.append_task_recovery_event(
                &format!("task-recovery:dead:{task}:{job_id}"),
                &TaskRecoveryEvent::VerificationRequired {
                    task_id: task,
                    record,
                },
            );
            alert_dead_letter(store, &job_id, Some(task), why);
            continue;
        }
        let req = ScheduleReq {
            preset_id: None,
            quota_pool: None,
            outcome: AttemptOutcome::NodeDisconnect {},
            fault_kind: RemoteFaultKind::NodeDisconnect {},
            reason: "worker node disconnected and lease expired; scheduling bounded automatic recovery",
            recheck_at_ms: None,
            max_retries,
        };
        let escalated = schedule_or_escalate(store, task, &job_id, 0, &state, &req, now_ms);
        if escalated {
            alert_dead_letter(
                store,
                &job_id,
                Some(task),
                "worker node disconnected and automatic retry cap reached",
            );
        }
    }
}

/// Wake every task whose persisted `ScheduledRetry` deadline is due at `now_ms`.
/// Enforces single-fire atomic wake claim (`task-recovery:wake:{task}:{seq}`),
/// respects cancel / mission pause / human takeover / unknown side effects, and
/// survives controller restarts identically.
pub(crate) fn wake_due_recoveries(
    store: &PostgresStore,
    root: &Path,
    lookup: &dyn Fn(&str) -> Option<String>,
    now_ms: i64,
) -> Vec<String> {
    let mut lines = Vec::new();
    let scheduled = match store.scheduled_recovery_tasks() {
        Ok(rows) => rows,
        Err(error) => {
            lines.push(format!("recovery-wake: read scheduled tasks: {error}"));
            return lines;
        }
    };
    for task in scheduled {
        if let Some(line) = wake_one_recovery(store, root, lookup, &task, now_ms) {
            lines.push(line);
        }
    }
    lines
}

fn wake_one_recovery(
    store: &PostgresStore,
    root: &Path,
    lookup: &dyn Fn(&str) -> Option<String>,
    task: &spawn_postgres::ScheduledRecoveryTask,
    now_ms: i64,
) -> Option<String> {
    if matches!(
        task.task_state.as_str(),
        "cancelled" | "landed" | "accepted"
    ) {
        let _ = store.append_task_recovery_event(
            &format!(
                "task-recovery:stopped-terminal:{}:{}",
                task.task_id, task.state.last_wake_seq
            ),
            &TaskRecoveryEvent::ControlStopped {
                task_id: task.task_id,
                stop_reason: RecoveryStopReason::Cancelled {},
                by: "controller".to_string(),
                at_ms: now_ms,
                reason: format!("task reached terminal state {}", task.task_state),
            },
        );
        return None;
    }
    if store
        .task_has_uncertain_return_lock(task.task_id)
        .unwrap_or(false)
    {
        let record = attempt_record(
            &task.state,
            task.remote_job.as_deref().unwrap_or("unknown"),
            now_ms,
            task.preset_id.as_deref(),
            None,
            AttemptOutcome::UnknownSideEffect {},
            "uncertain return publication blocks automatic wake; verify before replay",
        );
        let _ = store.append_task_recovery_event(
            &format!(
                "task-recovery:uncertain-wake:{}:{}",
                task.task_id, task.state.last_wake_seq
            ),
            &TaskRecoveryEvent::VerificationRequired {
                task_id: task.task_id,
                record,
            },
        );
        return None;
    }
    let wake_seq =
        task.state
            .due_wake_seq(&task.task_state, task.mission_active_unpaused, now_ms)?;
    // Effect-before-commit: reset and dispatch FIRST, then record WakeConsumed
    // with the real dispatched job_id. `spawn_task_delivered_remote` inside
    // `dispatch` holds the per-mission lock so concurrent wakes cannot
    // double-dispatch, and a failed restart/dispatch never consumes `wake_seq`
    // or strands the task in `RecoveryPhase::Clear`.
    if task.task_state == "delivered"
        && let Err(error) = store.task_restart(task.task_id, Some("auto-recovery scheduled wake"))
    {
        return Some(format!(
            "recovery-wake: task {} reset failed (will retry): {error}",
            task.task_id
        ));
    }
    let remote = build_wake_remote(store, task.task_id, task.remote_job.as_deref());
    let new_job = match dispatch(store, root, &remote, &lookup, DispatchMode::Auto) {
        Ok(val) => {
            if let Some(job_id) = val
                .get("remote_job")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                job_id.to_string()
            } else {
                return Some(format!(
                    "recovery-wake: task {} dispatch returned no remote_job (leaving wake #{wake_seq} unconsumed)",
                    task.task_id
                ));
            }
        }
        Err(error) => {
            return Some(format!(
                "recovery-wake: task {} wake dispatch refused (leaving wake #{wake_seq} unconsumed): {error}",
                task.task_id
            ));
        }
    };
    let wake_key = format!("task-recovery:wake:{}:{wake_seq}", task.task_id);
    let wake_evt = TaskRecoveryEvent::WakeConsumed {
        task_id: task.task_id,
        wake_seq,
        new_job_id: new_job.clone(),
        at_ms: now_ms,
        preset_id: task.preset_id.clone(),
        quota_pool: None,
    };
    if let Err(error) = store.append_task_recovery_event(&wake_key, &wake_evt) {
        return Some(format!(
            "recovery-wake: task {} dispatched {new_job} but WakeConsumed log failed: {error}",
            task.task_id
        ));
    }
    Some(format!(
        "recovery-wake: task {} woke once (seq {wake_seq}) -> dispatched {new_job}",
        task.task_id
    ))
}

fn build_wake_remote(store: &PostgresStore, task_id: i64, old_job_id: Option<&str>) -> Remote {
    let old = old_job_id.and_then(|id| store.remote_job(id).ok().flatten());
    let engine = old
        .as_ref()
        .and_then(|o| o.spec.pointer("/inputs/engine").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_ENGINE)
        .to_string();
    let model = old
        .as_ref()
        .and_then(|o| o.spec.pointer("/inputs/model").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let timeout_s = old
        .as_ref()
        .and_then(|o| o.spec.get("timeout_s").and_then(Value::as_u64))
        .filter(|s| *s >= 1)
        .unwrap_or(DEFAULT_TIMEOUT.as_secs());
    Remote::for_redispatch(
        task_id,
        engine,
        model,
        old.and_then(|o| o.attended_on),
        timeout_s,
    )
}

/// Integrator entry point: reconcile dead-letter recoveries and wake due timers.
pub(crate) fn step_from_env(store: &PostgresStore, root: &Path) {
    let now_ms = crate::grading::now_ms();
    reconcile_dead_letter_recoveries(store, &crate::config::env_value, now_ms);
    let configured = matches!(
        AgentResults::configured(root, &crate::config::env_value),
        Ok(Some(_))
    );
    if configured {
        for line in wake_due_recoveries(store, root, &crate::config::env_value, now_ms) {
            println!("{line}");
        }
    }
}

fn load_task_state(store: &PostgresStore, task: i64) -> TaskRecoveryState {
    let events = store.task_recovery_events(Some(task)).unwrap_or_default();
    TaskRecoveryState::fold(&events)
}

fn attempt_record(
    state: &TaskRecoveryState,
    job_id: &str,
    at_ms: i64,
    preset_id: Option<&str>,
    quota_pool: Option<&str>,
    outcome: AttemptOutcome,
    reason: &str,
) -> RecoveryAttemptRecord {
    let attempt = u32::try_from(state.attempts.len()).unwrap_or(0) + 1;
    RecoveryAttemptRecord {
        attempt,
        job_id: job_id.to_string(),
        at_ms,
        engine: None,
        model: None,
        preset_id: preset_id.map(str::to_string),
        quota_pool: quota_pool.map(str::to_string),
        outcome,
        reason: reason.to_string(),
        fallback_to_preset: None,
        fallback_to_pool: None,
        next_retry_at_ms: None,
    }
}
