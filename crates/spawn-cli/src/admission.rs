//! Unified dispatch admission gate, outbound execution guard, and `spawn policy`
//! CLI (#734).
//!
//! Every dispatch entry point — initial local/remote delivery, redispatch,
//! fallback/revival, and automation — calls [`admit_dispatch`] against live
//! PostgreSQL policies, grants, accounts, pricing, and concurrent budget
//! reservations. All allow/wait/deny outcomes persist sanitized evidence in
//! `spawn_dispatch_audit`.

use std::collections::BTreeSet;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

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
    DispatchAuditRecord, GrantIssueParams, OutboundMarkOutcome, PostgresStore,
};

use crate::{Flags, open_store};

/// Default reservation TTL (4 hours, matching remote agent default timeout).
pub(crate) const DEFAULT_RESERVATION_TTL_MS: i64 = 4 * 60 * 60 * 1000;
const DAY_MS: i64 = 86_400_000;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Usage text for `spawn policy`.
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

/// Unified admission request across all dispatch entry points.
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

/// Token returned when admission succeeds; passed to [`execute_outbound_guarded`]
/// or cancelled via [`cancel_before_outbound`] if pre-flight dispatch aborts.
#[derive(Debug, Clone)]
pub(crate) struct AdmittedDispatch {
    pub(crate) audit_id: i64,
    pub(crate) reservation_id: Option<String>,
    pub(crate) grant_id: Option<String>,
    pub(crate) effective_max_spend_micro_usd: Option<i64>,
    pub(crate) effective_policy: EffectivePolicy,
    pub(crate) account_id: Option<String>,
    pub(crate) mission_id: Option<i64>,
    pub(crate) task_id: Option<i64>,
    pub(crate) session_id: Option<String>,
    pub(crate) execution_id: Option<String>,
    pub(crate) entry: DispatchEntry,
    pub(crate) principal: String,
    pub(crate) engine: String,
    pub(crate) model: Option<String>,
    pub(crate) billing_kind: BillingKind,
    pub(crate) source: Option<String>,
    pub(crate) data_zone: Option<String>,
    pub(crate) required_permissions: BTreeSet<String>,
    pub(crate) external_relay_used: ExternalRelayPolicy,
    pub(crate) run_preference: PolicyLayer,
}

/// Result of [`admit_dispatch`].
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

/// Outcome returned by an outbound provider call executed under
/// [`execute_outbound_guarded`].
#[derive(Debug, Clone)]
pub(crate) enum OutboundOutcome<T> {
    /// Outbound call completed and returned an optional authoritative billing receipt.
    Completed {
        output: T,
        receipt_id: Option<String>,
        actual_micro_usd: Option<i64>,
    },
    /// Outbound call timed out with uncertain provider debit; reservation stays committed.
    TimedOut { reason: String },
}

impl<T> OutboundOutcome<T> {
    /// Map a fenced queue enqueue result to an outbound outcome: queued items
    /// remain in-flight until reconciled, while lost-fence skips settle at $0.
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

/// Coordinates of a remote agent dispatch passed to [`admit_remote_dispatch`].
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

struct AuditMeta<'a> {
    decision: &'a str,
    code: &'a str,
    reason: &'a str,
    model: Option<String>,
    account_id: Option<String>,
    billing_kind: &'a BillingKind,
    grant_id: Option<String>,
    reservation_id: Option<String>,
    max_spend_micro_usd: Option<i64>,
    effective_policy: &'a EffectivePolicy,
    evidence: Value,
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
    let pid = std::process::id();
    format!("{prefix}_{now:x}_{pid:x}_{seq:x}")
}

fn parse_account_status(summary: &BudgetAccountSummary) -> AccountStatus {
    let reason = summary
        .status_reason
        .clone()
        .unwrap_or_else(|| format!("account status is {}", summary.status));
    match summary.status.as_str() {
        "active" => AccountStatus::Active {},
        "revoked" => AccountStatus::Revoked { reason },
        "expired" => AccountStatus::Expired { reason },
        _ => AccountStatus::Unavailable { reason },
    }
}

fn parse_account_billing(summary: &BudgetAccountSummary) -> BillingKind {
    match summary.billing_kind.as_str() {
        "paid" => BillingKind::Paid {},
        "free" => BillingKind::Free {},
        _ => BillingKind::Subscription {
            pool_id: summary.pool_id.clone(),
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
    let Some(model_name) = model.filter(|m| !m.trim().is_empty()) else {
        return Ok(PricingStatus::Unknown {
            model: "<unspecified>".to_string(),
        });
    };
    let known = store
        .model_price_known(&json!({}), model_name)
        .map_err(|error| format!("check pricing for {model_name}: {error}"))?;
    if known {
        Ok(PricingStatus::Known {
            model: model_name.to_string(),
        })
    } else {
        Ok(PricingStatus::Unknown {
            model: model_name.to_string(),
        })
    }
}

fn load_grant_for_request(
    store: &PostgresStore,
    req: &DispatchRequest,
    account_id: Option<&str>,
    model: Option<&str>,
) -> Result<(Option<RelaxationGrant>, Option<String>), String> {
    if let Some(explicit_id) = req.grant_id.as_deref() {
        let found = store
            .dispatch_grant_get(explicit_id)
            .map_err(|error| format!("read grant {explicit_id}: {error}"))?;
        let missing = found
            .is_none()
            .then(|| format!("explicit grant '{explicit_id}' does not exist"));
        return Ok((found, missing));
    }
    let active = store
        .dispatch_grant_active_for(req.mission_id, req.task_id, account_id, model, req.entry)
        .map_err(|error| format!("lookup active grant: {error}"))?;
    Ok((active, None))
}

fn resolve_context(
    store: &PostgresStore,
    req: &DispatchRequest,
) -> Result<ResolvedContext, String> {
    let now_ms = store
        .db_now_ms()
        .map_err(|error| format!("read db clock: {error}"))?;
    let day_start_ms = now_ms - now_ms.rem_euclid(DAY_MS);
    let (global_policy, project_policy, _) = store
        .dispatch_policies_for_mission(req.mission_id)
        .map_err(|error| format!("read dispatch policies: {error}"))?;
    let base_effective = resolve_base_policy(&global_policy, &project_policy, &req.run_preference);
    let account_id = req
        .account_id
        .clone()
        .or_else(|| base_effective.locked_account.clone())
        .or_else(|| base_effective.preferred_account.clone());
    let model = req
        .model
        .clone()
        .or_else(|| base_effective.locked_model.clone())
        .or_else(|| base_effective.preferred_model.clone());
    let account_summary = match account_id.as_deref() {
        Some(acct) => store
            .budget_account_summary(acct)
            .map_err(|error| format!("read budget account {acct}: {error}"))?,
        None => None,
    };
    let billing_kind = req.billing_kind_override.clone().unwrap_or_else(|| {
        account_summary.as_ref().map_or(
            BillingKind::Subscription { pool_id: None },
            parse_account_billing,
        )
    });
    let account_status = account_summary
        .as_ref()
        .map_or(AccountStatus::Active {}, parse_account_status);
    let budget = account_budget_verification(account_summary.as_ref());
    let pricing = resolve_pricing(store, &billing_kind, model.as_deref())?;
    let mission_daily_spent_micro_usd = match req.mission_id {
        Some(mid) => store
            .mission_daily_spent_micro_usd(mid, day_start_ms)
            .map_err(|error| format!("read mission {mid} daily spend: {error}"))?,
        None => 0,
    };
    let (grant, missing_grant_reason) =
        load_grant_for_request(store, req, account_id.as_deref(), model.as_deref())?;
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

fn record_audit(
    store: &PostgresStore,
    req: &DispatchRequest,
    meta: AuditMeta<'_>,
) -> Result<i64, String> {
    let policy_json = serde_json::to_value(meta.effective_policy)
        .map_err(|error| format!("encode effective policy: {error}"))?;
    let rec = DispatchAuditRecord {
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
        model: meta.model,
        account_id: meta.account_id,
        billing_kind: meta.billing_kind.as_str().to_string(),
        grant_id: meta.grant_id,
        reservation_id: meta.reservation_id,
        max_spend_micro_usd: meta.max_spend_micro_usd,
        effective_policy: policy_json,
        evidence: meta.evidence,
    };
    store
        .dispatch_audit_record(&rec)
        .map_err(|error| format!("record dispatch audit: {error}"))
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
    let Some(acct_id) = ctx.account_id.clone() else {
        let msg = "paid dispatch requires a verified budget account_id";
        let audit_id = record_audit(
            store,
            req,
            AuditMeta {
                decision: "deny",
                code: AdmissionReasonCode::UnverifiableBudget {}.as_str(),
                reason: msg,
                model: ctx.model.clone(),
                account_id: None,
                billing_kind: &ctx.billing_kind,
                grant_id: grant_id.map(str::to_string),
                reservation_id: None,
                max_spend_micro_usd: Some(max_spend),
                effective_policy,
                evidence: json!({ "pricing": ctx.pricing, "budget": ctx.budget }),
            },
        )?;
        return Ok(Err(AdmissionGateOutcome::Deny {
            audit_id,
            code: AdmissionReasonCode::UnverifiableBudget {},
            reason: msg.to_string(),
        }));
    };
    let reserve_req = BudgetReserveRequest {
        reservation_id: fresh_id("res"),
        idempotency_key: req.idempotency_key.clone(),
        account_id: acct_id,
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
        .map_err(|error| format!("atomic budget reserve: {error}"))?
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
        } => {
            let mapped = map_reserve_deny_code(&code);
            let audit_id = record_audit(
                store,
                req,
                AuditMeta {
                    decision: "deny",
                    code: mapped.as_str(),
                    reason: &reason,
                    model: ctx.model.clone(),
                    account_id: ctx.account_id.clone(),
                    billing_kind: &ctx.billing_kind,
                    grant_id: grant_id.map(str::to_string),
                    reservation_id: None,
                    max_spend_micro_usd: Some(max_spend),
                    effective_policy,
                    evidence: json!({ "pricing": ctx.pricing, "accounting": accounting }),
                },
            )?;
            Ok(Err(AdmissionGateOutcome::Deny {
                audit_id,
                code: mapped,
                reason,
            }))
        }
    }
}

fn record_blocked(
    store: &PostgresStore,
    req: &DispatchRequest,
    ctx: &ResolvedContext,
    is_wait: bool,
    code: AdmissionReasonCode,
    reason: String,
    effective_policy: &EffectivePolicy,
) -> Result<AdmissionGateOutcome, String> {
    let audit_id = record_audit(
        store,
        req,
        AuditMeta {
            decision: if is_wait { "wait" } else { "deny" },
            code: code.as_str(),
            reason: &reason,
            model: ctx.model.clone(),
            account_id: ctx.account_id.clone(),
            billing_kind: &ctx.billing_kind,
            grant_id: effective_policy.applied_grant_id.clone(),
            reservation_id: None,
            max_spend_micro_usd: req.requested_max_spend_micro_usd,
            effective_policy,
            evidence: json!({ "pricing": ctx.pricing, "budget": ctx.budget }),
        },
    )?;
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

struct AllowedDecision {
    code: AdmissionReasonCode,
    reason: String,
    effective_max_spend_micro_usd: Option<i64>,
    grant_id: Option<String>,
    effective_policy: EffectivePolicy,
}

fn finish_admitted(
    store: &PostgresStore,
    req: &DispatchRequest,
    ctx: ResolvedContext,
    allowed: AllowedDecision,
) -> Result<AdmissionGateOutcome, String> {
    let (reservation_id, evidence) = match allowed.effective_max_spend_micro_usd {
        Some(max_spend) => match reserve_paid_budget(
            store,
            req,
            &ctx,
            &allowed.effective_policy,
            allowed.grant_id.as_deref(),
            max_spend,
        )? {
            Ok((res_id, ev)) => (Some(res_id), ev),
            Err(denied) => return Ok(denied),
        },
        None => (
            None,
            json!({ "pricing": ctx.pricing, "budget": ctx.budget }),
        ),
    };
    let audit_id = record_audit(
        store,
        req,
        AuditMeta {
            decision: "allow",
            code: allowed.code.as_str(),
            reason: &allowed.reason,
            model: ctx.model.clone(),
            account_id: ctx.account_id.clone(),
            billing_kind: &ctx.billing_kind,
            grant_id: allowed.grant_id.clone(),
            reservation_id: reservation_id.clone(),
            max_spend_micro_usd: allowed.effective_max_spend_micro_usd,
            effective_policy: &allowed.effective_policy,
            evidence,
        },
    )?;
    Ok(AdmissionGateOutcome::Admitted(Box::new(AdmittedDispatch {
        audit_id,
        reservation_id,
        grant_id: allowed.grant_id,
        effective_max_spend_micro_usd: allowed.effective_max_spend_micro_usd,
        effective_policy: allowed.effective_policy,
        account_id: ctx.account_id,
        mission_id: req.mission_id,
        task_id: req.task_id,
        session_id: req.session_id.clone(),
        execution_id: req.execution_id.clone(),
        entry: req.entry,
        principal: req.principal.clone(),
        engine: req.engine.clone(),
        model: ctx.model,
        billing_kind: ctx.billing_kind,
        source: req.source.clone(),
        data_zone: req.data_zone.clone(),
        required_permissions: req.required_permissions.clone(),
        external_relay_used: req.external_relay_used,
        run_preference: req.run_preference.clone(),
    })))
}

/// Evaluate policy, locks, grants, pricing, and concurrent budget reservation
/// in one unified gate, persisting a sanitized audit record for every decision.
pub(crate) fn admit_dispatch(
    store: &PostgresStore,
    req: &DispatchRequest,
) -> Result<AdmissionGateOutcome, String> {
    let ctx = resolve_context(store, req)?;
    if let Some(missing) = &ctx.missing_grant_reason {
        let audit_id = record_audit(
            store,
            req,
            AuditMeta {
                decision: "deny",
                code: AdmissionReasonCode::GrantScopeMismatch {}.as_str(),
                reason: missing,
                model: ctx.model,
                account_id: ctx.account_id,
                billing_kind: &ctx.billing_kind,
                grant_id: req.grant_id.clone(),
                reservation_id: None,
                max_spend_micro_usd: req.requested_max_spend_micro_usd,
                effective_policy: &ctx.base_effective,
                evidence: json!({ "missing_explicit_grant": req.grant_id }),
            },
        )?;
        return Ok(AdmissionGateOutcome::Deny {
            audit_id,
            code: AdmissionReasonCode::GrantScopeMismatch {},
            reason: sanitize_text(missing),
        });
    }

    let decision = evaluate_admission(&AdmissionInput {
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
    });

    match decision {
        AdmissionDecision::Wait {
            code,
            reason,
            effective_policy,
        } => record_blocked(store, req, &ctx, true, code, reason, &effective_policy),
        AdmissionDecision::Deny {
            code,
            reason,
            effective_policy,
        } => record_blocked(store, req, &ctx, false, code, reason, &effective_policy),
        AdmissionDecision::Allow {
            code,
            reason,
            effective_max_spend_micro_usd,
            grant_id,
            effective_policy,
        } => finish_admitted(
            store,
            req,
            ctx,
            AllowedDecision {
                code,
                reason,
                effective_max_spend_micro_usd,
                grant_id,
                effective_policy,
            },
        ),
    }
}

/// Cancel an unused paid reservation when dispatch fails BEFORE any outbound call.
pub(crate) fn cancel_before_outbound(store: &PostgresStore, admitted: &AdmittedDispatch) {
    if let Some(res_id) = admitted.reservation_id.as_deref() {
        let _ = store.budget_cancel_before_outbound(res_id);
    }
}

fn record_pre_outbound_block(
    store: &PostgresStore,
    admitted: &AdmittedDispatch,
    decision: &str,
    code: &str,
    reason: &str,
    policy_json: Value,
    stage: &str,
) {
    let _ = store.dispatch_audit_record(&DispatchAuditRecord {
        entry_point: admitted.entry.as_str().to_string(),
        decision: decision.to_string(),
        reason_code: code.to_string(),
        reason_text: reason.to_string(),
        mission_id: admitted.mission_id,
        task_id: admitted.task_id,
        session_id: admitted.session_id.clone(),
        execution_id: admitted.execution_id.clone(),
        principal: admitted.principal.clone(),
        engine: admitted.engine.clone(),
        model: admitted.model.clone(),
        account_id: admitted.account_id.clone(),
        billing_kind: admitted.billing_kind.as_str().to_string(),
        grant_id: admitted.grant_id.clone(),
        reservation_id: admitted.reservation_id.clone(),
        max_spend_micro_usd: admitted.effective_max_spend_micro_usd,
        effective_policy: policy_json,
        evidence: json!({ "stage": stage }),
    });
}

fn revalidate_before_outbound(
    store: &PostgresStore,
    admitted: &AdmittedDispatch,
) -> Result<(), String> {
    let now_ms = store
        .db_now_ms()
        .map_err(|error| format!("re-validate clock: {error}"))?;
    let (global_policy, project_policy, _) = store
        .dispatch_policies_for_mission(admitted.mission_id)
        .map_err(|error| format!("re-validate policies: {error}"))?;
    let account_summary = match admitted.account_id.as_deref() {
        Some(acct) => store
            .budget_account_summary(acct)
            .map_err(|error| format!("re-validate account {acct}: {error}"))?,
        None => None,
    };
    let mut check_grant = match admitted.grant_id.as_deref() {
        Some(gid) => store
            .dispatch_grant_get(gid)
            .map_err(|error| format!("re-validate grant {gid}: {error}"))?,
        None => None,
    };
    if let Some(g) = check_grant.as_mut() {
        g.uses_consumed = g.uses_consumed.saturating_sub(1);
    }
    let pricing = resolve_pricing(store, &admitted.billing_kind, admitted.model.as_deref())?;
    let mut check_budget = account_budget_verification(account_summary.as_ref());
    if let (
        BudgetVerification::Verified {
            in_flight_reserved_micro_usd,
            ..
        },
        Some(own_hold),
    ) = (&mut check_budget, admitted.effective_max_spend_micro_usd)
    {
        *in_flight_reserved_micro_usd = in_flight_reserved_micro_usd.saturating_sub(own_hold);
    }
    let day_start_ms = now_ms - now_ms.rem_euclid(DAY_MS);
    let mission_daily_spent_micro_usd = match admitted.mission_id {
        Some(mid) => store
            .mission_daily_spent_micro_usd(mid, day_start_ms)
            .map_err(|error| format!("re-validate mission {mid} daily spend: {error}"))?
            .saturating_sub(admitted.effective_max_spend_micro_usd.unwrap_or(0)),
        None => 0,
    };
    let recheck = evaluate_admission(&AdmissionInput {
        entry: admitted.entry,
        now_ms,
        mission_id: admitted.mission_id,
        task_id: admitted.task_id,
        engine: admitted.engine.clone(),
        model: admitted.model.clone(),
        account_id: admitted.account_id.clone(),
        source: admitted.source.clone(),
        data_zone: admitted.data_zone.clone(),
        required_permissions: admitted.required_permissions.clone(),
        external_relay_used: admitted.external_relay_used,
        billing_kind: admitted.billing_kind.clone(),
        candidate_availability: CandidateAvailability::Available {},
        account_status: account_summary
            .as_ref()
            .map_or(AccountStatus::Active {}, parse_account_status),
        pricing,
        budget: check_budget,
        mission_daily_spent_micro_usd,
        requested_max_spend_micro_usd: admitted.effective_max_spend_micro_usd,
        global_policy,
        project_policy,
        run_preference: admitted.run_preference.clone(),
        grant: check_grant,
    });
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

/// Re-validate live policies, grant revocation, and account status immediately
/// before firing an outbound call. If blocked mid-flight, cancels any
/// un-dispatched reservation, writes a sanitized deny audit row, and invokes
/// `call` ZERO times. After `call` runs, settles receipt or holds timeout as
/// committed unconfirmed spend (never releasing early).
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
        match store
            .budget_mark_outbound(res_id)
            .map_err(|error| format!("mark outbound {res_id}: {error}"))?
        {
            OutboundMarkOutcome::Ready { .. } => {}
            OutboundMarkOutcome::Blocked { code, reason, .. } => {
                let policy_json =
                    serde_json::to_value(&admitted.effective_policy).unwrap_or(json!({}));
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
    }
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
                    .map_err(|error| format!("settle reservation {res_id}: {error}"))?;
            }
            Ok(output)
        }
        Ok(OutboundOutcome::TimedOut { reason }) => {
            if let Some(res_id) = admitted.reservation_id.as_deref() {
                let _ = store.budget_timeout(res_id);
            }
            Err(format!(
                "outbound timed out (unconfirmed spend held committed): {}",
                sanitize_text(&reason)
            ))
        }
        Err(error) => {
            if let Some(res_id) = admitted.reservation_id.as_deref() {
                let _ = store.budget_timeout(res_id);
            }
            Err(sanitize_text(&error))
        }
    }
}

/// Gate a local dispatcher order before submitting it to the command queue.
/// Returns `Ok(None)` for control-only orders (stop, discard, supervisor digest).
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
    let mission_id = task_row.map(|t| t.mission_id);
    let source = task_row.and_then(|t| {
        t.contract
            .as_ref()
            .map(|c| c.contract.source.as_str().to_string())
    });
    let (engine, model) = match &order.action {
        CommandAction::Start {
            engine,
            model,
            model_label,
            ..
        } => (
            engine.clone(),
            model_label
                .clone()
                .or_else(|| model.map(|m| m.as_str().to_string())),
        ),
        CommandAction::Resume { model, .. } => (
            task_row
                .and_then(|t| t.preset_engine.clone())
                .unwrap_or_else(|| spawn_core::driver::DEFAULT.to_string()),
            task_row
                .and_then(|t| t.preset_model_label.clone())
                .or_else(|| model.map(|m| m.as_str().to_string())),
        ),
        _ => (
            task_row
                .and_then(|t| t.preset_engine.clone())
                .unwrap_or_else(|| spawn_core::driver::DEFAULT.to_string()),
            task_row
                .and_then(|t| t.preset_model_label.clone())
                .or_else(|| task_row.map(|t| t.model.as_str().to_string())),
        ),
    };
    let entry = if task_row.is_some_and(|t| t.revisions > 0) || order.key.contains("-retry-") {
        DispatchEntry::Redispatch {}
    } else {
        DispatchEntry::Initial {}
    };
    let req = DispatchRequest {
        entry,
        mission_id,
        task_id,
        session_id: Some(order.session_id.clone()),
        execution_id: None,
        principal: "spawn-dispatch".to_string(),
        engine,
        model,
        account_id: None,
        source,
        data_zone: Some("local".to_string()),
        required_permissions: BTreeSet::new(),
        external_relay_used: ExternalRelayPolicy::Forbidden {},
        billing_kind_override: None,
        candidate_availability: CandidateAvailability::Available {},
        requested_max_spend_micro_usd: None,
        run_preference: PolicyLayer::default(),
        grant_id: None,
        idempotency_key: format!("local:{}", order.key),
        reservation_ttl_ms: DEFAULT_RESERVATION_TTL_MS,
    };
    match admit_dispatch(store, &req)? {
        AdmissionGateOutcome::Admitted(admitted) => Ok(Some(*admitted)),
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
            "admission blocked ({}, audit #{audit_id}): {reason}",
            code.as_str()
        )),
    }
}

/// Gate a remote agent dispatch (`spawn task remote`, auto-placement, auto-redispatch,
/// or dead-letter restart) before enqueueing `spawn_task_delivered_remote`.
pub(crate) fn admit_remote_dispatch(
    store: &PostgresStore,
    ctx: &RemoteDispatchContext<'_>,
) -> Result<AdmittedDispatch, String> {
    let mut perms = BTreeSet::new();
    perms.insert("remote_node".to_string());
    let req = DispatchRequest {
        entry: ctx.entry,
        mission_id: Some(ctx.mission_id),
        task_id: Some(ctx.task_id),
        session_id: Some(ctx.session_id.to_string()),
        execution_id: Some(format!("exec_{}", ctx.job_id)),
        principal: match ctx.entry {
            DispatchEntry::Automation {} | DispatchEntry::Redispatch {} => {
                "spawn-integrate".to_string()
            }
            _ => "owner".to_string(),
        },
        engine: ctx.engine.to_string(),
        model: ctx.model.map(str::to_string),
        account_id: None,
        source: Some(ctx.source.to_string()),
        data_zone: Some("remote".to_string()),
        required_permissions: perms,
        external_relay_used: ExternalRelayPolicy::Forbidden {},
        billing_kind_override: None,
        candidate_availability: CandidateAvailability::Available {},
        requested_max_spend_micro_usd: None,
        run_preference: PolicyLayer::default(),
        grant_id: None,
        idempotency_key: format!("remote:{}", ctx.job_id),
        reservation_ttl_ms: DEFAULT_RESERVATION_TTL_MS,
    };
    match admit_dispatch(store, &req)? {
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
            "task {} blocked by dispatch admission ({}, audit #{audit_id}): {reason}",
            ctx.task_id,
            code.as_str()
        )),
    }
}

/// Gate a recovery revival (`Start` / `Resume`) before submitting to the command queue.
pub(crate) fn admit_revival(
    store: &PostgresStore,
    session_id: &str,
    action: &CommandAction,
) -> Result<Option<AdmittedDispatch>, String> {
    if session_id == crate::supervise::SUPERVISOR_SESSION {
        return Ok(None);
    }
    let (engine, model) = match action {
        CommandAction::Start {
            engine,
            model,
            model_label,
            ..
        } => (
            engine.clone(),
            model_label
                .clone()
                .or_else(|| model.map(|m| m.as_str().to_string())),
        ),
        CommandAction::Resume { model, .. } => (
            spawn_core::driver::DEFAULT.to_string(),
            model.map(|m| m.as_str().to_string()),
        ),
        _ => return Ok(None),
    };
    let (mission_id, task_id, source) = match store
        .session_active_mission_context(session_id)
        .map_err(|error| format!("resolve revival mission context for {session_id}: {error}"))?
    {
        Some((mid, tid, src)) => (Some(mid), Some(tid), src),
        None => (None, None, None),
    };
    let req = DispatchRequest {
        entry: DispatchEntry::Redispatch {},
        mission_id,
        task_id,
        session_id: Some(session_id.to_string()),
        execution_id: None,
        principal: "spawn-recover".to_string(),
        engine,
        model,
        account_id: None,
        source,
        data_zone: Some("local".to_string()),
        required_permissions: BTreeSet::new(),
        external_relay_used: ExternalRelayPolicy::Forbidden {},
        billing_kind_override: None,
        candidate_availability: CandidateAvailability::Available {},
        requested_max_spend_micro_usd: None,
        run_preference: PolicyLayer::default(),
        grant_id: None,
        idempotency_key: fresh_id("revive"),
        reservation_ttl_ms: DEFAULT_RESERVATION_TTL_MS,
    };
    match admit_dispatch(store, &req)? {
        AdmissionGateOutcome::Admitted(admitted) => Ok(Some(*admitted)),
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
            "revival blocked ({}, audit #{audit_id}): {reason}",
            code.as_str()
        )),
    }
}

/// Gate an automatic objective assignment before creating a new task.
pub(crate) fn admit_automation_assignment(
    store: &PostgresStore,
    mission_id: i64,
    source: Option<&str>,
    engine: &str,
    model: Option<&str>,
) -> Result<(), String> {
    let req = DispatchRequest {
        entry: DispatchEntry::Automation {},
        mission_id: Some(mission_id),
        task_id: None,
        session_id: None,
        execution_id: None,
        principal: "spawn-integrate".to_string(),
        engine: engine.to_string(),
        model: model.map(str::to_string),
        account_id: None,
        source: source.map(str::to_string),
        data_zone: None,
        required_permissions: BTreeSet::new(),
        external_relay_used: ExternalRelayPolicy::Forbidden {},
        billing_kind_override: None,
        candidate_availability: CandidateAvailability::Available {},
        requested_max_spend_micro_usd: None,
        run_preference: PolicyLayer::default(),
        grant_id: None,
        idempotency_key: fresh_id("auto"),
        reservation_ttl_ms: DEFAULT_RESERVATION_TTL_MS,
    };
    match admit_dispatch(store, &req)? {
        AdmissionGateOutcome::Admitted(admitted) => {
            // Pre-flight check only; actual execution reserves its own budget at delivery.
            cancel_before_outbound(store, &admitted);
            Ok(())
        }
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
            "automation assignment blocked ({}, audit #{audit_id}): {reason}",
            code.as_str()
        )),
    }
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

fn cmd_grant(rest: &[String]) -> Result<Value, String> {
    let flags = Flags::parse_with_switches(rest, &["allow-paid"])?;
    let store = open_store()?;
    let reason = flags
        .get("reason")
        .ok_or_else(|| format!("--reason is required\n{USAGE}"))?;
    let expires_in_s = parse_optional_i64(&flags, "expires-in")?
        .filter(|&s| s > 0)
        .ok_or_else(|| format!("--expires-in <positive seconds> is required\n{USAGE}"))?;
    let grant_id = flags.get("grant-id").unwrap_or_else(|| fresh_id("grant"));
    let now_ms = store.db_now_ms().map_err(|error| error.to_string())?;
    let expires_at_ms = now_ms.saturating_add(expires_in_s.saturating_mul(1000));
    let max_uses = flags
        .get("max-uses")
        .map(|raw| {
            raw.trim()
                .parse::<i32>()
                .map_err(|_| format!("--max-uses must be >= 1, not {raw:?}"))
        })
        .transpose()?
        .unwrap_or(1);
    let entry_points = flags.get("entries").map(|raw| {
        raw.split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect::<BTreeSet<_>>()
    });
    let scope = GrantScope {
        mission_id: parse_optional_i64(&flags, "mission")?,
        task_id: parse_optional_i64(&flags, "task")?,
        account_id: flags.get("account"),
        model: flags.get("model"),
        entry_points,
    };
    let mut relaxation: GrantRelaxation = match flags.get("relax-json") {
        Some(raw) => {
            serde_json::from_str(&raw).map_err(|error| format!("invalid --relax-json: {error}"))?
        }
        None => GrantRelaxation::default(),
    };
    if flags.switch("allow-paid") {
        relaxation.billing = Some(BillingPermission::PaidAllowed {});
    }
    if let Some(max_usd) = parse_optional_usd_micro(&flags, "max-usd")? {
        relaxation.max_run_micro_usd = Some(max_usd);
    }
    let issued_by = flags
        .get("issued-by")
        .unwrap_or_else(|| "owner".to_string());
    let grant = store
        .dispatch_grant_issue(&GrantIssueParams {
            grant_id: &grant_id,
            issued_by: &issued_by,
            reason: &reason,
            scope: &scope,
            relaxation: &relaxation,
            max_uses,
            expires_at_ms,
        })
        .map_err(|error| error.to_string())?;
    serde_json::to_value(&grant).map_err(|error| error.to_string())
}

fn parse_csv_set(raw: Option<String>) -> BTreeSet<String> {
    raw.map(|value| {
        value
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    })
    .unwrap_or_default()
}

fn parse_dispatch_entry(raw: Option<&str>) -> Result<DispatchEntry, String> {
    match raw.unwrap_or("initial") {
        "initial" => Ok(DispatchEntry::Initial {}),
        "redispatch" => Ok(DispatchEntry::Redispatch {}),
        "fallback" => Ok(DispatchEntry::Fallback {}),
        "automation" => Ok(DispatchEntry::Automation {}),
        other => Err(format!(
            "--entry must be initial|redispatch|fallback|automation, not {other:?}"
        )),
    }
}

fn parse_billing_override(raw: Option<&str>) -> Result<Option<BillingKind>, String> {
    match raw {
        None => Ok(None),
        Some("subscription") => Ok(Some(BillingKind::Subscription { pool_id: None })),
        Some("paid") => Ok(Some(BillingKind::Paid {})),
        Some("free") => Ok(Some(BillingKind::Free {})),
        Some(other) => Err(format!(
            "--billing must be subscription|paid|free, not {other:?}"
        )),
    }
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
    let mut child = match Command::new("curl")
        .args([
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
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            return Ok(OutboundOutcome::TimedOut {
                reason: format!("outbound curl spawn error: {error}"),
            });
        }
    };
    if let Some(mut stdin) = child.stdin.take()
        && let Err(error) = stdin.write_all(body.as_bytes())
    {
        return Ok(OutboundOutcome::TimedOut {
            reason: format!("outbound write error: {error}"),
        });
    }
    let output = match child.wait_with_output() {
        Ok(out) => out,
        Err(error) => {
            return Ok(OutboundOutcome::TimedOut {
                reason: format!("outbound wait error: {error}"),
            });
        }
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Ok(OutboundOutcome::TimedOut {
            reason: format!(
                "outbound request failed ({}): {}",
                output.status,
                sanitize_text(stderr.trim())
            ),
        });
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let (resp_body, code_str) = stdout.rsplit_once('\n').unwrap_or(("", stdout.trim()));
    let status = code_str.trim().parse::<u16>().unwrap_or(0);
    if !(200..300).contains(&status) {
        return Ok(OutboundOutcome::TimedOut {
            reason: format!("outbound endpoint returned HTTP {status}"),
        });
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
    let run_preference: PolicyLayer = match flags.get("run-policy") {
        Some(raw) => {
            serde_json::from_str(&raw).map_err(|error| format!("invalid --run-policy: {error}"))?
        }
        None => PolicyLayer::default(),
    };
    let candidate_availability = if flags.switch("unavailable") {
        CandidateAvailability::Unavailable {
            reason: flags
                .get("unavailable-reason")
                .unwrap_or_else(|| "locked candidate unavailable".to_string()),
        }
    } else {
        CandidateAvailability::Available {}
    };
    Ok(DispatchRequest {
        entry: parse_dispatch_entry(flags.get("entry").as_deref())?,
        mission_id: parse_optional_i64(flags, "mission")?,
        task_id: parse_optional_i64(flags, "task")?,
        session_id: flags.get("session"),
        execution_id: flags.get("execution"),
        principal: flags
            .get("principal")
            .unwrap_or_else(|| "owner".to_string()),
        engine: flags.get("engine").unwrap_or_else(|| "claude".to_string()),
        model: flags.get("model"),
        account_id: flags.get("account"),
        source: flags.get("source"),
        data_zone: flags.get("data-zone"),
        required_permissions: parse_csv_set(flags.get("permissions")),
        external_relay_used: if flags.switch("external-relay") {
            ExternalRelayPolicy::Allowed {}
        } else {
            ExternalRelayPolicy::Forbidden {}
        },
        billing_kind_override: parse_billing_override(flags.get("billing").as_deref())?,
        candidate_availability,
        requested_max_spend_micro_usd: parse_optional_usd_micro(flags, "max-usd")?,
        run_preference,
        grant_id: flags.get("grant"),
        idempotency_key: flags
            .get("idempotency-key")
            .unwrap_or_else(|| fresh_id("cli")),
        reservation_ttl_ms: parse_optional_i64(flags, "ttl-ms")?
            .filter(|&ms| ms > 0)
            .unwrap_or(DEFAULT_RESERVATION_TTL_MS),
    })
}

fn cmd_dispatch(rest: &[String]) -> Result<(i32, Value), String> {
    let flags = Flags::parse_with_switches(rest, &["external-relay", "unavailable"])?;
    let store = open_store()?;
    let req = build_cli_dispatch_request(&flags)?;
    let outcome = admit_dispatch(&store, &req)?;
    match outcome {
        AdmissionGateOutcome::Wait {
            audit_id,
            code,
            reason,
        } => Ok((
            2,
            json!({
                "decision": "wait",
                "audit_id": audit_id,
                "reason_code": code.as_str(),
                "reason": reason,
            }),
        )),
        AdmissionGateOutcome::Deny {
            audit_id,
            code,
            reason,
        } => Ok((
            2,
            json!({
                "decision": "deny",
                "audit_id": audit_id,
                "reason_code": code.as_str(),
                "reason": reason,
            }),
        )),
        AdmissionGateOutcome::Admitted(admitted) => {
            if let Some(url) = flags.get("outbound-url") {
                let timeout_ms = parse_optional_i64(&flags, "timeout-ms")?
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(5_000);
                let payload = json!({
                    "audit_id": admitted.audit_id,
                    "reservation_id": admitted.reservation_id,
                    "grant_id": admitted.grant_id,
                    "mission_id": admitted.mission_id,
                    "task_id": admitted.task_id,
                    "account_id": admitted.account_id,
                    "engine": admitted.engine,
                    "model": admitted.model,
                    "max_spend_micro_usd": admitted.effective_max_spend_micro_usd,
                    "idempotency_key": req.idempotency_key,
                });
                match execute_outbound_guarded(&store, &admitted, |_| {
                    post_outbound_json(&url, &payload, timeout_ms)
                }) {
                    Ok(outbound) => Ok((
                        0,
                        json!({
                            "decision": "allow",
                            "audit_id": admitted.audit_id,
                            "reservation_id": admitted.reservation_id,
                            "grant_id": admitted.grant_id,
                            "account_id": admitted.account_id,
                            "effective_max_spend_micro_usd": admitted.effective_max_spend_micro_usd,
                            "outbound": outbound,
                        }),
                    )),
                    Err(blocked) => Ok((
                        2,
                        json!({
                            "decision": "deny",
                            "audit_id": admitted.audit_id,
                            "reservation_id": admitted.reservation_id,
                            "reason": sanitize_text(&blocked),
                        }),
                    )),
                }
            } else {
                cancel_before_outbound(&store, &admitted);
                Ok((
                    0,
                    json!({
                        "decision": "allow",
                        "dry_run": true,
                        "audit_id": admitted.audit_id,
                        "grant_id": admitted.grant_id,
                        "account_id": admitted.account_id,
                        "effective_max_spend_micro_usd": admitted.effective_max_spend_micro_usd,
                        "effective_policy": admitted.effective_policy,
                    }),
                ))
            }
        }
    }
}

fn cmd_account(rest: &[String]) -> Result<Value, String> {
    let Some((sub, tail)) = rest.split_first() else {
        return Err(USAGE.to_string());
    };
    let flags = Flags::parse_with_switches(tail, &["verified"])?;
    let store = open_store()?;
    let account_id = flags
        .get("id")
        .ok_or_else(|| format!("--id <account> is required\n{USAGE}"))?;
    match sub.as_str() {
        "set" => {
            let provider = flags
                .get("provider")
                .ok_or_else(|| format!("--provider is required\n{USAGE}"))?;
            let billing_kind = flags
                .get("billing")
                .ok_or_else(|| format!("--billing subscription|paid|free is required\n{USAGE}"))?;
            let status = flags.get("status").unwrap_or_else(|| "active".to_string());
            let status_reason = flags.get("status-reason");
            let budget_micro_usd = parse_optional_usd_micro(&flags, "budget-usd")?;
            let pool_id = flags.get("pool");
            let summary = store
                .budget_account_upsert(&BudgetAccountUpsert {
                    account_id: &account_id,
                    provider: &provider,
                    billing_kind: &billing_kind,
                    status: &status,
                    status_reason: status_reason.as_deref(),
                    budget_micro_usd,
                    budget_verified: flags.switch("verified"),
                    pool_id: pool_id.as_deref(),
                })
                .map_err(|error| error.to_string())?;
            serde_json::to_value(&summary).map_err(|error| error.to_string())
        }
        "show" => {
            let summary = store
                .budget_account_summary(&account_id)
                .map_err(|error| error.to_string())?;
            serde_json::to_value(&summary).map_err(|error| error.to_string())
        }
        other => Err(format!("unknown policy account command {other:?}\n{USAGE}")),
    }
}

/// CLI entrypoint for `spawn policy ...`.
pub(crate) fn command(args: &[String]) -> Result<i32, String> {
    let Some((sub, rest)) = args.split_first() else {
        return Err(USAGE.to_string());
    };
    let value = match sub.as_str() {
        "show" => {
            let flags = Flags::parse(rest)?;
            let store = open_store()?;
            store
                .dispatch_policy_snapshot(parse_optional_i64(&flags, "mission")?)
                .map_err(|error| error.to_string())?
        }
        "set" => {
            let flags = Flags::parse(rest)?;
            let store = open_store()?;
            let scope_kind = flags
                .get("scope")
                .ok_or_else(|| format!("--scope global|project is required\n{USAGE}"))?;
            let scope_id = match scope_kind.as_str() {
                "global" => "default".to_string(),
                "project" => flags.get("mission").ok_or_else(|| {
                    format!("--mission N is required for --scope project\n{USAGE}")
                })?,
                other => return Err(format!("--scope must be global or project, not {other:?}")),
            };
            let raw_json = flags
                .get("json")
                .ok_or_else(|| format!("--json <policy-json> is required\n{USAGE}"))?;
            let policy: PolicyLayer = serde_json::from_str(&raw_json)
                .map_err(|error| format!("invalid --json policy: {error}"))?;
            store
                .dispatch_policy_set(&scope_kind, &scope_id, &policy, "owner")
                .map_err(|error| error.to_string())?
        }
        "grant" => cmd_grant(rest)?,
        "revoke" => {
            let flags = Flags::parse(rest)?;
            let store = open_store()?;
            let grant_id = flags
                .get("grant")
                .ok_or_else(|| format!("--grant <id> is required\n{USAGE}"))?;
            let reason = flags.get("reason").unwrap_or_default();
            let grant = store
                .dispatch_grant_revoke(&grant_id, "owner", &reason)
                .map_err(|error| error.to_string())?;
            serde_json::to_value(&grant).map_err(|error| error.to_string())?
        }
        "account" => cmd_account(rest)?,
        "dispatch" => {
            let (code, value) = cmd_dispatch(rest)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_string())
            );
            return Ok(code);
        }
        "reconcile" => {
            let store = open_store()?;
            store
                .budget_reconcile()
                .map_err(|error| error.to_string())?
        }
        "audit" => {
            let flags = Flags::parse(rest)?;
            let store = open_store()?;
            let entries = store
                .dispatch_audit_list(
                    parse_optional_i64(&flags, "mission")?,
                    parse_optional_i64(&flags, "task")?,
                    parse_optional_i64(&flags, "limit")?.unwrap_or(50),
                )
                .map_err(|error| error.to_string())?;
            json!({ "count": entries.len(), "entries": entries })
        }
        other => return Err(format!("unknown policy command {other:?}\n{USAGE}")),
    };
    println!(
        "{}",
        serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_string())
    );
    Ok(0)
}

#[cfg(test)]
#[path = "admission_tests.rs"]
mod tests;
