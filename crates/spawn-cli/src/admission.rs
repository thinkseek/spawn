//! Unified dispatch admission gate, outbound execution guard, and `spawn policy` CLI (#734).

use std::collections::BTreeSet;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use spawn_core::admission::{
    AccountStatus, AdmissionDecision, AdmissionInput, AdmissionReasonCode, BillingKind,
    BillingPermission, BudgetVerification, CandidateAvailability, DispatchEntry, EffectivePolicy,
    ExternalRelayPolicy, GrantRelaxation, GrantScope, PolicyLayer, PricingStatus, RelaxationGrant,
    evaluate_admission, resolve_base_policy, sanitize_text, usd_to_micro_usd,
};
use spawn_core::command::CommandAction;
use spawn_core::time::{Clock, SystemClock};
use spawn_postgres::{
    BudgetAccountSummary, BudgetAccountUpsert, BudgetReserveOutcome, BudgetReserveRequest,
    DispatchAuditRecord, DispatchFenceClaimRequest, GrantIssueParams, OutboundMarkOutcome,
    PostgresStore,
};

use crate::{Flags, open_store};

pub(crate) const DEFAULT_RESERVATION_TTL_MS: i64 = 4 * 60 * 60 * 1000;
const DAY_MS: i64 = 86_400_000;
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) const USAGE: &str = "usage:
  spawn policy show [--mission N]
  spawn policy set --scope global|project [--mission N] --json <policy-json>
  spawn policy grant --reason <text> --expires-in <secs> [--grant-id <id>] [--issued-by <principal>]
                     [--mission N] [--task N] [--account <id>] [--model <model>]
                     [--entries <initial,redispatch,fallback,automation>]
                     [--allow-paid] [--max-usd <usd>] [--relax-json <json>] [--max-uses <N>]
  spawn policy revoke --grant <id> [--reason <text>]
  spawn policy account set --id <account> --provider <name> --billing subscription|paid|free
                           [--status active|revoked|expired|unavailable] [--status-reason <text>]
                           [--budget-usd <usd>] [--verified] [--pool <id>]
  spawn policy account show --id <account>
  spawn policy dispatch [--entry initial|redispatch|fallback|automation] [--mission N] [--task N]
                        [--engine <name>] [--model <model>] [--account <id>] [--grant <id>]
                        [--max-usd <usd>] [--billing subscription|paid|free] [--data-zone <z>]
                        [--source <src>] [--permissions <a,b>] [--external-relay]
                        [--unavailable] [--unavailable-reason <text>] [--run-policy <json>]
                        [--idempotency-key <key>] [--ttl-ms <ms>] [--outbound-url <http://...>]
                        [--timeout-ms <ms>]
  spawn policy reconcile
  spawn policy audit [--mission N] [--task N] [--limit N]";

#[derive(Debug, Clone)]
pub(crate) struct DispatchRequest {
    pub(crate) entry: DispatchEntry,
    pub(crate) mission_id: Option<i64>,
    pub(crate) task_id: Option<i64>,
    pub(crate) session_id: Option<String>,
    pub(crate) execution_id: Option<String>,
    pub(crate) principal: String,
    pub(crate) engine: String,
    pub(crate) model: Option<String>,
    pub(crate) account_id: Option<String>,
    pub(crate) source: Option<String>,
    pub(crate) data_zone: Option<String>,
    pub(crate) required_permissions: BTreeSet<String>,
    pub(crate) external_relay_used: ExternalRelayPolicy,
    pub(crate) billing_kind_override: Option<BillingKind>,
    pub(crate) candidate_availability: CandidateAvailability,
    pub(crate) requested_max_spend_micro_usd: Option<i64>,
    pub(crate) run_preference: PolicyLayer,
    pub(crate) grant_id: Option<String>,
    pub(crate) idempotency_key: String,
    pub(crate) reservation_ttl_ms: i64,
}

impl DispatchRequest {
    fn base(
        entry: DispatchEntry,
        principal: &str,
        engine: String,
        idempotency_key: String,
    ) -> Self {
        Self {
            entry,
            mission_id: None,
            task_id: None,
            session_id: None,
            execution_id: None,
            principal: principal.to_string(),
            engine,
            model: None,
            account_id: None,
            source: None,
            data_zone: None,
            required_permissions: BTreeSet::new(),
            external_relay_used: ExternalRelayPolicy::Forbidden {},
            billing_kind_override: None,
            candidate_availability: CandidateAvailability::Available {},
            requested_max_spend_micro_usd: None,
            run_preference: PolicyLayer::default(),
            grant_id: None,
            idempotency_key,
            reservation_ttl_ms: DEFAULT_RESERVATION_TTL_MS,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct AdmittedDispatch {
    pub(crate) audit_id: i64,
    pub(crate) reservation_id: Option<String>,
    pub(crate) grant_id: Option<String>,
    pub(crate) effective_max_spend_micro_usd: Option<i64>,
    pub(crate) effective_policy: EffectivePolicy,
    pub(crate) billing_kind: BillingKind,
    /// Per-attempt ownership token for the subscription/free outbound fence.
    /// `None` for metered paid admissions, which own a reservation instead.
    pub(crate) fence_claim_token: Option<String>,
    req: DispatchRequest,
}

#[derive(Debug, Clone)]
pub(crate) enum AdmissionGateOutcome {
    Admitted(Box<AdmittedDispatch>),
    Wait {
        audit_id: i64,
        code: AdmissionReasonCode,
        reason: String,
    },
    Deny {
        audit_id: i64,
        code: AdmissionReasonCode,
        reason: String,
    },
}

#[derive(Debug, Clone)]
pub(crate) enum OutboundOutcome<T> {
    Completed {
        output: T,
        receipt_id: Option<String>,
        actual_micro_usd: Option<i64>,
    },
    TimedOut {
        reason: String,
    },
}

impl<T> OutboundOutcome<T> {
    pub(crate) fn fence_completed(output: T, queued: bool, key: &str) -> Self {
        let (receipt_id, actual_micro_usd) = if queued {
            (None, None)
        } else {
            (Some(format!("fence_not_queued:{key}")), Some(0))
        };
        Self::Completed {
            output,
            receipt_id,
            actual_micro_usd,
        }
    }
}

pub(crate) struct RemoteDispatchContext<'a> {
    pub(crate) mission_id: i64,
    pub(crate) task_id: i64,
    pub(crate) session_id: &'a str,
    pub(crate) source: &'a str,
    pub(crate) engine: &'a str,
    pub(crate) model: Option<&'a str>,
    pub(crate) entry: DispatchEntry,
    pub(crate) job_id: &'a str,
}

struct ResolvedContext {
    now_ms: i64,
    day_start_ms: i64,
    global_policy: PolicyLayer,
    project_policy: PolicyLayer,
    base_effective: EffectivePolicy,
    model: Option<String>,
    account_id: Option<String>,
    billing_kind: BillingKind,
    account_status: AccountStatus,
    budget: BudgetVerification,
    pricing: PricingStatus,
    mission_daily_spent_micro_usd: i64,
    grant: Option<RelaxationGrant>,
    missing_grant_reason: Option<String>,
}

fn fresh_id(prefix: &str) -> String {
    let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let now = Clock::now(&SystemClock).0;
    format!("{prefix}_{now:x}_{:x}_{seq:x}", std::process::id())
}

fn parse_account_status(s: &BudgetAccountSummary) -> AccountStatus {
    let reason = s
        .status_reason
        .clone()
        .unwrap_or_else(|| format!("account status is {}", s.status));
    match s.status.as_str() {
        "active" => AccountStatus::Active {},
        "revoked" => AccountStatus::Revoked { reason },
        "expired" => AccountStatus::Expired { reason },
        _ => AccountStatus::Unavailable { reason },
    }
}

fn parse_account_billing(s: &BudgetAccountSummary) -> BillingKind {
    match s.billing_kind.as_str() {
        "paid" => BillingKind::Paid {},
        "free" => BillingKind::Free {},
        _ => BillingKind::Subscription {
            pool_id: s.pool_id.clone(),
        },
    }
}

fn account_budget_verification(summary: Option<&BudgetAccountSummary>) -> BudgetVerification {
    let Some(acct) = summary else {
        return BudgetVerification::Unverifiable {
            reason: "account budget record not found".to_string(),
        };
    };
    if !acct.budget_verified {
        return BudgetVerification::Unverifiable {
            reason: format!("account '{}' budget is unverified", acct.account_id),
        };
    }
    let Some(budget_micro_usd) = acct.budget_micro_usd else {
        return BudgetVerification::Unverifiable {
            reason: format!(
                "account '{}' has no configured budget limit",
                acct.account_id
            ),
        };
    };
    BudgetVerification::Verified {
        budget_micro_usd,
        spent_micro_usd: acct.spent_micro_usd,
        committed_micro_usd: acct.committed_micro_usd,
        in_flight_reserved_micro_usd: acct.in_flight_reserved_micro_usd,
    }
}

fn resolve_pricing(
    store: &PostgresStore,
    billing: &BillingKind,
    model: Option<&str>,
) -> Result<PricingStatus, String> {
    if !matches!(billing, BillingKind::Paid {}) {
        return Ok(PricingStatus::SubscriptionOrFree {});
    }
    let Some(name) = model.filter(|m| !m.trim().is_empty()) else {
        return Ok(PricingStatus::Unknown {
            model: "<unspecified>".to_string(),
        });
    };
    let known = store
        .model_price_known(&json!({}), name)
        .map_err(|e| format!("check pricing for {name}: {e}"))?;
    let model = name.to_string();
    Ok(if known {
        PricingStatus::Known { model }
    } else {
        PricingStatus::Unknown { model }
    })
}

fn resolve_context(
    store: &PostgresStore,
    req: &DispatchRequest,
    revalidating: bool,
) -> Result<ResolvedContext, String> {
    let now_ms = store.db_now_ms().map_err(|e| format!("read clock: {e}"))?;
    let day_start_ms = now_ms - now_ms.rem_euclid(DAY_MS);
    let (global_policy, project_policy, _) = store
        .dispatch_policies_for_mission(req.mission_id)
        .map_err(|e| format!("read dispatch policies: {e}"))?;
    let base_effective = resolve_base_policy(&global_policy, &project_policy, &req.run_preference);
    let (account_id, model) = if revalidating {
        (req.account_id.clone(), req.model.clone())
    } else {
        (
            req.account_id
                .clone()
                .or_else(|| base_effective.locked_account.clone())
                .or_else(|| base_effective.preferred_account.clone()),
            req.model
                .clone()
                .or_else(|| base_effective.locked_model.clone())
                .or_else(|| base_effective.preferred_model.clone()),
        )
    };
    let summary = account_id
        .as_deref()
        .map(|a| {
            store
                .budget_account_summary(a)
                .map_err(|e| format!("read budget account {a}: {e}"))
        })
        .transpose()?
        .flatten();
    let billing_kind = req.billing_kind_override.clone().unwrap_or_else(|| {
        summary.as_ref().map_or(
            BillingKind::Subscription { pool_id: None },
            parse_account_billing,
        )
    });
    let account_status = summary
        .as_ref()
        .map_or(AccountStatus::Active {}, parse_account_status);
    let budget = account_budget_verification(summary.as_ref());
    let pricing = resolve_pricing(store, &billing_kind, model.as_deref())?;
    let mission_daily_spent_micro_usd = match req.mission_id {
        Some(mid) => store
            .mission_daily_spent_micro_usd(mid, day_start_ms)
            .map_err(|e| format!("read mission {mid} daily spend: {e}"))?,
        None => 0,
    };
    let (grant, missing_grant_reason) = if let Some(id) = req.grant_id.as_deref() {
        let found = store
            .dispatch_grant_get(id)
            .map_err(|e| format!("read grant {id}: {e}"))?;
        let missing = (!revalidating && found.is_none())
            .then(|| format!("explicit grant '{id}' does not exist"));
        (found, missing)
    } else if revalidating {
        (None, None)
    } else {
        let active = store
            .dispatch_grant_active_for(
                req.mission_id,
                req.task_id,
                account_id.as_deref(),
                model.as_deref(),
                req.entry,
            )
            .map_err(|e| format!("lookup active grant: {e}"))?;
        (active, None)
    };
    Ok(ResolvedContext {
        now_ms,
        day_start_ms,
        global_policy,
        project_policy,
        base_effective,
        model,
        account_id,
        billing_kind,
        account_status,
        budget,
        pricing,
        mission_daily_spent_micro_usd,
        grant,
        missing_grant_reason,
    })
}

struct AuditMeta<'a> {
    decision: &'a str,
    code: &'a str,
    reason: &'a str,
    grant_id: Option<String>,
    reservation_id: Option<String>,
    max_spend_micro_usd: Option<i64>,
    effective_policy: Value,
    evidence: Value,
}

fn write_audit(
    store: &PostgresStore,
    req: &DispatchRequest,
    model: Option<String>,
    account_id: Option<String>,
    billing_kind: &BillingKind,
    meta: AuditMeta<'_>,
) -> Result<i64, String> {
    store
        .dispatch_audit_record(&DispatchAuditRecord {
            entry_point: req.entry.as_str().to_string(),
            decision: meta.decision.to_string(),
            reason_code: meta.code.to_string(),
            reason_text: sanitize_text(meta.reason),
            mission_id: req.mission_id,
            task_id: req.task_id,
            session_id: req.session_id.clone(),
            execution_id: req.execution_id.clone(),
            principal: req.principal.clone(),
            engine: req.engine.clone(),
            model,
            account_id,
            billing_kind: billing_kind.as_str().to_string(),
            grant_id: meta.grant_id,
            reservation_id: meta.reservation_id,
            max_spend_micro_usd: meta.max_spend_micro_usd,
            effective_policy: meta.effective_policy,
            evidence: meta.evidence,
        })
        .map_err(|e| format!("record dispatch audit: {e}"))
}

fn record_audit(
    store: &PostgresStore,
    req: &DispatchRequest,
    ctx: &ResolvedContext,
    policy: &EffectivePolicy,
    mut meta: AuditMeta<'_>,
) -> Result<i64, String> {
    meta.effective_policy =
        serde_json::to_value(policy).map_err(|e| format!("encode effective policy: {e}"))?;
    write_audit(
        store,
        req,
        ctx.model.clone(),
        ctx.account_id.clone(),
        &ctx.billing_kind,
        meta,
    )
}

fn map_reserve_deny_code(code: &str) -> AdmissionReasonCode {
    match code {
        "grant_revoked" => AdmissionReasonCode::GrantRevoked {},
        "grant_expired" => AdmissionReasonCode::GrantExpired {},
        "grant_exhausted" => AdmissionReasonCode::GrantExhausted {},
        "account_revoked" => AdmissionReasonCode::AccountRevoked {},
        "account_unavailable" => AdmissionReasonCode::AccountUnavailable {},
        "unverifiable_budget" => AdmissionReasonCode::UnverifiableBudget {},
        "exceeds_project_daily_cap" => AdmissionReasonCode::ExceedsProjectDailyCap {},
        "idempotency_key_conflict" => AdmissionReasonCode::IdempotencyKeyConflict {},
        _ => AdmissionReasonCode::InsufficientBudget {},
    }
}

fn reserve_paid_budget(
    store: &PostgresStore,
    req: &DispatchRequest,
    ctx: &ResolvedContext,
    effective_policy: &EffectivePolicy,
    grant_id: Option<&str>,
    max_spend: i64,
) -> Result<Result<(String, Value), AdmissionGateOutcome>, String> {
    let deny = |code: AdmissionReasonCode, reason: String, evidence: Value| {
        let meta = AuditMeta {
            decision: "deny",
            code: code.as_str(),
            reason: &reason,
            grant_id: grant_id.map(str::to_string),
            reservation_id: None,
            max_spend_micro_usd: Some(max_spend),
            effective_policy: Value::Null,
            evidence,
        };
        let audit_id = record_audit(store, req, ctx, effective_policy, meta)?;
        Ok(Err(AdmissionGateOutcome::Deny {
            audit_id,
            code,
            reason,
        }))
    };
    let Some(account_id) = ctx.account_id.clone() else {
        return deny(
            AdmissionReasonCode::UnverifiableBudget {},
            "paid dispatch requires a verified budget account_id".to_string(),
            json!({ "pricing": ctx.pricing, "budget": ctx.budget }),
        );
    };
    let reserve_req = BudgetReserveRequest {
        reservation_id: fresh_id("res"),
        idempotency_key: req.idempotency_key.clone(),
        account_id,
        mission_id: req.mission_id,
        task_id: req.task_id,
        execution_id: req.execution_id.clone(),
        grant_id: grant_id.map(str::to_string),
        reserved_micro_usd: max_spend,
        effective_account_cap_micro_usd: effective_policy.max_account_micro_usd,
        project_daily_cap_micro_usd: effective_policy.max_project_daily_micro_usd,
        day_start_ms: ctx.day_start_ms,
        ttl_ms: req.reservation_ttl_ms.max(1_000),
    };
    match store
        .budget_reserve(&reserve_req)
        .map_err(|e| format!("atomic budget reserve: {e}"))?
    {
        BudgetReserveOutcome::Admitted {
            reservation_id,
            idempotent,
            accounting,
        } => Ok(Ok((
            reservation_id,
            json!({ "pricing": ctx.pricing, "idempotent": idempotent, "accounting": accounting }),
        ))),
        BudgetReserveOutcome::Denied {
            code,
            reason,
            accounting,
        } => deny(
            map_reserve_deny_code(&code),
            reason,
            json!({ "pricing": ctx.pricing, "accounting": accounting }),
        ),
    }
}

fn build_admission_input(req: &DispatchRequest, ctx: &ResolvedContext) -> AdmissionInput {
    AdmissionInput {
        entry: req.entry,
        now_ms: ctx.now_ms,
        mission_id: req.mission_id,
        task_id: req.task_id,
        engine: req.engine.clone(),
        model: ctx.model.clone(),
        account_id: ctx.account_id.clone(),
        source: req.source.clone(),
        data_zone: req.data_zone.clone(),
        required_permissions: req.required_permissions.clone(),
        external_relay_used: req.external_relay_used,
        billing_kind: ctx.billing_kind.clone(),
        candidate_availability: req.candidate_availability.clone(),
        account_status: ctx.account_status.clone(),
        pricing: ctx.pricing.clone(),
        budget: ctx.budget.clone(),
        mission_daily_spent_micro_usd: ctx.mission_daily_spent_micro_usd,
        requested_max_spend_micro_usd: req.requested_max_spend_micro_usd,
        global_policy: ctx.global_policy.clone(),
        project_policy: ctx.project_policy.clone(),
        run_preference: req.run_preference.clone(),
        grant: ctx.grant.clone(),
    }
}

fn record_blocked(
    store: &PostgresStore,
    req: &DispatchRequest,
    ctx: &ResolvedContext,
    policy: &EffectivePolicy,
    is_wait: bool,
    (code, reason, grant_id, evidence): (AdmissionReasonCode, String, Option<String>, Value),
) -> Result<AdmissionGateOutcome, String> {
    let meta = AuditMeta {
        decision: if is_wait { "wait" } else { "deny" },
        code: code.as_str(),
        reason: &reason,
        grant_id,
        reservation_id: None,
        max_spend_micro_usd: req.requested_max_spend_micro_usd,
        effective_policy: Value::Null,
        evidence,
    };
    let audit_id = record_audit(store, req, ctx, policy, meta)?;
    Ok(if is_wait {
        AdmissionGateOutcome::Wait {
            audit_id,
            code,
            reason,
        }
    } else {
        AdmissionGateOutcome::Deny {
            audit_id,
            code,
            reason,
        }
    })
}

pub(crate) fn admit_dispatch(
    store: &PostgresStore,
    req: &DispatchRequest,
) -> Result<AdmissionGateOutcome, String> {
    let ctx = resolve_context(store, req, false)?;
    let default_ev = || json!({ "pricing": ctx.pricing, "budget": ctx.budget });
    if let Some(missing) = &ctx.missing_grant_reason {
        return record_blocked(
            store,
            req,
            &ctx,
            &ctx.base_effective,
            false,
            (
                AdmissionReasonCode::GrantScopeMismatch {},
                sanitize_text(missing),
                req.grant_id.clone(),
                json!({ "missing_explicit_grant": req.grant_id }),
            ),
        );
    }
    let (code, reason, max_spend, grant_id, effective_policy) =
        match evaluate_admission(&build_admission_input(req, &ctx)) {
            AdmissionDecision::Allow {
                code,
                reason,
                effective_max_spend_micro_usd,
                grant_id,
                effective_policy,
            } => (
                code,
                reason,
                effective_max_spend_micro_usd,
                grant_id,
                effective_policy,
            ),
            AdmissionDecision::Wait {
                code,
                reason,
                effective_policy,
            } => {
                let g = effective_policy.applied_grant_id.clone();
                return record_blocked(
                    store,
                    req,
                    &ctx,
                    &effective_policy,
                    true,
                    (code, reason, g, default_ev()),
                );
            }
            AdmissionDecision::Deny {
                code,
                reason,
                effective_policy,
            } => {
                let g = effective_policy.applied_grant_id.clone();
                return record_blocked(
                    store,
                    req,
                    &ctx,
                    &effective_policy,
                    false,
                    (code, reason, g, default_ev()),
                );
            }
        };
    finish_admitted(
        store,
        req,
        ctx,
        code,
        &reason,
        (max_spend, grant_id, effective_policy),
    )
}

fn finish_admitted(
    store: &PostgresStore,
    req: &DispatchRequest,
    ctx: ResolvedContext,
    code: AdmissionReasonCode,
    reason: &str,
    (max_spend, grant_id, effective_policy): (Option<i64>, Option<String>, EffectivePolicy),
) -> Result<AdmissionGateOutcome, String> {
    // Per-attempt fence ownership token. A fresh token is generated before
    // the claim so a concurrent same-key claimant can never cancel or advance
    // this attempt's fence; the database row stays bound to the first owner.
    let (reservation_id, evidence, fence_claim_token) = if let Some(max) = max_spend {
        match reserve_paid_budget(
            store,
            req,
            &ctx,
            &effective_policy,
            grant_id.as_deref(),
            max,
        )? {
            Ok((res_id, ev)) => (Some(res_id), ev, None),
            Err(denied) => return Ok(denied),
        }
    } else {
        let fence_token = fresh_id("fence");
        let fence = store
            .dispatch_fence_claim(&DispatchFenceClaimRequest {
                idempotency_key: req.idempotency_key.clone(),
                claim_token: fence_token.clone(),
                billing_kind: ctx.billing_kind.as_str().to_string(),
                account_id: ctx.account_id.clone(),
                mission_id: req.mission_id,
                task_id: req.task_id,
                grant_id: grant_id.clone(),
            })
            .map_err(|e| format!("claim dispatch idempotency fence: {e}"))?;
        let idempotent = fence
            .get("idempotent")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        (
            None,
            json!({
                "pricing": ctx.pricing,
                "budget": ctx.budget,
                "idempotent": idempotent,
                "fence_state": fence.get("state").cloned().unwrap_or(Value::Null),
            }),
            Some(fence_token),
        )
    };
    let meta = AuditMeta {
        decision: "allow",
        code: code.as_str(),
        reason,
        grant_id: grant_id.clone(),
        reservation_id: reservation_id.clone(),
        max_spend_micro_usd: max_spend,
        effective_policy: Value::Null,
        evidence,
    };
    let audit_id = record_audit(store, req, &ctx, &effective_policy, meta).inspect_err(|_| {
        release_pre_outbound(
            store,
            reservation_id.as_deref(),
            &req.idempotency_key,
            fence_claim_token.as_deref(),
        );
    })?;
    let resolved_req = DispatchRequest {
        account_id: ctx.account_id,
        model: ctx.model,
        grant_id: grant_id.clone(),
        billing_kind_override: Some(ctx.billing_kind.clone()),
        candidate_availability: CandidateAvailability::Available {},
        requested_max_spend_micro_usd: max_spend,
        ..req.clone()
    };
    Ok(AdmissionGateOutcome::Admitted(Box::new(AdmittedDispatch {
        audit_id,
        reservation_id,
        grant_id,
        effective_max_spend_micro_usd: max_spend,
        effective_policy,
        billing_kind: ctx.billing_kind,
        fence_claim_token,
        req: resolved_req,
    })))
}

fn release_pre_outbound(
    store: &PostgresStore,
    res_id: Option<&str>,
    key: &str,
    token: Option<&str>,
) {
    if let Some(id) = res_id {
        let _ = store.budget_cancel_before_outbound(id);
    } else {
        let _ = store.dispatch_fence_cancel(key, token.unwrap_or(""));
    }
}

pub(crate) fn cancel_before_outbound(store: &PostgresStore, admitted: &AdmittedDispatch) {
    release_pre_outbound(
        store,
        admitted.reservation_id.as_deref(),
        &admitted.req.idempotency_key,
        admitted.fence_claim_token.as_deref(),
    );
}

fn record_pre_outbound_block(
    store: &PostgresStore,
    admitted: &AdmittedDispatch,
    decision: &str,
    code: &str,
    reason: &str,
    effective_policy: Value,
    stage: &str,
) {
    let _ = write_audit(
        store,
        &admitted.req,
        admitted.req.model.clone(),
        admitted.req.account_id.clone(),
        &admitted.billing_kind,
        AuditMeta {
            decision,
            code,
            reason,
            grant_id: admitted.grant_id.clone(),
            reservation_id: admitted.reservation_id.clone(),
            max_spend_micro_usd: admitted.effective_max_spend_micro_usd,
            effective_policy,
            evidence: json!({ "stage": stage }),
        },
    );
}

fn revalidate_before_outbound(
    store: &PostgresStore,
    admitted: &AdmittedDispatch,
) -> Result<(), String> {
    let mut ctx = resolve_context(store, &admitted.req, true)?;
    if let Some(g) = ctx.grant.as_mut() {
        g.uses_consumed = g.uses_consumed.saturating_sub(1);
    }
    if let (
        BudgetVerification::Verified {
            in_flight_reserved_micro_usd,
            ..
        },
        Some(own_hold),
    ) = (&mut ctx.budget, admitted.effective_max_spend_micro_usd)
    {
        *in_flight_reserved_micro_usd = in_flight_reserved_micro_usd.saturating_sub(own_hold);
    }
    if admitted.req.mission_id.is_some() {
        ctx.mission_daily_spent_micro_usd = ctx
            .mission_daily_spent_micro_usd
            .saturating_sub(admitted.effective_max_spend_micro_usd.unwrap_or(0));
    }
    let recheck = evaluate_admission(&build_admission_input(&admitted.req, &ctx));
    if !matches!(recheck, AdmissionDecision::Allow { .. }) {
        cancel_before_outbound(store, admitted);
        let policy_json = serde_json::to_value(recheck.effective_policy()).unwrap_or(json!({}));
        let msg = format!("pre-outbound re-validation blocked: {}", recheck.reason());
        record_pre_outbound_block(
            store,
            admitted,
            recheck.kind_str(),
            recheck.code().as_str(),
            &msg,
            policy_json,
            "pre_outbound_revalidation",
        );
        return Err(format!(
            "pre-outbound re-validation failed ({}): {}",
            recheck.code().as_str(),
            recheck.reason()
        ));
    }
    Ok(())
}

pub(crate) fn execute_outbound_guarded<T, F>(
    store: &PostgresStore,
    admitted: &AdmittedDispatch,
    call: F,
) -> Result<T, String>
where
    F: FnOnce(&AdmittedDispatch) -> Result<OutboundOutcome<T>, String>,
{
    revalidate_before_outbound(store, admitted)?;
    if let Some(res_id) = admitted.reservation_id.as_deref() {
        if let OutboundMarkOutcome::Blocked { code, reason, .. } = store
            .budget_mark_outbound(res_id)
            .map_err(|e| format!("mark outbound {res_id}: {e}"))?
        {
            let policy_json = serde_json::to_value(&admitted.effective_policy).unwrap_or(json!({}));
            record_pre_outbound_block(
                store,
                admitted,
                "deny",
                &code,
                &reason,
                policy_json,
                "mark_outbound",
            );
            return Err(format!("outbound blocked ({code}): {reason}"));
        }
    } else {
        let token = admitted.fence_claim_token.as_deref().unwrap_or("");
        let fence = store
            .dispatch_fence_mark_outbound(&admitted.req.idempotency_key, token)
            .map_err(|e| format!("mark dispatch fence outbound: {e}"))?;
        if !fence.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            let code = fence
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("fence_not_active")
                .to_string();
            let reason = sanitize_text(
                fence
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("outbound blocked"),
            );
            let policy_json = serde_json::to_value(&admitted.effective_policy).unwrap_or(json!({}));
            record_pre_outbound_block(
                store,
                admitted,
                "deny",
                &code,
                &reason,
                policy_json,
                "mark_outbound",
            );
            return Err(format!("outbound blocked ({code}): {reason}"));
        }
    }
    let mark_timeout = || {
        if let Some(res_id) = admitted.reservation_id.as_deref() {
            let _ = store.budget_timeout(res_id);
        }
    };
    match call(admitted) {
        Ok(OutboundOutcome::Completed {
            output,
            receipt_id,
            actual_micro_usd,
        }) => {
            if let (Some(res_id), Some(rcpt), Some(actual)) = (
                admitted.reservation_id.as_deref(),
                receipt_id.as_deref(),
                actual_micro_usd,
            ) {
                store
                    .budget_settle(res_id, rcpt, actual)
                    .map_err(|e| format!("settle reservation {res_id}: {e}"))?;
            }
            Ok(output)
        }
        Ok(OutboundOutcome::TimedOut { reason }) => {
            mark_timeout();
            Err(format!(
                "outbound timed out (unconfirmed spend held committed): {}",
                sanitize_text(&reason)
            ))
        }
        Err(error) => {
            mark_timeout();
            Err(sanitize_text(&error))
        }
    }
}

fn require_admitted(
    store: &PostgresStore,
    req: &DispatchRequest,
    prefix: &str,
) -> Result<AdmittedDispatch, String> {
    match admit_dispatch(store, req)? {
        AdmissionGateOutcome::Admitted(admitted) => Ok(*admitted),
        AdmissionGateOutcome::Wait {
            audit_id,
            code,
            reason,
        }
        | AdmissionGateOutcome::Deny {
            audit_id,
            code,
            reason,
        } => Err(format!(
            "{prefix} ({}, audit #{audit_id}): {reason}",
            code.as_str()
        )),
    }
}

fn action_engine_model(
    action: &CommandAction,
    default_engine: impl FnOnce() -> String,
    preset_model: Option<String>,
) -> Option<(String, Option<String>)> {
    match action {
        CommandAction::Start {
            engine,
            model,
            model_label,
            ..
        } => Some((
            engine.clone(),
            model_label
                .clone()
                .or_else(|| model.map(|m| m.as_str().to_string())),
        )),
        CommandAction::Resume { model, .. } => Some((
            default_engine(),
            preset_model.or_else(|| model.map(|m| m.as_str().to_string())),
        )),
        _ => None,
    }
}

pub(crate) fn admit_local_order(
    store: &PostgresStore,
    work: &crate::deliver::Work,
    order: &crate::dispatch::Order,
) -> Result<Option<AdmittedDispatch>, String> {
    let task_id = crate::deliver::delivered_task(&order.key).or(order.task);
    let starts = matches!(
        order.action,
        CommandAction::Start { .. } | CommandAction::Resume { .. }
    );
    if (task_id.is_none() && !starts) || order.session_id == crate::supervise::SUPERVISOR_SESSION {
        return Ok(None);
    }
    let task_row = task_id.and_then(|id| work.tasks.iter().find(|t| t.id == id));
    let def_eng = || {
        task_row
            .and_then(|t| t.preset_engine.clone())
            .unwrap_or_else(|| spawn_core::driver::DEFAULT.to_string())
    };
    let preset_model = task_row.and_then(|t| t.preset_model_label.clone());
    let (engine, model) = action_engine_model(&order.action, def_eng, preset_model.clone())
        .unwrap_or_else(|| {
            (
                def_eng(),
                preset_model.or_else(|| task_row.map(|t| t.model.as_str().to_string())),
            )
        });
    let entry = if task_row.is_some_and(|t| t.revisions > 0) || order.key.contains("-retry-") {
        DispatchEntry::Redispatch {}
    } else {
        DispatchEntry::Initial {}
    };
    let req = DispatchRequest {
        mission_id: task_row.map(|t| t.mission_id),
        task_id,
        session_id: Some(order.session_id.clone()),
        model,
        source: task_row.and_then(|t| {
            t.contract
                .as_ref()
                .map(|c| c.contract.source.as_str().to_string())
        }),
        data_zone: Some("local".to_string()),
        ..DispatchRequest::base(
            entry,
            "spawn-dispatch",
            engine,
            // Per-attempt fence key: the durable exact-once dedup for a local
            // order is agent_commands.idempotency_key = order.key (see
            // `submit` via spawn_session_local_submit /
            // spawn_task_delivery_submit). A deterministic fence key would
            // permanently wedge the order when submit() returns Ok(false)
            // without writing a command row (remote lock held, generation
            // drift, transient DB error), since the fence is advanced to
            // 'outbound' before submit runs.
            fresh_id("local"),
        )
    };
    require_admitted(store, &req, "admission blocked").map(Some)
}

pub(crate) fn admit_remote_dispatch(
    store: &PostgresStore,
    ctx: &RemoteDispatchContext<'_>,
) -> Result<AdmittedDispatch, String> {
    let principal = match ctx.entry {
        DispatchEntry::Automation {} | DispatchEntry::Redispatch {} => "spawn-integrate",
        _ => "owner",
    };
    let req = DispatchRequest {
        mission_id: Some(ctx.mission_id),
        task_id: Some(ctx.task_id),
        session_id: Some(ctx.session_id.to_string()),
        execution_id: Some(format!("exec_{}", ctx.job_id)),
        model: ctx.model.map(str::to_string),
        source: Some(ctx.source.to_string()),
        data_zone: Some("remote".to_string()),
        required_permissions: BTreeSet::from(["remote_node".to_string()]),
        ..DispatchRequest::base(
            ctx.entry,
            principal,
            ctx.engine.to_string(),
            format!("remote:{}", ctx.job_id),
        )
    };
    require_admitted(
        store,
        &req,
        &format!("task {} blocked by dispatch admission", ctx.task_id),
    )
}

pub(crate) fn admit_revival(
    store: &PostgresStore,
    session_id: &str,
    action: &CommandAction,
) -> Result<Option<AdmittedDispatch>, String> {
    if session_id == crate::supervise::SUPERVISOR_SESSION {
        return Ok(None);
    }
    let Some((engine, model)) =
        action_engine_model(action, || spawn_core::driver::DEFAULT.to_string(), None)
    else {
        return Ok(None);
    };
    let (mission_id, task_id, source) = store
        .session_active_mission_context(session_id)
        .map_err(|e| format!("resolve revival mission context for {session_id}: {e}"))?
        .map_or((None, None, None), |(m, t, s)| (Some(m), Some(t), s));
    let req = DispatchRequest {
        mission_id,
        task_id,
        session_id: Some(session_id.to_string()),
        model,
        source,
        data_zone: Some("local".to_string()),
        ..DispatchRequest::base(
            DispatchEntry::Redispatch {},
            "spawn-recover",
            engine,
            fresh_id("revive"),
        )
    };
    require_admitted(store, &req, "revival blocked").map(Some)
}

pub(crate) fn admit_automation_assignment(
    store: &PostgresStore,
    mission_id: i64,
    source: Option<&str>,
    engine: &str,
    model: Option<&str>,
) -> Result<(), String> {
    let req = DispatchRequest {
        mission_id: Some(mission_id),
        model: model.map(str::to_string),
        source: source.map(str::to_string),
        ..DispatchRequest::base(
            DispatchEntry::Automation {},
            "spawn-integrate",
            engine.to_string(),
            fresh_id("auto"),
        )
    };
    let admitted = require_admitted(store, &req, "automation assignment blocked")?;
    cancel_before_outbound(store, &admitted);
    Ok(())
}

fn req_flag(flags: &Flags, name: &str, hint: &str) -> Result<String, String> {
    flags
        .get(name)
        .ok_or_else(|| format!("{hint} is required\n{USAGE}"))
}

fn to_json<T: Serialize>(v: T) -> Result<Value, String> {
    serde_json::to_value(v).map_err(|e| e.to_string())
}

fn opt_json<T: DeserializeOwned + Default>(flags: &Flags, name: &str) -> Result<T, String> {
    flags
        .get(name)
        .map(|raw| serde_json::from_str(&raw).map_err(|e| format!("invalid --{name}: {e}")))
        .transpose()
        .map(Option::unwrap_or_default)
}

fn parse_optional_i64(flags: &Flags, name: &str) -> Result<Option<i64>, String> {
    flags
        .get(name)
        .map(|raw| {
            raw.trim()
                .parse::<i64>()
                .map_err(|_| format!("--{name} must be an integer, not {raw:?}"))
        })
        .transpose()
}

fn parse_optional_usd_micro(flags: &Flags, name: &str) -> Result<Option<i64>, String> {
    flags
        .get(name)
        .map(|raw| {
            let usd = raw
                .trim()
                .parse::<f64>()
                .map_err(|_| format!("--{name} must be a USD number, not {raw:?}"))?;
            usd_to_micro_usd(usd)
        })
        .transpose()
}

fn parse_csv_set(raw: &str, lowercase: bool) -> BTreeSet<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            if lowercase {
                s.to_ascii_lowercase()
            } else {
                s.to_string()
            }
        })
        .collect()
}

fn cmd_grant(rest: &[String]) -> Result<Value, String> {
    let flags = Flags::parse_with_switches(rest, &["allow-paid"])?;
    let store = open_store()?;
    let reason = req_flag(&flags, "reason", "--reason")?;
    let expires_in_s = parse_optional_i64(&flags, "expires-in")?
        .filter(|&s| s > 0)
        .ok_or_else(|| format!("--expires-in <positive seconds> is required\n{USAGE}"))?;
    let grant_id = flags.get("grant-id").unwrap_or_else(|| fresh_id("grant"));
    let expires_at_ms = store
        .db_now_ms()
        .map_err(|e| e.to_string())?
        .saturating_add(expires_in_s.saturating_mul(1000));
    let max_uses = flags
        .get("max-uses")
        .map(|raw| {
            raw.trim()
                .parse::<i32>()
                .map_err(|_| format!("--max-uses must be >= 1, not {raw:?}"))
        })
        .transpose()?
        .unwrap_or(1);
    let scope = GrantScope {
        mission_id: parse_optional_i64(&flags, "mission")?,
        task_id: parse_optional_i64(&flags, "task")?,
        account_id: flags.get("account"),
        model: flags.get("model"),
        entry_points: flags.get("entries").map(|r| parse_csv_set(&r, true)),
    };
    let mut relaxation: GrantRelaxation = opt_json(&flags, "relax-json")?;
    if flags.switch("allow-paid") {
        relaxation.billing = Some(BillingPermission::PaidAllowed {});
    }
    if let Some(max_usd) = parse_optional_usd_micro(&flags, "max-usd")? {
        relaxation.max_run_micro_usd = Some(max_usd);
    }
    let issued_by = flags.get("issued-by").unwrap_or_else(|| "owner".into());
    to_json(
        store
            .dispatch_grant_issue(&GrantIssueParams {
                grant_id: &grant_id,
                issued_by: &issued_by,
                reason: &reason,
                scope: &scope,
                relaxation: &relaxation,
                max_uses,
                expires_at_ms,
            })
            .map_err(|e| e.to_string())?,
    )
}

fn post_outbound_json(
    url: &str,
    payload: &Value,
    timeout_ms: u64,
) -> Result<OutboundOutcome<Value>, String> {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err(format!(
            "--outbound-url must start with http:// or https://, not {url:?}"
        ));
    }
    let body = serde_json::to_string(payload).map_err(|e| format!("encode outbound json: {e}"))?;
    let ms = timeout_ms.max(100);
    let max_time = format!("{}.{:03}", ms / 1000, ms % 1000);
    let timed_out = |reason: String| Ok(OutboundOutcome::TimedOut { reason });
    let curl_args = [
        "--silent",
        "--show-error",
        "--max-time",
        &max_time,
        "--noproxy",
        "127.0.0.1,localhost,::1",
        "-X",
        "POST",
        "-H",
        "Content-Type: application/json",
        "--write-out",
        "\n%{http_code}",
        "--data-binary",
        "@-",
        "--",
        url,
    ];
    let mut child = match Command::new("curl")
        .args(curl_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return timed_out(format!("outbound curl spawn error: {e}")),
    };
    if let Some(mut stdin) = child.stdin.take()
        && let Err(e) = stdin.write_all(body.as_bytes())
    {
        return timed_out(format!("outbound write error: {e}"));
    }
    let output = match child.wait_with_output() {
        Ok(out) => out,
        Err(e) => return timed_out(format!("outbound wait error: {e}")),
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return timed_out(format!(
            "outbound request failed ({}): {}",
            output.status,
            sanitize_text(stderr.trim())
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let (resp_body, code_str) = stdout.rsplit_once('\n').unwrap_or(("", stdout.trim()));
    let status = code_str.trim().parse::<u16>().unwrap_or(0);
    if !(200..300).contains(&status) {
        return timed_out(format!("outbound endpoint returned HTTP {status}"));
    }
    let parsed: Value = serde_json::from_str(resp_body.trim())
        .unwrap_or_else(|_| json!({ "status": status, "body": sanitize_text(resp_body) }));
    let receipt_id = parsed
        .get("receipt_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let actual_micro_usd = parsed
        .get("actual_micro_usd")
        .and_then(Value::as_i64)
        .or_else(|| {
            parsed
                .get("actual_usd")
                .and_then(Value::as_f64)
                .and_then(|usd| usd_to_micro_usd(usd).ok())
        });
    Ok(OutboundOutcome::Completed {
        output: json!({ "status": status, "body": parsed }),
        receipt_id,
        actual_micro_usd,
    })
}

fn build_cli_dispatch_request(flags: &Flags) -> Result<DispatchRequest, String> {
    let entry = match flags.get("entry").as_deref().unwrap_or("initial") {
        "initial" => DispatchEntry::Initial {},
        "redispatch" => DispatchEntry::Redispatch {},
        "fallback" => DispatchEntry::Fallback {},
        "automation" => DispatchEntry::Automation {},
        other => {
            return Err(format!(
                "--entry must be initial|redispatch|fallback|automation, not {other:?}"
            ));
        }
    };
    let billing_kind_override = match flags.get("billing").as_deref() {
        None => None,
        Some("subscription") => Some(BillingKind::Subscription { pool_id: None }),
        Some("paid") => Some(BillingKind::Paid {}),
        Some("free") => Some(BillingKind::Free {}),
        Some(other) => {
            return Err(format!(
                "--billing must be subscription|paid|free, not {other:?}"
            ));
        }
    };
    let external_relay_used = if flags.switch("external-relay") {
        ExternalRelayPolicy::Allowed {}
    } else {
        ExternalRelayPolicy::Forbidden {}
    };
    let candidate_availability = if flags.switch("unavailable") {
        CandidateAvailability::Unavailable {
            reason: flags
                .get("unavailable-reason")
                .unwrap_or_else(|| "locked candidate unavailable".into()),
        }
    } else {
        CandidateAvailability::Available {}
    };
    let principal = flags.get("principal").unwrap_or_else(|| "owner".into());
    Ok(DispatchRequest {
        mission_id: parse_optional_i64(flags, "mission")?,
        task_id: parse_optional_i64(flags, "task")?,
        session_id: flags.get("session"),
        execution_id: flags.get("execution"),
        model: flags.get("model"),
        account_id: flags.get("account"),
        source: flags.get("source"),
        data_zone: flags.get("data-zone"),
        required_permissions: flags
            .get("permissions")
            .map(|r| parse_csv_set(&r, false))
            .unwrap_or_default(),
        external_relay_used,
        billing_kind_override,
        candidate_availability,
        requested_max_spend_micro_usd: parse_optional_usd_micro(flags, "max-usd")?,
        run_preference: opt_json(flags, "run-policy")?,
        grant_id: flags.get("grant"),
        reservation_ttl_ms: parse_optional_i64(flags, "ttl-ms")?
            .filter(|&ms| ms > 0)
            .unwrap_or(DEFAULT_RESERVATION_TTL_MS),
        ..DispatchRequest::base(
            entry,
            &principal,
            flags.get("engine").unwrap_or_else(|| "claude".into()),
            flags
                .get("idempotency-key")
                .unwrap_or_else(|| fresh_id("cli")),
        )
    })
}

fn cmd_dispatch(rest: &[String]) -> Result<(i32, Value), String> {
    let flags = Flags::parse_with_switches(rest, &["external-relay", "unavailable"])?;
    let timeout_ms = parse_optional_i64(&flags, "timeout-ms")?
        .and_then(|v| u64::try_from(v).ok())
        .unwrap_or(5_000);
    let url = flags.get("outbound-url");
    let store = open_store()?;
    let req = build_cli_dispatch_request(&flags)?;
    let admitted = match admit_dispatch(&store, &req)? {
        AdmissionGateOutcome::Admitted(a) => a,
        AdmissionGateOutcome::Wait {
            audit_id,
            code,
            reason,
        } => {
            return Ok((
                2,
                json!({ "decision": "wait", "audit_id": audit_id, "reason_code": code.as_str(), "reason": reason }),
            ));
        }
        AdmissionGateOutcome::Deny {
            audit_id,
            code,
            reason,
        } => {
            return Ok((
                2,
                json!({ "decision": "deny", "audit_id": audit_id, "reason_code": code.as_str(), "reason": reason }),
            ));
        }
    };
    let Some(url) = url else {
        cancel_before_outbound(&store, &admitted);
        return Ok((
            0,
            json!({
                "decision": "allow", "dry_run": true,
                "audit_id": admitted.audit_id, "grant_id": admitted.grant_id,
                "account_id": admitted.req.account_id,
                "effective_max_spend_micro_usd": admitted.effective_max_spend_micro_usd,
                "effective_policy": admitted.effective_policy,
            }),
        ));
    };
    let payload = json!({
        "audit_id": admitted.audit_id, "reservation_id": admitted.reservation_id,
        "grant_id": admitted.grant_id, "mission_id": admitted.req.mission_id,
        "task_id": admitted.req.task_id, "account_id": admitted.req.account_id,
        "engine": admitted.req.engine, "model": admitted.req.model,
        "max_spend_micro_usd": admitted.effective_max_spend_micro_usd,
        "idempotency_key": req.idempotency_key,
    });
    match execute_outbound_guarded(&store, &admitted, |_| {
        post_outbound_json(&url, &payload, timeout_ms)
    }) {
        Ok(outbound) => Ok((
            0,
            json!({
                "decision": "allow", "audit_id": admitted.audit_id,
                "reservation_id": admitted.reservation_id, "grant_id": admitted.grant_id,
                "account_id": admitted.req.account_id,
                "effective_max_spend_micro_usd": admitted.effective_max_spend_micro_usd,
                "outbound": outbound,
            }),
        )),
        Err(blocked) => Ok((
            2,
            json!({
                "decision": "deny", "audit_id": admitted.audit_id,
                "reservation_id": admitted.reservation_id, "reason": sanitize_text(&blocked),
            }),
        )),
    }
}

fn cmd_account(rest: &[String]) -> Result<Value, String> {
    let Some((sub, tail)) = rest.split_first() else {
        return Err(USAGE.to_string());
    };
    let flags = Flags::parse_with_switches(tail, &["verified"])?;
    let store = open_store()?;
    let account_id = req_flag(&flags, "id", "--id <account>")?;
    match sub.as_str() {
        "set" => {
            let provider = req_flag(&flags, "provider", "--provider")?;
            let billing_kind = req_flag(&flags, "billing", "--billing subscription|paid|free")?;
            let status = flags.get("status").unwrap_or_else(|| "active".into());
            let (status_reason, pool_id) = (flags.get("status-reason"), flags.get("pool"));
            to_json(
                store
                    .budget_account_upsert(&BudgetAccountUpsert {
                        account_id: &account_id,
                        provider: &provider,
                        billing_kind: &billing_kind,
                        status: &status,
                        status_reason: status_reason.as_deref(),
                        budget_micro_usd: parse_optional_usd_micro(&flags, "budget-usd")?,
                        budget_verified: flags.switch("verified"),
                        pool_id: pool_id.as_deref(),
                    })
                    .map_err(|e| e.to_string())?,
            )
        }
        "show" => to_json(
            store
                .budget_account_summary(&account_id)
                .map_err(|e| e.to_string())?,
        ),
        other => Err(format!("unknown policy account command {other:?}\n{USAGE}")),
    }
}

pub(crate) fn command(args: &[String]) -> Result<i32, String> {
    let Some((sub, rest)) = args.split_first() else {
        return Err(USAGE.to_string());
    };
    let (code, value) = match sub.as_str() {
        "show" => (
            0,
            open_store()?
                .dispatch_policy_snapshot(parse_optional_i64(&Flags::parse(rest)?, "mission")?)
                .map_err(|e| e.to_string())?,
        ),
        "set" => {
            let flags = Flags::parse(rest)?;
            let scope_kind = req_flag(&flags, "scope", "--scope global|project")?;
            let scope_id = match scope_kind.as_str() {
                "global" => "default".to_string(),
                "project" => flags.get("mission").ok_or_else(|| {
                    format!("--mission N is required for --scope project\n{USAGE}")
                })?,
                other => return Err(format!("--scope must be global or project, not {other:?}")),
            };
            let raw = req_flag(&flags, "json", "--json <policy-json>")?;
            let policy: PolicyLayer =
                serde_json::from_str(&raw).map_err(|e| format!("invalid --json policy: {e}"))?;
            (
                0,
                open_store()?
                    .dispatch_policy_set(&scope_kind, &scope_id, &policy, "owner")
                    .map_err(|e| e.to_string())?,
            )
        }
        "grant" => (0, cmd_grant(rest)?),
        "revoke" => {
            let flags = Flags::parse(rest)?;
            let grant_id = req_flag(&flags, "grant", "--grant <id>")?;
            let grant = open_store()?
                .dispatch_grant_revoke(&grant_id, "owner", &flags.get("reason").unwrap_or_default())
                .map_err(|e| e.to_string())?;
            (0, to_json(&grant)?)
        }
        "account" => (0, cmd_account(rest)?),
        "dispatch" => cmd_dispatch(rest)?,
        "reconcile" => (
            0,
            open_store()?
                .budget_reconcile()
                .map_err(|e| e.to_string())?,
        ),
        "audit" => {
            let flags = Flags::parse(rest)?;
            let entries = open_store()?
                .dispatch_audit_list(
                    parse_optional_i64(&flags, "mission")?,
                    parse_optional_i64(&flags, "task")?,
                    parse_optional_i64(&flags, "limit")?.unwrap_or(50),
                )
                .map_err(|e| e.to_string())?;
            (0, json!({ "count": entries.len(), "entries": entries }))
        }
        other => return Err(format!("unknown policy command {other:?}\n{USAGE}")),
    };
    println!(
        "{}",
        serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".into())
    );
    Ok(code)
}

#[cfg(test)]
#[path = "admission_tests.rs"]
mod tests;
