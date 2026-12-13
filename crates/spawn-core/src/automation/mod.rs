//! Authorized schedules, event triggers, and long-running goals (Issue #740).
//!
//! Pure domain types and decision rules shared by storage (`spawn-postgres`),
//! runtime execution (`spawn-cli`), HTTP API, and Web console:
//! - Cron/interval scheduling with IANA timezones, DST transitions, and misfire
//!   handling (`Skip` vs `CatchUpOnce`).
//! - Deterministic deduplication keys for `(schedule_id, slot)` and
//!   `(source, event_id)`.
//! - Long-running goal guardrails (progress checks, max rounds, spend caps,
//!   wall-clock limits).
//! - Project boundary re-checking on every trigger and strict separation
//!   between paid-usage authorization and outbound-action authorization.
//! - Exactly-once outbound delivery state machine (draft != publish; verify
//!   unknown outcomes before retrying, never double-send).

pub mod schedule;
pub mod tz;

use serde::{Deserialize, Serialize};

pub use schedule::{
    CronExpr, DEFAULT_ON_TIME_GRACE_MS, MisfirePolicy, ScheduledSlot, SlotEvaluation,
    evaluate_cron, evaluate_interval,
};
pub use tz::{CivilDateTime, LocalResolution, TimeZoneSpec, validate_timezone_name};

/// Stop limits for a long-running continuous goal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LongRunLimits {
    /// Maximum rounds permitted before stopping.
    pub max_rounds: u32,
    /// Cumulative spend cap in micro-USD (`1_000_000` = `$1.00`).
    pub max_spend_usd_micros: i64,
    /// Maximum wall-clock runtime in milliseconds since `started_at_ms`.
    pub max_wall_clock_ms: i64,
    /// Minimum interval in milliseconds between progress checks.
    pub progress_check_every_ms: i64,
}

impl LongRunLimits {
    /// Validate that all guardrails are strictly positive.
    pub fn validate(&self) -> Result<(), String> {
        if self.max_rounds == 0 {
            return Err("long_run_limits.max_rounds must be >= 1".to_string());
        }
        if self.max_spend_usd_micros < 0 {
            return Err("long_run_limits.max_spend_usd_micros must be >= 0".to_string());
        }
        if self.max_wall_clock_ms <= 0 {
            return Err("long_run_limits.max_wall_clock_ms must be > 0".to_string());
        }
        if self.progress_check_every_ms <= 0 {
            return Err("long_run_limits.progress_check_every_ms must be > 0".to_string());
        }
        Ok(())
    }
}

/// Trigger definition for an automation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TriggerSpec {
    /// Cron schedule evaluated in an IANA timezone.
    Schedule {
        /// Standard 5-field cron expression.
        cron: String,
        /// IANA timezone name (e.g. `Asia/Shanghai`, `America/New_York`, `UTC`).
        timezone: String,
        /// Policy when downtime spans missed slots.
        misfire: MisfirePolicy,
    },
    /// Fixed UTC interval anchored at `anchor_ms`.
    Interval {
        /// Period between slots in seconds.
        every_secs: u64,
        /// Anchor epoch milliseconds.
        anchor_ms: i64,
        /// Policy when downtime spans missed slots.
        misfire: MisfirePolicy,
    },
    /// Event trigger deduplicated by `(source, event_id)`.
    Event {
        /// Event producer identifier (e.g. `github`, `webhook`, `monitor`).
        source: String,
        /// Event type filter (e.g. `issue.opened`, `alert.fired`, `*`).
        event_type: String,
    },
    /// Continuous goal with periodic progress checks and hard stop bounds.
    LongRunning {
        /// Hard bounds for rounds, spend, wall-clock duration, and check cadence.
        limits: LongRunLimits,
    },
}

impl TriggerSpec {
    /// Short SQL/wire discriminator string.
    pub const fn kind_str(&self) -> &'static str {
        match self {
            Self::Schedule { .. } => "schedule",
            Self::Interval { .. } => "interval",
            Self::Event { .. } => "event",
            Self::LongRunning { .. } => "long_running",
        }
    }

    /// Validate syntax and invariants of this trigger specification.
    pub fn validate(&self, tzif_bytes: Option<&[u8]>) -> Result<(), String> {
        match self {
            Self::Schedule { cron, timezone, .. } => {
                CronExpr::parse(cron)?;
                TimeZoneSpec::resolve(timezone, tzif_bytes)?;
                Ok(())
            }
            Self::Interval { every_secs, .. } => {
                if *every_secs == 0 {
                    return Err("interval every_secs must be >= 1".to_string());
                }
                Ok(())
            }
            Self::Event { source, event_type } => {
                validate_identifier("event source", source)?;
                if event_type.trim().is_empty() || event_type.len() > 128 {
                    return Err("event_type must be 1..=128 bytes".to_string());
                }
                Ok(())
            }
            Self::LongRunning { limits } => limits.validate(),
        }
    }
}

/// Paid-usage authorization (strictly separate from outbound publish authorization).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PaidUsageAuth {
    /// Subscription-only execution; paid API calls are strictly forbidden.
    SubscriptionOnly {},
    /// Explicit paid budget authorization with cap, grant id, and optional expiry.
    Authorized {
        /// Maximum cumulative paid spend in micro-USD.
        max_usd_micros: i64,
        /// Explicit authorization grant identifier.
        grant_id: String,
        /// Optional UTC expiry epoch milliseconds.
        expires_at_ms: Option<i64>,
    },
}

impl PaidUsageAuth {
    /// Validate paid-usage authorization fields.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::SubscriptionOnly {} => Ok(()),
            Self::Authorized {
                max_usd_micros,
                grant_id,
                ..
            } => {
                if *max_usd_micros <= 0 {
                    return Err("paid_auth.max_usd_micros must be > 0".to_string());
                }
                validate_identifier("paid_auth.grant_id", grant_id)
            }
        }
    }
}

/// Outbound delivery authorization (strictly separate from paid-usage authorization).
///
/// Producing a deliverable draft NEVER implies publish authorization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OutboundAuth {
    /// Draft deliverables only; external publishing is strictly forbidden.
    DraftOnly {},
    /// Explicit publish authorization scoped to channel, allowlisted recipients,
    /// grant identifier, and optional expiry.
    PublishAuthorized {
        /// Authorized outbound channel (e.g. `webhook`, `email`, `github_comment`).
        channel: String,
        /// Explicit recipient allowlist (must be non-empty).
        allowed_recipients: Vec<String>,
        /// Explicit outbound authorization grant identifier.
        grant_id: String,
        /// Optional UTC expiry epoch milliseconds.
        expires_at_ms: Option<i64>,
    },
}

impl OutboundAuth {
    /// Validate outbound authorization fields.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::DraftOnly {} => Ok(()),
            Self::PublishAuthorized {
                channel,
                allowed_recipients,
                grant_id,
                ..
            } => {
                validate_identifier("outbound_auth.channel", channel)?;
                validate_identifier("outbound_auth.grant_id", grant_id)?;
                if allowed_recipients.is_empty() {
                    return Err(
                        "outbound_auth.allowed_recipients must not be empty when publish is authorized"
                            .to_string(),
                    );
                }
                for recipient in allowed_recipients {
                    if recipient.trim().is_empty() || recipient.len() > 256 {
                        return Err("invalid recipient in outbound_auth".to_string());
                    }
                }
                Ok(())
            }
        }
    }
}

/// Configured deliverable destination for an automation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DeliveryTarget {
    /// Internal mission deliverable / workspace report (no external recipient).
    MissionReport {
        /// Logical location or artifact path prefix inside the project.
        location: String,
    },
    /// Outbound channel target (always creates a draft unless `OutboundAuth::PublishAuthorized`
    /// explicitly authorizes the channel and recipient).
    OutboundChannel {
        /// Channel name (e.g. `email`, `slack`, `github_issue`, `sandbox_sink`).
        channel: String,
        /// Target recipient identifier.
        recipient: String,
    },
}

impl DeliveryTarget {
    /// Validate delivery target fields.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::MissionReport { location } => {
                if location.trim().is_empty() || location.len() > 256 {
                    return Err("delivery_target.location must be 1..=256 bytes".to_string());
                }
                Ok(())
            }
            Self::OutboundChannel { channel, recipient } => {
                validate_identifier("delivery_target.channel", channel)?;
                if recipient.trim().is_empty() || recipient.len() > 256 {
                    return Err("delivery_target.recipient must be 1..=256 bytes".to_string());
                }
                Ok(())
            }
        }
    }
}

/// Lifecycle state of an automation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AutomationState {
    /// Active and eligible to fire on triggers.
    Active {},
    /// Paused by owner/operator; no new runs and in-flight work cancelled.
    Paused {
        /// Human-readable pause reason.
        reason: String,
    },
    /// Completed normally (e.g. goal satisfied).
    Completed {
        /// Completion summary.
        reason: String,
    },
    /// Stopped automatically by a guardrail limit.
    Stopped {
        /// Which guardrail stopped the automation.
        stop_reason: StopReason,
    },
    /// Permanently cancelled; no new runs and in-flight work cancelled.
    Cancelled {
        /// Cancellation reason.
        reason: String,
    },
    /// Authorization revoked; no new runs and in-flight work cancelled.
    AuthRevoked {
        /// Revocation reason.
        reason: String,
    },
}

impl AutomationState {
    /// SQL `state` column value.
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Active {} => "active",
            Self::Paused { .. } => "paused",
            Self::Completed { .. } => "completed",
            Self::Stopped { .. } => "stopped",
            Self::Cancelled { .. } => "cancelled",
            Self::AuthRevoked { .. } => "auth_revoked",
        }
    }
}

/// Reason a long-running goal or automation was stopped automatically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StopReason {
    /// Configured `max_rounds` was reached.
    MaxRoundsReached {},
    /// Configured `max_spend_usd_micros` was reached or exceeded.
    SpendCapReached {},
    /// Configured `max_wall_clock_ms` elapsed.
    WallClockLimitReached {},
    /// Goal completion condition was met.
    GoalSatisfied {},
    /// Project boundary changed or mission closed/paused.
    ProjectBoundaryChanged {},
}

impl StopReason {
    /// Concise machine/human label for logs and UI.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MaxRoundsReached {} => "max_rounds_reached",
            Self::SpendCapReached {} => "spend_cap_reached",
            Self::WallClockLimitReached {} => "wall_clock_limit_reached",
            Self::GoalSatisfied {} => "goal_satisfied",
            Self::ProjectBoundaryChanged {} => "project_boundary_changed",
        }
    }
}

/// Lifecycle state of an individual automation run's outbound delivery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OutboundState {
    /// Internal mission deliverable; no external outbound send needed.
    NotRequired {},
    /// Deliverable draft created; NOT authorized or published externally.
    DraftReady {
        /// Reference or link to the draft deliverable.
        draft_ref: String,
        /// Timestamp when the draft was produced.
        created_at_ms: i64,
    },
    /// Authorized outbound send queued with deterministic idempotency key.
    PendingPublish {
        /// Stable idempotency key for this send attempt.
        idempotency_key: String,
        /// Target channel.
        channel: String,
        /// Target recipient.
        recipient: String,
        /// Draft deliverable reference being published.
        draft_ref: String,
    },
    /// Send was attempted but the outcome is unknown (timeout/crash):
    /// MUST verify before retrying; blind retry is forbidden.
    OutcomeUnknown {
        /// Stable idempotency key of the uncertain send.
        idempotency_key: String,
        /// Target channel.
        channel: String,
        /// Target recipient.
        recipient: String,
        /// Draft deliverable reference.
        draft_ref: String,
        /// When the uncertain send was attempted.
        attempted_at_ms: i64,
        /// Number of verification probes performed so far.
        verify_attempts: u32,
    },
    /// Delivery verified exactly once with external receipt.
    VerifiedPublished {
        /// Stable idempotency key.
        idempotency_key: String,
        /// Target channel.
        channel: String,
        /// Target recipient.
        recipient: String,
        /// External receipt / confirmation identifier.
        receipt_id: String,
        /// When delivery was verified.
        verified_at_ms: i64,
    },
    /// Outbound publish blocked due to missing/revoked/mismatched outbound auth.
    PublishBlocked {
        /// Why publish was blocked.
        reason: String,
        /// Draft deliverable that remains available locally.
        draft_ref: String,
    },
}

/// Result of probing an external channel to resolve an `OutcomeUnknown` send.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OutboundVerifyOutcome {
    /// Channel confirmed the message with `idempotency_key` was already delivered.
    ConfirmedDelivered {
        /// External receipt identifier returned by the channel.
        receipt_id: String,
    },
    /// Channel confirmed no delivery occurred for `idempotency_key`; safe to retry once.
    ConfirmedNotDelivered {},
    /// Channel still cannot confirm delivery status; escalate for human decision.
    StillUnknown {
        /// Diagnostic detail from the probe.
        detail: String,
    },
}

/// Next safe action decided by [`decide_outbound_step`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OutboundDecision {
    /// Keep as local draft only; never publish externally.
    KeepDraftOnly {
        /// Draft reference.
        draft_ref: String,
        /// Why publish is withheld.
        reason: String,
    },
    /// Authorized to perform the outbound send with `idempotency_key`.
    SendAuthorized {
        /// Stable idempotency key.
        idempotency_key: String,
        /// Target channel.
        channel: String,
        /// Target recipient.
        recipient: String,
        /// Draft reference.
        draft_ref: String,
    },
    /// Outcome is unknown; MUST verify first and MUST NOT re-send yet.
    VerifyBeforeRetry {
        /// Idempotency key to look up on the target channel.
        idempotency_key: String,
        /// Target channel.
        channel: String,
        /// Target recipient.
        recipient: String,
    },
    /// Already verified delivered; do nothing (prevents double-send).
    AlreadyDelivered {
        /// Confirmed receipt identifier.
        receipt_id: String,
    },
    /// Requires human decision before taking any further outbound action.
    NeedsDecision {
        /// Explanation shown in the timeline's decision-needed list.
        reason: String,
    },
}

/// Live mission/project boundary snapshot checked on every trigger admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectBoundarySnapshot {
    /// Expected project boundary recorded on the automation.
    pub expected_boundary: String,
    /// Current live project boundary computed from the mission.
    pub live_boundary: String,
    /// Current mission lifecycle state (`open`, `active`, `done`, `dropped`).
    pub mission_state: String,
    /// Current mission pause/halt status.
    pub mission_availability: MissionAvailability,
}

/// Closed availability state of the parent mission (avoids bool Cartesian product).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissionAvailability {
    /// Mission is neither paused nor halted.
    Runnable,
    /// Mission is paused by owner.
    Paused,
    /// Mission is halted on a gate/policy error.
    Halted,
}

/// Whether a trigger execution requires paid API usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageBillingMode {
    /// Covered by subscription quota; zero incremental paid spend.
    Subscription,
    /// Requires paid API usage with estimated cost in micro-USD.
    Paid {
        /// Estimated maximum cost of this run in micro-USD.
        estimated_usd_micros: i64,
    },
}

/// Verdict of re-checking project boundary and paid-usage authorization on a trigger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BoundaryVerdict {
    /// Trigger is allowed to proceed.
    Allowed {},
    /// Trigger is denied before dispatching any task.
    Denied {
        /// Machine-readable denial code.
        code: String,
        /// Human-readable reason.
        reason: String,
    },
}

/// Status of an individual automation execution run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// Admitted and queued for dispatch.
    Queued,
    /// Linked task is actively executing.
    Running,
    /// Run completed and deliverable recorded.
    Completed,
    /// Run failed.
    Failed,
    /// Run cancelled (due to pause/cancel/auth revocation).
    Cancelled,
    /// Trigger blocked by boundary, budget, or authorization check.
    Blocked,
}

impl RunStatus {
    /// SQL status string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Blocked => "blocked",
        }
    }

    /// Parse from SQL string.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "queued" => Ok(Self::Queued),
            "running" => Ok(Self::Running),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            "blocked" => Ok(Self::Blocked),
            other => Err(format!("unknown automation run status '{other}'")),
        }
    }
}

/// One deliverable link produced during an automation run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliverableLink {
    /// Run identifier.
    pub run_id: i64,
    /// Automation identifier.
    pub automation_id: i64,
    /// Optional linked mission task identifier.
    pub task_id: Option<i64>,
    /// Deliverable location / link / reference.
    pub deliverable_ref: String,
    /// Current outbound state of this deliverable.
    pub outbound_state: OutboundState,
}

/// One item requiring owner decision surfaced in the overnight timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionNeededItem {
    /// Automation identifier.
    pub automation_id: i64,
    /// Optional run identifier.
    pub run_id: Option<i64>,
    /// Concise category (`draft_awaiting_publish`, `outbound_outcome_unknown`,
    /// `boundary_changed`, `stop_limit_reached`, `auth_revoked`).
    pub category: String,
    /// Human-readable explanation of what needs a decision.
    pub summary: String,
    /// Timestamp when this decision item arose.
    pub at_ms: i64,
}

/// One timeline entry for an automation execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineRunEntry {
    /// Run identifier.
    pub run_id: i64,
    /// Automation identifier.
    pub automation_id: i64,
    /// Automation name.
    pub automation_name: String,
    /// Linked mission identifier.
    pub mission_id: i64,
    /// Linked mission task identifier, if dispatched.
    pub task_id: Option<i64>,
    /// Trigger kind (`schedule`, `interval`, `event`, `long_running`).
    pub trigger_kind: String,
    /// Canonical deduplication key.
    pub dedup_key: String,
    /// Human-readable slot or event label.
    pub slot_label: Option<String>,
    /// Run lifecycle status.
    pub status: RunStatus,
    /// Cost recorded for this run in micro-USD.
    pub cost_usd_micros: i64,
    /// Billing classification (`subscription` or `paid`).
    pub billing: String,
    /// Deliverable link, if produced.
    pub deliverable_ref: Option<String>,
    /// Outbound state of this run.
    pub outbound_state: OutboundState,
    /// Optional block or decision note.
    pub decision_needed: Option<String>,
    /// When the run started.
    pub started_at_ms: i64,
    /// When the run finished, if terminal.
    pub finished_at_ms: Option<i64>,
}

/// Overnight / multi-run timeline summary for user verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OvernightSummary {
    /// Total runs in the timeline window.
    pub total_runs: usize,
    /// Runs completed cleanly.
    pub completed_runs: usize,
    /// Runs blocked by boundary/auth/budget checks.
    pub blocked_runs: usize,
    /// Runs cancelled cleanly.
    pub cancelled_runs: usize,
    /// Total cost across all runs in micro-USD.
    pub total_cost_usd_micros: i64,
    /// Paid cost across paid runs in micro-USD.
    pub paid_cost_usd_micros: i64,
    /// All produced deliverable links.
    pub deliverables: Vec<DeliverableLink>,
    /// All items requiring human decision.
    pub decisions_needed: Vec<DecisionNeededItem>,
}

/// Deterministic deduplication key for a scheduled slot `(schedule_id, slot)`.
pub fn schedule_dedup_key(automation_id: i64, slot_key: &str) -> String {
    format!("schedule:{automation_id}:{slot_key}")
}

/// Deterministic deduplication key for an event `(source, event_id)`.
pub fn event_dedup_key(source: &str, event_id: &str) -> String {
    format!("event:{source}:{event_id}")
}

/// Deterministic deduplication key for a long-running goal round.
pub fn long_run_dedup_key(automation_id: i64, round: u32) -> String {
    format!("longrun:{automation_id}:round:{round}")
}

/// Re-check project boundary and paid-usage authorization before EVERY trigger.
///
/// Note: Outbound publish authorization is deliberately NOT checked here and
/// NEVER grants paid-usage permission.
pub fn evaluate_boundary_and_paid_auth(
    state: &AutomationState,
    boundary: &ProjectBoundarySnapshot,
    paid_auth: &PaidUsageAuth,
    spent_usd_micros: i64,
    billing: UsageBillingMode,
    now_ms: i64,
) -> BoundaryVerdict {
    if !matches!(state, AutomationState::Active {}) {
        return BoundaryVerdict::Denied {
            code: "automation_not_active".to_string(),
            reason: format!("automation state is {}", state.as_str()),
        };
    }
    if boundary.mission_state != "open" && boundary.mission_state != "active" {
        return BoundaryVerdict::Denied {
            code: "mission_closed".to_string(),
            reason: format!("mission state is {}", boundary.mission_state),
        };
    }
    match boundary.mission_availability {
        MissionAvailability::Runnable => {}
        MissionAvailability::Paused => {
            return BoundaryVerdict::Denied {
                code: "mission_paused".to_string(),
                reason: "parent mission is paused".to_string(),
            };
        }
        MissionAvailability::Halted => {
            return BoundaryVerdict::Denied {
                code: "mission_halted".to_string(),
                reason: "parent mission is halted".to_string(),
            };
        }
    }
    if boundary.expected_boundary != boundary.live_boundary {
        return BoundaryVerdict::Denied {
            code: "project_boundary_changed".to_string(),
            reason: format!(
                "project boundary drifted from '{}' to '{}'",
                boundary.expected_boundary, boundary.live_boundary
            ),
        };
    }
    match billing {
        UsageBillingMode::Subscription => BoundaryVerdict::Allowed {},
        UsageBillingMode::Paid {
            estimated_usd_micros,
        } => match paid_auth {
            PaidUsageAuth::SubscriptionOnly {} => BoundaryVerdict::Denied {
                code: "paid_usage_not_authorized".to_string(),
                reason:
                    "automation is restricted to subscription_only; paid usage is not authorized"
                        .to_string(),
            },
            PaidUsageAuth::Authorized {
                max_usd_micros,
                expires_at_ms,
                ..
            } => {
                if let Some(exp) = expires_at_ms
                    && now_ms >= *exp
                {
                    return BoundaryVerdict::Denied {
                        code: "paid_auth_expired".to_string(),
                        reason: "paid usage authorization has expired".to_string(),
                    };
                }
                let projected = spent_usd_micros.saturating_add(estimated_usd_micros.max(0));
                if projected > *max_usd_micros {
                    return BoundaryVerdict::Denied {
                        code: "paid_cap_exceeded".to_string(),
                        reason: format!(
                            "projected paid spend {projected} exceeds cap {max_usd_micros}"
                        ),
                    };
                }
                BoundaryVerdict::Allowed {}
            }
        },
    }
}

/// Evaluate long-running goal guardrails before admitting the next round.
pub fn evaluate_long_run_guardrails(
    limits: &LongRunLimits,
    rounds_completed: u32,
    spent_usd_micros: i64,
    started_at_ms: i64,
    now_ms: i64,
) -> Option<StopReason> {
    if rounds_completed >= limits.max_rounds {
        return Some(StopReason::MaxRoundsReached {});
    }
    if spent_usd_micros >= limits.max_spend_usd_micros {
        return Some(StopReason::SpendCapReached {});
    }
    if now_ms.saturating_sub(started_at_ms) >= limits.max_wall_clock_ms {
        return Some(StopReason::WallClockLimitReached {});
    }
    None
}

/// Decide the next safe outbound delivery step.
///
/// Hard invariants enforced:
/// 1. `OutboundAuth::DraftOnly {}` NEVER publishes, even when a draft exists or
///    paid usage is authorized.
/// 2. `OutboundState::OutcomeUnknown` NEVER blindly retries; it demands
///    verification first, transitioning to `VerifiedPublished` if confirmed
///    delivered, retrying with the same `idempotency_key` ONLY if confirmed not
///    delivered, and escalating for human decision if still unknown.
/// 3. `OutboundState::VerifiedPublished` NEVER double-sends.
pub fn decide_outbound_step(
    outbound_auth: &OutboundAuth,
    target: &DeliveryTarget,
    current_state: &OutboundState,
    verify_outcome: Option<&OutboundVerifyOutcome>,
    now_ms: i64,
) -> OutboundDecision {
    match current_state {
        OutboundState::NotRequired {} => OutboundDecision::KeepDraftOnly {
            draft_ref: String::new(),
            reason: "internal mission deliverable requires no external send".to_string(),
        },
        OutboundState::VerifiedPublished { receipt_id, .. } => OutboundDecision::AlreadyDelivered {
            receipt_id: receipt_id.clone(),
        },
        OutboundState::PublishBlocked { reason, draft_ref } => OutboundDecision::KeepDraftOnly {
            draft_ref: draft_ref.clone(),
            reason: reason.clone(),
        },
        OutboundState::OutcomeUnknown {
            idempotency_key,
            channel,
            recipient,
            draft_ref,
            ..
        } => match verify_outcome {
            None => OutboundDecision::VerifyBeforeRetry {
                idempotency_key: idempotency_key.clone(),
                channel: channel.clone(),
                recipient: recipient.clone(),
            },
            Some(OutboundVerifyOutcome::ConfirmedDelivered { receipt_id }) => {
                OutboundDecision::AlreadyDelivered {
                    receipt_id: receipt_id.clone(),
                }
            }
            Some(OutboundVerifyOutcome::StillUnknown { detail }) => {
                OutboundDecision::NeedsDecision {
                    reason: format!(
                        "outbound outcome for {channel}:{recipient} ({idempotency_key}) remains unknown: {detail}"
                    ),
                }
            }
            Some(OutboundVerifyOutcome::ConfirmedNotDelivered {}) => check_publish_auth(
                outbound_auth,
                channel,
                recipient,
                idempotency_key,
                draft_ref,
                now_ms,
            ),
        },
        OutboundState::DraftReady { draft_ref, .. } => match target {
            DeliveryTarget::MissionReport { .. } => OutboundDecision::KeepDraftOnly {
                draft_ref: draft_ref.clone(),
                reason: "mission report target stays internal".to_string(),
            },
            DeliveryTarget::OutboundChannel { channel, recipient } => match outbound_auth {
                OutboundAuth::DraftOnly {} => OutboundDecision::KeepDraftOnly {
                    draft_ref: draft_ref.clone(),
                    reason: "deliverable draft is not authorized for external publish".to_string(),
                },
                OutboundAuth::PublishAuthorized { .. } => OutboundDecision::KeepDraftOnly {
                    draft_ref: draft_ref.clone(),
                    reason: format!(
                        "draft ready for {channel}:{recipient}; explicit publish step required"
                    ),
                },
            },
        },
        OutboundState::PendingPublish {
            idempotency_key,
            channel,
            recipient,
            draft_ref,
        } => check_publish_auth(
            outbound_auth,
            channel,
            recipient,
            idempotency_key,
            draft_ref,
            now_ms,
        ),
    }
}

fn check_publish_auth(
    outbound_auth: &OutboundAuth,
    channel: &str,
    recipient: &str,
    idempotency_key: &str,
    draft_ref: &str,
    now_ms: i64,
) -> OutboundDecision {
    match outbound_auth {
        OutboundAuth::DraftOnly {} => OutboundDecision::KeepDraftOnly {
            draft_ref: draft_ref.to_string(),
            reason: "outbound_auth is draft_only; external publish forbidden".to_string(),
        },
        OutboundAuth::PublishAuthorized {
            channel: auth_channel,
            allowed_recipients,
            expires_at_ms,
            ..
        } => {
            if let Some(exp) = expires_at_ms
                && now_ms >= *exp
            {
                return OutboundDecision::NeedsDecision {
                    reason: "outbound publish authorization has expired".to_string(),
                };
            }
            if auth_channel != channel {
                return OutboundDecision::KeepDraftOnly {
                    draft_ref: draft_ref.to_string(),
                    reason: format!(
                        "outbound channel '{channel}' does not match authorized channel '{auth_channel}'"
                    ),
                };
            }
            if !allowed_recipients.iter().any(|r| r == recipient) {
                return OutboundDecision::KeepDraftOnly {
                    draft_ref: draft_ref.to_string(),
                    reason: format!("recipient '{recipient}' is not in outbound allowlist"),
                };
            }
            OutboundDecision::SendAuthorized {
                idempotency_key: idempotency_key.to_string(),
                channel: channel.to_string(),
                recipient: recipient.to_string(),
                draft_ref: draft_ref.to_string(),
            }
        }
    }
}

/// Build an overnight timeline summary from chronological execution entries.
pub fn summarize_overnight_timeline(entries: &[TimelineRunEntry]) -> OvernightSummary {
    let mut completed_runs = 0_usize;
    let mut blocked_runs = 0_usize;
    let mut cancelled_runs = 0_usize;
    let mut total_cost_usd_micros = 0_i64;
    let mut paid_cost_usd_micros = 0_i64;
    let mut deliverables = Vec::new();
    let mut decisions_needed = Vec::new();

    for entry in entries {
        match entry.status {
            RunStatus::Completed => completed_runs += 1,
            RunStatus::Blocked => blocked_runs += 1,
            RunStatus::Cancelled => cancelled_runs += 1,
            RunStatus::Queued | RunStatus::Running | RunStatus::Failed => {}
        }
        total_cost_usd_micros = total_cost_usd_micros.saturating_add(entry.cost_usd_micros);
        if entry.billing == "paid" {
            paid_cost_usd_micros = paid_cost_usd_micros.saturating_add(entry.cost_usd_micros);
        }
        if let Some(ref dref) = entry.deliverable_ref {
            deliverables.push(DeliverableLink {
                run_id: entry.run_id,
                automation_id: entry.automation_id,
                task_id: entry.task_id,
                deliverable_ref: dref.clone(),
                outbound_state: entry.outbound_state.clone(),
            });
        }
        if let Some(ref note) = entry.decision_needed {
            let category = match &entry.outbound_state {
                OutboundState::DraftReady { .. } => "draft_awaiting_publish",
                OutboundState::OutcomeUnknown { .. } => "outbound_outcome_unknown",
                OutboundState::PublishBlocked { .. } => "publish_blocked",
                _ if entry.status == RunStatus::Blocked => "trigger_blocked",
                _ => "decision_required",
            };
            decisions_needed.push(DecisionNeededItem {
                automation_id: entry.automation_id,
                run_id: Some(entry.run_id),
                category: category.to_string(),
                summary: note.clone(),
                at_ms: entry.finished_at_ms.unwrap_or(entry.started_at_ms),
            });
        }
    }

    OvernightSummary {
        total_runs: entries.len(),
        completed_runs,
        blocked_runs,
        cancelled_runs,
        total_cost_usd_micros,
        paid_cost_usd_micros,
        deliverables,
        decisions_needed,
    }
}

fn validate_identifier(label: &str, value: &str) -> Result<(), String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err(format!("{label} must be 1..=128 bytes"));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
    {
        return Err(format!("{label} contains unsupported characters: {value}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automation::tz::{MS_PER_MIN, utc_ms};

    #[test]
    fn downtime_across_three_slots_respects_skip_and_catch_up_once() {
        let expr = CronExpr::parse("0 * * * *").unwrap();
        let tz = TimeZoneSpec::resolve("UTC", None).unwrap();
        // Watermark at 00:00, service down until 03:15 -> missed 01:00, 02:00, 03:00 (3 slots).
        let wm = utc_ms(2026, 5, 10, 0, 0);
        let now = utc_ms(2026, 5, 10, 3, 15);

        let skipped = evaluate_cron(
            &expr,
            &tz,
            wm,
            now,
            MisfirePolicy::Skip {},
            DEFAULT_ON_TIME_GRACE_MS,
        );
        assert!(skipped.to_fire.is_empty(), "skip must catch up 0 times");
        assert_eq!(skipped.skipped_slots.len(), 3);
        assert_eq!(skipped.next_due_ms, Some(utc_ms(2026, 5, 10, 4, 0)));

        let catch_up = evaluate_cron(
            &expr,
            &tz,
            wm,
            now,
            MisfirePolicy::CatchUpOnce {},
            DEFAULT_ON_TIME_GRACE_MS,
        );
        assert_eq!(catch_up.to_fire.len(), 1, "catch_up_once must fire once");
        assert_eq!(catch_up.to_fire[0].slot_key, "2026-05-10T03:00@UTC");
        assert!(catch_up.to_fire[0].is_catch_up);
        assert_eq!(catch_up.skipped_slots.len(), 2);
        assert_eq!(catch_up.next_due_ms, Some(utc_ms(2026, 5, 10, 4, 0)));

        // Re-evaluating after restart at 03:20 with updated watermark fires 0 times.
        let after_restart = evaluate_cron(
            &expr,
            &tz,
            catch_up.new_watermark_ms,
            utc_ms(2026, 5, 10, 3, 20),
            MisfirePolicy::CatchUpOnce {},
            DEFAULT_ON_TIME_GRACE_MS,
        );
        assert!(after_restart.to_fire.is_empty());
    }

    #[test]
    fn dst_spring_forward_and_fall_back_transitions_never_double_fire() {
        let ny = TimeZoneSpec::resolve("America/New_York", None).unwrap();

        // 2026-03-08 02:30 America/New_York falls in spring-forward gap (02:00 -> 03:00 EDT = 07:00Z).
        let spring_expr = CronExpr::parse("30 2 * * *").unwrap();
        let spring_slots =
            spring_expr.slots_in_window(&ny, utc_ms(2026, 3, 8, 5, 0), utc_ms(2026, 3, 8, 9, 0));
        assert_eq!(spring_slots.len(), 1);
        assert_eq!(
            spring_slots[0].slot_key,
            "2026-03-08T02:30@America/New_York"
        );
        assert_eq!(
            spring_slots[0].resolution,
            LocalResolution::SpringGap {
                adjusted_epoch_ms: utc_ms(2026, 3, 8, 7, 0)
            }
        );

        // 2026-11-01 01:30 America/New_York occurs twice (05:30Z EDT and 06:30Z EST); must fire ONCE.
        let fall_expr = CronExpr::parse("30 1 * * *").unwrap();
        let fall_slots =
            fall_expr.slots_in_window(&ny, utc_ms(2026, 11, 1, 4, 0), utc_ms(2026, 11, 1, 8, 0));
        assert_eq!(
            fall_slots.len(),
            1,
            "DST fall-back overlap must produce 1 slot"
        );
        assert_eq!(fall_slots[0].slot_key, "2026-11-01T01:30@America/New_York");
        assert_eq!(
            fall_slots[0].resolution,
            LocalResolution::FallOverlap {
                first_epoch_ms: utc_ms(2026, 11, 1, 5, 30),
                second_epoch_ms: utc_ms(2026, 11, 1, 6, 30),
            }
        );
        assert_eq!(fall_slots[0].fire_ms, utc_ms(2026, 11, 1, 5, 30));
    }

    #[test]
    fn tzif_zoneinfo_matches_builtin_dst_transitions() {
        let Ok(bytes) = std::fs::read("/usr/share/zoneinfo/America/New_York") else {
            return;
        };
        let from_file = TimeZoneSpec::from_tzif("America/New_York", &bytes).unwrap();
        let builtin = TimeZoneSpec::resolve("America/New_York", None).unwrap();
        for dt in [
            CivilDateTime {
                year: 2026,
                month: 3,
                day: 8,
                hour: 2,
                minute: 30,
                second: 0,
            },
            CivilDateTime {
                year: 2026,
                month: 11,
                day: 1,
                hour: 1,
                minute: 30,
                second: 0,
            },
            CivilDateTime {
                year: 2026,
                month: 7,
                day: 15,
                hour: 9,
                minute: 0,
                second: 0,
            },
        ] {
            assert_eq!(from_file.resolve_local(dt), builtin.resolve_local(dt));
        }
    }

    #[test]
    fn paid_auth_and_outbound_auth_are_strictly_separate_and_verify_unknown_before_retry() {
        let boundary = ProjectBoundarySnapshot {
            expected_boundary: "mission:1:/repo/demo".to_string(),
            live_boundary: "mission:1:/repo/demo".to_string(),
            mission_state: "active".to_string(),
            mission_availability: MissionAvailability::Runnable,
        };
        // Subscription-only rejects paid execution even if everything else is healthy.
        let denied = evaluate_boundary_and_paid_auth(
            &AutomationState::Active {},
            &boundary,
            &PaidUsageAuth::SubscriptionOnly {},
            0,
            UsageBillingMode::Paid {
                estimated_usd_micros: 100_000,
            },
            1_000,
        );
        assert!(
            matches!(denied, BoundaryVerdict::Denied { ref code, .. } if code == "paid_usage_not_authorized")
        );

        // Project boundary drift is caught on every trigger.
        let drifted = ProjectBoundarySnapshot {
            live_boundary: "mission:1:/repo/other".to_string(),
            ..boundary.clone()
        };
        let drift_denied = evaluate_boundary_and_paid_auth(
            &AutomationState::Active {},
            &drifted,
            &PaidUsageAuth::Authorized {
                max_usd_micros: 5_000_000,
                grant_id: "paid-1".to_string(),
                expires_at_ms: None,
            },
            0,
            UsageBillingMode::Subscription,
            1_000,
        );
        assert!(
            matches!(drift_denied, BoundaryVerdict::Denied { ref code, .. } if code == "project_boundary_changed")
        );

        // Draft deliverable NEVER equals publish authorization.
        let target = DeliveryTarget::OutboundChannel {
            channel: "sandbox_sink".to_string(),
            recipient: "demo@example.invalid".to_string(),
        };
        let draft = OutboundState::DraftReady {
            draft_ref: "artifact://run-1/draft.md".to_string(),
            created_at_ms: 1_000,
        };
        let step = decide_outbound_step(&OutboundAuth::DraftOnly {}, &target, &draft, None, 2_000);
        assert!(matches!(step, OutboundDecision::KeepDraftOnly { .. }));

        // Unknown outcome MUST verify first, never blind-retry, and never double-send.
        let auth = OutboundAuth::PublishAuthorized {
            channel: "sandbox_sink".to_string(),
            allowed_recipients: vec!["demo@example.invalid".to_string()],
            grant_id: "out-1".to_string(),
            expires_at_ms: None,
        };
        let unknown = OutboundState::OutcomeUnknown {
            idempotency_key: "pub-run-1".to_string(),
            channel: "sandbox_sink".to_string(),
            recipient: "demo@example.invalid".to_string(),
            draft_ref: "artifact://run-1/draft.md".to_string(),
            attempted_at_ms: 2_000,
            verify_attempts: 0,
        };
        assert!(matches!(
            decide_outbound_step(&auth, &target, &unknown, None, 3_000),
            OutboundDecision::VerifyBeforeRetry { .. }
        ));
        assert!(matches!(
            decide_outbound_step(
                &auth,
                &target,
                &unknown,
                Some(&OutboundVerifyOutcome::ConfirmedDelivered {
                    receipt_id: "rcpt-42".to_string()
                }),
                3_000
            ),
            OutboundDecision::AlreadyDelivered { ref receipt_id } if receipt_id == "rcpt-42"
        ));
        assert!(matches!(
            decide_outbound_step(
                &auth,
                &target,
                &unknown,
                Some(&OutboundVerifyOutcome::ConfirmedNotDelivered {}),
                3_000
            ),
            OutboundDecision::SendAuthorized { ref idempotency_key, .. } if idempotency_key == "pub-run-1"
        ));
    }

    #[test]
    fn long_run_guardrails_enforce_rounds_spend_and_wall_clock() {
        let limits = LongRunLimits {
            max_rounds: 3,
            max_spend_usd_micros: 500_000,
            max_wall_clock_ms: 60 * MS_PER_MIN,
            progress_check_every_ms: 10 * MS_PER_MIN,
        };
        assert_eq!(
            evaluate_long_run_guardrails(&limits, 2, 499_999, 1_000, 1_000 + 59 * MS_PER_MIN),
            None
        );
        assert_eq!(
            evaluate_long_run_guardrails(&limits, 3, 100_000, 1_000, 1_000 + 10 * MS_PER_MIN),
            Some(StopReason::MaxRoundsReached {})
        );
        assert_eq!(
            evaluate_long_run_guardrails(&limits, 1, 500_000, 1_000, 1_000 + 10 * MS_PER_MIN),
            Some(StopReason::SpendCapReached {})
        );
        assert_eq!(
            evaluate_long_run_guardrails(&limits, 1, 100_000, 1_000, 1_000 + 60 * MS_PER_MIN),
            Some(StopReason::WallClockLimitReached {})
        );
    }
}
