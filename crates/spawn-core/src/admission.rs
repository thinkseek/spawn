//! Unified dispatch admission policy engine (#734).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::redact::redact;

/// One US dollar expressed in integer microdollars (`1 USD = 1_000_000 micro_usd`).
pub const MICRO_USD_PER_USD: i64 = 1_000_000;

const MICRO_USD_PER_USD_F64: f64 = 1_000_000.0;
const MAX_EXACT_F64_INT: f64 = 9_007_199_254_740_991.0;

/// Convert a non-negative finite USD amount to integer microdollars.
pub fn usd_to_micro_usd(usd: f64) -> Result<i64, String> {
    if !usd.is_finite() || usd < 0.0 {
        return Err(format!("USD amount must be finite and >= 0, got {usd}"));
    }
    let scaled = (usd * MICRO_USD_PER_USD_F64).round();
    if !scaled.is_finite() || !(0.0..=MAX_EXACT_F64_INT).contains(&scaled) {
        return Err(format!("USD amount {usd} overflows microdollars"));
    }
    #[allow(clippy::cast_possible_truncation)]
    Ok(scaled as i64)
}

/// Format integer microdollars as `$X.XXXXXX` (trimmed to at least 2 decimals).
#[must_use]
pub fn format_micro_usd(micro_usd: i64) -> String {
    let sign = if micro_usd < 0 { "-" } else { "" };
    let abs = micro_usd.unsigned_abs();
    let whole = abs / 1_000_000;
    let frac = abs % 1_000_000;
    let frac_str = format!("{frac:06}");
    let trimmed = frac_str.trim_end_matches('0');
    let frac_display = if trimmed.len() < 2 {
        &frac_str[..2]
    } else {
        trimmed
    };
    format!("{sign}${whole}.{frac_display}")
}

/// Which dispatch entry point requested admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DispatchEntry {
    /// Initial task delivery or first execution start.
    Initial {},
    /// Retry, restart, or revision re-dispatch.
    Redispatch {},
    /// Fallback or degradation to another candidate/provider.
    Fallback {},
    /// Unattended background automation (objectives, schedules, auto-placement).
    Automation {},
}

impl_str_enum!(DispatchEntry, braced_parse_ci {
    Initial => "initial",
    Redispatch => "redispatch",
    Fallback => "fallback",
    Automation => "automation",
});

/// Billing permission enforced by a policy layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BillingPermission {
    /// Only subscription or explicitly free usage is allowed.
    SubscriptionOnly {},
    /// Metered paid usage is allowed when pricing, budget, and spend cap verify.
    PaidAllowed {},
}

impl BillingPermission {
    /// Strict intersection: `SubscriptionOnly` always dominates `PaidAllowed`.
    #[must_use]
    pub const fn intersect(self, other: Self) -> Self {
        match (self, other) {
            (Self::PaidAllowed {}, Self::PaidAllowed {}) => Self::PaidAllowed {},
            _ => Self::SubscriptionOnly {},
        }
    }
}

/// Whether external relay endpoints are permitted inside the data boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ExternalRelayPolicy {
    /// External relays are forbidden.
    Forbidden {},
    /// External relays are allowed.
    Allowed {},
}

impl ExternalRelayPolicy {
    /// Strict intersection: `Forbidden` always dominates `Allowed`.
    #[must_use]
    pub const fn intersect(self, other: Self) -> Self {
        match (self, other) {
            (Self::Allowed {}, Self::Allowed {}) => Self::Allowed {},
            _ => Self::Forbidden {},
        }
    }
}

/// Billing mode of a candidate account/model execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BillingKind {
    /// Covered by a subscription account (optionally belonging to a shared pool).
    Subscription {
        /// Shared quota pool identifier, when applicable.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pool_id: Option<String>,
    },
    /// Explicitly zero-cost local or free tier usage.
    Free {},
    /// Metered pay-per-use call requiring pricing, verifiable budget, and reservation.
    Paid {},
}

impl BillingKind {
    /// Wire/SQL name for this billing kind.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Subscription { .. } => "subscription",
            Self::Free {} => "free",
            Self::Paid {} => "paid",
        }
    }
}

/// Availability of the selected candidate engine/model on target hosts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CandidateAvailability {
    /// Candidate is ready to accept dispatch.
    Available {},
    /// Candidate cannot run right now; `reason` explains why.
    Unavailable {
        /// Human-readable unavailability reason.
        reason: String,
    },
}

/// Live authorization status of an account or subscription lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AccountStatus {
    /// Account is active and usable.
    Active {},
    /// Account authorization was explicitly revoked.
    Revoked {
        /// Revocation explanation.
        reason: String,
    },
    /// Account credentials or lease expired.
    Expired {
        /// Expiration explanation.
        reason: String,
    },
    /// Account is transiently unavailable (rate-limited, offline, Keep unreachable).
    Unavailable {
        /// Unavailability explanation.
        reason: String,
    },
}

/// Pricing verification state for the requested model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PricingStatus {
    /// Model has verified rates in `spawn_model_prices` / price catalog.
    Known {
        /// Resolved model identifier.
        model: String,
    },
    /// Execution does not incur metered API charges.
    SubscriptionOrFree {},
    /// Model has no known pricing rates; paid execution must be refused.
    Unknown {
        /// Unpriced model identifier.
        model: String,
    },
}

/// Budget verification snapshot for the candidate account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BudgetVerification {
    /// Account budget and accounting buckets were read from the authoritative ledger.
    Verified {
        /// Total account budget ceiling in microdollars.
        budget_micro_usd: i64,
        /// Confirmed spend in microdollars.
        spent_micro_usd: i64,
        /// Unconfirmed timed-out spend held committed in microdollars.
        committed_micro_usd: i64,
        /// Active in-flight reservations in microdollars.
        in_flight_reserved_micro_usd: i64,
    },
    /// Budget cannot be verified (missing account, unverified balance, or read failure).
    Unverifiable {
        /// Why budget could not be verified.
        reason: String,
    },
}

impl BudgetVerification {
    /// Remaining unencumbered budget in microdollars, clamped to `>= 0`.
    #[must_use]
    pub fn available_micro_usd(&self) -> Option<i64> {
        match self {
            Self::Verified {
                budget_micro_usd,
                spent_micro_usd,
                committed_micro_usd,
                in_flight_reserved_micro_usd,
            } => {
                let encumbered = spent_micro_usd
                    .saturating_add(*committed_micro_usd)
                    .saturating_add(*in_flight_reserved_micro_usd);
                Some(budget_micro_usd.saturating_sub(encumbered).max(0))
            }
            Self::Unverifiable { .. } => None,
        }
    }
}

/// One layer of admission policy (global default, project policy, or per-run preference).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyLayer {
    /// Preferred execution engine (overridable by more specific layers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_engine: Option<String>,
    /// Preferred model identifier (overridable by more specific layers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_model: Option<String>,
    /// Preferred account identifier (overridable by more specific layers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_account: Option<String>,
    /// Billing permission (intersects: `SubscriptionOnly` wins).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing: Option<BillingPermission>,
    /// Hard model lock; when unavailable, explain reason and wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked_model: Option<String>,
    /// Hard account lock; when unavailable, explain reason and wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked_account: Option<String>,
    /// Allowed engine set (intersects across layers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_engines: Option<BTreeSet<String>>,
    /// Allowed model set (intersects across layers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_models: Option<BTreeSet<String>>,
    /// Allowed account set (intersects across layers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_accounts: Option<BTreeSet<String>>,
    /// Allowed capability permissions (intersects across layers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_permissions: Option<BTreeSet<String>>,
    /// Allowed repository/source boundaries (intersects across layers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_sources: Option<BTreeSet<String>>,
    /// Allowed data zones/regions (intersects across layers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_data_zones: Option<BTreeSet<String>>,
    /// External relay policy (intersects: `Forbidden` wins).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_relay: Option<ExternalRelayPolicy>,
    /// Maximum spend per dispatch run in microdollars (intersects by `min`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_run_micro_usd: Option<i64>,
    /// Maximum daily project spend in microdollars (intersects by `min`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_project_daily_micro_usd: Option<i64>,
    /// Maximum account spend cap in microdollars (intersects by `min`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_account_micro_usd: Option<i64>,
}

/// Scope restricting where a [`RelaxationGrant`] may be applied.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantScope {
    /// Mission/project id this grant is scoped to (`None` = any mission).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mission_id: Option<i64>,
    /// Task id this grant is scoped to (`None` = any task).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<i64>,
    /// Account id this grant is scoped to (`None` = any account).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// Model id this grant is scoped to (`None` = any model).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Entry points (`initial`, `redispatch`, `fallback`, `automation`) allowed by this grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_points: Option<BTreeSet<String>>,
}

/// Explicit relaxations authorized by a [`RelaxationGrant`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantRelaxation {
    /// Optional billing relaxation (e.g. `PaidAllowed {}`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing: Option<BillingPermission>,
    /// Explicit per-run spend ceiling in microdollars authorized by this grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_run_micro_usd: Option<i64>,
    /// Extra models permitted for this grant.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub extra_models: BTreeSet<String>,
    /// Extra accounts permitted for this grant.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub extra_accounts: BTreeSet<String>,
    /// Extra permissions permitted for this grant.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub extra_permissions: BTreeSet<String>,
    /// Extra data zones permitted for this grant.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub extra_data_zones: BTreeSet<String>,
    /// Optional external relay relaxation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_relay: Option<ExternalRelayPolicy>,
}

/// Explicit authorized one-time (or bounded) policy relaxation grant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelaxationGrant {
    /// Unique grant identifier.
    pub grant_id: String,
    /// Principal that issued the grant (must satisfy [`is_authorized_grant_issuer`]).
    pub issued_by: String,
    /// Sanitized operator reason for the grant.
    pub reason: String,
    /// Scope where the grant is valid.
    pub scope: GrantScope,
    /// Specific relaxations granted.
    pub relaxation: GrantRelaxation,
    /// Maximum times this grant may be consumed (default 1 for one-time relaxation).
    pub max_uses: i32,
    /// Number of times already consumed.
    pub uses_consumed: i32,
    /// Creation time in Unix milliseconds.
    pub created_at_ms: i64,
    /// Mandatory expiry time in Unix milliseconds.
    pub expires_at_ms: i64,
    /// Revocation time in Unix milliseconds, when revoked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at_ms: Option<i64>,
    /// Principal that revoked the grant, when revoked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_by: Option<String>,
}

/// Resolved policy after applying precedence (`global -> project -> per-run`)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectivePolicy {
    /// Resolved preferred engine (`per-run -> project -> global`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_engine: Option<String>,
    /// Resolved preferred model (`per-run -> project -> global`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_model: Option<String>,
    /// Resolved preferred account (`per-run -> project -> global`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_account: Option<String>,
    /// Effective billing permission (default `SubscriptionOnly`).
    pub billing: BillingPermission,
    /// Effective locked model, if any layer locked it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked_model: Option<String>,
    /// Effective locked account, if any layer locked it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked_account: Option<String>,
    /// Conflict detail if two layers locked different models.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_lock_conflict: Option<String>,
    /// Conflict detail if two layers locked different accounts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_lock_conflict: Option<String>,
    /// Intersected allowed engines (`None` = unconstrained).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_engines: Option<BTreeSet<String>>,
    /// Intersected allowed models (`None` = unconstrained).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_models: Option<BTreeSet<String>>,
    /// Intersected allowed accounts (`None` = unconstrained).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_accounts: Option<BTreeSet<String>>,
    /// Intersected allowed permissions (`None` = unconstrained).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_permissions: Option<BTreeSet<String>>,
    /// Intersected allowed sources (`None` = unconstrained).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_sources: Option<BTreeSet<String>>,
    /// Intersected allowed data zones (`None` = unconstrained).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_data_zones: Option<BTreeSet<String>>,
    /// Intersected external relay policy.
    pub external_relay: ExternalRelayPolicy,
    /// Intersected max spend per run in microdollars.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_run_micro_usd: Option<i64>,
    /// Intersected daily project spend cap in microdollars.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_project_daily_micro_usd: Option<i64>,
    /// Intersected account budget cap in microdollars.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_account_micro_usd: Option<i64>,
    /// Grant applied to produce this effective policy, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_grant_id: Option<String>,
}

/// Complete input to the pure admission evaluator.
#[derive(Debug, Clone)]
pub struct AdmissionInput {
    /// Entry point requesting dispatch.
    pub entry: DispatchEntry,
    /// Current evaluation time in Unix milliseconds.
    pub now_ms: i64,
    /// Mission/project identifier, if applicable.
    pub mission_id: Option<i64>,
    /// Task identifier, if applicable.
    pub task_id: Option<i64>,
    /// Candidate engine identifier.
    pub engine: String,
    /// Candidate model identifier, if resolved.
    pub model: Option<String>,
    /// Candidate account identifier, if resolved.
    pub account_id: Option<String>,
    /// Repository/source boundary of the dispatch.
    pub source: Option<String>,
    /// Data zone of the target execution environment.
    pub data_zone: Option<String>,
    /// Capability permissions required by this run.
    pub required_permissions: BTreeSet<String>,
    /// Whether this dispatch routes through an external relay.
    pub external_relay_used: ExternalRelayPolicy,
    /// Billing mode of the candidate execution.
    pub billing_kind: BillingKind,
    /// Availability of the candidate engine/model.
    pub candidate_availability: CandidateAvailability,
    /// Live status of the candidate account.
    pub account_status: AccountStatus,
    /// Pricing verification state for the candidate model.
    pub pricing: PricingStatus,
    /// Live account budget verification snapshot.
    pub budget: BudgetVerification,
    /// Mission spend already recorded today (UTC) in microdollars.
    pub mission_daily_spent_micro_usd: i64,
    /// Estimated maximum spend for this run in microdollars.
    pub requested_max_spend_micro_usd: Option<i64>,
    /// Global default policy layer.
    pub global_policy: PolicyLayer,
    /// Project/mission policy layer.
    pub project_policy: PolicyLayer,
    /// Per-run preference layer.
    pub run_preference: PolicyLayer,
    /// Explicit relaxation grant presented for this run, if any.
    pub grant: Option<RelaxationGrant>,
}

/// Machine-readable reason code for every admission verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum AdmissionReasonCode {
    /// Dispatch admitted.
    Allowed {},
    /// Locked model or account is currently unavailable; wait without fallback.
    LockedCandidateUnavailable {},
    /// Policy layers declared mutually incompatible locks.
    ConflictingLock {},
    /// Candidate model does not match the locked model.
    ModelLocked {},
    /// Candidate account does not match the locked account.
    AccountLocked {},
    /// Engine is outside the intersected allowed engine set.
    EngineNotAllowed {},
    /// Model is outside the intersected allowed model set.
    ModelNotAllowed {},
    /// Account is outside the intersected allowed account set.
    AccountNotAllowed {},
    /// Required permission is outside the intersected permission set.
    PermissionDenied {},
    /// Source repository is outside the intersected source boundary.
    SourceBoundaryDenied {},
    /// Target data zone is outside the intersected data boundary.
    DataZoneDenied {},
    /// External relay usage is forbidden by policy intersection.
    ExternalRelayDenied {},
    /// Target account authorization was revoked.
    AccountRevoked {},
    /// Target account is expired or unavailable.
    AccountUnavailable {},
    /// Candidate engine/model is unavailable.
    CandidateUnavailable {},
    /// Paid usage requested under subscription-only policy without valid grant.
    PaidNotAuthorized {},
    /// Automatic fallback to paid usage is forbidden without explicit fallback grant.
    AutoPaidFallbackForbidden {},
    /// Candidate paid model has unknown pricing rates.
    UnknownPricing {},
    /// Account budget cannot be verified.
    UnverifiableBudget {},
    /// Paid dispatch lacks a finite positive maximum spend bound.
    UnboundedMaxSpend {},
    /// Requested maximum spend exceeds the effective per-run spend cap.
    ExceedsRunCap {},
    /// Dispatch would exceed the intersected project daily spend cap.
    ExceedsProjectDailyCap {},
    /// Account lacks sufficient unencumbered budget.
    InsufficientBudget {},
    /// Grant was not issued by an authorized principal.
    GrantUnauthorizedIssuer {},
    /// Grant was revoked before dispatch.
    GrantRevoked {},
    /// Grant has expired.
    GrantExpired {},
    /// Grant has already exhausted its allowed uses.
    GrantExhausted {},
    /// Grant scope does not match this dispatch request.
    GrantScopeMismatch {},
    /// Idempotency key is already bound to another account or grant.
    IdempotencyKeyConflict {},
}

impl_str_enum!(AdmissionReasonCode, braced_as_str {
    Allowed => "allowed",
    LockedCandidateUnavailable => "locked_candidate_unavailable",
    ConflictingLock => "conflicting_lock",
    ModelLocked => "model_locked",
    AccountLocked => "account_locked",
    EngineNotAllowed => "engine_not_allowed",
    ModelNotAllowed => "model_not_allowed",
    AccountNotAllowed => "account_not_allowed",
    PermissionDenied => "permission_denied",
    SourceBoundaryDenied => "source_boundary_denied",
    DataZoneDenied => "data_zone_denied",
    ExternalRelayDenied => "external_relay_denied",
    AccountRevoked => "account_revoked",
    AccountUnavailable => "account_unavailable",
    CandidateUnavailable => "candidate_unavailable",
    PaidNotAuthorized => "paid_not_authorized",
    AutoPaidFallbackForbidden => "auto_paid_fallback_forbidden",
    UnknownPricing => "unknown_pricing",
    UnverifiableBudget => "unverifiable_budget",
    UnboundedMaxSpend => "unbounded_max_spend",
    ExceedsRunCap => "exceeds_run_cap",
    ExceedsProjectDailyCap => "exceeds_project_daily_cap",
    InsufficientBudget => "insufficient_budget",
    GrantUnauthorizedIssuer => "grant_unauthorized_issuer",
    GrantRevoked => "grant_revoked",
    GrantExpired => "grant_expired",
    GrantExhausted => "grant_exhausted",
    GrantScopeMismatch => "grant_scope_mismatch",
    IdempotencyKeyConflict => "idempotency_key_conflict",
});

/// Outcome returned by [`evaluate_admission`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum AdmissionDecision {
    /// Dispatch is admitted.
    Allow {
        /// Reason code (`Allowed`).
        code: AdmissionReasonCode,
        /// Sanitized explanation.
        reason: String,
        /// Bounded maximum spend in microdollars when metered paid execution is admitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effective_max_spend_micro_usd: Option<i64>,
        /// Relaxation grant consumed by this admission, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grant_id: Option<String>,
        /// Resolved effective policy snapshot.
        effective_policy: EffectivePolicy,
    },
    /// Dispatch must wait without falling back to another model/account.
    Wait {
        /// Reason code explaining why it waits.
        code: AdmissionReasonCode,
        /// Sanitized explanation for the user/operator.
        reason: String,
        /// Resolved effective policy snapshot.
        effective_policy: EffectivePolicy,
    },
    /// Dispatch is refused.
    Deny {
        /// Reason code explaining the refusal.
        code: AdmissionReasonCode,
        /// Sanitized explanation for the user/operator.
        reason: String,
        /// Resolved effective policy snapshot.
        effective_policy: EffectivePolicy,
    },
}

impl AdmissionDecision {
    /// Wire/SQL decision label (`allow`, `wait`, or `deny`).
    #[must_use]
    pub const fn kind_str(&self) -> &'static str {
        match self {
            Self::Allow { .. } => "allow",
            Self::Wait { .. } => "wait",
            Self::Deny { .. } => "deny",
        }
    }

    /// Reason code carried by this decision.
    #[must_use]
    pub const fn code(&self) -> AdmissionReasonCode {
        match self {
            Self::Allow { code, .. } | Self::Wait { code, .. } | Self::Deny { code, .. } => *code,
        }
    }

    /// Sanitized human-readable explanation carried by this decision.
    #[must_use]
    pub fn reason(&self) -> &str {
        match self {
            Self::Allow { reason, .. } | Self::Wait { reason, .. } | Self::Deny { reason, .. } => {
                reason
            }
        }
    }

    /// Effective policy snapshot attached to this decision.
    #[must_use]
    pub const fn effective_policy(&self) -> &EffectivePolicy {
        match self {
            Self::Allow {
                effective_policy, ..
            }
            | Self::Wait {
                effective_policy, ..
            }
            | Self::Deny {
                effective_policy, ..
            } => effective_policy,
        }
    }
}

/// Only `owner` and `admin` principals may issue or revoke policy relaxation grants.
#[must_use]
pub fn is_authorized_grant_issuer(principal: &str) -> bool {
    matches!(
        principal.trim().to_ascii_lowercase().as_str(),
        "owner" | "admin"
    )
}

/// Sanitize a single text string for audit storage.
#[must_use]
pub fn sanitize_text(text: &str) -> String {
    redact(text)
}

/// Recursively sanitize every JSON string value for audit storage.
pub fn sanitize_audit_value(value: &mut Value) {
    crate::redact::redact_strings(value);
}

fn intersect_lock(
    kind: &str,
    layers: [&PolicyLayer; 3],
    field: impl Fn(&PolicyLayer) -> Option<&str>,
) -> (Option<String>, Option<String>) {
    let mut locked: Option<&str> = None;
    for trimmed in layers
        .into_iter()
        .filter_map(field)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(prev) = locked {
            if prev != trimmed {
                return (
                    Some(prev.to_string()),
                    Some(format!(
                        "conflicting {kind} locks across policy layers: {prev} vs {trimmed}"
                    )),
                );
            }
        } else {
            locked = Some(trimmed);
        }
    }
    (locked.map(str::to_string), None)
}

fn pick_layer_str(
    layers: [&PolicyLayer; 3],
    field: impl Fn(&PolicyLayer) -> &Option<String>,
) -> Option<String> {
    layers.into_iter().rev().find_map(|l| field(l).clone())
}

fn intersect_layer_sets(
    layers: [&PolicyLayer; 3],
    field: impl Fn(&PolicyLayer) -> &Option<BTreeSet<String>>,
) -> Option<BTreeSet<String>> {
    layers.into_iter().filter_map(|l| field(l).as_ref()).fold(
        None::<BTreeSet<String>>,
        |acc, set| {
            Some(match acc {
                None => set.clone(),
                Some(prev) => prev.intersection(set).cloned().collect(),
            })
        },
    )
}

fn min_layer(
    layers: [&PolicyLayer; 3],
    field: impl Fn(&PolicyLayer) -> Option<i64>,
) -> Option<i64> {
    layers.into_iter().filter_map(field).min()
}

/// Resolve base precedence and intersection across global, project, and per-run layers
#[must_use]
pub fn resolve_base_policy(
    global: &PolicyLayer,
    project: &PolicyLayer,
    run: &PolicyLayer,
) -> EffectivePolicy {
    let layers = [global, project, run];
    let billing = layers.into_iter().filter_map(|l| l.billing).fold(
        global
            .billing
            .unwrap_or(BillingPermission::SubscriptionOnly {}),
        BillingPermission::intersect,
    );
    let external_relay = layers.into_iter().filter_map(|l| l.external_relay).fold(
        global
            .external_relay
            .unwrap_or(ExternalRelayPolicy::Allowed {}),
        ExternalRelayPolicy::intersect,
    );
    let (locked_model, model_lock_conflict) =
        intersect_lock("model", layers, |l| l.locked_model.as_deref());
    let (locked_account, account_lock_conflict) =
        intersect_lock("account", layers, |l| l.locked_account.as_deref());
    EffectivePolicy {
        preferred_engine: pick_layer_str(layers, |l| &l.preferred_engine),
        preferred_model: pick_layer_str(layers, |l| &l.preferred_model),
        preferred_account: pick_layer_str(layers, |l| &l.preferred_account),
        billing,
        locked_model,
        locked_account,
        model_lock_conflict,
        account_lock_conflict,
        allowed_engines: intersect_layer_sets(layers, |l| &l.allowed_engines),
        allowed_models: intersect_layer_sets(layers, |l| &l.allowed_models),
        allowed_accounts: intersect_layer_sets(layers, |l| &l.allowed_accounts),
        allowed_permissions: intersect_layer_sets(layers, |l| &l.allowed_permissions),
        allowed_sources: intersect_layer_sets(layers, |l| &l.allowed_sources),
        allowed_data_zones: intersect_layer_sets(layers, |l| &l.allowed_data_zones),
        external_relay,
        max_run_micro_usd: min_layer(layers, |l| l.max_run_micro_usd),
        max_project_daily_micro_usd: min_layer(layers, |l| l.max_project_daily_micro_usd),
        max_account_micro_usd: min_layer(layers, |l| l.max_account_micro_usd),
        applied_grant_id: None,
    }
}

fn check_scope<T: Copy + PartialEq + std::fmt::Display + std::fmt::Debug>(
    grant_id: &str,
    label: &str,
    scoped: Option<T>,
    actual: Option<T>,
) -> Result<(), (AdmissionReasonCode, String)> {
    if let Some(expected) = scoped
        && actual != Some(expected)
    {
        return Err((
            AdmissionReasonCode::GrantScopeMismatch {},
            format!("grant {grant_id} is scoped to {label}{expected}, not {actual:?}"),
        ));
    }
    Ok(())
}

fn validate_grant(
    grant: &RelaxationGrant,
    input: &AdmissionInput,
) -> Result<(), (AdmissionReasonCode, String)> {
    let id = &grant.grant_id;
    let fail = |c, msg| Err((c, msg));
    if !is_authorized_grant_issuer(&grant.issued_by) {
        return fail(
            AdmissionReasonCode::GrantUnauthorizedIssuer {},
            format!(
                "grant {id} issuer '{}' is not authorized to relax dispatch policy",
                sanitize_text(&grant.issued_by)
            ),
        );
    }
    if grant.revoked_at_ms.is_some() {
        return fail(
            AdmissionReasonCode::GrantRevoked {},
            format!("grant {id} has been revoked"),
        );
    }
    if input.now_ms >= grant.expires_at_ms {
        return fail(
            AdmissionReasonCode::GrantExpired {},
            format!("grant {id} expired at {}", grant.expires_at_ms),
        );
    }
    if grant.uses_consumed >= grant.max_uses {
        return fail(
            AdmissionReasonCode::GrantExhausted {},
            format!(
                "grant {id} exhausted ({}/{})",
                grant.uses_consumed, grant.max_uses
            ),
        );
    }
    check_scope(id, "mission #", grant.scope.mission_id, input.mission_id)?;
    check_scope(id, "task #", grant.scope.task_id, input.task_id)?;
    check_scope(
        id,
        "account ",
        grant.scope.account_id.as_deref(),
        input.account_id.as_deref(),
    )?;
    check_scope(
        id,
        "model ",
        grant.scope.model.as_deref(),
        input.model.as_deref(),
    )?;
    if grant
        .scope
        .entry_points
        .as_ref()
        .is_some_and(|e| !e.contains(input.entry.as_str()))
    {
        return fail(
            AdmissionReasonCode::GrantScopeMismatch {},
            format!(
                "grant {id} does not authorize entry point {}",
                input.entry.as_str()
            ),
        );
    }
    Ok(())
}

fn apply_grant(effective: &mut EffectivePolicy, grant: &RelaxationGrant) {
    let r = &grant.relaxation;
    if let Some(billing) = r.billing {
        effective.billing = billing;
    }
    if let Some(cap) = r.max_run_micro_usd {
        effective.max_run_micro_usd = Some(cap);
    }
    if let Some(relay) = r.external_relay {
        effective.external_relay = relay;
    }
    for (target, extra) in [
        (&mut effective.allowed_models, &r.extra_models),
        (&mut effective.allowed_accounts, &r.extra_accounts),
        (&mut effective.allowed_permissions, &r.extra_permissions),
        (&mut effective.allowed_data_zones, &r.extra_data_zones),
    ] {
        if !extra.is_empty()
            && let Some(allowed) = target.as_mut()
        {
            allowed.extend(extra.iter().cloned());
        }
    }
    effective.applied_grant_id = Some(grant.grant_id.clone());
}

fn deny(
    code: AdmissionReasonCode,
    reason: &str,
    effective_policy: EffectivePolicy,
) -> AdmissionDecision {
    AdmissionDecision::Deny {
        code,
        reason: sanitize_text(reason),
        effective_policy,
    }
}

fn wait(
    code: AdmissionReasonCode,
    reason: &str,
    effective_policy: EffectivePolicy,
) -> AdmissionDecision {
    AdmissionDecision::Wait {
        code,
        reason: sanitize_text(reason),
        effective_policy,
    }
}

fn check_locks_and_availability(
    input: &AdmissionInput,
    effective: &EffectivePolicy,
) -> Option<AdmissionDecision> {
    if let Some(conflict) = [
        &effective.model_lock_conflict,
        &effective.account_lock_conflict,
    ]
    .into_iter()
    .flatten()
    .next()
    {
        return Some(deny(
            AdmissionReasonCode::ConflictingLock {},
            conflict,
            effective.clone(),
        ));
    }
    for (locked, actual, code, label) in [
        (
            effective.locked_model.as_deref(),
            input.model.as_deref(),
            AdmissionReasonCode::ModelLocked {},
            "model",
        ),
        (
            effective.locked_account.as_deref(),
            input.account_id.as_deref(),
            AdmissionReasonCode::AccountLocked {},
            "account",
        ),
    ] {
        if let Some(want) = locked
            && actual != Some(want)
        {
            return Some(deny(
                code,
                &format!("{label} is locked to {want}; refusing candidate {actual:?}"),
                effective.clone(),
            ));
        }
    }
    let has_lock = effective.locked_model.is_some() || effective.locked_account.is_some();
    if let CandidateAvailability::Unavailable { reason } = &input.candidate_availability {
        return Some(if has_lock {
            wait(
                AdmissionReasonCode::LockedCandidateUnavailable {},
                &format!(
                    "locked candidate (model={:?}, account={:?}) is unavailable: {reason}; waiting without fallback",
                    effective.locked_model, effective.locked_account
                ),
                effective.clone(),
            )
        } else {
            deny(
                AdmissionReasonCode::CandidateUnavailable {},
                &format!("candidate is unavailable: {reason}"),
                effective.clone(),
            )
        });
    }
    let acct = input.account_id.as_deref().unwrap_or("default");
    match &input.account_status {
        AccountStatus::Active {} => None,
        AccountStatus::Revoked { reason } => Some(deny(
            AdmissionReasonCode::AccountRevoked {},
            &format!("account {acct:?} is revoked: {reason}"),
            effective.clone(),
        )),
        AccountStatus::Expired { reason } | AccountStatus::Unavailable { reason } => {
            Some(if effective.locked_account.is_some() {
                wait(
                    AdmissionReasonCode::LockedCandidateUnavailable {},
                    &format!(
                        "locked account {:?} is unavailable: {reason}; waiting without fallback",
                        effective.locked_account
                    ),
                    effective.clone(),
                )
            } else {
                deny(
                    AdmissionReasonCode::AccountUnavailable {},
                    &format!("account {acct:?} is unavailable: {reason}"),
                    effective.clone(),
                )
            })
        }
    }
}

fn check_boundaries(input: &AdmissionInput, eff: &EffectivePolicy) -> Option<AdmissionDecision> {
    if eff
        .allowed_engines
        .as_ref()
        .is_some_and(|e| !e.contains(&input.engine))
    {
        return Some(deny(
            AdmissionReasonCode::EngineNotAllowed {},
            &format!("engine '{}' is not in allowed engines", input.engine),
            eff.clone(),
        ));
    }
    for (set, val, code, msg) in [
        (
            &eff.allowed_models,
            &input.model,
            AdmissionReasonCode::ModelNotAllowed {},
            "model {:?} is not in allowed models",
        ),
        (
            &eff.allowed_accounts,
            &input.account_id,
            AdmissionReasonCode::AccountNotAllowed {},
            "account {:?} is not in allowed accounts",
        ),
        (
            &eff.allowed_sources,
            &input.source,
            AdmissionReasonCode::SourceBoundaryDenied {},
            "source {:?} is outside allowed source boundary",
        ),
        (
            &eff.allowed_data_zones,
            &input.data_zone,
            AdmissionReasonCode::DataZoneDenied {},
            "data zone {:?} is outside allowed data boundary",
        ),
    ] {
        if set
            .as_ref()
            .is_some_and(|s| !val.as_deref().is_some_and(|v| s.contains(v)))
        {
            return Some(deny(
                code,
                &msg.replace("{:?}", &format!("{val:?}")),
                eff.clone(),
            ));
        }
    }
    if let Some(perms) = &eff.allowed_permissions
        && let Some(p) = input
            .required_permissions
            .iter()
            .find(|p| !perms.contains(*p))
    {
        return Some(deny(
            AdmissionReasonCode::PermissionDenied {},
            &format!("permission '{p}' is excluded by intersected policy"),
            eff.clone(),
        ));
    }
    if matches!(input.external_relay_used, ExternalRelayPolicy::Allowed {})
        && matches!(eff.external_relay, ExternalRelayPolicy::Forbidden {})
    {
        return Some(deny(
            AdmissionReasonCode::ExternalRelayDenied {},
            "external relay usage is forbidden by policy intersection",
            eff.clone(),
        ));
    }
    None
}

fn resolve_bounded_max_spend(
    requested: Option<i64>,
    cap: Option<i64>,
) -> Result<i64, (AdmissionReasonCode, String)> {
    let max_spend = match (requested, cap) {
        (Some(req), Some(cap)) if req > cap => {
            return Err((
                AdmissionReasonCode::ExceedsRunCap {},
                format!(
                    "requested max spend {} exceeds effective per-run cap {}",
                    format_micro_usd(req),
                    format_micro_usd(cap)
                ),
            ));
        }
        (Some(req), _) => req,
        (None, Some(cap)) => cap,
        (None, None) => {
            return Err((
                AdmissionReasonCode::UnboundedMaxSpend {},
                "paid dispatch has no finite maximum spend bound; refusing unbounded paid run"
                    .to_string(),
            ));
        }
    };
    if max_spend <= 0 {
        return Err((
            AdmissionReasonCode::UnboundedMaxSpend {},
            format!(
                "paid dispatch requires positive maximum spend bound, got {}",
                format_micro_usd(max_spend)
            ),
        ));
    }
    Ok(max_spend)
}

fn check_paid_guards(
    input: &AdmissionInput,
    effective: &EffectivePolicy,
    grant_allows_fallback_paid: bool,
) -> Result<i64, (AdmissionReasonCode, String)> {
    if !matches!(effective.billing, BillingPermission::PaidAllowed {}) {
        return Err((
            AdmissionReasonCode::PaidNotAuthorized {},
            format!(
                "paid execution on entry '{}' is forbidden under subscription-only policy without \
                 an explicit authorized grant",
                input.entry.as_str()
            ),
        ));
    }
    if matches!(input.entry, DispatchEntry::Fallback {}) && !grant_allows_fallback_paid {
        return Err((
            AdmissionReasonCode::AutoPaidFallbackForbidden {},
            "automatic fallback to paid usage is forbidden without an explicit fallback grant"
                .to_string(),
        ));
    }
    if let PricingStatus::Unknown { model } = &input.pricing {
        return Err((
            AdmissionReasonCode::UnknownPricing {},
            format!("model '{model}' has unknown pricing; paid dispatch is forbidden"),
        ));
    }
    let available = match &input.budget {
        BudgetVerification::Unverifiable { reason } => {
            return Err((
                AdmissionReasonCode::UnverifiableBudget {},
                format!("account budget is unverifiable ({reason}); paid dispatch is forbidden"),
            ));
        }
        BudgetVerification::Verified {
            budget_micro_usd,
            spent_micro_usd,
            committed_micro_usd,
            in_flight_reserved_micro_usd,
        } => {
            let capped = effective
                .max_account_micro_usd
                .map_or(*budget_micro_usd, |cap| cap.min(*budget_micro_usd));
            let encumbered = spent_micro_usd
                .saturating_add(*committed_micro_usd)
                .saturating_add(*in_flight_reserved_micro_usd);
            capped.saturating_sub(encumbered).max(0)
        }
    };
    let max_spend = resolve_bounded_max_spend(
        input.requested_max_spend_micro_usd,
        effective.max_run_micro_usd,
    )?;
    if let Some(daily_cap) = effective.max_project_daily_micro_usd
        && input
            .mission_daily_spent_micro_usd
            .saturating_add(max_spend)
            > daily_cap
    {
        return Err((
            AdmissionReasonCode::ExceedsProjectDailyCap {},
            format!(
                "project daily spend {} + requested {} exceeds daily cap {}",
                format_micro_usd(input.mission_daily_spent_micro_usd),
                format_micro_usd(max_spend),
                format_micro_usd(daily_cap)
            ),
        ));
    }
    if max_spend > available {
        return Err((
            AdmissionReasonCode::InsufficientBudget {},
            format!(
                "requested max spend {} exceeds available verified budget {}",
                format_micro_usd(max_spend),
                format_micro_usd(available)
            ),
        ));
    }
    Ok(max_spend)
}

/// Evaluate unified dispatch admission for one dispatch attempt.
#[must_use]
pub fn evaluate_admission(input: &AdmissionInput) -> AdmissionDecision {
    let mut effective = resolve_base_policy(
        &input.global_policy,
        &input.project_policy,
        &input.run_preference,
    );

    let mut grant_allows_fallback_paid = false;
    if let Some(grant) = &input.grant {
        if let Err((code, reason)) = validate_grant(grant, input) {
            return deny(code, &reason, effective);
        }
        grant_allows_fallback_paid = grant.relaxation.billing
            == Some(BillingPermission::PaidAllowed {})
            && grant
                .scope
                .entry_points
                .as_ref()
                .is_some_and(|entries| entries.contains(DispatchEntry::Fallback {}.as_str()));
        apply_grant(&mut effective, grant);
    }

    if let Some(blocked) = check_locks_and_availability(input, &effective) {
        return blocked;
    }
    if let Some(blocked) = check_boundaries(input, &effective) {
        return blocked;
    }

    let effective_max_spend_micro_usd = match &input.billing_kind {
        BillingKind::Paid {} => {
            match check_paid_guards(input, &effective, grant_allows_fallback_paid) {
                Ok(bound) => Some(bound),
                Err((code, reason)) => return deny(code, &reason, effective),
            }
        }
        BillingKind::Subscription { .. } | BillingKind::Free {} => None,
    };

    let grant_id = effective.applied_grant_id.clone();
    let reason = match effective_max_spend_micro_usd {
        Some(bound) => format!(
            "admitted {} paid dispatch on {} ({:?}) bounded at {}",
            input.entry.as_str(),
            input.engine,
            input.model,
            format_micro_usd(bound)
        ),
        None => format!(
            "admitted {} {} dispatch on {} ({:?})",
            input.entry.as_str(),
            input.billing_kind.as_str(),
            input.engine,
            input.model
        ),
    };
    AdmissionDecision::Allow {
        code: AdmissionReasonCode::Allowed {},
        reason: sanitize_text(&reason),
        effective_max_spend_micro_usd,
        grant_id,
        effective_policy: effective,
    }
}
