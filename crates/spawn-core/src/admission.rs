//! Unified dispatch admission policy engine (#734).
//!
//! Evaluates policy precedence and intersection across three layers
//! (`global default -> project policy -> per-run preference`), validates
//! explicit authorized relaxation grants (scope, expiry, revocation, use cap),
//! enforces model/account locks, forbids automatic fallback to paid usage when
//! pricing is unknown, budget is unverifiable, or maximum spend is unbounded,
//! and sanitizes all audit text and JSON payloads via [`crate::redact::redact`].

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

impl DispatchEntry {
    /// Wire/SQL name for this entry point.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Initial {} => "initial",
            Self::Redispatch {} => "redispatch",
            Self::Fallback {} => "fallback",
            Self::Automation {} => "automation",
        }
    }

    /// Parse a wire/SQL entry point name.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "initial" => Some(Self::Initial {}),
            "redispatch" => Some(Self::Redispatch {}),
            "fallback" => Some(Self::Fallback {}),
            "automation" => Some(Self::Automation {}),
            _ => None,
        }
    }
}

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
///
/// Preferences (`preferred_*`) override along `global -> project -> per-run`.
/// Constraints (permissions, locks, data boundaries, spend caps) ALWAYS intersect.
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
/// and strict constraint intersection (plus any validated relaxation grant).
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
}

impl AdmissionReasonCode {
    /// Stable snake_case SQL/wire code string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Allowed {} => "allowed",
            Self::LockedCandidateUnavailable {} => "locked_candidate_unavailable",
            Self::ConflictingLock {} => "conflicting_lock",
            Self::ModelLocked {} => "model_locked",
            Self::AccountLocked {} => "account_locked",
            Self::EngineNotAllowed {} => "engine_not_allowed",
            Self::ModelNotAllowed {} => "model_not_allowed",
            Self::AccountNotAllowed {} => "account_not_allowed",
            Self::PermissionDenied {} => "permission_denied",
            Self::SourceBoundaryDenied {} => "source_boundary_denied",
            Self::DataZoneDenied {} => "data_zone_denied",
            Self::ExternalRelayDenied {} => "external_relay_denied",
            Self::AccountRevoked {} => "account_revoked",
            Self::AccountUnavailable {} => "account_unavailable",
            Self::CandidateUnavailable {} => "candidate_unavailable",
            Self::PaidNotAuthorized {} => "paid_not_authorized",
            Self::AutoPaidFallbackForbidden {} => "auto_paid_fallback_forbidden",
            Self::UnknownPricing {} => "unknown_pricing",
            Self::UnverifiableBudget {} => "unverifiable_budget",
            Self::UnboundedMaxSpend {} => "unbounded_max_spend",
            Self::ExceedsRunCap {} => "exceeds_run_cap",
            Self::ExceedsProjectDailyCap {} => "exceeds_project_daily_cap",
            Self::InsufficientBudget {} => "insufficient_budget",
            Self::GrantUnauthorizedIssuer {} => "grant_unauthorized_issuer",
            Self::GrantRevoked {} => "grant_revoked",
            Self::GrantExpired {} => "grant_expired",
            Self::GrantExhausted {} => "grant_exhausted",
            Self::GrantScopeMismatch {} => "grant_scope_mismatch",
        }
    }
}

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
    match value {
        Value::String(text) => *text = redact(text),
        Value::Array(items) => {
            for item in items {
                sanitize_audit_value(item);
            }
        }
        Value::Object(map) => {
            for entry in map.values_mut() {
                sanitize_audit_value(entry);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn intersect_sets(
    a: Option<&BTreeSet<String>>,
    b: Option<&BTreeSet<String>>,
) -> Option<BTreeSet<String>> {
    match (a, b) {
        (None, None) => None,
        (Some(set), None) | (None, Some(set)) => Some(set.clone()),
        (Some(left), Some(right)) => Some(left.intersection(right).cloned().collect()),
    }
}

fn intersect_three_sets(
    global: Option<&BTreeSet<String>>,
    project: Option<&BTreeSet<String>>,
    run: Option<&BTreeSet<String>>,
) -> Option<BTreeSet<String>> {
    let gp = intersect_sets(global, project);
    intersect_sets(gp.as_ref(), run)
}

fn min_opt(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

fn min_three(a: Option<i64>, b: Option<i64>, c: Option<i64>) -> Option<i64> {
    min_opt(min_opt(a, b), c)
}

fn intersect_lock(
    kind: &str,
    global: Option<&str>,
    project: Option<&str>,
    run: Option<&str>,
) -> (Option<String>, Option<String>) {
    let mut locked: Option<&str> = None;
    for candidate in [global, project, run].into_iter().flatten() {
        let trimmed = candidate.trim();
        if trimmed.is_empty() {
            continue;
        }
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
    field(layers[2])
        .clone()
        .or_else(|| field(layers[1]).clone())
        .or_else(|| field(layers[0]).clone())
}

fn intersect_layer_sets(
    layers: [&PolicyLayer; 3],
    field: impl Fn(&PolicyLayer) -> &Option<BTreeSet<String>>,
) -> Option<BTreeSet<String>> {
    intersect_three_sets(
        field(layers[0]).as_ref(),
        field(layers[1]).as_ref(),
        field(layers[2]).as_ref(),
    )
}

/// Resolve base precedence and intersection across global, project, and per-run layers
/// (without applying any relaxation grant).
#[must_use]
pub fn resolve_base_policy(
    global: &PolicyLayer,
    project: &PolicyLayer,
    run: &PolicyLayer,
) -> EffectivePolicy {
    let layers = [global, project, run];
    let billing = [global.billing, project.billing, run.billing]
        .into_iter()
        .flatten()
        .fold(
            global
                .billing
                .unwrap_or(BillingPermission::SubscriptionOnly {}),
            BillingPermission::intersect,
        );
    let external_relay = [
        global.external_relay,
        project.external_relay,
        run.external_relay,
    ]
    .into_iter()
    .flatten()
    .fold(
        global
            .external_relay
            .unwrap_or(ExternalRelayPolicy::Allowed {}),
        ExternalRelayPolicy::intersect,
    );
    let (locked_model, model_lock_conflict) = intersect_lock(
        "model",
        global.locked_model.as_deref(),
        project.locked_model.as_deref(),
        run.locked_model.as_deref(),
    );
    let (locked_account, account_lock_conflict) = intersect_lock(
        "account",
        global.locked_account.as_deref(),
        project.locked_account.as_deref(),
        run.locked_account.as_deref(),
    );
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
        max_run_micro_usd: min_three(
            global.max_run_micro_usd,
            project.max_run_micro_usd,
            run.max_run_micro_usd,
        ),
        max_project_daily_micro_usd: min_three(
            global.max_project_daily_micro_usd,
            project.max_project_daily_micro_usd,
            run.max_project_daily_micro_usd,
        ),
        max_account_micro_usd: min_three(
            global.max_account_micro_usd,
            project.max_account_micro_usd,
            run.max_account_micro_usd,
        ),
        applied_grant_id: None,
    }
}

fn validate_grant(
    grant: &RelaxationGrant,
    input: &AdmissionInput,
) -> Result<(), (AdmissionReasonCode, String)> {
    if !is_authorized_grant_issuer(&grant.issued_by) {
        return Err((
            AdmissionReasonCode::GrantUnauthorizedIssuer {},
            format!(
                "grant {} issuer '{}' is not authorized to relax dispatch policy",
                grant.grant_id,
                sanitize_text(&grant.issued_by)
            ),
        ));
    }
    if grant.revoked_at_ms.is_some() {
        return Err((
            AdmissionReasonCode::GrantRevoked {},
            format!("grant {} has been revoked", grant.grant_id),
        ));
    }
    if input.now_ms >= grant.expires_at_ms {
        return Err((
            AdmissionReasonCode::GrantExpired {},
            format!(
                "grant {} expired at {}",
                grant.grant_id, grant.expires_at_ms
            ),
        ));
    }
    if grant.uses_consumed >= grant.max_uses {
        return Err((
            AdmissionReasonCode::GrantExhausted {},
            format!(
                "grant {} exhausted ({}/{})",
                grant.grant_id, grant.uses_consumed, grant.max_uses
            ),
        ));
    }
    if let Some(scope_mission) = grant.scope.mission_id
        && input.mission_id != Some(scope_mission)
    {
        return Err((
            AdmissionReasonCode::GrantScopeMismatch {},
            format!(
                "grant {} is scoped to mission #{scope_mission}, not {:?}",
                grant.grant_id, input.mission_id
            ),
        ));
    }
    if let Some(scope_task) = grant.scope.task_id
        && input.task_id != Some(scope_task)
    {
        return Err((
            AdmissionReasonCode::GrantScopeMismatch {},
            format!(
                "grant {} is scoped to task #{scope_task}, not {:?}",
                grant.grant_id, input.task_id
            ),
        ));
    }
    if let Some(scope_account) = grant.scope.account_id.as_deref()
        && input.account_id.as_deref() != Some(scope_account)
    {
        return Err((
            AdmissionReasonCode::GrantScopeMismatch {},
            format!(
                "grant {} is scoped to account {scope_account}, not {:?}",
                grant.grant_id, input.account_id
            ),
        ));
    }
    if let Some(scope_model) = grant.scope.model.as_deref()
        && input.model.as_deref() != Some(scope_model)
    {
        return Err((
            AdmissionReasonCode::GrantScopeMismatch {},
            format!(
                "grant {} is scoped to model {scope_model}, not {:?}",
                grant.grant_id, input.model
            ),
        ));
    }
    if let Some(entries) = &grant.scope.entry_points
        && !entries.contains(input.entry.as_str())
    {
        return Err((
            AdmissionReasonCode::GrantScopeMismatch {},
            format!(
                "grant {} does not authorize entry point {}",
                grant.grant_id,
                input.entry.as_str()
            ),
        ));
    }
    Ok(())
}

fn apply_grant(effective: &mut EffectivePolicy, grant: &RelaxationGrant) {
    if let Some(billing) = grant.relaxation.billing {
        effective.billing = billing;
    }
    if let Some(cap) = grant.relaxation.max_run_micro_usd {
        effective.max_run_micro_usd = Some(cap);
    }
    if let Some(relay) = grant.relaxation.external_relay {
        effective.external_relay = relay;
    }
    if !grant.relaxation.extra_models.is_empty()
        && let Some(allowed) = effective.allowed_models.as_mut()
    {
        allowed.extend(grant.relaxation.extra_models.iter().cloned());
    }
    if !grant.relaxation.extra_accounts.is_empty()
        && let Some(allowed) = effective.allowed_accounts.as_mut()
    {
        allowed.extend(grant.relaxation.extra_accounts.iter().cloned());
    }
    if !grant.relaxation.extra_permissions.is_empty()
        && let Some(allowed) = effective.allowed_permissions.as_mut()
    {
        allowed.extend(grant.relaxation.extra_permissions.iter().cloned());
    }
    if !grant.relaxation.extra_data_zones.is_empty()
        && let Some(allowed) = effective.allowed_data_zones.as_mut()
    {
        allowed.extend(grant.relaxation.extra_data_zones.iter().cloned());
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
    if let Some(conflict) = &effective.model_lock_conflict {
        return Some(deny(
            AdmissionReasonCode::ConflictingLock {},
            conflict,
            effective.clone(),
        ));
    }
    if let Some(conflict) = &effective.account_lock_conflict {
        return Some(deny(
            AdmissionReasonCode::ConflictingLock {},
            conflict,
            effective.clone(),
        ));
    }
    if let Some(locked_model) = effective.locked_model.as_deref()
        && input.model.as_deref() != Some(locked_model)
    {
        return Some(deny(
            AdmissionReasonCode::ModelLocked {},
            &format!(
                "model is locked to {locked_model}; refusing candidate {:?}",
                input.model
            ),
            effective.clone(),
        ));
    }
    if let Some(locked_account) = effective.locked_account.as_deref()
        && input.account_id.as_deref() != Some(locked_account)
    {
        return Some(deny(
            AdmissionReasonCode::AccountLocked {},
            &format!(
                "account is locked to {locked_account}; refusing candidate {:?}",
                input.account_id
            ),
            effective.clone(),
        ));
    }
    let has_lock = effective.locked_model.is_some() || effective.locked_account.is_some();
    if let CandidateAvailability::Unavailable { reason } = &input.candidate_availability {
        if has_lock {
            return Some(wait(
                AdmissionReasonCode::LockedCandidateUnavailable {},
                &format!(
                    "locked candidate (model={:?}, account={:?}) is unavailable: {reason}; waiting \
                     without fallback",
                    effective.locked_model, effective.locked_account
                ),
                effective.clone(),
            ));
        }
        return Some(deny(
            AdmissionReasonCode::CandidateUnavailable {},
            &format!("candidate is unavailable: {reason}"),
            effective.clone(),
        ));
    }
    match &input.account_status {
        AccountStatus::Active {} => None,
        AccountStatus::Revoked { reason } => Some(deny(
            AdmissionReasonCode::AccountRevoked {},
            &format!(
                "account {:?} is revoked: {reason}",
                input.account_id.as_deref().unwrap_or("default")
            ),
            effective.clone(),
        )),
        AccountStatus::Expired { reason } | AccountStatus::Unavailable { reason } => {
            if effective.locked_account.is_some() {
                Some(wait(
                    AdmissionReasonCode::LockedCandidateUnavailable {},
                    &format!(
                        "locked account {:?} is unavailable: {reason}; waiting without fallback",
                        effective.locked_account
                    ),
                    effective.clone(),
                ))
            } else {
                Some(deny(
                    AdmissionReasonCode::AccountUnavailable {},
                    &format!(
                        "account {:?} is unavailable: {reason}",
                        input.account_id.as_deref().unwrap_or("default")
                    ),
                    effective.clone(),
                ))
            }
        }
    }
}

fn check_boundaries(
    input: &AdmissionInput,
    effective: &EffectivePolicy,
) -> Option<AdmissionDecision> {
    if let Some(engines) = &effective.allowed_engines
        && !engines.contains(&input.engine)
    {
        return Some(deny(
            AdmissionReasonCode::EngineNotAllowed {},
            &format!("engine '{}' is not in allowed engines", input.engine),
            effective.clone(),
        ));
    }
    if let Some(models) = &effective.allowed_models {
        let allowed = input.model.as_deref().is_some_and(|m| models.contains(m));
        if !allowed {
            return Some(deny(
                AdmissionReasonCode::ModelNotAllowed {},
                &format!("model {:?} is not in allowed models", input.model),
                effective.clone(),
            ));
        }
    }
    if let Some(accounts) = &effective.allowed_accounts {
        let allowed = input
            .account_id
            .as_deref()
            .is_some_and(|a| accounts.contains(a));
        if !allowed {
            return Some(deny(
                AdmissionReasonCode::AccountNotAllowed {},
                &format!("account {:?} is not in allowed accounts", input.account_id),
                effective.clone(),
            ));
        }
    }
    if let Some(allowed_perms) = &effective.allowed_permissions {
        for perm in &input.required_permissions {
            if !allowed_perms.contains(perm) {
                return Some(deny(
                    AdmissionReasonCode::PermissionDenied {},
                    &format!("permission '{perm}' is excluded by intersected policy"),
                    effective.clone(),
                ));
            }
        }
    }
    if let Some(sources) = &effective.allowed_sources {
        let ok = input.source.as_deref().is_some_and(|s| sources.contains(s));
        if !ok {
            return Some(deny(
                AdmissionReasonCode::SourceBoundaryDenied {},
                &format!(
                    "source {:?} is outside allowed source boundary",
                    input.source
                ),
                effective.clone(),
            ));
        }
    }
    if let Some(zones) = &effective.allowed_data_zones {
        let ok = input
            .data_zone
            .as_deref()
            .is_some_and(|z| zones.contains(z));
        if !ok {
            return Some(deny(
                AdmissionReasonCode::DataZoneDenied {},
                &format!(
                    "data zone {:?} is outside allowed data boundary",
                    input.data_zone
                ),
                effective.clone(),
            ));
        }
    }
    if matches!(input.external_relay_used, ExternalRelayPolicy::Allowed {})
        && matches!(effective.external_relay, ExternalRelayPolicy::Forbidden {})
    {
        return Some(deny(
            AdmissionReasonCode::ExternalRelayDenied {},
            "external relay usage is forbidden by policy intersection",
            effective.clone(),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    fn base_input() -> AdmissionInput {
        AdmissionInput {
            entry: DispatchEntry::Initial {},
            now_ms: 10_000,
            mission_id: Some(7),
            task_id: Some(42),
            engine: "claude".to_string(),
            model: Some("claude-sonnet-4-6".to_string()),
            account_id: Some("acct-sub-1".to_string()),
            source: Some("repo/app".to_string()),
            data_zone: Some("cn-internal".to_string()),
            required_permissions: set(&["read", "write"]),
            external_relay_used: ExternalRelayPolicy::Forbidden {},
            billing_kind: BillingKind::Subscription {
                pool_id: Some("pool-a".to_string()),
            },
            candidate_availability: CandidateAvailability::Available {},
            account_status: AccountStatus::Active {},
            pricing: PricingStatus::SubscriptionOrFree {},
            budget: BudgetVerification::Verified {
                budget_micro_usd: MICRO_USD_PER_USD,
                spent_micro_usd: 0,
                committed_micro_usd: 0,
                in_flight_reserved_micro_usd: 0,
            },
            mission_daily_spent_micro_usd: 0,
            requested_max_spend_micro_usd: None,
            global_policy: PolicyLayer::default(),
            project_policy: PolicyLayer::default(),
            run_preference: PolicyLayer::default(),
            grant: None,
        }
    }

    #[test]
    fn precedence_overrides_preferences_and_intersects_constraints() {
        let global = PolicyLayer {
            preferred_engine: Some("claude".into()),
            preferred_model: Some("m-global".into()),
            preferred_account: Some("acct-global".into()),
            billing: Some(BillingPermission::PaidAllowed {}),
            allowed_permissions: Some(set(&["read", "write", "network"])),
            allowed_data_zones: Some(set(&["cn-internal", "us-east"])),
            max_run_micro_usd: Some(1_000_000),
            ..PolicyLayer::default()
        };
        let project = PolicyLayer {
            preferred_model: Some("m-project".into()),
            billing: Some(BillingPermission::SubscriptionOnly {}),
            allowed_permissions: Some(set(&["read", "write"])),
            allowed_data_zones: Some(set(&["cn-internal"])),
            max_run_micro_usd: Some(500_000),
            ..PolicyLayer::default()
        };
        let run = PolicyLayer {
            preferred_model: Some("m-run".into()),
            billing: Some(BillingPermission::PaidAllowed {}), // cannot widen!
            allowed_permissions: Some(set(&["read", "write", "network"])), // cannot widen!
            allowed_data_zones: Some(set(&["cn-internal", "us-east"])), // cannot widen!
            max_run_micro_usd: Some(2_000_000),               // cannot widen!
            ..PolicyLayer::default()
        };
        let eff = resolve_base_policy(&global, &project, &run);
        assert_eq!(eff.preferred_engine.as_deref(), Some("claude"));
        assert_eq!(eff.preferred_model.as_deref(), Some("m-run"));
        assert_eq!(eff.preferred_account.as_deref(), Some("acct-global"));
        assert_eq!(eff.billing, BillingPermission::SubscriptionOnly {});
        assert_eq!(eff.allowed_permissions, Some(set(&["read", "write"])));
        assert_eq!(eff.allowed_data_zones, Some(set(&["cn-internal"])));
        assert_eq!(eff.max_run_micro_usd, Some(500_000));
    }

    #[test]
    fn locked_model_or_account_waits_with_explanation_when_unavailable() {
        let mut input = base_input();
        input.project_policy.locked_model = Some("claude-sonnet-4-6".into());
        input.candidate_availability = CandidateAvailability::Unavailable {
            reason: "rate limited until 12:00Z".into(),
        };
        let decision = evaluate_admission(&input);
        assert_eq!(decision.kind_str(), "wait");
        assert_eq!(
            decision.code(),
            AdmissionReasonCode::LockedCandidateUnavailable {}
        );
        assert!(decision.reason().contains("rate limited"));
    }

    #[test]
    fn paid_guards_reject_unknown_pricing_unverifiable_budget_unbounded_spend_and_fallback() {
        let mut input = base_input();
        input.billing_kind = BillingKind::Paid {};
        input.global_policy.billing = Some(BillingPermission::PaidAllowed {});
        input.project_policy.billing = Some(BillingPermission::PaidAllowed {});
        input.requested_max_spend_micro_usd = Some(300_000);

        // Unknown pricing -> deny
        input.pricing = PricingStatus::Unknown {
            model: "mystery-model".into(),
        };
        assert_eq!(
            evaluate_admission(&input).code(),
            AdmissionReasonCode::UnknownPricing {}
        );

        // Unverifiable budget -> deny
        input.pricing = PricingStatus::Known {
            model: "claude-sonnet-4-6".into(),
        };
        input.budget = BudgetVerification::Unverifiable {
            reason: "no verified balance".into(),
        };
        assert_eq!(
            evaluate_admission(&input).code(),
            AdmissionReasonCode::UnverifiableBudget {}
        );

        // Unbounded max spend -> deny
        input.budget = BudgetVerification::Verified {
            budget_micro_usd: MICRO_USD_PER_USD,
            spent_micro_usd: 0,
            committed_micro_usd: 0,
            in_flight_reserved_micro_usd: 0,
        };
        input.requested_max_spend_micro_usd = None;
        assert_eq!(
            evaluate_admission(&input).code(),
            AdmissionReasonCode::UnboundedMaxSpend {}
        );

        // Automatic fallback to paid -> deny without explicit fallback grant
        input.requested_max_spend_micro_usd = Some(300_000);
        input.entry = DispatchEntry::Fallback {};
        assert_eq!(
            evaluate_admission(&input).code(),
            AdmissionReasonCode::AutoPaidFallbackForbidden {}
        );
    }

    #[test]
    fn relaxation_grant_checks_issuer_expiry_revocation_uses_and_scope() {
        let mut input = base_input();
        input.billing_kind = BillingKind::Paid {};
        input.pricing = PricingStatus::Known {
            model: "claude-sonnet-4-6".into(),
        };
        input.requested_max_spend_micro_usd = Some(300_000);

        let valid_grant = RelaxationGrant {
            grant_id: "g-1".into(),
            issued_by: "owner".into(),
            reason: "one-time paid approval".into(),
            scope: GrantScope {
                mission_id: Some(7),
                task_id: Some(42),
                account_id: Some("acct-sub-1".into()),
                model: Some("claude-sonnet-4-6".into()),
                entry_points: Some(set(&["initial"])),
            },
            relaxation: GrantRelaxation {
                billing: Some(BillingPermission::PaidAllowed {}),
                max_run_micro_usd: Some(300_000),
                ..GrantRelaxation::default()
            },
            max_uses: 1,
            uses_consumed: 0,
            created_at_ms: 1_000,
            expires_at_ms: 20_000,
            revoked_at_ms: None,
            revoked_by: None,
        };

        input.grant = Some(valid_grant.clone());
        assert_eq!(
            evaluate_admission(&input).code(),
            AdmissionReasonCode::Allowed {}
        );

        // Unauthorized issuer
        let mut bad_issuer = valid_grant.clone();
        bad_issuer.issued_by = "supervisor".into();
        input.grant = Some(bad_issuer);
        assert_eq!(
            evaluate_admission(&input).code(),
            AdmissionReasonCode::GrantUnauthorizedIssuer {}
        );

        // Revoked
        let mut revoked = valid_grant.clone();
        revoked.revoked_at_ms = Some(5_000);
        input.grant = Some(revoked);
        assert_eq!(
            evaluate_admission(&input).code(),
            AdmissionReasonCode::GrantRevoked {}
        );

        // Expired
        let mut expired = valid_grant.clone();
        expired.expires_at_ms = 9_999;
        input.grant = Some(expired);
        assert_eq!(
            evaluate_admission(&input).code(),
            AdmissionReasonCode::GrantExpired {}
        );

        // Exhausted
        let mut exhausted = valid_grant;
        exhausted.uses_consumed = 1;
        input.grant = Some(exhausted);
        assert_eq!(
            evaluate_admission(&input).code(),
            AdmissionReasonCode::GrantExhausted {}
        );
    }

    #[test]
    fn audit_sanitization_redacts_secrets() {
        let mut val = serde_json::json!({
            "reason": "Bearer secret-token-123456 failed with sk-ant-api03-abcdef1234567890",
            "nested": ["postgres://user:supersecret@db:5432/spawn"]
        });
        sanitize_audit_value(&mut val);
        let text = val.to_string();
        assert!(!text.contains("secret-token-123456"));
        assert!(!text.contains("supersecret"));
        assert!(!text.contains("sk-ant-api03-abcdef1234567890"));
    }
}
