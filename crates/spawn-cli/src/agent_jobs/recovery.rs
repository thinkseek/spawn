//! Durable automatic recovery, quota-pool failover, scheduled wake, and unknown-side-effect guard.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Value, json};
use spawn_core::grading::GradedPreset;
use spawn_core::node_proto::result::{
    AUTH_FAILURE, AUTH_REVOKED, QUOTA_EXHAUSTED, RATE_LIMITED, ResultMeta,
};
use spawn_core::task_recovery::{
    AttemptOutcome, AuthFailureCause, CandidateAuth, CandidateRequirements,
    DEFAULT_MAX_AUTO_RETRIES, DEFAULT_POOL_ADMISSION_CAP, FailoverCandidate, FailoverSelection,
    FaultHints, MAX_POOL_ADMISSION_CAP, PoolAdmission, PoolEventOutcome, PoolTracker,
    QuotaPoolEvent, RecoveryAttemptRecord, RecoveryPhase, RecoveryStopReason, RemoteFaultKind,
    SideEffectState, TaskRecoveryEvent, TaskRecoveryState, bounded_retry_delay_ms,
    classify_remote_fault, cooldown_until_ms, select_failover_candidate,
};
use spawn_postgres::{
    FaultNext, NodeStatus, NodeV1, PostgresStore, RemoteAgentCompleted, RoutedTask,
};

use super::{
    Collected, Dest, DispatchMode, Failure, Remote, alert_dead_letter, dispatch, fault_quiet,
    fire_alert_once,
};
use crate::integrate::AgentResults;

pub(crate) const MAX_RECOVERY_RETRIES_ENV: &str = "SPAWN_REMOTE_RECOVERY_MAX_RETRIES";
pub(crate) const POOL_MAX_CONCURRENCY_ENV: &str = "SPAWN_POOL_MAX_CONCURRENCY";

pub(crate) fn max_auto_recovery_retries_from(lookup: &dyn Fn(&str) -> Option<String>) -> u32 {
    lookup(MAX_RECOVERY_RETRIES_ENV)
        .and_then(|raw| raw.trim().parse().ok())
        .unwrap_or(DEFAULT_MAX_AUTO_RETRIES)
}

pub(crate) fn pool_admission_cap_from(lookup: &dyn Fn(&str) -> Option<String>) -> u32 {
    lookup(POOL_MAX_CONCURRENCY_ENV)
        .and_then(|raw| raw.trim().parse::<u32>().ok())
        .filter(|cap| *cap > 0)
        .unwrap_or(DEFAULT_POOL_ADMISSION_CAP)
        .min(MAX_POOL_ADMISSION_CAP)
}

fn pool_tracker(store: &PostgresStore, lookup: &dyn Fn(&str) -> Option<String>) -> PoolTracker {
    let events = store.quota_pool_events().unwrap_or_default();
    PoolTracker::fold_with_cap(&events, pool_admission_cap_from(lookup))
}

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
    let usd: f64 = lookup("SPAWN_FAILOVER_MAX_PRICE_PER_MTOK_USD")?
        .trim()
        .parse()
        .ok()?;
    (usd.is_finite() && usd >= 0.0)
        .then(|| format!("{:.0}", usd * 1_000_000.0).parse().ok())
        .flatten()
}

struct FaultCtx<'a> {
    store: &'a PostgresStore,
    dest: &'a Dest<'a>,
    results: &'a AgentResults,
    job: &'a RemoteAgentCompleted,
    task: i64,
    now_ms: i64,
}

struct ScheduleReq<'a> {
    preset_id: Option<&'a str>,
    quota_pool: Option<&'a str>,
    outcome: AttemptOutcome,
    fault_kind: RemoteFaultKind,
    reason: &'a str,
    recheck_at_ms: Option<i64>,
    max_retries: u32,
}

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

struct PoolInputs {
    routed: Option<RoutedTask>,
    catalog: Vec<GradedPreset>,
    current_preset: Option<String>,
    pool_id: String,
}

fn load_pool_inputs(ctx: &FaultCtx<'_>, pool_hint: Option<&str>) -> Result<PoolInputs, Collected> {
    let routed = ctx
        .store
        .routed_task(ctx.task)
        .map_err(|e| Collected::Later(format!("task {}: {e}", ctx.task)))?;
    let catalog = ctx
        .store
        .grading_catalog()
        .map_err(|e| Collected::Later(format!("the grading catalog: {e}")))?;
    let current_preset = routed.as_ref().and_then(|r| r.preset_id.clone());
    let pool_id = current_preset
        .as_deref()
        .and_then(|id| catalog.iter().find(|p| p.preset_id == id))
        .map_or_else(
            || pool_hint.unwrap_or("pool:default").to_string(),
            |p| preset_quota_pool(p, pool_hint),
        );
    Ok(PoolInputs {
        routed,
        catalog,
        current_preset,
        pool_id,
    })
}

fn append_verification_required(
    store: &PostgresStore,
    task: i64,
    state: &TaskRecoveryState,
    key: &str,
    (job_id, now_ms, preset_id, why): (&str, i64, Option<&str>, &str),
) {
    let record = attempt_record(
        state,
        job_id,
        now_ms,
        preset_id,
        None,
        AttemptOutcome::UnknownSideEffect {},
        why,
    );
    let _ = store.append_task_recovery_event(
        key,
        &TaskRecoveryEvent::VerificationRequired {
            task_id: task,
            record,
        },
    );
}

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
        quota_pool: meta
            .env
            .as_ref()
            .and_then(|e| e.get("quota_pool"))
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| usage_fault.as_ref().and_then(|u| u.account.as_deref())),
        side_effect_state: if uncertain_lock {
            SideEffectState::Unknown {}
        } else {
            SideEffectState::Clean {}
        },
    };
    let classified = match (
        failure.evidence.as_str(),
        classify_remote_fault(meta, &hints, now_ms),
    ) {
        (QUOTA_EXHAUSTED, None | Some(RemoteFaultKind::ExitNoCommits { .. })) => {
            RemoteFaultKind::QuotaExhausted { reset_at_ms: None }
        }
        (RATE_LIMITED, None | Some(RemoteFaultKind::ExitNoCommits { .. })) => {
            RemoteFaultKind::RateLimited {
                retry_after_ms: None,
            }
        }
        (_, Some(kind)) => kind,
        (_, None) => return None,
    };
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
            let next = match dead_letter_unstruck(&ctx, "unknown_side_effect") {
                Ok(n) => n,
                Err(e) => return Some(Collected::Later(e)),
            };
            let state = load_task_state(store, task);
            let key = format!(
                "task-recovery:fault:{task}:{}:{}",
                job.job_id, job.lease_epoch
            );
            append_verification_required(
                store,
                task,
                &state,
                &key,
                (&job.job_id, now_ms, None, why),
            );
            alert_dead_letter(store, &job.job_id, Some(task), why);
            Some(Collected::Faulted {
                failure: Failure {
                    reason: why.clone(),
                    ..failure
                },
                next,
            })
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

fn handle_exit_no_commits(
    ctx: &FaultCtx<'_>,
    failure: Failure,
    exit_code: Option<i32>,
    max_retries: u32,
) -> Collected {
    let outcome = fault_quiet(ctx.store, ctx.results, ctx.job, failure);
    if let Collected::Faulted {
        next: Some(FaultNext::DeadLetter),
        ref failure,
    } = outcome
    {
        let state = load_task_state(ctx.store, ctx.task);
        if matches!(
            state.phase,
            RecoveryPhase::StoppedByControl { .. } | RecoveryPhase::NeedsVerification { .. }
        ) {
            if matches!(state.phase, RecoveryPhase::NeedsVerification { .. }) {
                alert_dead_letter(ctx.store, &ctx.job.job_id, Some(ctx.task), &failure.reason);
            }
        } else {
            let req = ScheduleReq {
                preset_id: None,
                quota_pool: None,
                outcome: AttemptOutcome::ExitNoCommits {},
                fault_kind: RemoteFaultKind::ExitNoCommits { exit_code },
                reason: &failure.reason,
                recheck_at_ms: None,
                max_retries,
            };
            if schedule_or_escalate(
                ctx.store,
                ctx.task,
                &ctx.job.job_id,
                ctx.job.lease_epoch,
                &state,
                &req,
                ctx.now_ms,
            ) {
                alert_dead_letter(ctx.store, &ctx.job.job_id, Some(ctx.task), &failure.reason);
            }
        }
    }
    outcome
}

fn dead_letter_unstruck(ctx: &FaultCtx<'_>, evidence: &str) -> Result<Option<FaultNext>, String> {
    ctx.store
        .remote_job_fault(
            &ctx.job.job_id,
            ctx.job.lease_epoch,
            evidence,
            false,
            FaultNext::DeadLetter,
        )
        .map(|outcome| {
            ctx.results.remove(&ctx.job.job_id, ctx.job.lease_epoch);
            outcome.next()
        })
        .map_err(|e| format!("judge {}'s fault: {e}", ctx.job.job_id))
}

fn handle_auth_failure(
    ctx: &FaultCtx<'_>,
    failure: Failure,
    auth_cause: AuthFailureCause,
    pool_hint: Option<&str>,
) -> Collected {
    let inp = match load_pool_inputs(ctx, pool_hint) {
        Ok(i) => i,
        Err(c) => return c,
    };
    let mut tracker = pool_tracker(ctx.store, ctx.dest.lookup);
    let pool_evt = QuotaPoolEvent::AuthFailed {
        pool_id: inp.pool_id.clone(),
        cause: auth_cause,
        at_ms: ctx.now_ms,
        reason: failure.reason.clone(),
    };
    let pool_key = format!(
        "quota-pool:auth:{}:{}:{}",
        inp.pool_id, ctx.job.job_id, ctx.job.lease_epoch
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
        let key = format!("reauth_required:{p}");
        let cause_str = match cause {
            AuthFailureCause::Revoked {} => "revoked",
            AuthFailureCause::Http401 {} => "consecutive_401",
        };
        let record = json!({
            "type": "alert.fired", "key": key, "kind": "model_auth",
            "subject": format!("task #{}", ctx.task),
            "evidence": { "pool_id": p, "task": ctx.task, "cause": cause_str, "reason": failure.reason },
            "text": format!("task #{}: quota pool {p} requires re-authentication ({cause_str}: {})", ctx.task, failure.reason),
            "notice": false,
        });
        let _ = fire_alert_once(
            ctx.store,
            &record,
            &key,
            &format!(
                "spawn: task #{}: re-auth triggered once for pool {p}",
                ctx.task
            ),
        );
    }
    let evidence = match auth_cause {
        AuthFailureCause::Revoked {} => AUTH_REVOKED,
        AuthFailureCause::Http401 {} => AUTH_FAILURE,
    };
    let next = match dead_letter_unstruck(ctx, evidence) {
        Ok(n) => n,
        Err(e) => return Collected::Later(e),
    };
    let state = load_task_state(ctx.store, ctx.task);
    if let Some(c) = maybe_peer_failover(
        ctx,
        &inp,
        &tracker,
        &state,
        AttemptOutcome::AuthFailure {},
        None,
        &failure,
    ) {
        return c;
    }
    let record = attempt_record(
        &state,
        &ctx.job.job_id,
        ctx.now_ms,
        inp.current_preset.as_deref(),
        Some(&inp.pool_id),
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
            pool_id: inp.pool_id,
            cause: auth_cause,
        },
    );
    Collected::Faulted { failure, next }
}

/// Returns `true` when `candidate` belongs to the same quota pool and, for
/// local-quota engines (`agy`/`codex`), the same model family as `failed`.
/// Prevents a `claude_gpt` exhaustion from cooling a `gemini` preset that
/// shares `pool:agy:default`.
pub(crate) fn preset_matches_cool_scope(
    failed: Option<&GradedPreset>,
    candidate: &GradedPreset,
    failed_pool: &str,
    candidate_pool: &str,
) -> bool {
    if candidate_pool != failed_pool {
        return false;
    }
    let Some(failed) = failed else {
        return true;
    };
    match (
        crate::grading::resource_routing::local_quota_family(
            &failed.engine_label,
            &failed.model_label,
        ),
        crate::grading::resource_routing::local_quota_family(
            &candidate.engine_label,
            &candidate.model_label,
        ),
    ) {
        (Some(f1), Some(f2)) => f1 == f2,
        _ => true,
    }
}

/// Returns `true` when active, non-drained, non-degraded nodes still advertise
/// at least one healthy sibling local-quota account for `failed`'s
/// `(engine, family)` — so a single depleted account must not freeze the whole
/// multi-account preset pool for hours.
pub(crate) fn has_healthy_local_quota_peer(
    nodes: &[NodeV1],
    failed: &GradedPreset,
    failed_profile: Option<&str>,
) -> bool {
    let Some(family) = crate::grading::resource_routing::local_quota_family(
        &failed.engine_label,
        &failed.model_label,
    ) else {
        return false;
    };
    let failed_profile = failed_profile.map(str::trim).filter(|s| !s.is_empty());
    let mut matched_failed = false;
    let mut other_healthy = 0usize;
    let mut total_healthy = 0usize;
    let mut total_depleted = 0usize;
    for node in nodes {
        if node.status != NodeStatus::Active || node.drained || node.degraded {
            continue;
        }
        for q in &node.local_quotas {
            if q.engine != failed.engine_label || q.family != family {
                continue;
            }
            let is_healthy = !q.disabled && q.remaining_pct.is_some_and(|pct| pct > 0);
            let is_depleted = q.disabled || q.remaining_pct == Some(0);
            let is_failed = failed_profile
                .is_some_and(|fp| q.profile == fp || q.account_label.as_deref() == Some(fp));
            if is_failed {
                matched_failed = true;
            } else if is_healthy {
                other_healthy += 1;
            }
            if is_healthy {
                total_healthy += 1;
            } else if is_depleted {
                total_depleted += 1;
            }
        }
    }
    if matched_failed {
        other_healthy >= 1
    } else {
        total_healthy >= 2 || (total_depleted >= 1 && total_healthy >= 1)
    }
}

fn apply_quota_pool_cooldown(
    ctx: &FaultCtx<'_>,
    inp: &PoolInputs,
    failed_preset: Option<&GradedPreset>,
    pool_hint: Option<&str>,
    cool_until: i64,
    evidence: &str,
) {
    let pool_key = format!(
        "quota-pool:cool:{}:{}:{}",
        inp.pool_id, ctx.job.job_id, ctx.job.lease_epoch
    );
    let _ = ctx.store.append_quota_pool_event(
        &pool_key,
        &QuotaPoolEvent::Cooled {
            pool_id: inp.pool_id.clone(),
            cooling_until_ms: cool_until,
            reason: evidence.to_string(),
        },
    );
    for preset in &inp.catalog {
        let p_pool = preset_quota_pool(
            preset,
            (inp.current_preset.as_deref() == Some(preset.preset_id.as_str()))
                .then_some(pool_hint)
                .flatten(),
        );
        if preset_matches_cool_scope(failed_preset, preset, &inp.pool_id, &p_pool) {
            let _ = ctx
                .store
                .grading_cool(&preset.preset_id, Some(cool_until), evidence);
        }
    }
}

fn handle_quota_or_rate_limit(
    ctx: &FaultCtx<'_>,
    failure: Failure,
    fault_kind: RemoteFaultKind,
    pool_hint: Option<&str>,
    max_retries: u32,
) -> Collected {
    let inp = match load_pool_inputs(ctx, pool_hint) {
        Ok(i) => i,
        Err(c) => return c,
    };
    let cool_until = cooldown_until_ms(&fault_kind, ctx.now_ms)
        .unwrap_or_else(|| ctx.now_ms.saturating_add(30_000));
    let (evidence, outcome_kind) = match &fault_kind {
        RemoteFaultKind::RateLimited { .. } => (RATE_LIMITED, AttemptOutcome::RateLimited {}),
        _ => (QUOTA_EXHAUSTED, AttemptOutcome::QuotaExhausted {}),
    };
    let failed_preset = inp
        .current_preset
        .as_deref()
        .and_then(|id| inp.catalog.iter().find(|p| p.preset_id == id));
    let healthy_local_peer = failed_preset.is_some_and(|preset| {
        ctx.store
            .nodes_v1()
            .is_ok_and(|nodes| has_healthy_local_quota_peer(&nodes, preset, pool_hint))
    });
    if !healthy_local_peer {
        apply_quota_pool_cooldown(ctx, &inp, failed_preset, pool_hint, cool_until, evidence);
    }
    let next = match dead_letter_unstruck(ctx, evidence) {
        Ok(n) => n,
        Err(e) => return Collected::Later(e),
    };
    let tracker = pool_tracker(ctx.store, ctx.dest.lookup);
    let state = load_task_state(ctx.store, ctx.task);
    if matches!(state.phase, RecoveryPhase::StoppedByControl { .. }) {
        return Collected::Faulted { failure, next };
    }
    if !healthy_local_peer
        && let Some(c) = maybe_peer_failover(
            ctx,
            &inp,
            &tracker,
            &state,
            outcome_kind,
            Some(cool_until),
            &failure,
        )
    {
        return c;
    }
    let recheck_at_ms = if healthy_local_peer {
        Some(ctx.now_ms.saturating_add(15_000))
    } else {
        Some(cool_until)
    };
    let req = ScheduleReq {
        preset_id: inp.current_preset.as_deref(),
        quota_pool: Some(&inp.pool_id),
        outcome: outcome_kind,
        fault_kind,
        reason: &failure.reason,
        recheck_at_ms,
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
    } else if healthy_local_peer {
        format!(
            "{}; healthy sibling local-quota accounts remain — scheduled automatic retry at {}",
            failure.reason,
            recheck_at_ms.unwrap_or(ctx.now_ms)
        )
    } else {
        format!(
            "{}; all candidates exhausted — scheduled automatic recheck at {cool_until}",
            failure.reason
        )
    };
    if escalated
        || (!healthy_local_peer && matches!(outcome_kind, AttemptOutcome::QuotaExhausted {}))
    {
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

fn maybe_peer_failover(
    ctx: &FaultCtx<'_>,
    inp: &PoolInputs,
    tracker: &PoolTracker,
    state: &TaskRecoveryState,
    outcome_kind: AttemptOutcome,
    cool_until: Option<i64>,
    failure: &Failure,
) -> Option<Collected> {
    let (routed_row, cur_id) = (inp.routed.as_ref()?, inp.current_preset.as_deref()?);
    if routed_row.state != "delivered"
        || matches!(state.phase, RecoveryPhase::StoppedByControl { .. })
    {
        return None;
    }
    let fctx = FailoverCtx {
        routed: routed_row,
        current_preset: cur_id,
        current_pool: &inp.pool_id,
        catalog: &inp.catalog,
        tracker,
        state,
        outcome_kind,
        cool_until,
    };
    let rejections = u32::try_from(fctx.routed.quality_rejections).unwrap_or(0);
    let mut exclude_pools = fctx.state.tried_pools.clone();
    if !exclude_pools.iter().any(|p| p == fctx.current_pool) {
        exclude_pools.push(fctx.current_pool.to_string());
    }
    let req = CandidateRequirements {
        required_grade: fctx
            .routed
            .difficulty
            .for_rework(rejections)
            .required_grade(),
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
    let live_nodes = ctx.store.nodes_v1().unwrap_or_default();
    let eligible_catalog = crate::grading::resource_routing::filter_catalog_by_live_nodes(
        fctx.catalog.to_vec(),
        &live_nodes,
        ctx.now_ms,
    );
    let candidates: Vec<FailoverCandidate> = eligible_catalog
        .iter()
        .filter_map(|preset| {
            let grade = preset.routing_grade()?;
            let override_pool =
                (fctx.current_preset == preset.preset_id).then_some(fctx.current_pool);
            let quota_pool = preset_quota_pool(preset, override_pool);
            let authorization = if fctx
                .tracker
                .get(&quota_pool)
                .is_some_and(spawn_core::task_recovery::QuotaPoolState::needs_reauth)
            {
                CandidateAuth::Revoked {}
            } else {
                CandidateAuth::Authorized {}
            };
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
                price_per_mtok_micros: prices.get(&preset.model_label).copied(),
                cost_rank: preset.cost_rank,
                cooling_until_ms: preset.cooling_until_ms,
            })
        })
        .collect();
    let FailoverSelection::Selected { candidate, .. } =
        select_failover_candidate(&candidates, &req, fctx.tracker, ctx.now_ms)
    else {
        return None;
    };
    commit_peer_failover(ctx, &fctx, &candidate, failure)
}

fn advertised_execution_profile(
    store: &PostgresStore,
    catalog: &[GradedPreset],
    candidate: &FailoverCandidate,
) -> Option<String> {
    let prof = catalog
        .iter()
        .find(|p| p.preset_id == candidate.preset_id)
        .and_then(|p| p.execution_profile.as_ref())?
        .as_str();
    let want_label = format!("{}-profile:{prof}", candidate.engine);
    let advertised = store.nodes_v1().ok().is_some_and(|nodes| {
        nodes.iter().any(|n| {
            n.status == spawn_postgres::NodeStatus::Active
                && !n.drained
                && n.spec
                    .as_ref()
                    .and_then(|s| s.get("labels"))
                    .and_then(Value::as_array)
                    .is_some_and(|ls| ls.iter().any(|l| l.as_str() == Some(&want_label)))
        })
    });
    advertised.then(|| prof.to_string())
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
    let mut remote = Remote::from_old_job(
        ctx.task,
        old.as_ref(),
        Some((candidate.engine.clone(), Some(candidate.model.clone()))),
    );
    remote.execution_profile = advertised_execution_profile(ctx.store, fctx.catalog, candidate);
    let fallback_job_id = match dispatch(
        ctx.store,
        ctx.dest.root,
        &remote,
        &ctx.dest.lookup,
        DispatchMode::Auto,
    ) {
        Ok(val) => {
            if let Some(job_id) = remote_job_id(&val) {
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

pub(crate) fn record_attempt_succeeded(
    store: &PostgresStore,
    task: i64,
    job: &RemoteAgentCompleted,
    now_ms: i64,
) {
    let state = load_task_state(store, task);
    let preset_id = store
        .routed_task(task)
        .ok()
        .flatten()
        .and_then(|r| r.preset_id);
    let catalog = store.grading_catalog().ok().unwrap_or_default();
    let derived_pool = preset_id
        .as_deref()
        .and_then(|id| catalog.iter().find(|p| p.preset_id == id))
        .map(|p| preset_quota_pool(p, None));
    let pool_id = derived_pool.or_else(|| {
        state
            .attempts
            .last()
            .and_then(|attempt| attempt.quota_pool.clone())
    });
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
        let _ = store.append_task_recovery_event(
            &format!("task-recovery:ok:{task}:{}:{}", job.job_id, job.lease_epoch),
            &TaskRecoveryEvent::AttemptSucceeded {
                task_id: task,
                record,
            },
        );
    }
}

pub(crate) fn suppresses_dead_letter_alert(store: &PostgresStore, task: i64) -> bool {
    matches!(
        load_task_state(store, task).phase,
        RecoveryPhase::ScheduledRetry { .. } | RecoveryPhase::StoppedByControl { .. }
    )
}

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
            append_verification_required(
                store,
                task,
                &state,
                &format!("task-recovery:dead:{task}:{job_id}"),
                (&job_id, now_ms, None, why),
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
        if schedule_or_escalate(store, task, &job_id, 0, &state, &req, now_ms) {
            alert_dead_letter(
                store,
                &job_id,
                Some(task),
                "worker node disconnected and automatic retry cap reached",
            );
        }
    }
}

pub(crate) fn wake_due_recoveries(
    store: &PostgresStore,
    root: &Path,
    lookup: &dyn Fn(&str) -> Option<String>,
    now_ms: i64,
) -> Vec<String> {
    let scheduled = match store.scheduled_recovery_tasks() {
        Ok(rows) => rows,
        Err(e) => return vec![format!("recovery-wake: read scheduled tasks: {e}")],
    };
    let catalog = store.grading_catalog().unwrap_or_default();
    let mut tracker = pool_tracker(store, lookup);
    let mut active_by_pool = active_jobs_by_pool(store, &catalog);
    scheduled
        .iter()
        .filter_map(|t| {
            wake_one_recovery(
                store,
                root,
                lookup,
                t,
                now_ms,
                &mut tracker,
                &mut active_by_pool,
            )
        })
        .collect()
}

fn recovery_pool_id(task: &spawn_postgres::ScheduledRecoveryTask) -> Option<String> {
    task.state
        .attempts
        .last()
        .and_then(|attempt| attempt.quota_pool.clone())
}

fn active_jobs_by_pool(store: &PostgresStore, catalog: &[GradedPreset]) -> BTreeMap<String, u32> {
    let mut by_pool = BTreeMap::new();
    let Ok(active) = store.active_agent_jobs_by_preset() else {
        return by_pool;
    };
    for (preset_id, count) in active {
        let Some(preset) = catalog.iter().find(|p| p.preset_id == preset_id) else {
            continue;
        };
        let pool = preset_quota_pool(preset, None);
        let slot = by_pool.entry(pool).or_insert(0);
        *slot = slot.saturating_add(count);
    }
    by_pool
}

fn pool_wait_line(
    task_id: i64,
    wake_seq: u64,
    pool: &str,
    now_ms: i64,
    tracker: &PoolTracker,
    active_by_pool: &BTreeMap<String, u32>,
) -> Option<String> {
    let active = active_by_pool.get(pool).copied().unwrap_or(0);
    let PoolAdmission::Wait { until_ms, reason } = tracker.admission(pool, now_ms, active) else {
        return None;
    };
    let recheck = until_ms.map_or_else(
        || "until a running job frees a slot".to_string(),
        |until| format!("at {until} ms"),
    );
    Some(format!(
        "recovery-wake: task {task_id} deferred: pool {pool} {} ({recheck}); wake #{wake_seq} left pending",
        reason.as_str()
    ))
}

fn record_pool_admission(
    store: &PostgresStore,
    pool: &str,
    job_id: &str,
    now_ms: i64,
    tracker: &mut PoolTracker,
    active_by_pool: &mut BTreeMap<String, u32>,
) {
    let admitted = QuotaPoolEvent::Admitted {
        pool_id: pool.to_string(),
        job_id: job_id.to_string(),
        at_ms: now_ms,
    };
    let key = format!("quota-pool:admit:{pool}:{job_id}");
    let _ = store.append_quota_pool_event(&key, &admitted);
    tracker.apply(&admitted);
    let active = active_by_pool.entry(pool.to_string()).or_insert(0);
    *active = active.saturating_add(1);
}

fn uncertain_wake_blocked(
    store: &PostgresStore,
    task: &spawn_postgres::ScheduledRecoveryTask,
    now_ms: i64,
) -> bool {
    if !store
        .task_has_uncertain_return_lock(task.task_id)
        .unwrap_or(false)
    {
        return false;
    }
    append_verification_required(
        store,
        task.task_id,
        &task.state,
        &format!(
            "task-recovery:uncertain-wake:{}:{}",
            task.task_id, task.state.last_wake_seq
        ),
        (
            task.remote_job.as_deref().unwrap_or("unknown"),
            now_ms,
            task.preset_id.as_deref(),
            "uncertain return publication blocks automatic wake; verify before replay",
        ),
    );
    true
}

fn wake_one_recovery(
    store: &PostgresStore,
    root: &Path,
    lookup: &dyn Fn(&str) -> Option<String>,
    task: &spawn_postgres::ScheduledRecoveryTask,
    now_ms: i64,
    tracker: &mut PoolTracker,
    active_by_pool: &mut BTreeMap<String, u32>,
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
    if uncertain_wake_blocked(store, task, now_ms) {
        return None;
    }
    let wake_seq =
        task.state
            .due_wake_seq(&task.task_state, task.mission_active_unpaused, now_ms)?;
    let pool_id = recovery_pool_id(task);
    if let Some(pool) = pool_id.as_deref()
        && let Some(line) = pool_wait_line(
            task.task_id,
            wake_seq,
            pool,
            now_ms,
            tracker,
            active_by_pool,
        )
    {
        return Some(line);
    }
    if task.task_state == "delivered"
        && let Err(error) = store.task_restart(task.task_id, Some("auto-recovery scheduled wake"))
    {
        return Some(format!(
            "recovery-wake: task {} reset failed (will retry): {error}",
            task.task_id
        ));
    }
    let old = task
        .remote_job
        .as_deref()
        .and_then(|id| store.remote_job(id).ok().flatten());
    let remote = Remote::from_old_job(task.task_id, old.as_ref(), None);
    let new_job = match dispatch(store, root, &remote, &lookup, DispatchMode::Auto) {
        Ok(val) => match remote_job_id(&val) {
            Some(job_id) => job_id.to_string(),
            None => {
                return Some(format!(
                    "recovery-wake: task {} dispatch returned no remote_job (leaving wake #{wake_seq} unconsumed)",
                    task.task_id
                ));
            }
        },
        Err(error) => {
            return Some(format!(
                "recovery-wake: task {} wake dispatch refused (leaving wake #{wake_seq} unconsumed): {error}",
                task.task_id
            ));
        }
    };
    if let Some(pool) = pool_id.as_deref() {
        record_pool_admission(store, pool, &new_job, now_ms, tracker, active_by_pool);
    }
    let wake_key = format!("task-recovery:wake:{}:{wake_seq}", task.task_id);
    if let Err(error) = store.append_task_recovery_event(
        &wake_key,
        &TaskRecoveryEvent::WakeConsumed {
            task_id: task.task_id,
            wake_seq,
            new_job_id: new_job.clone(),
            at_ms: now_ms,
            preset_id: task.preset_id.clone(),
            quota_pool: pool_id,
        },
    ) {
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

fn remote_job_id(val: &Value) -> Option<&str> {
    val.get("remote_job")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
}

pub(crate) fn step_from_env(store: &PostgresStore, root: &Path) {
    let now_ms = crate::grading::now_ms();
    reconcile_dead_letter_recoveries(store, &crate::config::env_value, now_ms);
    if matches!(
        AgentResults::configured(root, &crate::config::env_value),
        Ok(Some(_))
    ) {
        for line in wake_due_recoveries(store, root, &crate::config::env_value, now_ms) {
            println!("{line}");
        }
    }
}

fn load_task_state(store: &PostgresStore, task: i64) -> TaskRecoveryState {
    TaskRecoveryState::fold(&store.task_recovery_events(Some(task)).unwrap_or_default())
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
    RecoveryAttemptRecord {
        attempt: u32::try_from(state.attempts.len()).unwrap_or(0) + 1,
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
