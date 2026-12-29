//! Closed-ADT automatic recovery, quota-pool failover, single-fire wake,

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::grading::SkillGrade;
use crate::node_proto::result::{ResultMeta, RunOutcome, WrapperErrorKind};
use crate::task_recovery_verified::{
    spawn_task_recovery_aimd_aimd_cap_clamp, spawn_task_recovery_aimd_aimd_step_on_success,
    spawn_task_recovery_aimd_aimd_step_on_throttle, spawn_task_recovery_aimd_clamp_cooldown_ms,
    spawn_task_recovery_aimd_decide_auto_retry, spawn_task_recovery_aimd_should_trigger_reauth,
};

/// Closed authentication failure cause matching the verified reauth gate.
pub use crate::task_recovery_verified::SpawnTaskRecoveryAimdAuthCause as AuthCause;
/// Closed decision of the verified auto-retry eligibility and side-effect gate.
pub use crate::task_recovery_verified::SpawnTaskRecoveryAimdRetryGateDecision as RetryGateDecision;

/// Default cap on automatic bounded recovery retries before explicit human
pub const DEFAULT_MAX_AUTO_RETRIES: u32 = 3;

/// Number of consecutive HTTP 401 failures on one quota pool before triggering
pub const CONSECUTIVE_401_REAUTH_THRESHOLD: u32 = 2;

/// Minimum transient `Retry-After` delay respected for HTTP 429 (1 second).
pub const MIN_RATE_LIMIT_MS: i64 = 1_000;

/// Default transient 429 cooldown when no `Retry-After` hint is present (30 s).
pub const DEFAULT_RATE_LIMIT_MS: i64 = 30_000;

/// Default hard quota-exhaustion cooldown when no reset timestamp is present (30 min).
pub const DEFAULT_QUOTA_COOLDOWN_MS: i64 = 1_800_000;

/// Upper bound on any single persisted cooldown or retry delay (24 hours).
pub const MAX_COOLDOWN_MS: i64 = 86_400_000;

/// Default AIMD ceiling for one quota pool's admitted recovery concurrency.
pub const DEFAULT_POOL_ADMISSION_CAP: u32 = 12;

/// Largest accepted configured pool admission ceiling.
pub const MAX_POOL_ADMISSION_CAP: u32 = 64;

/// Minimum spacing between two recovery dispatches from the same pool.
pub const POOL_ADMISSION_SPACING_MS: i64 = 10_000;

/// Event-kind tag for persisted task recovery events in `spawn_events`.
pub const TASK_RECOVERY_EVENT_KIND: &str = "task_recovery.event";

/// Event-kind tag for persisted quota-pool cooldown/auth events in `spawn_events`.
pub const QUOTA_POOL_EVENT_KIND: &str = "quota_pool.event";

/// Why an authentication failure happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AuthFailureCause {
    /// Explicit token/subscription revocation: triggers re-auth immediately once.
    Revoked {},
    /// Upstream HTTP 401 unauthorized: triggers re-auth once after consecutive 401s.
    Http401 {},
}

/// Closed classification of a remote task execution fault.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RemoteFaultKind {
    /// Transient HTTP 429 rate limit; respects `Retry-After`, cools pool, never strikes node.
    RateLimited {
        /// Parsed `Retry-After` delay in milliseconds, if supplied.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_ms: Option<i64>,
    },
    /// Hard account/subscription quota exhaustion; cools pool until reset/recheck, never strikes node.
    QuotaExhausted {
        /// Persisted reset or recheck Unix timestamp in milliseconds, if known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reset_at_ms: Option<i64>,
    },
    /// Account authentication failure; never strikes node; triggers re-auth at most once per incident.
    AuthFailure {
        /// Whether credentials were revoked or returned HTTP 401.
        auth_cause: AuthFailureCause,
    },
    /// Worker node disconnected, lease expired, or fenced.
    NodeDisconnect {},
    /// Process exited non-zero or by signal without committing work; never treated as quota exhaustion.
    ExitNoCommits {
        /// Exit code when terminated normally with non-zero status.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
    },
    /// Outcome or external side effect is unknown; must ask for verification rather than blind replay.
    UnknownSideEffect {
        /// Human-readable reason side effects cannot be assumed absent.
        why: String,
    },
}

/// Structured side-channel hints read alongside [`ResultMeta`] (e.g. from
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FaultHints<'a> {
    /// Structured fault tag from a `usage_report` (`rate_limited`, `quota_exhausted`, `auth_failure`).
    pub usage_fault: Option<&'a str>,
    /// Explicit quota reset timestamp in Unix epoch milliseconds.
    pub reset_at_ms: Option<i64>,
    /// Redacted quota pool identifier (`keep:<16hex>` or logical pool key).
    pub quota_pool: Option<&'a str>,
    /// Whether an unsettled push or external mutation leaves side effects unknown.
    pub side_effect_state: SideEffectState,
}

/// Closed knowledge state of an interrupted run's external side effects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SideEffectState {
    /// No uncertain external side effect is known.
    Clean {},
    /// External or branch side effects are uncertain and require verification before replay.
    Unknown {},
}

impl_default_variant!(SideEffectState => Clean);

/// Parse an HTTP `Retry-After` value (delta seconds, RFC3339 UTC timestamp,
pub fn parse_retry_after_ms(raw: &str, now_ms: i64) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(seconds) = trimmed.parse::<i64>() {
        return Some(spawn_task_recovery_aimd_clamp_cooldown_ms(
            seconds.max(0).saturating_mul(1_000),
            MIN_RATE_LIMIT_MS,
            MIN_RATE_LIMIT_MS,
            MAX_COOLDOWN_MS,
        ));
    }
    parse_utc_timestamp_ms(trimmed).map(|target| {
        spawn_task_recovery_aimd_clamp_cooldown_ms(
            target.saturating_sub(now_ms),
            MIN_RATE_LIMIT_MS,
            MIN_RATE_LIMIT_MS,
            MAX_COOLDOWN_MS,
        )
    })
}

/// Parse an RFC3339 UTC (`YYYY-MM-DDTHH:MM:SSZ`) or IMF-fixdate
pub fn parse_utc_timestamp_ms(raw: &str) -> Option<i64> {
    let s = raw.trim();
    parse_rfc3339_utc_ms(s).or_else(|| parse_http_date_ms(s))
}

fn parse_hms(s: &str) -> Option<(u32, u32, u32)> {
    let mut t = s.split(':');
    let hms = (
        t.next()?.parse().ok()?,
        t.next()?.parse().ok()?,
        t.next()?.parse().ok()?,
    );
    t.next().is_none().then_some(hms)
}

fn parse_rfc3339_utc_ms(s: &str) -> Option<i64> {
    let body = s.strip_suffix(['Z', 'z'])?;
    let (date, time) = body.split_once(['T', 't'])?;
    let mut d = date.split('-');
    let (year, month, day) = (
        d.next()?.parse().ok()?,
        d.next()?.parse().ok()?,
        d.next()?.parse().ok()?,
    );
    if d.next().is_some() {
        return None;
    }
    let (hour, min, sec) = parse_hms(time.split('.').next()?)?;
    utc_ymd_hms_to_ms(year, month, day, hour, min, sec)
}

fn parse_http_date_ms(s: &str) -> Option<i64> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let parts: Vec<&str> = s.split_once(',')?.1.split_whitespace().collect();
    if parts.len() != 5 || !parts[4].eq_ignore_ascii_case("GMT") {
        return None;
    }
    let day: u32 = parts[0].parse().ok()?;
    let month = u32::try_from(
        MONTHS
            .iter()
            .position(|m| m.eq_ignore_ascii_case(parts[1]))?,
    )
    .ok()?
        + 1;
    let year: i64 = parts[2].parse().ok()?;
    let (hour, min, sec) = parse_hms(parts[3])?;
    utc_ymd_hms_to_ms(year, month, day, hour, min, sec)
}

fn utc_ymd_hms_to_ms(
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    min: u32,
    sec: u32,
) -> Option<i64> {
    if !(1970..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || min > 59
        || sec > 60
    {
        return None;
    }
    let days = crate::time::days_from_civil(year, i64::from(month), i64::from(day));
    days.checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3_600 + i64::from(min) * 60 + i64::from(sec))?
        .checked_mul(1_000)
}

/// Extract structured [`RemoteFaultKind`] from `meta` and structured `hints`.
pub fn classify_remote_fault(
    meta: &ResultMeta,
    hints: &FaultHints<'_>,
    now_ms: i64,
) -> Option<RemoteFaultKind> {
    let env_get = |key: &str| {
        meta.env
            .as_ref()
            .and_then(|env| env.get(key))
            .map(String::as_str)
    };
    let side_effect_unknown = matches!(hints.side_effect_state, SideEffectState::Unknown {})
        || env_get("side_effect_state").is_some_and(|v| v.trim().eq_ignore_ascii_case("unknown"));
    if side_effect_unknown {
        let why = env_get("side_effect_reason")
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("side-effect state is unknown after interruption; verify before replay");
        return Some(RemoteFaultKind::UnknownSideEffect {
            why: why.to_string(),
        });
    }

    let retry_after_raw = env_get("retry_after")
        .or_else(|| env_get("retry_after_s"))
        .or_else(|| env_get("quota_retry_after_s"));
    let retry_after_ms = retry_after_raw.and_then(|raw| parse_retry_after_ms(raw, now_ms));
    let reset_at_ms = hints
        .reset_at_ms
        .or_else(|| env_get("quota_reset_at_ms").and_then(|raw| raw.trim().parse::<i64>().ok()))
        .filter(|ts| *ts > now_ms)
        .map(|ts| ts.min(now_ms.saturating_add(MAX_COOLDOWN_MS)));

    match meta.outcome().ok()? {
        RunOutcome::WrapperError(wrapper) => match WrapperErrorKind::classify(wrapper) {
            WrapperErrorKind::RateLimited {} => {
                Some(RemoteFaultKind::RateLimited { retry_after_ms })
            }
            WrapperErrorKind::QuotaExhausted {} => Some(RemoteFaultKind::QuotaExhausted {
                reset_at_ms: resolve_quota_reset_ms(reset_at_ms, retry_after_ms, now_ms),
            }),
            WrapperErrorKind::AuthRevoked {} => Some(RemoteFaultKind::AuthFailure {
                auth_cause: AuthFailureCause::Revoked {},
            }),
            WrapperErrorKind::AuthFailure {} => Some(RemoteFaultKind::AuthFailure {
                auth_cause: auth_cause_from_env(env_get("auth_cause")),
            }),
            WrapperErrorKind::SandboxFailed {} if meta.is_post_run_handback_failure() => {
                Some(RemoteFaultKind::ExitNoCommits {
                    exit_code: meta.exit_code.and_then(|c| i32::try_from(c).ok()),
                })
            }
            _ => None,
        },
        RunOutcome::TimedOut => {
            if env_get("side_effect_state").is_some_and(|v| v.trim().eq_ignore_ascii_case("clean"))
            {
                return None;
            }
            Some(RemoteFaultKind::UnknownSideEffect {
                why: "remote agent timed out with unknown side-effect state; verify before replay"
                    .to_string(),
            })
        }
        RunOutcome::Exited { code, .. } if code != 0 => {
            if !has_zero_work(meta) {
                return None;
            }
            if let Some(explicit) = classify_structured_fault_tag(
                hints.usage_fault,
                retry_after_ms,
                reset_at_ms,
                now_ms,
                env_get("auth_cause"),
            ) {
                return Some(explicit);
            }
            Some(RemoteFaultKind::ExitNoCommits {
                exit_code: Some(i32::from(code)),
            })
        }
        RunOutcome::Signalled(_) => {
            has_zero_work(meta).then_some(RemoteFaultKind::ExitNoCommits { exit_code: None })
        }
        RunOutcome::SelfFenced | RunOutcome::Exited { .. } => None,
    }
}

fn has_zero_work(meta: &ResultMeta) -> bool {
    meta.agent_return
        .as_ref()
        .is_none_or(|ret| ret.head == ret.base && ret.bundle_bytes == 0)
}

fn auth_cause_from_env(raw: Option<&str>) -> AuthFailureCause {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("revoked" | "token_revoked" | "auth_revoked") => AuthFailureCause::Revoked {},
        _ => AuthFailureCause::Http401 {},
    }
}

fn resolve_quota_reset_ms(
    reset_at_ms: Option<i64>,
    retry_after_ms: Option<i64>,
    now_ms: i64,
) -> Option<i64> {
    reset_at_ms.or_else(|| retry_after_ms.map(|delay| now_ms.saturating_add(delay)))
}

fn classify_structured_fault_tag(
    tag: Option<&str>,
    retry_after_ms: Option<i64>,
    reset_at_ms: Option<i64>,
    now_ms: i64,
    auth_cause_hint: Option<&str>,
) -> Option<RemoteFaultKind> {
    match tag.map(str::trim)? {
        "rate_limited" => Some(RemoteFaultKind::RateLimited { retry_after_ms }),
        "quota_exhausted" => Some(RemoteFaultKind::QuotaExhausted {
            reset_at_ms: resolve_quota_reset_ms(reset_at_ms, retry_after_ms, now_ms),
        }),
        "auth_revoked" => Some(RemoteFaultKind::AuthFailure {
            auth_cause: AuthFailureCause::Revoked {},
        }),
        "auth_failure" => Some(RemoteFaultKind::AuthFailure {
            auth_cause: auth_cause_from_env(auth_cause_hint),
        }),
        _ => None,
    }
}

/// Bounded exponential backoff delay in milliseconds for automatic retry
pub fn bounded_retry_delay_ms(attempt: u32, hint_ms: Option<i64>) -> i64 {
    if let Some(hint) = hint_ms {
        return spawn_task_recovery_aimd_clamp_cooldown_ms(
            hint,
            MIN_RATE_LIMIT_MS,
            MIN_RATE_LIMIT_MS,
            MAX_COOLDOWN_MS,
        );
    }
    match attempt {
        0 | 1 => 30_000,
        2 => 60_000,
        3 => 120_000,
        4 => 240_000,
        _ => 300_000,
    }
}

/// Compute the persisted cooldown deadline for a rate limit or quota exhaustion.
pub fn cooldown_until_ms(fault: &RemoteFaultKind, now_ms: i64) -> Option<i64> {
    match fault {
        RemoteFaultKind::RateLimited { retry_after_ms } => {
            let delay = retry_after_ms.map_or_else(
                || {
                    spawn_task_recovery_aimd_clamp_cooldown_ms(
                        0,
                        MIN_RATE_LIMIT_MS,
                        DEFAULT_RATE_LIMIT_MS,
                        MAX_COOLDOWN_MS,
                    )
                },
                |raw| {
                    spawn_task_recovery_aimd_clamp_cooldown_ms(
                        raw,
                        MIN_RATE_LIMIT_MS,
                        MIN_RATE_LIMIT_MS,
                        MAX_COOLDOWN_MS,
                    )
                },
            );
            Some(now_ms.saturating_add(delay))
        }
        RemoteFaultKind::QuotaExhausted { reset_at_ms } => {
            let raw = reset_at_ms
                .filter(|ts| *ts > now_ms)
                .map_or(0, |ts| ts.saturating_sub(now_ms));
            let delay = spawn_task_recovery_aimd_clamp_cooldown_ms(
                raw,
                1,
                DEFAULT_QUOTA_COOLDOWN_MS,
                MAX_COOLDOWN_MS,
            );
            Some(now_ms.saturating_add(delay))
        }
        RemoteFaultKind::AuthFailure { .. }
        | RemoteFaultKind::NodeDisconnect {}
        | RemoteFaultKind::ExitNoCommits { .. }
        | RemoteFaultKind::UnknownSideEffect { .. } => None,
    }
}

/// Decide whether a fault permits bounded automatic retry, requiring human
/// verification when side effects are unknown and escalating exhausted budgets.
#[must_use]
pub fn decide_auto_retry(
    side_effect_unknown: bool,
    fault_allows_auto_retry: bool,
    retries_used: i64,
    max_retries: i64,
) -> RetryGateDecision {
    spawn_task_recovery_aimd_decide_auto_retry(
        side_effect_unknown,
        fault_allows_auto_retry,
        retries_used,
        max_retries,
    )
}

/// Authentication standing of one quota pool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PoolAuthState {
    /// Credentials are valid and usable.
    Authorized {},
    /// Re-authentication has already been triggered once for this incident.
    ReauthRequired {
        /// Timestamp when re-auth was triggered.
        triggered_at_ms: i64,
        /// Cause of the re-auth trigger.
        cause: AuthFailureCause,
        /// Redacted human-readable reason.
        reason: String,
    },
}

impl_default_variant!(PoolAuthState => Authorized);

/// Folded runtime state of one quota pool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaPoolState {
    /// Pool identifier (redacted account/pool key, never plaintext secrets).
    pub pool_id: String,
    /// Pool cooldown expiration in epoch ms; skips every preset in this pool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooling_until_ms: Option<i64>,
    /// Current AIMD concurrency ceiling. A 429 halves it; success ramps it by one.
    #[serde(default = "default_pool_admission_cap")]
    pub admitted: u32,
    /// Configured upper bound for `admitted`.
    #[serde(default = "default_pool_admission_cap")]
    pub cap: u32,
    /// Earliest next recovery dispatch allowed by admission spacing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_admit_at_ms: Option<i64>,
    /// Consecutive HTTP 401 failures observed since last success or re-auth.
    pub consecutive_401: u32,
    /// Authentication standing (`Authorized` or `ReauthRequired`).
    pub auth_state: PoolAuthState,
    /// Count of times re-auth was triggered across the pool's history (for audit/tests).
    pub reauth_triggers: u32,
}

fn default_pool_admission_cap() -> u32 {
    DEFAULT_POOL_ADMISSION_CAP
}

impl Default for QuotaPoolState {
    fn default() -> Self {
        Self {
            pool_id: String::new(),
            cooling_until_ms: None,
            admitted: DEFAULT_POOL_ADMISSION_CAP,
            cap: DEFAULT_POOL_ADMISSION_CAP,
            next_admit_at_ms: None,
            consecutive_401: 0,
            auth_state: PoolAuthState::Authorized {},
            reauth_triggers: 0,
        }
    }
}

impl QuotaPoolState {
    /// Whether the pool is cooling at `now_ms`.
    pub fn is_cooling_at(&self, now_ms: i64) -> bool {
        self.cooling_until_ms.is_some_and(|until| until > now_ms)
    }

    /// Whether the pool is blocked awaiting re-authentication.
    pub fn needs_reauth(&self) -> bool {
        matches!(self.auth_state, PoolAuthState::ReauthRequired { .. })
    }
}

/// Why one pool cannot admit another recovery dispatch right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PoolWaitReason {
    /// The pool-level 429/quota cooldown has not expired.
    Cooling {},
    /// `active` jobs already occupy this pool's current AIMD ceiling.
    Concurrency {},
    /// The previous recovery admission is inside the spacing window.
    Spacing {},
}

impl PoolWaitReason {
    /// Stable human-readable label for recovery log lines.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cooling {} => "cooling",
            Self::Concurrency {} => "concurrency",
            Self::Spacing {} => "spacing",
        }
    }
}

/// Closed admission decision for one pool at one instant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolAdmission {
    /// A recovery dispatch may start now.
    Admit {
        /// Current AIMD concurrency ceiling.
        admitted: u32,
        /// Configured ceiling cap.
        cap: u32,
    },
    /// The dispatch must wait and leave its wake unconsumed.
    Wait {
        /// Earliest useful recheck time; `None` when waiting for a job slot.
        until_ms: Option<i64>,
        /// Closed wait cause.
        reason: PoolWaitReason,
    },
}

/// Durable quota-pool event persisted to `spawn_events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QuotaPoolEvent {
    /// Cool the entire quota pool until `cooling_until_ms`.
    Cooled {
        /// Pool identifier.
        pool_id: String,
        /// Cooldown expiration timestamp in ms.
        cooling_until_ms: i64,
        /// Reason (`rate_limited`, `quota_exhausted`).
        reason: String,
    },
    /// A recovery dispatch was admitted from this pool; establishes spacing.
    Admitted {
        /// Pool identifier.
        pool_id: String,
        /// New remote job identifier.
        job_id: String,
        /// Admission timestamp in ms.
        at_ms: i64,
    },
    /// Record an authentication failure (revoked or HTTP 401) on `pool_id`.
    AuthFailed {
        /// Pool identifier.
        pool_id: String,
        /// Failure cause (`revoked` or `http401`).
        cause: AuthFailureCause,
        /// Timestamp of the failure.
        at_ms: i64,
        /// Redacted reason.
        reason: String,
    },
    /// Record a successful execution on `pool_id`, resetting consecutive 401s.
    Succeeded {
        /// Pool identifier.
        pool_id: String,
    },
    /// Record completed re-authentication for `pool_id`, restoring authorization.
    ReauthCompleted {
        /// Pool identifier.
        pool_id: String,
        /// Actor who completed re-auth.
        by: String,
    },
}

/// Outcome of applying one [`QuotaPoolEvent`] to [`PoolTracker`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolEventOutcome {
    /// State updated with no new re-auth trigger.
    Updated {},
    /// This event transitioned the pool into `ReauthRequired` for the first time
    TriggerReauthOnce {
        /// Pool identifier requiring re-authentication.
        pool_id: String,
        /// Cause that triggered re-authentication.
        cause: AuthFailureCause,
    },
}

/// In-memory fold of durable [`QuotaPoolEvent`] records across all pools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolTracker {
    pools: BTreeMap<String, QuotaPoolState>,
    cap: u32,
}

impl Default for PoolTracker {
    fn default() -> Self {
        Self {
            pools: BTreeMap::new(),
            cap: DEFAULT_POOL_ADMISSION_CAP,
        }
    }
}

impl PoolTracker {
    /// Create a tracker with a specific AIMD ceiling cap.
    pub fn with_cap(cap: u32) -> Self {
        Self {
            cap: u32::try_from(spawn_task_recovery_aimd_aimd_cap_clamp(i64::from(cap)))
                .unwrap_or(1),
            ..Self::default()
        }
    }

    /// Fold a sequence of durable events in order.
    pub fn fold<'a>(events: impl IntoIterator<Item = &'a QuotaPoolEvent>) -> Self {
        let mut tracker = Self::default();
        for event in events {
            let _ = tracker.apply(event);
        }
        tracker
    }

    /// Fold events with an explicit configured ceiling cap.
    pub fn fold_with_cap<'a>(
        events: impl IntoIterator<Item = &'a QuotaPoolEvent>,
        cap: u32,
    ) -> Self {
        let mut tracker = Self::with_cap(cap);
        for event in events {
            let _ = tracker.apply(event);
        }
        tracker
    }

    /// Apply one event, returning [`PoolEventOutcome::TriggerReauthOnce`] ONLY on
    pub fn apply(&mut self, event: &QuotaPoolEvent) -> PoolEventOutcome {
        match event {
            QuotaPoolEvent::Cooled {
                pool_id,
                cooling_until_ms,
                ..
            } => {
                let entry = self.entry(pool_id);
                entry.cooling_until_ms = Some(
                    entry
                        .cooling_until_ms
                        .map_or(*cooling_until_ms, |prev| prev.max(*cooling_until_ms)),
                );
                entry.admitted = u32::try_from(spawn_task_recovery_aimd_aimd_step_on_throttle(
                    i64::from(entry.admitted),
                    i64::from(entry.cap),
                ))
                .unwrap_or(1);
                entry.next_admit_at_ms = None;
                PoolEventOutcome::Updated {}
            }
            QuotaPoolEvent::Admitted { pool_id, at_ms, .. } => {
                let entry = self.entry(pool_id);
                let next = at_ms.saturating_add(POOL_ADMISSION_SPACING_MS);
                entry.next_admit_at_ms =
                    Some(entry.next_admit_at_ms.map_or(next, |prev| prev.max(next)));
                PoolEventOutcome::Updated {}
            }
            QuotaPoolEvent::AuthFailed {
                pool_id,
                cause,
                at_ms,
                reason,
            } => {
                let entry = self.entry(pool_id);
                let already_triggered = entry.needs_reauth();
                if matches!(cause, AuthFailureCause::Http401 {}) {
                    entry.consecutive_401 = entry.consecutive_401.saturating_add(1);
                }
                let verified_cause = match cause {
                    AuthFailureCause::Revoked {} => AuthCause::Revoked,
                    AuthFailureCause::Http401 {} => AuthCause::Http401,
                };
                let should_trigger = spawn_task_recovery_aimd_should_trigger_reauth(
                    verified_cause,
                    i64::from(entry.consecutive_401),
                    already_triggered,
                );
                if should_trigger {
                    entry.auth_state = PoolAuthState::ReauthRequired {
                        triggered_at_ms: *at_ms,
                        cause: *cause,
                        reason: reason.clone(),
                    };
                    entry.reauth_triggers = entry.reauth_triggers.saturating_add(1);
                    PoolEventOutcome::TriggerReauthOnce {
                        pool_id: pool_id.clone(),
                        cause: *cause,
                    }
                } else {
                    PoolEventOutcome::Updated {}
                }
            }
            QuotaPoolEvent::Succeeded { pool_id } => {
                let entry = self.entry(pool_id);
                entry.consecutive_401 = 0;
                entry.admitted = u32::try_from(spawn_task_recovery_aimd_aimd_step_on_success(
                    i64::from(entry.admitted),
                    i64::from(entry.cap),
                ))
                .unwrap_or(1);
                PoolEventOutcome::Updated {}
            }
            QuotaPoolEvent::ReauthCompleted { pool_id, .. } => {
                let entry = self.entry(pool_id);
                entry.consecutive_401 = 0;
                entry.auth_state = PoolAuthState::Authorized {};
                entry.cooling_until_ms = None;
                PoolEventOutcome::Updated {}
            }
        }
    }

    /// Decide whether one more recovery dispatch may enter `pool_id`.
    ///
    /// `active_jobs` is the number of currently queued/leased/running agent
    /// jobs whose presets share this pool. Unknown pools start fully admitted.
    pub fn admission(&self, pool_id: &str, now_ms: i64, active_jobs: u32) -> PoolAdmission {
        let Some(pool) = self.pools.get(pool_id) else {
            if active_jobs >= self.cap {
                return PoolAdmission::Wait {
                    until_ms: None,
                    reason: PoolWaitReason::Concurrency {},
                };
            }
            return PoolAdmission::Admit {
                admitted: self.cap,
                cap: self.cap,
            };
        };
        if let Some(until_ms) = pool.cooling_until_ms.filter(|until| *until > now_ms) {
            return PoolAdmission::Wait {
                until_ms: Some(until_ms),
                reason: PoolWaitReason::Cooling {},
            };
        }
        if active_jobs >= pool.admitted {
            return PoolAdmission::Wait {
                until_ms: None,
                reason: PoolWaitReason::Concurrency {},
            };
        }
        if let Some(until_ms) = pool.next_admit_at_ms.filter(|until| *until > now_ms) {
            return PoolAdmission::Wait {
                until_ms: Some(until_ms),
                reason: PoolWaitReason::Spacing {},
            };
        }
        PoolAdmission::Admit {
            admitted: pool.admitted,
            cap: pool.cap,
        }
    }

    /// Look up one pool's folded state.
    pub fn get(&self, pool_id: &str) -> Option<&QuotaPoolState> {
        self.pools.get(pool_id)
    }

    fn entry(&mut self, pool_id: &str) -> &mut QuotaPoolState {
        let cap = self.cap;
        self.pools
            .entry(pool_id.to_string())
            .or_insert_with(|| QuotaPoolState {
                pool_id: pool_id.to_string(),
                admitted: cap,
                cap,
                ..QuotaPoolState::default()
            })
    }
}

/// Authorization standing of a failover candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CandidateAuth {
    /// Authorized for the task/project.
    Authorized {},
    /// Not authorized for the task/project.
    Unauthorized {},
    /// Subscription/credential explicitly revoked.
    Revoked {},
}

/// One candidate preset/account evaluated for peer failover.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailoverCandidate {
    /// Stable preset identifier.
    pub preset_id: String,
    /// Engine name (`claude`, `codex`, `agy`, ...).
    pub engine: String,
    /// Model name (`claude-sonnet-4-6`, ...).
    pub model: String,
    /// Independent quota pool key; presets sharing quota carry the same key.
    pub quota_pool: String,
    /// Proven skill grade.
    pub grade: SkillGrade,
    /// Authorization standing.
    pub authorization: CandidateAuth,
    /// Required capabilities advertised by this candidate.
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Context window capacity in tokens, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window_tokens: Option<u64>,
    /// Sustained requests-per-minute limit, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpm_limit: Option<u32>,
    /// Price ceiling metric in micro-USD per million tokens ($1.00 = 1_000_000).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_per_mtok_micros: Option<u64>,
    /// Routing cost rank (lower preferred).
    pub cost_rank: u32,
    /// Preset-level cooldown timestamp in ms, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooling_until_ms: Option<i64>,
}

/// Constraints a peer failover candidate must satisfy simultaneously.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateRequirements {
    /// Minimum required skill grade.
    pub required_grade: SkillGrade,
    /// Allowed engines (empty means any authorized engine).
    pub allowed_engines: Vec<String>,
    /// Allowed models (empty means any authorized model).
    pub allowed_models: Vec<String>,
    /// Required capability tags (every tag must be present on the candidate).
    pub required_capabilities: Vec<String>,
    /// Minimum required context window in tokens.
    pub min_context_tokens: Option<u64>,
    /// Minimum required rate limit (RPM).
    pub min_rpm: Option<u32>,
    /// Maximum allowed price per million tokens in micro-USD (unknown fails closed).
    pub max_price_per_mtok_micros: Option<u64>,
    /// Pools excluded from selection (failed pool + already-tried pools).
    pub exclude_pools: Vec<String>,
    /// Presets excluded from selection.
    pub exclude_presets: Vec<String>,
}

/// Why one candidate was rejected during peer failover admission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CandidateSkipReason {
    /// Preset itself was already tried or excluded.
    ExcludedPreset {},
    /// Candidate shares a quota pool with the failed/tried attempt (prevents shared-pool loops).
    SharedQuotaPool {
        /// Shared pool identifier.
        pool_id: String,
    },
    /// Candidate authorization is missing or revoked.
    Unauthorized {},
    /// Engine is outside the allowed engine list.
    EngineNotAllowed {},
    /// Model is outside the allowed model list.
    ModelNotAllowed {},
    /// Proven skill grade is below the task's required grade.
    InsufficientGrade {},
    /// Candidate is missing a required capability.
    MissingCapability {
        /// Name of the missing capability.
        capability: String,
    },
    /// Candidate context window is unknown or below `min_context_tokens`.
    InsufficientContext {},
    /// Candidate rate limit is unknown or below `min_rpm`.
    InsufficientRateLimit {},
    /// Candidate price is unknown or exceeds `max_price_per_mtok_micros`.
    ExceedsPriceCap {},
    /// Candidate's pool requires re-authentication.
    PoolReauthRequired {
        /// Pool identifier awaiting re-auth.
        pool_id: String,
    },
    /// Candidate or its quota pool is cooling until `until_ms`.
    Cooling {
        /// Cooldown expiration timestamp in ms.
        until_ms: i64,
    },
}

/// Audit record of a candidate skipped during failover selection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedCandidate {
    /// Rejected preset id.
    pub preset_id: String,
    /// Rejected candidate's quota pool.
    pub quota_pool: String,
    /// Why it was rejected.
    pub reason: CandidateSkipReason,
}

/// Closed outcome of peer failover candidate selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailoverSelection {
    /// An authorized, capable, independent-pool candidate was chosen.
    Selected {
        /// Chosen fallback candidate.
        candidate: FailoverCandidate,
        /// Audit list of candidates rejected before selecting `candidate`.
        skipped: Vec<SkippedCandidate>,
    },
    /// No eligible candidate is currently available.
    AllExhausted {
        /// Earliest persisted cooldown expiration across otherwise-eligible candidates, if any.
        earliest_recheck_at_ms: Option<i64>,
        /// Audit list of why every candidate was rejected.
        skipped: Vec<SkippedCandidate>,
    },
}

/// Select the cheapest eligible peer failover candidate satisfying engine/model
pub fn select_failover_candidate(
    candidates: &[FailoverCandidate],
    req: &CandidateRequirements,
    pools: &PoolTracker,
    now_ms: i64,
) -> FailoverSelection {
    let mut eligible: Vec<&FailoverCandidate> = Vec::new();
    let mut skipped: Vec<SkippedCandidate> = Vec::new();
    let mut earliest_recheck: Option<i64> = None;

    for candidate in candidates {
        match check_candidate(candidate, req, pools, now_ms) {
            Ok(()) => eligible.push(candidate),
            Err(reason) => {
                if let CandidateSkipReason::Cooling { until_ms } = &reason {
                    earliest_recheck =
                        Some(earliest_recheck.map_or(*until_ms, |prev| prev.min(*until_ms)));
                }
                skipped.push(SkippedCandidate {
                    preset_id: candidate.preset_id.clone(),
                    quota_pool: candidate.quota_pool.clone(),
                    reason,
                });
            }
        }
    }

    eligible.sort_by(|a, b| {
        a.cost_rank
            .cmp(&b.cost_rank)
            .then_with(|| a.preset_id.cmp(&b.preset_id))
    });

    if let Some(chosen) = eligible.first() {
        FailoverSelection::Selected {
            candidate: (*chosen).clone(),
            skipped,
        }
    } else {
        FailoverSelection::AllExhausted {
            earliest_recheck_at_ms: earliest_recheck,
            skipped,
        }
    }
}

fn check_candidate(
    c: &FailoverCandidate,
    req: &CandidateRequirements,
    pools: &PoolTracker,
    now_ms: i64,
) -> Result<(), CandidateSkipReason> {
    if req.exclude_presets.iter().any(|p| p == &c.preset_id) {
        return Err(CandidateSkipReason::ExcludedPreset {});
    }
    if req.exclude_pools.iter().any(|p| p == &c.quota_pool) {
        return Err(CandidateSkipReason::SharedQuotaPool {
            pool_id: c.quota_pool.clone(),
        });
    }
    if !matches!(c.authorization, CandidateAuth::Authorized {}) {
        return Err(CandidateSkipReason::Unauthorized {});
    }
    if !req.allowed_engines.is_empty() && !req.allowed_engines.iter().any(|e| e == &c.engine) {
        return Err(CandidateSkipReason::EngineNotAllowed {});
    }
    if !req.allowed_models.is_empty() && !req.allowed_models.iter().any(|m| m == &c.model) {
        return Err(CandidateSkipReason::ModelNotAllowed {});
    }
    if c.grade < req.required_grade {
        return Err(CandidateSkipReason::InsufficientGrade {});
    }
    if let Some(missing) = req
        .required_capabilities
        .iter()
        .find(|cap| !c.capabilities.iter().any(|have| have == *cap))
    {
        return Err(CandidateSkipReason::MissingCapability {
            capability: missing.clone(),
        });
    }
    if let Some(min_ctx) = req.min_context_tokens
        && c.context_window_tokens.is_none_or(|ctx| ctx < min_ctx)
    {
        return Err(CandidateSkipReason::InsufficientContext {});
    }
    if let Some(min_rpm) = req.min_rpm
        && c.rpm_limit.is_none_or(|rpm| rpm < min_rpm)
    {
        return Err(CandidateSkipReason::InsufficientRateLimit {});
    }
    if let Some(max_price) = req.max_price_per_mtok_micros
        && c.price_per_mtok_micros
            .is_none_or(|price| price > max_price)
    {
        return Err(CandidateSkipReason::ExceedsPriceCap {});
    }
    if let Some(pool) = pools.get(&c.quota_pool)
        && pool.needs_reauth()
    {
        return Err(CandidateSkipReason::PoolReauthRequired {
            pool_id: c.quota_pool.clone(),
        });
    }
    let pool_cool = pools
        .get(&c.quota_pool)
        .and_then(|pool| pool.cooling_until_ms)
        .filter(|until| *until > now_ms);
    let preset_cool = c.cooling_until_ms.filter(|until| *until > now_ms);
    let cool_until = match (pool_cool, preset_cool) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    if let Some(until_ms) = cool_until {
        return Err(CandidateSkipReason::Cooling { until_ms });
    }
    Ok(())
}

/// Why automatic recovery was halted by explicit control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RecoveryStopReason {
    /// Task was cancelled.
    Cancelled {},
    /// Mission or task was paused.
    Paused {},
    /// Operator explicitly took over handling the task.
    HumanTakeover {},
}

/// Why the task currently needs a human decision on Home and Task Detail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HumanDecisionReason {
    /// Bounded automatic retries hit the retry cap.
    RetriesExhausted {},
    /// Credential revocation or consecutive 401s require re-authentication.
    ReauthRequired {
        /// Redacted quota pool identifier.
        pool_id: String,
    },
    /// Interruption left external/push side effects unknown; blind replay refused.
    VerifySideEffect {},
    /// Upstream recorded multiple charges across the attempt chain; reconcile bills.
    ReconcileBilling {},
    /// Human explicitly took over the task.
    HumanTakeover {},
}

/// Who is currently responsible for advancing the task (surfaced on Home and Task Detail).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HandlerKind {
    /// Active worker executing on a node or local session.
    Worker {
        /// Node hosting the worker, if remote.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node: Option<String>,
        /// Engine running the worker.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        engine: Option<String>,
        /// Model running the worker.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    /// Automatic recovery scheduler waiting for the persisted retry/recheck timestamp.
    AutoRetry {
        /// Persisted Unix epoch ms when the task will wake once.
        next_retry_at_ms: i64,
        /// Current automatic retry count.
        attempt: u32,
        /// Maximum allowed automatic retries.
        max_attempts: u32,
    },
    /// Supervisor reviewing or coordinating the task.
    Supervisor {},
    /// Human decision or intervention required.
    Human {
        /// Closed reason explaining why a human is needed.
        reason: HumanDecisionReason,
    },
}

/// Closed outcome of one attempt in the task's recovery audit trail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AttemptOutcome {
    /// Throttled by transient HTTP 429.
    RateLimited {},
    /// Primary account/pool exhausted hard quota.
    QuotaExhausted {},
    /// Primary account failed authentication (revoked or 401).
    AuthFailure {},
    /// Worker node disconnected or lease fenced.
    NodeDisconnect {},
    /// Agent exited non-zero without commits.
    ExitNoCommits {},
    /// Side-effect state unknown; verification requested.
    UnknownSideEffect {},
    /// Peer failover candidate dispatched.
    FailoverDispatched {},
    /// Scheduled retry woke once after cooldown/backoff.
    ScheduledRetryWoken {},
    /// Attempt succeeded and reported its work.
    Succeeded {},
    /// Retry cap reached and escalated to human.
    Escalated {},
    /// Stopped by cancel, pause, or human takeover.
    Stopped {},
}

/// One durable audit entry recording an attempt (exhausted primary, failover,
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryAttemptRecord {
    /// 1-based attempt number in this recovery sequence.
    pub attempt: u32,
    /// Remote job id of this attempt.
    pub job_id: String,
    /// Timestamp when this event occurred in epoch ms.
    pub at_ms: i64,
    /// Engine used by this attempt, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    /// Model used by this attempt, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Preset id used by this attempt, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset_id: Option<String>,
    /// Redacted quota pool of this attempt, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_pool: Option<String>,
    /// Closed outcome of this attempt.
    pub outcome: AttemptOutcome,
    /// Redacted human-readable reason.
    pub reason: String,
    /// Fallback preset chosen when failing over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_to_preset: Option<String>,
    /// Fallback pool chosen when failing over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_to_pool: Option<String>,
    /// Scheduled next retry timestamp when waiting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_retry_at_ms: Option<i64>,
}

/// Closed phase of a task's durable recovery state machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RecoveryPhase {
    /// No active recovery wait or escalation.
    Clear {},
    /// Waiting to wake once at `next_retry_at_ms`.
    ScheduledRetry {
        /// Retry attempt count scheduled (1-based).
        attempt: u32,
        /// Cap on automatic retries.
        max_attempts: u32,
        /// Persisted Unix epoch ms when wake becomes due.
        next_retry_at_ms: i64,
        /// Monotonic wake sequence fenced by an idempotency key.
        wake_seq: u64,
        /// Triggering fault classification.
        fault: RemoteFaultKind,
        /// Human-readable reason.
        reason: String,
    },
    /// Escalated explicitly because automatic retries reached `max_attempts`.
    Escalated {
        /// Attempts spent before escalation.
        attempts: u32,
        /// Configured retry cap.
        max_attempts: u32,
        /// Last fault classification.
        fault: RemoteFaultKind,
        /// Human-readable escalation reason.
        reason: String,
    },
    /// Waiting for human re-authentication (triggered once per incident).
    ReauthRequired {
        /// Redacted quota pool needing re-auth.
        pool_id: String,
        /// Cause of auth failure.
        cause: AuthFailureCause,
        /// Human-readable reason.
        reason: String,
    },
    /// Side-effect state is unknown; blind replay refused until verified.
    NeedsVerification {
        /// Job whose side effects must be verified.
        job_id: String,
        /// Human-readable reason.
        reason: String,
    },
    /// Stopped immediately by cancel, pause, or human takeover.
    StoppedByControl {
        /// Control reason that stopped automatic redispatch.
        stop_reason: RecoveryStopReason,
        /// Actor who stopped automatic redispatch.
        by: String,
    },
}

impl_default_variant!(RecoveryPhase => Clear);

/// Durable task recovery event appended to `spawn_events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TaskRecoveryEvent {
    /// Primary failed and immediately failed over to an independent candidate.
    FailoverDispatched {
        /// Task id.
        task_id: i64,
        /// Exhausted/failed primary attempt audit record.
        primary: RecoveryAttemptRecord,
        /// Newly dispatched fallback job id.
        fallback_job_id: String,
    },
    /// All candidates exhausted or transient fault scheduled a bounded retry.
    RetryScheduled {
        /// Task id.
        task_id: i64,
        /// Attempt record for the fault that triggered the schedule.
        record: RecoveryAttemptRecord,
        /// Retry cap enforced for this task.
        max_attempts: u32,
        /// Persisted wake timestamp in ms.
        next_retry_at_ms: i64,
        /// Monotonic wake sequence fenced by `task-recovery:wake:{task}:{seq}`.
        wake_seq: u64,
        /// Classified fault.
        fault: RemoteFaultKind,
    },
    /// A scheduled retry woke once and dispatched a replacement job.
    WakeConsumed {
        /// Task id.
        task_id: i64,
        /// Wake sequence consumed.
        wake_seq: u64,
        /// Replacement job id dispatched by this wake.
        new_job_id: String,
        /// Timestamp when woken.
        at_ms: i64,
        /// Preset id used on wake, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preset_id: Option<String>,
        /// Pool used on wake, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        quota_pool: Option<String>,
    },
    /// Bounded automatic retries reached cap; explicitly escalated to human.
    Escalated {
        /// Task id.
        task_id: i64,
        /// Attempt record for the final fault.
        record: RecoveryAttemptRecord,
        /// Cap reached.
        max_attempts: u32,
        /// Classified fault.
        fault: RemoteFaultKind,
    },
    /// Authentication failure with no fallback; awaiting re-auth once.
    ReauthRequired {
        /// Task id.
        task_id: i64,
        /// Attempt record.
        record: RecoveryAttemptRecord,
        /// Redacted pool id.
        pool_id: String,
        /// Auth failure cause.
        cause: AuthFailureCause,
    },
    /// Side-effect state is unknown; blind replay blocked until verified.
    VerificationRequired {
        /// Task id.
        task_id: i64,
        /// Attempt record.
        record: RecoveryAttemptRecord,
    },
    /// Operator verified an unknown side-effect state and cleared the block.
    VerificationResolved {
        /// Task id.
        task_id: i64,
        /// Job id verified.
        job_id: String,
        /// Actor who verified.
        by: String,
        /// Resolution note.
        note: String,
        /// Timestamp in ms.
        at_ms: i64,
    },
    /// Automatic redispatch stopped immediately by cancel, pause, or takeover.
    ControlStopped {
        /// Task id.
        task_id: i64,
        /// Stop reason.
        stop_reason: RecoveryStopReason,
        /// Actor who stopped it.
        by: String,
        /// Timestamp in ms.
        at_ms: i64,
        /// Optional note.
        reason: String,
    },
    /// An execution succeeded and reported work (completes audit trail).
    AttemptSucceeded {
        /// Task id.
        task_id: i64,
        /// Attempt record of the successful delivery.
        record: RecoveryAttemptRecord,
    },
}

impl TaskRecoveryEvent {
    /// Task id owned by this event.
    pub fn task_id(&self) -> i64 {
        match self {
            Self::FailoverDispatched { task_id, .. }
            | Self::RetryScheduled { task_id, .. }
            | Self::WakeConsumed { task_id, .. }
            | Self::Escalated { task_id, .. }
            | Self::ReauthRequired { task_id, .. }
            | Self::VerificationRequired { task_id, .. }
            | Self::VerificationResolved { task_id, .. }
            | Self::ControlStopped { task_id, .. }
            | Self::AttemptSucceeded { task_id, .. } => *task_id,
        }
    }
}

/// Folded durable recovery state for one task.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TaskRecoveryState {
    /// Current phase.
    pub phase: RecoveryPhase,
    /// Number of bounded automatic retries consumed so far.
    pub auto_retries: u32,
    /// Highest wake sequence allocated so far.
    pub last_wake_seq: u64,
    /// Wake sequences already consumed (enforces at-most-once wake).
    pub consumed_wakes: BTreeSet<u64>,
    /// Job ids already handled by recovery (idempotency across restarts).
    pub handled_jobs: BTreeSet<String>,
    /// Pools already tried in this task's recovery chain (prevents loops).
    pub tried_pools: Vec<String>,
    /// Complete chronological audit trail of attempts.
    pub attempts: Vec<RecoveryAttemptRecord>,
    /// Last updated timestamp in ms.
    pub updated_at_ms: Option<i64>,
}

impl TaskRecoveryState {
    /// Fold durable events for one task in chronological order.
    pub fn fold<'a>(events: impl IntoIterator<Item = &'a TaskRecoveryEvent>) -> Self {
        let mut state = Self::default();
        for event in events {
            state.apply(event);
        }
        state
    }

    fn push_synthetic_attempt(
        &mut self,
        job_id: String,
        at_ms: i64,
        preset_id: Option<String>,
        quota_pool: Option<String>,
        outcome: AttemptOutcome,
        reason: String,
    ) {
        let attempt = u32::try_from(self.attempts.len()).unwrap_or(0) + 1;
        self.attempts.push(RecoveryAttemptRecord {
            attempt,
            job_id,
            at_ms,
            engine: None,
            model: None,
            preset_id,
            quota_pool,
            outcome,
            reason,
            fallback_to_preset: None,
            fallback_to_pool: None,
            next_retry_at_ms: None,
        });
    }

    fn apply_failover(&mut self, primary: &RecoveryAttemptRecord, fallback_job_id: &str) {
        self.handled_jobs.insert(primary.job_id.clone());
        if let Some(pool) = &primary.quota_pool
            && !self.tried_pools.contains(pool)
        {
            self.tried_pools.push(pool.clone());
        }
        self.attempts.push(primary.clone());
        self.push_synthetic_attempt(
            fallback_job_id.to_string(),
            primary.at_ms,
            primary.fallback_to_preset.clone(),
            primary.fallback_to_pool.clone(),
            AttemptOutcome::FailoverDispatched {},
            format!("failed over from {}", primary.job_id),
        );
        self.phase = RecoveryPhase::Clear {};
        self.updated_at_ms = Some(primary.at_ms);
    }

    fn record_job_phase(&mut self, record: &RecoveryAttemptRecord, phase: RecoveryPhase) {
        self.handled_jobs.insert(record.job_id.clone());
        self.attempts.push(record.clone());
        self.phase = phase;
        self.updated_at_ms = Some(record.at_ms);
    }

    fn apply_wake_consumed(
        &mut self,
        wake_seq: u64,
        new_job_id: &str,
        at_ms: i64,
        preset_id: Option<&str>,
        quota_pool: Option<&str>,
    ) {
        self.consumed_wakes.insert(wake_seq);
        self.last_wake_seq = self.last_wake_seq.max(wake_seq);
        self.push_synthetic_attempt(
            new_job_id.to_string(),
            at_ms,
            preset_id.map(str::to_string),
            quota_pool.map(str::to_string),
            AttemptOutcome::ScheduledRetryWoken {},
            format!("scheduled wake #{wake_seq} dispatched {new_job_id}"),
        );
        if matches!(self.phase, RecoveryPhase::ScheduledRetry { wake_seq: cur, .. } if cur == wake_seq)
        {
            self.phase = RecoveryPhase::Clear {};
        }
        self.updated_at_ms = Some(at_ms);
    }

    fn apply_control_stopped(
        &mut self,
        stop_reason: RecoveryStopReason,
        by: &str,
        at_ms: i64,
        reason: &str,
    ) {
        self.push_synthetic_attempt(
            "control".to_string(),
            at_ms,
            None,
            None,
            AttemptOutcome::Stopped {},
            reason.to_string(),
        );
        self.phase = RecoveryPhase::StoppedByControl {
            stop_reason,
            by: by.to_string(),
        };
        self.updated_at_ms = Some(at_ms);
    }

    /// Apply one durable event to the state.
    pub fn apply(&mut self, event: &TaskRecoveryEvent) {
        match event {
            TaskRecoveryEvent::FailoverDispatched {
                primary,
                fallback_job_id,
                ..
            } => self.apply_failover(primary, fallback_job_id),
            TaskRecoveryEvent::RetryScheduled {
                record,
                max_attempts,
                next_retry_at_ms,
                wake_seq,
                fault,
                ..
            } => {
                self.auto_retries = self.auto_retries.max(record.attempt);
                self.last_wake_seq = self.last_wake_seq.max(*wake_seq);
                let phase = RecoveryPhase::ScheduledRetry {
                    attempt: record.attempt,
                    max_attempts: *max_attempts,
                    next_retry_at_ms: *next_retry_at_ms,
                    wake_seq: *wake_seq,
                    fault: fault.clone(),
                    reason: record.reason.clone(),
                };
                self.record_job_phase(record, phase);
            }
            TaskRecoveryEvent::WakeConsumed {
                wake_seq,
                new_job_id,
                at_ms,
                preset_id,
                quota_pool,
                ..
            } => self.apply_wake_consumed(
                *wake_seq,
                new_job_id,
                *at_ms,
                preset_id.as_deref(),
                quota_pool.as_deref(),
            ),
            TaskRecoveryEvent::Escalated {
                record,
                max_attempts,
                fault,
                ..
            } => {
                self.auto_retries = self.auto_retries.max(*max_attempts);
                let phase = RecoveryPhase::Escalated {
                    attempts: record.attempt,
                    max_attempts: *max_attempts,
                    fault: fault.clone(),
                    reason: record.reason.clone(),
                };
                self.record_job_phase(record, phase);
            }
            TaskRecoveryEvent::ReauthRequired {
                record,
                pool_id,
                cause,
                ..
            } => {
                let phase = RecoveryPhase::ReauthRequired {
                    pool_id: pool_id.clone(),
                    cause: *cause,
                    reason: record.reason.clone(),
                };
                self.record_job_phase(record, phase);
            }
            TaskRecoveryEvent::VerificationRequired { record, .. } => {
                let phase = RecoveryPhase::NeedsVerification {
                    job_id: record.job_id.clone(),
                    reason: record.reason.clone(),
                };
                self.record_job_phase(record, phase);
            }
            TaskRecoveryEvent::VerificationResolved { at_ms, .. } => {
                if matches!(self.phase, RecoveryPhase::NeedsVerification { .. }) {
                    self.phase = RecoveryPhase::Clear {};
                }
                self.updated_at_ms = Some(*at_ms);
            }
            TaskRecoveryEvent::ControlStopped {
                stop_reason,
                by,
                at_ms,
                reason,
                ..
            } => self.apply_control_stopped(*stop_reason, by, *at_ms, reason),
            TaskRecoveryEvent::AttemptSucceeded { record, .. } => {
                self.record_job_phase(record, RecoveryPhase::Clear {});
            }
        }
    }

    /// Whether automatic redispatch is due right now, returning the `wake_seq`
    pub fn due_wake_seq(
        &self,
        task_state: &str,
        mission_active_unpaused: bool,
        now_ms: i64,
    ) -> Option<u64> {
        if !mission_active_unpaused {
            return None;
        }
        if matches!(task_state, "cancelled" | "landed" | "accepted") {
            return None;
        }
        match &self.phase {
            RecoveryPhase::ScheduledRetry {
                next_retry_at_ms,
                wake_seq,
                ..
            } if now_ms >= *next_retry_at_ms && !self.consumed_wakes.contains(wake_seq) => {
                Some(*wake_seq)
            }
            _ => None,
        }
    }

    /// Next monotonic wake sequence to allocate for this task.
    pub fn next_wake_seq(&self) -> u64 {
        self.last_wake_seq.saturating_add(1)
    }
}

/// One preserved upstream billing/cost record attached to a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskChargeRecord {
    /// Task id billed.
    pub task_id: i64,
    /// Execution id (`exec_<job_id>` or local execution id).
    pub execution_id: String,
    /// Upstream provider message/bill identifier.
    pub message_id: String,
    /// Model billed.
    pub model: String,
    /// Preserved exact decimal USD string (e.g. `"0.300000"`).
    pub usd: String,
    /// Event timestamp in epoch ms.
    pub at_ms: i64,
}

/// Reconciliation flag raised when upstream actually billed at least two
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BillingReconciliationAlert {
    /// Task id with multiple billed executions.
    pub task_id: i64,
    /// Number of distinct billed executions represented by [`Self::preserved_bills`].
    pub bill_count: usize,
    /// Sum of preserved execution totals in exact decimal USD.
    pub total_usd: String,
    /// Human-readable reconciliation explanation.
    pub reason: String,
    /// One aggregated record per distinct billed execution, kept for verification.
    pub preserved_bills: Vec<TaskChargeRecord>,
}

struct ExecutionBill {
    total_nanos: i128,
    first_at_ms: i64,
    latest_at_ms: i64,
    message_id: String,
    model: String,
}

/// Detect potential upstream double-billing on a task.
pub fn detect_duplicate_charges(
    task_id: i64,
    charges: &[TaskChargeRecord],
    had_recovery_or_retry: bool,
) -> Option<BillingReconciliationAlert> {
    if !had_recovery_or_retry {
        return None;
    }

    let mut bills_by_execution: BTreeMap<&str, ExecutionBill> = BTreeMap::new();
    let mut total_nanos: i128 = 0;
    for bill in charges {
        if bill.task_id != task_id {
            continue;
        }
        let Some(nanos) = parse_usd_nanos(&bill.usd).filter(|n| *n > 0) else {
            continue;
        };
        total_nanos = total_nanos.saturating_add(nanos);
        let entry = bills_by_execution
            .entry(bill.execution_id.as_str())
            .or_insert_with(|| ExecutionBill {
                total_nanos: 0,
                first_at_ms: bill.at_ms,
                latest_at_ms: bill.at_ms,
                message_id: bill.message_id.clone(),
                model: bill.model.clone(),
            });
        entry.total_nanos = entry.total_nanos.saturating_add(nanos);
        if bill.at_ms < entry.first_at_ms {
            entry.first_at_ms = bill.at_ms;
            entry.message_id.clone_from(&bill.message_id);
            entry.model.clone_from(&bill.model);
        }
        if bill.at_ms > entry.latest_at_ms {
            entry.latest_at_ms = bill.at_ms;
        }
    }

    if bills_by_execution.len() < 2 {
        return None;
    }

    let mut executions: Vec<(&str, ExecutionBill)> = bills_by_execution.into_iter().collect();
    executions.sort_by(|a, b| {
        a.1.first_at_ms
            .cmp(&b.1.first_at_ms)
            .then_with(|| a.0.cmp(b.0))
    });
    let preserved_bills: Vec<TaskChargeRecord> = executions
        .into_iter()
        .map(|(execution_id, bill)| TaskChargeRecord {
            task_id,
            execution_id: execution_id.to_string(),
            message_id: bill.message_id,
            model: bill.model,
            usd: format_usd_nanos(bill.total_nanos),
            at_ms: bill.latest_at_ms,
        })
        .collect();

    let total_usd = format_usd_nanos(total_nanos);
    let bill_count = preserved_bills.len();
    let reason = format!(
        "upstream billed {bill_count} distinct execution(s) across a retry/recovery \
         chain for task #{task_id} (total ${total_usd}); per-execution totals are \
         preserved for manual reconciliation"
    );
    Some(BillingReconciliationAlert {
        task_id,
        bill_count,
        total_usd,
        reason,
        preserved_bills,
    })
}

fn parse_usd_nanos(raw: &str) -> Option<i128> {
    let s = raw.trim();
    if s.is_empty() || s.starts_with('-') {
        return None;
    }
    let (whole_str, frac_str) = match s.split_once('.') {
        Some((w, f)) => (w, f),
        None => (s, ""),
    };
    let whole: i128 = whole_str.parse().ok()?;
    let mut frac_scaled: i128 = 0;
    let mut digits = 0usize;
    for ch in frac_str.chars().take(9) {
        let d = i128::from(ch.to_digit(10)?);
        frac_scaled = frac_scaled * 10 + d;
        digits += 1;
    }
    for _ in digits..9 {
        frac_scaled *= 10;
    }
    whole.checked_mul(1_000_000_000)?.checked_add(frac_scaled)
}

fn format_usd_nanos(nanos: i128) -> String {
    let whole = nanos / 1_000_000_000;
    let frac = (nanos % 1_000_000_000).unsigned_abs();
    let frac_str = format!("{frac:09}");
    let trimmed = frac_str.trim_end_matches('0');
    if trimmed.len() <= 2 {
        format!("{whole}.{:02}", frac / 10_000_000)
    } else {
        format!("{whole}.{trimmed}")
    }
}

/// Serialized recovery summary attached to a task on `/api/missions` and read
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRecoveryView {
    /// Who is currently responsible for advancing this task.
    pub handler: HandlerKind,
    /// Current durable recovery phase.
    pub phase: RecoveryPhase,
    /// Chronological audit trail of recovery attempts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attempts: Vec<RecoveryAttemptRecord>,
    /// Billing reconciliation warning when upstream billed multiple distinct charges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing_reconciliation: Option<BillingReconciliationAlert>,
    /// Last recovery state update timestamp in ms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at_ms: Option<i64>,
}

/// Active worker context passed when building a [`TaskRecoveryView`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActiveWorkerInfo {
    /// Node hosting the active job, if remote.
    pub node: Option<String>,
    /// Engine name, if known.
    pub engine: Option<String>,
    /// Model name, if known.
    pub model: Option<String>,
}

/// Project the durable recovery state + billing reconciliation into the single
pub fn build_recovery_view(
    state: &TaskRecoveryState,
    billing: Option<BillingReconciliationAlert>,
    worker: &ActiveWorkerInfo,
) -> Option<TaskRecoveryView> {
    let has_activity = !matches!(state.phase, RecoveryPhase::Clear {})
        || !state.attempts.is_empty()
        || billing.is_some();
    if !has_activity {
        return None;
    }
    let handler = match &state.phase {
        RecoveryPhase::ScheduledRetry {
            next_retry_at_ms,
            attempt,
            max_attempts,
            ..
        } => HandlerKind::AutoRetry {
            next_retry_at_ms: *next_retry_at_ms,
            attempt: *attempt,
            max_attempts: *max_attempts,
        },
        RecoveryPhase::Escalated { .. } => HandlerKind::Human {
            reason: HumanDecisionReason::RetriesExhausted {},
        },
        RecoveryPhase::ReauthRequired { pool_id, .. } => HandlerKind::Human {
            reason: HumanDecisionReason::ReauthRequired {
                pool_id: pool_id.clone(),
            },
        },
        RecoveryPhase::NeedsVerification { .. } => HandlerKind::Human {
            reason: HumanDecisionReason::VerifySideEffect {},
        },
        RecoveryPhase::StoppedByControl {
            stop_reason: RecoveryStopReason::HumanTakeover {},
            ..
        } => HandlerKind::Human {
            reason: HumanDecisionReason::HumanTakeover {},
        },
        RecoveryPhase::StoppedByControl { .. } => HandlerKind::Supervisor {},
        RecoveryPhase::Clear {} => {
            if billing.is_some() {
                HandlerKind::Human {
                    reason: HumanDecisionReason::ReconcileBilling {},
                }
            } else {
                HandlerKind::Worker {
                    node: worker.node.clone(),
                    engine: worker.engine.clone(),
                    model: worker.model.clone(),
                }
            }
        }
    };
    Some(TaskRecoveryView {
        handler,
        phase: state.phase.clone(),
        attempts: state.attempts.clone(),
        billing_reconciliation: billing,
        updated_at_ms: state.updated_at_ms,
    })
}

#[cfg(test)]
#[path = "task_recovery_tests.rs"]
mod tests;
