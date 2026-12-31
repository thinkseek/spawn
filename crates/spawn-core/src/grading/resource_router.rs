//! Deterministic execution resource selection and explainability (issue #737).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::{FrictionBucket, GradedPreset, PresetState, SkillGrade, TaskDifficulty, TaskUrgency};

mod effect_scoring;
/// Cairn-generated zero-unsafe `GlobalEffectScorer` kernel
/// (`spec/cairn/effect_scoring.ca`, `spec/cairn/effect_scoring.proof.json`).
#[allow(missing_docs, clippy::enum_variant_names)]
#[rustfmt::skip]
pub mod effect_scoring_verified;
mod explain;

use effect_scoring::apply_global_effect_loss;
use explain::{compare_candidates, explain_not_chosen, explain_winner};

/// Basis-point denominator (`100.00%`).
pub const BPS_SCALE: u64 = 10_000;

/// Minimum judged peer-task samples required before empirical delivery metrics
pub const MIN_EVIDENCE_SAMPLES: u32 = super::DEMOTE_MIN_TOTAL;

/// Default TTL in seconds before a quota reading becomes stale (`unknown`).
pub const DEFAULT_QUOTA_TTL_SECS: u64 = 300;

/// Quota reset horizon (2 hours) within which remaining subscription quota
pub const NEAR_RESET_SECS: u64 = 7_200;

/// Imputed value of delivery time under [`RoutingPolicy::Auto`] (`$0.001/s`).
pub const AUTO_TIME_VALUE_MICRO_USD_PER_SEC: u64 = 1_000;

const MAX_EXTRA_REWORK_BPS: u64 = 50_000;

pub(crate) fn rounded_bps(num: u64, den: u64) -> Option<u32> {
    let bps = num
        .saturating_mul(BPS_SCALE)
        .saturating_add(den / 2)
        .checked_div(den)?;
    Some(u32::try_from(bps.min(BPS_SCALE)).unwrap_or(10_000))
}

pub(crate) fn rounded_div(sum: u64, count: u64) -> u64 {
    sum.saturating_add(count / 2)
        .checked_div(count)
        .unwrap_or(0)
}

/// User-selectable execution resource routing policy.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum RoutingPolicy {
    /// Balanced expected delivery cost (cash + opportunity cost + delivery time).
    #[default]
    Auto,
    /// Prefer subscription-covered resources and expiring quota before cash spend.
    SubscriptionFirst,
    /// Maximize empirical peer-task first-pass rate (or trusted grade on cold start).
    QualityFirst,
    /// Minimize expected end-to-end delivery time (queue + prep + exec + verify + rework).
    SpeedFirst,
}

impl RoutingPolicy {
    /// All four policies in canonical UI/CLI order.
    pub const ALL: [Self; 4] = [
        Self::Auto,
        Self::SubscriptionFirst,
        Self::QualityFirst,
        Self::SpeedFirst,
    ];
    /// Parse a wire policy name.
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim().to_ascii_lowercase();
        Self::ALL.into_iter().find(|p| p.as_str() == trimmed)
    }
}

impl_str_enum!(RoutingPolicy, as_str {
    Auto => "auto",
    SubscriptionFirst => "subscription-first",
    QualityFirst => "quality-first",
    SpeedFirst => "speed-first",
});
impl_display_as_str!(RoutingPolicy);

/// Data sensitivity scope enforced during hard filtering.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum DataScope {
    /// Publicly shareable code or docs.
    Public,
    /// Standard internal repository workspace.
    #[default]
    Internal,
    /// Sensitive data allowed only on explicitly authorized resources.
    Confidential,
    /// Must remain on local/self-hosted execution resources.
    LocalOnly,
}

impl_str_enum!(DataScope, as_str {
    Public => "public",
    Internal => "internal",
    Confidential => "confidential",
    LocalOnly => "local_only",
});

impl DataScope {
    /// Parse a wire data scope name.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "public" => Some(Self::Public),
            "internal" => Some(Self::Internal),
            "confidential" => Some(Self::Confidential),
            "local_only" | "local-only" => Some(Self::LocalOnly),
            _ => None,
        }
    }
}

/// Explicit lock pinning a task to one preset, model, engine, or node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "lock_kind", rename_all = "snake_case")]
pub enum ResourceLock {
    /// Pin to a specific graded preset id.
    Preset {
        /// Required `preset_id`.
        preset_id: String,
    },
    /// Pin to a specific model label.
    Model {
        /// Required `model_label`.
        model_label: String,
    },
    /// Pin to a specific engine / driver name.
    Engine {
        /// Required engine name.
        engine: String,
    },
    /// Pin to a specific node id or node name.
    Node {
        /// Required node identifier or name.
        node: String,
    },
}

impl ResourceLock {
    fn matches(&self, candidate: &ResourceCandidate, engine: &str) -> bool {
        match self {
            Self::Preset { preset_id } => candidate.preset.preset_id == *preset_id,
            Self::Model { model_label } => candidate.preset.model_label == *model_label,
            Self::Engine { engine: wanted } => {
                engine == *wanted || candidate.preset.engine_label == *wanted
            }
            Self::Node { node } => {
                candidate.node.node_id == *node || candidate.node.node_name == *node
            }
        }
    }

    fn describe(&self) -> String {
        match self {
            Self::Preset { preset_id } => format!("preset:{preset_id}"),
            Self::Model { model_label } => format!("model:{model_label}"),
            Self::Engine { engine } => format!("engine:{engine}"),
            Self::Node { node } => format!("node:{node}"),
        }
    }
}

/// Paid-spend admission policy for a dispatch request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum PaidMode {
    /// Only zero-incremental-cash (subscription/free) candidates are permitted.
    SubscriptionOnly {},
    /// Incremental cash spend is allowed up to `max_incremental_cash_micro_usd`.
    AllowPaidUpToCap {},
    /// Incremental cash spend is allowed without a per-task cap.
    AllowPaidUnbounded {},
}

impl_default_variant!(
    PaidMode => AllowPaidUpToCap,
    SandboxRequirement => UnattendedNamespace,
    QuotaGuard => AllowUnknownConservative,
    BusyNodePolicy => QueueWithWait,
    PermissionState => Authorized,
    NodeHealthState => Ready,
    NodeIsolation => Namespace,
    WarmBaseState => Cold,
);

/// Budget guard checked during hard filtering.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetConstraint {
    /// Whether paid cash spend is permitted at all.
    #[serde(default)]
    pub paid_mode: PaidMode,
    /// Per-task maximum incremental cash spend in micro-USD.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_incremental_cash_micro_usd: Option<u64>,
}

/// Sandbox isolation requirement for a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "requirement", rename_all = "snake_case")]
pub enum SandboxRequirement {
    /// Unattended execution requiring a verified namespace sandbox.
    UnattendedNamespace {},
    /// Attended execution pinned to a specific operator node name.
    AttendedNode {
        /// Expected node name.
        node_name: String,
    },
    /// No sandbox restriction.
    Any {},
}

/// How stale/unknown quota readings are handled during hard filtering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "guard", rename_all = "snake_case")]
pub enum QuotaGuard {
    /// Keep candidate with `quota_status: unknown` and conservative opportunity cost (never assumed full).
    AllowUnknownConservative {},
    /// Reject candidates whose quota reading is stale or unavailable.
    RequireFreshQuota {},
}

/// How a full node (`free_slots == 0`) is handled during hard filtering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "queue_policy", rename_all = "snake_case")]
pub enum BusyNodePolicy {
    /// Allow queueing on a healthy busy node while penalizing its queue wait in time estimates.
    QueueWithWait {},
    /// Hard-filter any node with `free_slots == 0`.
    RequireFreeSlot {},
}

/// All task-level constraints passed to [`select_resource`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceRoutingRequest {
    /// Initial task difficulty.
    pub difficulty: TaskDifficulty,
    /// Prior quality rejections (steps up required grade via [`TaskDifficulty::for_rework`]).
    #[serde(default)]
    pub quality_rejections: u32,
    /// User-selected routing policy.
    #[serde(default)]
    pub policy: RoutingPolicy,
    /// Waiting mode (`interactive` default vs `async` background/batch).
    #[serde(default)]
    pub urgency: TaskUrgency,
    /// Optional explicit resource lock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock: Option<ResourceLock>,
    /// Required model capability tags (`tool_use`, `vision`, `reasoning`, ...).
    #[serde(default)]
    pub required_capabilities: Vec<String>,
    /// Minimum required model context window in tokens (`0` = unconstrained).
    #[serde(default)]
    pub min_context_tokens: u32,
    /// Data sensitivity scope of this task.
    #[serde(default)]
    pub data_scope: DataScope,
    /// Budget / paid-spend constraint.
    #[serde(default)]
    pub budget: BudgetConstraint,
    /// Minimum required available host memory in MiB (`0` = unconstrained).
    #[serde(default)]
    pub min_node_mem_mb: u64,
    /// Sandbox/attendance requirement.
    #[serde(default)]
    pub sandbox: SandboxRequirement,
    /// Required node placement labels (all must be present on the node).
    #[serde(default)]
    pub required_node_labels: Vec<String>,
    /// Maximum acceptable queue wait in seconds (`None` = unconstrained).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_queue_wait_secs: Option<u64>,
    /// Busy-node admission rule (`QueueWithWait` vs `RequireFreeSlot`).
    #[serde(default)]
    pub busy_node_policy: BusyNodePolicy,
    /// Quota staleness TTL in seconds; readings older than this become `unknown`.
    #[serde(default = "default_quota_ttl_secs")]
    pub quota_ttl_secs: u64,
    /// How unknown/stale quota is treated during hard filtering.
    #[serde(default)]
    pub quota_guard: QuotaGuard,
}

const fn default_quota_ttl_secs() -> u64 {
    DEFAULT_QUOTA_TTL_SECS
}

impl Default for ResourceRoutingRequest {
    fn default() -> Self {
        Self {
            difficulty: TaskDifficulty::L2,
            quality_rejections: 0,
            policy: RoutingPolicy::Auto,
            urgency: TaskUrgency::Interactive,
            lock: None,
            required_capabilities: Vec::new(),
            min_context_tokens: 0,
            data_scope: DataScope::Internal,
            budget: BudgetConstraint::default(),
            min_node_mem_mb: 0,
            sandbox: SandboxRequirement::Any {},
            required_node_labels: Vec::new(),
            max_queue_wait_secs: None,
            busy_node_policy: BusyNodePolicy::QueueWithWait {},
            quota_ttl_secs: DEFAULT_QUOTA_TTL_SECS,
            quota_guard: QuotaGuard::AllowUnknownConservative {},
        }
    }
}

/// Authorization state of a candidate for the current project/principal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PermissionState {
    /// Candidate is authorized to run this task.
    Authorized {},
    /// Candidate is denied by project/account authorization or revoked lease.
    Denied {
        /// Redacted reason.
        reason: String,
    },
}

/// Model capabilities advertised by a candidate preset.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCapabilities {
    /// Supported capability tags (`tool_use`, `vision`, `reasoning`, ...).
    #[serde(default)]
    pub tags: Vec<String>,
    /// Maximum context window in tokens (`0` = unknown/unreported).
    #[serde(default)]
    pub max_context_tokens: u32,
}

/// Billing model separating incremental cash spend from subscription quota.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BillingSpec {
    /// Covered by a shared subscription quota pool (`0` incremental cash).
    Subscription {
        /// Shared quota pool identifier.
        pool_id: String,
        /// Quota units consumed per pass.
        unit_cost_units: u64,
        /// Equivalent opportunity cost per pass in micro-USD (never cash spend).
        base_opportunity_micro_usd: u64,
    },
    /// Billed as incremental cash per execution pass.
    PayPerUse {
        /// Estimated cash cost for one pass in micro-USD (`None` = unpriced).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        per_pass_cash_micro_usd: Option<u64>,
    },
    /// Subscription pool with paid overflow when the pool is exhausted.
    HybridOverflow {
        /// Shared quota pool identifier.
        pool_id: String,
        /// Quota units consumed per pass when covered by the pool.
        unit_cost_units: u64,
        /// Equivalent opportunity cost per pass when using pool quota.
        base_opportunity_micro_usd: u64,
        /// Incremental cash cost per pass if overflowing to paid API (`None` = unpriced).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        overflow_per_pass_cash_micro_usd: Option<u64>,
    },
}

/// Raw quota pool reading before staleness normalization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum QuotaSnapshotInput {
    /// Observed quota counters at `observed_at_ms`.
    Observed {
        /// Reported remaining units before subtracting shared in-flight reservations.
        remaining_units: u64,
        /// Total pool capacity units for the window.
        total_units: u64,
        /// Units currently reserved/in-flight across all presets sharing this pool.
        reserved_units: u64,
        /// Observation timestamp in Unix epoch milliseconds.
        observed_at_ms: i64,
        /// Scheduled quota reset timestamp in Unix epoch milliseconds, if known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resets_at_ms: Option<i64>,
    },
    /// Explicitly known to be exhausted.
    Exhausted {
        /// Scheduled reset/recovery timestamp in Unix epoch milliseconds, if known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resets_at_ms: Option<i64>,
    },
    /// No official quota telemetry available.
    Unavailable {},
}

/// Shared quota pool state referenced by one or more candidates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedQuotaPool {
    /// Stable shared pool identifier (`provider:account_hash` or Keep entry id).
    pub pool_id: String,
    /// Latest raw quota telemetry.
    pub snapshot: QuotaSnapshotInput,
    /// Active pool-level cooldown end timestamp (e.g. after 429/exhaustion).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooling_until_ms: Option<i64>,
}

/// Normalized quota state at evaluation time: stale data ALWAYS resolves to
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum QuotaFreshness {
    /// Fresh observation within TTL with verified remaining capacity.
    Fresh {
        /// Remaining units after subtracting shared in-flight reservations.
        remaining_units: u64,
        /// Pool capacity units for the window.
        total_units: u64,
        /// Seconds until scheduled quota reset, if known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resets_in_secs: Option<u64>,
    },
    /// Stale or absent quota telemetry: NEVER assumed full.
    Unknown {
        /// Age of the stale reading in seconds (`None` when never observed).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stale_age_secs: Option<u64>,
    },
    /// Exhausted or actively cooling.
    Exhausted {
        /// Seconds until reset or cooldown end, if known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resets_in_secs: Option<u64>,
    },
    /// Candidate is pay-per-use and does not draw from a subscription pool.
    NotApplicable {},
}

impl SharedQuotaPool {
    /// Resolve pool freshness at `now_ms` against `ttl_secs`.
    pub fn resolve(&self, now_ms: i64, ttl_secs: u64) -> QuotaFreshness {
        if let Some(until) = self.cooling_until_ms.filter(|&until| until > now_ms) {
            let secs = u64::try_from(until.saturating_sub(now_ms)).unwrap_or(0) / 1000;
            return QuotaFreshness::Exhausted {
                resets_in_secs: Some(secs),
            };
        }
        let secs_until =
            |at: i64| u64::try_from(at.saturating_sub(now_ms).max(0)).unwrap_or(0) / 1000;
        match self.snapshot {
            QuotaSnapshotInput::Unavailable {} => QuotaFreshness::Unknown {
                stale_age_secs: None,
            },
            QuotaSnapshotInput::Exhausted { resets_at_ms } => QuotaFreshness::Exhausted {
                resets_in_secs: resets_at_ms.map(secs_until),
            },
            QuotaSnapshotInput::Observed {
                remaining_units,
                total_units,
                reserved_units,
                observed_at_ms,
                resets_at_ms,
            } => {
                if observed_at_ms > now_ms {
                    return QuotaFreshness::Unknown {
                        stale_age_secs: None,
                    };
                }
                let age_secs =
                    u64::try_from(now_ms.saturating_sub(observed_at_ms)).unwrap_or(u64::MAX) / 1000;
                if age_secs > ttl_secs {
                    return QuotaFreshness::Unknown {
                        stale_age_secs: Some(age_secs),
                    };
                }
                let resets_in_secs = resets_at_ms.map(secs_until);
                let effective = remaining_units.saturating_sub(reserved_units);
                if effective == 0 {
                    QuotaFreshness::Exhausted { resets_in_secs }
                } else {
                    QuotaFreshness::Fresh {
                        remaining_units: effective,
                        total_units: total_units.max(effective),
                        resets_in_secs,
                    }
                }
            }
        }
    }
}

/// Closed operational health of a candidate execution node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum NodeHealthState {
    /// Active and beating normally.
    Ready {},
    /// Offline / lost heartbeat / revoked.
    Offline {},
    /// Operator-drained (refuses new leases).
    Drained {},
    /// Fault-degraded after repeated host faults.
    Degraded {},
}

/// Closed sandbox isolation posture of a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "isolation", rename_all = "snake_case")]
pub enum NodeIsolation {
    /// Verified Linux namespace (`bwrap`) sandbox.
    Namespace {},
    /// No namespace sandbox (attended only).
    Unisolated {},
}

/// Whether the node holds a warm workspace base cache for this task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cache", rename_all = "snake_case")]
pub enum WarmBaseState {
    /// Base commit is cached locally (faster prep).
    Warm {},
    /// Cold workspace checkout required.
    Cold {},
}

/// Node resource and queue snapshot evaluated alongside a preset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeResourceSnapshot {
    /// Unique node identifier (`SHA-256` hex or `"local"`).
    pub node_id: String,
    /// Human-readable node name (`n252`, `n199`, `local`, ...).
    pub node_name: String,
    /// Node health state.
    #[serde(default)]
    pub health: NodeHealthState,
    /// Sandbox isolation posture.
    #[serde(default)]
    pub isolation: NodeIsolation,
    /// Engines supported by this node (`claude`, `agy`, `codex`, ...).
    #[serde(default)]
    pub supported_engines: Vec<String>,
    /// Per-engine model allowlists advertised by `spec.engine_models`.
    /// When an engine key is present and non-empty, only listed models may run on this node.
    #[serde(default)]
    pub engine_models: BTreeMap<String, Vec<String>>,
    /// Placement labels advertised by this node.
    #[serde(default)]
    pub labels: Vec<String>,
    /// Total configured slots for the candidate's engine (`0` = engine unavailable).
    pub capacity_slots: u64,
    /// Currently free slots for the candidate's engine.
    pub free_slots: u64,
    /// Number of queued jobs ahead on this node.
    #[serde(default)]
    pub active_queue_depth: u64,
    /// Estimated queue wait in seconds caused by current node load/backlog.
    #[serde(default)]
    pub estimated_queue_wait_secs: u64,
    /// 1-minute load average scaled by 1000.
    #[serde(default)]
    pub load1_milli: u64,
    /// Available memory in MiB.
    pub mem_available_mb: u64,
    /// Warm base cache status.
    #[serde(default)]
    pub warm_base: WarmBaseState,
}

/// Outcome of one historical peer task, strictly separating agent quality from
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PeerOutcome {
    /// Accepted/landed with zero quality rejections.
    FirstPass {},
    /// Required one or more quality-driven rework rounds.
    QualityRework {
        /// Number of quality rework rounds.
        rework_rounds: u32,
        /// Total rework time spent in seconds.
        rework_secs: u64,
    },
    /// Hit execution timeout (failed clean exit within SLA; counted against clean delivery).
    Timeout {
        /// Execution seconds elapsed before timeout.
        exec_secs: u64,
    },
    /// Failed or interrupted by infrastructure friction; NEVER penalized against model quality.
    InfraFault {
        /// Closed system friction bucket.
        bucket: FrictionBucket,
    },
}

/// One peer-task timing and quality sample used to build [`PeerTaskStats`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerTaskObservation {
    /// Preset that originally ran the task.
    pub preset_id: String,
    /// Task difficulty tier.
    pub difficulty: TaskDifficulty,
    /// Quality vs infrastructure outcome classification.
    pub outcome: PeerOutcome,
    /// Observed queue wait in seconds.
    pub queue_secs: u64,
    /// Observed workspace/context prep time in seconds.
    pub prep_secs: u64,
    /// Observed initial execution time in seconds.
    pub exec_secs: u64,
    /// Observed review/gate verification time in seconds.
    pub verify_secs: u64,
}

/// Aggregated peer-task statistics for one `(preset_id, difficulty)` slice.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerTaskStats {
    /// Judged peer tasks (`FirstPass` + `QualityRework`; infra faults strictly excluded).
    pub judged_samples: u32,
    /// Judged peer tasks that passed on the first attempt.
    pub first_pass_samples: u32,
    /// Judged peer tasks that timed out before clean exit.
    #[serde(default)]
    pub timeout_samples: u32,
    /// Infrastructure-fault observations excluded from model quality.
    pub infra_fault_samples: u32,
    /// Sum of quality rework rounds across judged tasks.
    pub total_rework_rounds: u64,
    /// Average queue wait in seconds across judged tasks.
    pub avg_queue_secs: u64,
    /// Average preparation time in seconds across judged tasks.
    pub avg_prep_secs: u64,
    /// Average single-pass execution time in seconds across judged tasks.
    pub avg_exec_secs: u64,
    /// 80th-percentile execution time in seconds across judged tasks (`0` = not measured).
    #[serde(default)]
    pub p80_exec_secs: u64,
    /// Average verification/gate time in seconds across judged tasks.
    pub avg_verify_secs: u64,
    /// Average total rework time in seconds among reworked tasks.
    pub avg_rework_secs_when_reworked: u64,
}

impl PeerTaskStats {
    /// Empirical first-pass rate in basis points (`0..=10_000`), or `None` when unjudged.
    pub fn first_pass_bps(&self) -> Option<u32> {
        rounded_bps(
            u64::from(self.first_pass_samples),
            u64::from(self.judged_samples),
        )
    }

    /// Empirical clean-exit pass rate (excluding timed-out runs) in basis points (`0..=10_000`).
    pub fn clean_pass_bps(&self) -> Option<u32> {
        let clean = self
            .first_pass_samples
            .min(self.judged_samples.saturating_sub(self.timeout_samples));
        rounded_bps(u64::from(clean), u64::from(self.judged_samples))
    }

    /// True once enough judged samples exist to leave cold-start fallback.
    pub const fn is_sufficient(&self) -> bool {
        self.judged_samples >= MIN_EVIDENCE_SAMPLES
    }
}

#[derive(Default)]
struct PeerAcc {
    stats: PeerTaskStats,
    rework_rounds: u64,
    queue_samples: Vec<u64>,
    prep_samples: Vec<u64>,
    exec_samples: Vec<u64>,
    verify_samples: Vec<u64>,
    rework_samples: Vec<u64>,
}

fn insert_sorted(v: &mut Vec<u64>, x: u64) {
    v.insert(v.partition_point(|&e| e <= x), x);
}

fn sorted_pct(v: &[u64], p: usize) -> u64 {
    if v.is_empty() {
        0
    } else {
        v[(v.len() * p).div_ceil(100).saturating_sub(1)]
    }
}

impl PeerAcc {
    fn push(&mut self, obs: &PeerTaskObservation) {
        let mut exec_obs = obs.exec_secs;
        match obs.outcome {
            PeerOutcome::InfraFault { .. } => {
                self.stats.infra_fault_samples = self.stats.infra_fault_samples.saturating_add(1);
                return;
            }
            PeerOutcome::FirstPass {} => {
                self.stats.first_pass_samples = self.stats.first_pass_samples.saturating_add(1);
            }
            PeerOutcome::QualityRework {
                rework_rounds,
                rework_secs,
            } => {
                self.rework_rounds = self
                    .rework_rounds
                    .saturating_add(u64::from(rework_rounds.max(1)));
                insert_sorted(&mut self.rework_samples, rework_secs);
            }
            PeerOutcome::Timeout { exec_secs } => {
                self.stats.timeout_samples = self.stats.timeout_samples.saturating_add(1);
                self.rework_rounds = self.rework_rounds.saturating_add(1);
                exec_obs = exec_obs.max(exec_secs);
                insert_sorted(&mut self.rework_samples, exec_obs);
            }
        }
        self.stats.judged_samples = self.stats.judged_samples.saturating_add(1);
        self.stats.total_rework_rounds = self.rework_rounds;
        insert_sorted(&mut self.queue_samples, obs.queue_secs);
        insert_sorted(&mut self.prep_samples, obs.prep_secs);
        insert_sorted(&mut self.exec_samples, exec_obs);
        insert_sorted(&mut self.verify_samples, obs.verify_secs);
        self.stats.avg_queue_secs = sorted_pct(&self.queue_samples, 50);
        self.stats.avg_prep_secs = sorted_pct(&self.prep_samples, 50);
        self.stats.avg_exec_secs = sorted_pct(&self.exec_samples, 50);
        self.stats.p80_exec_secs = sorted_pct(&self.exec_samples, 80);
        self.stats.avg_verify_secs = sorted_pct(&self.verify_samples, 50);
        self.stats.avg_rework_secs_when_reworked = sorted_pct(&self.rework_samples, 50);
    }
}

/// Incremental aggregator maintaining sorted timing distributions per `(preset_id, difficulty)`.
#[derive(Default)]
pub struct PeerEvidenceAccumulator {
    buckets: BTreeMap<String, BTreeMap<TaskDifficulty, PeerAcc>>,
}

impl PeerEvidenceAccumulator {
    /// Fold one observation into its `(preset_id, difficulty)` bucket.
    pub fn push(&mut self, obs: &PeerTaskObservation) {
        self.buckets
            .entry(obs.preset_id.clone())
            .or_default()
            .entry(obs.difficulty)
            .or_default()
            .push(obs);
    }

    /// Return aggregated stats for `(preset_id, difficulty)` without allocating.
    pub fn stats(&self, preset_id: &str, difficulty: TaskDifficulty) -> Option<PeerTaskStats> {
        self.buckets
            .get(preset_id)?
            .get(&difficulty)
            .map(|b| b.stats)
    }

    /// Consume into a flat `(preset_id, difficulty)` stats map.
    pub fn into_stats_map(self) -> BTreeMap<(String, TaskDifficulty), PeerTaskStats> {
        self.buckets
            .into_iter()
            .flat_map(|(id, m)| m.into_iter().map(move |(d, b)| ((id.clone(), d), b.stats)))
            .collect()
    }
}

/// Aggregate raw peer-task observations into [`PeerTaskStats`] per `(preset_id, difficulty)`.
pub fn aggregate_peer_evidence(
    observations: &[PeerTaskObservation],
) -> BTreeMap<(String, TaskDifficulty), PeerTaskStats> {
    let mut acc = PeerEvidenceAccumulator::default();
    for obs in observations {
        acc.push(obs);
    }
    acc.into_stats_map()
}

/// One execution resource candidate (graded preset + node + billing + capabilities + peer evidence).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceCandidate {
    /// Stable candidate identifier (e.g. `<preset_id>@<node_name>`).
    pub candidate_id: String,
    /// Underlying graded preset from the grading catalog.
    pub preset: GradedPreset,
    /// Authorization status for this project/task.
    #[serde(default)]
    pub permission: PermissionState,
    /// Model capabilities advertised for this preset.
    #[serde(default)]
    pub capabilities: ModelCapabilities,
    /// Allowed data scopes for this candidate (empty defaults to `[DataScope::Public]`).
    #[serde(default)]
    pub allowed_data_scopes: Vec<DataScope>,
    /// Subscription vs pay-per-use billing specification.
    pub billing: BillingSpec,
    /// Target execution node resource snapshot.
    pub node: NodeResourceSnapshot,
    /// Historical peer-task statistics for this preset at the task's difficulty.
    #[serde(default)]
    pub peer_evidence: PeerTaskStats,
}

/// Closed reason why a node failed resource admission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "node_reason", rename_all = "snake_case")]
pub enum NodeBlockReason {
    /// Node is offline or lost.
    Offline {},
    /// Node is operator-drained.
    Drained {},
    /// Node is fault-degraded.
    Degraded {},
    /// Node does not support the preset's engine or has 0 total slots.
    EngineUnsupported {
        /// Required engine driver name.
        engine: String,
    },
    /// Node advertises a non-empty `engine_models` allowlist for the engine that omits this model.
    ModelUnsupported {
        /// Required engine driver name.
        engine: String,
        /// Required model label.
        model: String,
    },
    /// Node has 0 free slots and request requires an immediate free slot.
    NoFreeSlots {},
    /// Node queue wait exceeds request's `max_queue_wait_secs`.
    QueueWaitExceeded {
        /// Estimated queue wait in seconds.
        estimated_secs: u64,
        /// Request maximum allowed queue wait in seconds.
        limit_secs: u64,
    },
    /// Available memory is below the request minimum.
    InsufficientMemory {
        /// Reported available memory in MiB.
        available_mb: u64,
        /// Required memory in MiB.
        required_mb: u64,
    },
    /// Sandbox or attendance mismatch.
    SandboxMismatch {
        /// Human-readable mismatch detail.
        detail: String,
    },
    /// Node is missing a required placement label.
    MissingLabel {
        /// Missing label.
        label: String,
    },
}

/// Closed hard-filter rejection reason recorded for eliminated candidates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum FilterReason {
    /// Preset is not in a routable state (`unexamined` or `disabled`).
    PresetNotRoutable {
        /// Current preset state.
        state: PresetState,
    },
    /// Preset has neither a locked nor a calibrated grade.
    PresetUngraded {},
    /// Preset's routing grade is below the required task grade.
    GradeBelowRequired {
        /// Preset's routing grade.
        grade: SkillGrade,
        /// Required grade at routed difficulty.
        required: SkillGrade,
    },
    /// Preset is currently in cooldown until `cooling_until_ms`.
    PresetCooling {
        /// Cooldown expiry timestamp in epoch milliseconds.
        cooling_until_ms: i64,
    },
    /// Preset is restricted to `async` tasks and skipped for `interactive` routing.
    AsyncOnlyRestricted {},
    /// Candidate is not authorized by project/account permissions.
    PermissionDenied {
        /// Authorization denial detail.
        reason: String,
    },
    /// Candidate does not match an explicit task/project lock.
    LockedMismatch {
        /// Description of the active lock.
        locked_target: String,
    },
    /// Model lacks a required capability tag or context window size.
    MissingCapability {
        /// Missing capability or context window requirement.
        capability: String,
    },
    /// Candidate is not permitted for the task's data scope.
    DataScopeDisallowed {
        /// Required data scope.
        required_scope: DataScope,
    },
    /// Paid spend is disallowed under `SubscriptionOnly`.
    PaidDisallowed {},
    /// Paid candidate has no verified price while a budget cap is active (fail-closed).
    UnpricedPaidBlocked {},
    /// Estimated incremental cash spend exceeds budget cap.
    OverBudget {
        /// Estimated incremental cash spend including expected rework, in micro-USD.
        estimated_incremental_micro_usd: u64,
        /// Configured per-task budget cap in micro-USD.
        limit_micro_usd: u64,
    },
    /// Node failed resource or admission checks.
    NodeUnavailable {
        /// Specific node block reason.
        reason: NodeBlockReason,
    },
    /// Shared quota pool is exhausted, cooling, or has insufficient remaining units.
    QuotaPoolExhausted {
        /// Shared pool identifier.
        pool_id: String,
        /// Seconds until reset/cooldown end, if known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resets_in_secs: Option<u64>,
    },
    /// Shared quota pool telemetry is stale or missing and `RequireFreshQuota` is enforced.
    QuotaUnknownBlocked {
        /// Shared pool identifier.
        pool_id: String,
        /// Stale age in seconds, if an expired reading existed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stale_age_secs: Option<u64>,
    },
}

impl FilterReason {
    /// Concise human-readable summary of one rejection reason.
    pub fn describe(&self) -> String {
        match self {
            Self::PresetNotRoutable { state } => format!("preset state is {state} (not routable)"),
            Self::PresetUngraded {} => "preset has no calibrated or locked grade".to_string(),
            Self::GradeBelowRequired { grade, required } => {
                format!("grade {grade} is below required {required}")
            }
            Self::PresetCooling { cooling_until_ms } => {
                format!("preset cooling until {cooling_until_ms} ms")
            }
            Self::AsyncOnlyRestricted {} => {
                "preset is restricted to async-only tasks (skipped for interactive)".to_string()
            }
            Self::PermissionDenied { reason } => format!("permission denied: {reason}"),
            Self::LockedMismatch { locked_target } => {
                format!("does not match lock ({locked_target})")
            }
            Self::MissingCapability { capability } => format!("missing capability: {capability}"),
            Self::DataScopeDisallowed { required_scope } => {
                format!("data scope {} not allowed", required_scope.as_str())
            }
            Self::PaidDisallowed {} => "paid cash spend disallowed (subscription-only)".to_string(),
            Self::UnpricedPaidBlocked {} => {
                "paid candidate is unpriced under an active budget cap".to_string()
            }
            Self::OverBudget {
                estimated_incremental_micro_usd,
                limit_micro_usd,
            } => format!(
                "estimated incremental spend {} exceeds budget cap {}",
                format_usd(*estimated_incremental_micro_usd),
                format_usd(*limit_micro_usd)
            ),
            Self::NodeUnavailable { reason } => describe_node_block(reason),
            Self::QuotaPoolExhausted {
                pool_id,
                resets_in_secs,
            } => match resets_in_secs {
                Some(secs) => format!("shared quota pool {pool_id} exhausted (resets in {secs}s)"),
                None => format!("shared quota pool {pool_id} exhausted"),
            },
            Self::QuotaUnknownBlocked {
                pool_id,
                stale_age_secs,
            } => match stale_age_secs {
                Some(age) => format!("quota pool {pool_id} stale ({age}s old -> unknown)"),
                None => format!("quota pool {pool_id} telemetry unavailable (unknown)"),
            },
        }
    }
}

fn describe_node_block(reason: &NodeBlockReason) -> String {
    match reason {
        NodeBlockReason::Offline {} => "node offline".to_string(),
        NodeBlockReason::Drained {} => "node drained".to_string(),
        NodeBlockReason::Degraded {} => "node degraded".to_string(),
        NodeBlockReason::EngineUnsupported { engine } => format!("node lacks engine pool {engine}"),
        NodeBlockReason::ModelUnsupported { engine, model } => {
            format!("node does not serve {engine} model {model}")
        }
        NodeBlockReason::NoFreeSlots {} => "node has no free engine slots".to_string(),
        NodeBlockReason::QueueWaitExceeded {
            estimated_secs,
            limit_secs,
        } => format!("node queue wait {estimated_secs}s exceeds limit {limit_secs}s"),
        NodeBlockReason::InsufficientMemory {
            available_mb,
            required_mb,
        } => format!("node memory {available_mb} MiB below required {required_mb} MiB"),
        NodeBlockReason::SandboxMismatch { detail } => detail.clone(),
        NodeBlockReason::MissingLabel { label } => format!("node missing label {label}"),
    }
}

/// Phase-by-phase expected delivery time estimate in seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryTimeEstimate {
    /// Expected queue wait before execution starts (seconds).
    pub queue_secs: u64,
    /// Expected workspace/context preparation time (seconds).
    pub prep_secs: u64,
    /// Expected single-pass execution time (seconds).
    pub exec_secs: u64,
    /// Expected review/gate verification time (seconds).
    pub verify_secs: u64,
    /// Expected rework time weighted by peer failure/rework rate (seconds).
    pub expected_rework_secs: u64,
    /// End-to-end expected delivery time.
    pub total_expected_secs: u64,
}

/// Separated economic cost estimate: incremental cash spend vs subscription opportunity cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryCostEstimate {
    /// Base single-pass incremental cash price in micro-USD (`0` for subscription).
    pub per_pass_cash_micro_usd: u64,
    /// Expected incremental cash spend including expected rework passes, in micro-USD.
    pub incremental_cash_micro_usd: u64,
    /// Expected subscription quota opportunity cost in micro-USD (strictly separate from cash).
    pub subscription_opportunity_micro_usd: u64,
    /// Combined Auto-policy objective value (cash + opportunity + imputed time value) in micro-USD.
    pub auto_objective_micro_usd: u64,
    /// Global Effect-First loss score used by [`RoutingPolicy::Auto`] (lower = better effect).
    /// Dominated by clean-delivery failure risk, urgency-aware tail latency, and scarce-pool preservation.
    #[serde(default)]
    pub effect_loss: u64,
}

/// Source of quality/timing numbers for a candidate estimate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum CandidateEvidenceSource {
    /// Derived from `>= MIN_EVIDENCE_SAMPLES` judged peer tasks (infra faults excluded).
    PeerEmpirical {
        /// Judged peer sample count.
        judged_samples: u32,
        /// Infrastructure fault count excluded from model quality.
        infra_fault_excluded: u32,
    },
    /// Cold start / insufficient peer samples: uses conservative prior and trusted grading.
    TrustedGradingPrior {
        /// Observed judged peer samples (`< MIN_EVIDENCE_SAMPLES`).
        judged_samples: u32,
        /// Infrastructure fault count excluded from model quality.
        infra_fault_excluded: u32,
    },
}

/// Full delivery estimate computed for one eligible candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryEstimate {
    /// Expected first-pass success rate in basis points (`0..=10_000`).
    pub first_pass_bps: u32,
    /// Expected clean-exit pass rate (excluding timeouts) in basis points (`0..=10_000`).
    #[serde(default)]
    pub clean_pass_bps: u32,
    /// Expected total execution passes including rework, in basis points (`10_000` = 1.00 pass).
    pub expected_passes_bps: u64,
    /// Phase-by-phase expected delivery time breakdown.
    pub time: DeliveryTimeEstimate,
    /// Strictly separated cash vs subscription opportunity cost breakdown.
    pub cost: DeliveryCostEstimate,
    /// Whether estimate is backed by empirical peer evidence or cold-start prior.
    pub evidence: CandidateEvidenceSource,
}

/// Whether selection used empirical peer evidence or fell back to trusted grading.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum EvidenceMode {
    /// At least one eligible candidate had sufficient peer-task evidence.
    EmpiricalPeerEvidence {},
    /// Cold start / insufficient evidence: fell back to existing trusted grading order.
    TrustedGradingFallback {
        /// Required minimum judged samples.
        min_samples: u32,
        /// Largest judged sample count seen across eligible candidates.
        max_observed_samples: u32,
    },
}

/// Effective billing classification used for one candidate evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum EffectiveBilling {
    /// Covered by a subscription quota pool (`0` incremental cash).
    Subscription {
        /// Shared quota pool id.
        pool_id: String,
    },
    /// Pay-per-use incremental cash billing.
    PayPerUse {},
    /// Hybrid subscription overflowing to incremental cash because pool is exhausted.
    PaidOverflow {
        /// Exhausted shared quota pool id.
        pool_id: String,
    },
}

/// Shared identity, billing, quota, and delivery estimate for an eligible candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateSummary {
    /// Stable candidate id.
    pub candidate_id: String,
    /// Preset id.
    pub preset_id: String,
    /// Engine driver name.
    pub engine: String,
    /// Model label.
    pub model_label: String,
    /// Preset routing grade.
    pub routing_grade: SkillGrade,
    /// Preset lifecycle state.
    pub preset_state: PresetState,
    /// Preset cost rank.
    pub cost_rank: u32,
    /// Node id.
    pub node_id: String,
    /// Node name.
    pub node_name: String,
    /// Effective billing classification.
    pub billing: EffectiveBilling,
    /// Normalized quota pool freshness (`unknown` when stale — never assumed full).
    pub quota: QuotaFreshness,
    /// Full delivery quality, time, and separated cost estimate.
    pub estimate: DeliveryEstimate,
}

/// Summary of the selected execution resource and why it won.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectedCandidate {
    /// Identity, billing, quota, and delivery estimate (flattened on JSON wire).
    #[serde(flatten)]
    pub summary: CandidateSummary,
    /// Concrete rationale lines explaining why this candidate won.
    pub reasons: Vec<String>,
}

/// One eligible non-winning alternative with an explicit reason it was not chosen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlternativeCandidate {
    /// Identity, billing, quota, and delivery estimate (flattened on JSON wire).
    #[serde(flatten)]
    pub summary: CandidateSummary,
    /// Specific reason this candidate ranked behind the chosen resource.
    pub not_chosen_reason: String,
}

/// One candidate eliminated during hard filtering, carrying all rejection reasons.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedCandidate {
    /// Stable candidate id.
    pub candidate_id: String,
    /// Preset id.
    pub preset_id: String,
    /// Node name.
    pub node_name: String,
    /// Every hard-filter rule this candidate failed.
    pub reasons: Vec<FilterReason>,
    /// Concise combined summary for display.
    pub summary: String,
}

/// Deterministic, fully explainable output of [`select_resource`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceSelectionDecision {
    /// Policy evaluated.
    pub policy: RoutingPolicy,
    /// Original task difficulty.
    pub difficulty: TaskDifficulty,
    /// Stepped difficulty after quality rejections.
    pub routed_difficulty: TaskDifficulty,
    /// Minimum required skill grade.
    pub required_grade: SkillGrade,
    /// Whether ranking used empirical evidence or trusted grading fallback.
    pub evidence_mode: EvidenceMode,
    /// Winning candidate, or `None` when zero candidates passed hard filters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<SelectedCandidate>,
    /// Eligible non-winning alternatives in deterministic ranked order.
    pub alternatives: Vec<AlternativeCandidate>,
    /// Hard-filtered candidates with explicit rejection reasons.
    pub rejected: Vec<RejectedCandidate>,
    /// Populated when `selected` is `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zero_candidate_reason: Option<String>,
}

struct EvaluatedCandidate<'a> {
    candidate: &'a ResourceCandidate,
    engine: String,
    grade: SkillGrade,
    billing: EffectiveBilling,
    quota: QuotaFreshness,
    estimate: DeliveryEstimate,
}

impl EvaluatedCandidate<'_> {
    fn to_summary(&self) -> CandidateSummary {
        CandidateSummary {
            candidate_id: self.candidate.candidate_id.clone(),
            preset_id: self.candidate.preset.preset_id.clone(),
            engine: self.engine.clone(),
            model_label: self.candidate.preset.model_label.clone(),
            routing_grade: self.grade,
            preset_state: self.candidate.preset.state,
            cost_rank: self.candidate.preset.cost_rank,
            node_id: self.candidate.node.node_id.clone(),
            node_name: self.candidate.node.node_name.clone(),
            billing: self.billing.clone(),
            quota: self.quota,
            estimate: self.estimate,
        }
    }
}

fn rank_eligible<'a>(
    req: &ResourceRoutingRequest,
    mut eligible: Vec<EvaluatedCandidate<'a>>,
    routed: TaskDifficulty,
) -> (Vec<EvaluatedCandidate<'a>>, EvidenceMode, bool) {
    let max = eligible
        .iter()
        .map(|e| e.candidate.peer_evidence.judged_samples)
        .max()
        .unwrap_or(0);
    let mode = if max >= MIN_EVIDENCE_SAMPLES {
        EvidenceMode::EmpiricalPeerEvidence {}
    } else {
        EvidenceMode::TrustedGradingFallback {
            min_samples: MIN_EVIDENCE_SAMPLES,
            max_observed_samples: max,
        }
    };
    let cold = matches!(mode, EvidenceMode::TrustedGradingFallback { .. });
    apply_global_effect_loss(req, routed, &mut eligible);
    eligible.sort_by(|a, b| compare_candidates(req.policy, cold, a, b));
    (eligible, mode, cold)
}

/// Fast-path winner selection skipping rejected/alternative explanation strings.
pub(crate) fn select_resource_winner(
    request: &ResourceRoutingRequest,
    candidates: &[ResourceCandidate],
    pools: &[SharedQuotaPool],
    now_ms: i64,
) -> Option<CandidateSummary> {
    let routed = request.difficulty.for_rework(request.quality_rejections);
    let pool_map = pools
        .iter()
        .map(|p| {
            (
                p.pool_id.as_str(),
                p.resolve(now_ms, request.quota_ttl_secs),
            )
        })
        .collect();
    let eligible: Vec<_> = candidates
        .iter()
        .filter_map(|c| {
            evaluate_candidate(request, c, &pool_map, routed.required_grade(), now_ms).ok()
        })
        .collect();
    if eligible.is_empty() {
        return None;
    }
    Some(rank_eligible(request, eligible, routed).0[0].to_summary())
}

/// Deterministically hard-filter, estimate, rank, and explain execution
pub fn select_resource(
    request: &ResourceRoutingRequest,
    candidates: &[ResourceCandidate],
    pools: &[SharedQuotaPool],
    now_ms: i64,
) -> ResourceSelectionDecision {
    let routed_difficulty = request.difficulty.for_rework(request.quality_rejections);
    let required_grade = routed_difficulty.required_grade();
    let pool_map = pools
        .iter()
        .map(|p| {
            (
                p.pool_id.as_str(),
                p.resolve(now_ms, request.quota_ttl_secs),
            )
        })
        .collect();

    let mut eligible = Vec::new();
    let mut rejected = Vec::new();
    for candidate in candidates {
        match evaluate_candidate(request, candidate, &pool_map, required_grade, now_ms) {
            Ok(eval) => eligible.push(eval),
            Err(reasons) => rejected.push(RejectedCandidate {
                candidate_id: candidate.candidate_id.clone(),
                preset_id: candidate.preset.preset_id.clone(),
                node_name: candidate.node.node_name.clone(),
                summary: reasons
                    .iter()
                    .map(FilterReason::describe)
                    .collect::<Vec<_>>()
                    .join("; "),
                reasons,
            }),
        }
    }
    rejected.sort_by(|a, b| a.candidate_id.cmp(&b.candidate_id));

    if eligible.is_empty() {
        return zero_candidate_decision(
            request,
            routed_difficulty,
            required_grade,
            candidates.is_empty(),
            rejected,
        );
    }

    let (eligible, evidence_mode, cold_start) = rank_eligible(request, eligible, routed_difficulty);

    let winner = &eligible[0];
    let selected = SelectedCandidate {
        summary: winner.to_summary(),
        reasons: explain_winner(request.policy, evidence_mode, winner, &eligible[1..]),
    };
    let alternatives = eligible[1..]
        .iter()
        .map(|alt| AlternativeCandidate {
            summary: alt.to_summary(),
            not_chosen_reason: explain_not_chosen(request.policy, cold_start, winner, alt),
        })
        .collect();

    ResourceSelectionDecision {
        policy: request.policy,
        difficulty: request.difficulty,
        routed_difficulty,
        required_grade,
        evidence_mode,
        selected: Some(selected),
        alternatives,
        rejected,
        zero_candidate_reason: None,
    }
}

fn zero_candidate_decision(
    request: &ResourceRoutingRequest,
    routed_difficulty: TaskDifficulty,
    required_grade: SkillGrade,
    empty_input: bool,
    rejected: Vec<RejectedCandidate>,
) -> ResourceSelectionDecision {
    let reason = if empty_input {
        "no candidates configured".to_string()
    } else {
        let distinct: BTreeSet<String> = rejected.iter().map(|r| r.summary.clone()).collect();
        format!(
            "all {} candidate(s) failed hard filters: {}",
            rejected.len(),
            distinct.into_iter().take(4).collect::<Vec<_>>().join(" | ")
        )
    };
    ResourceSelectionDecision {
        policy: request.policy,
        difficulty: request.difficulty,
        routed_difficulty,
        required_grade,
        evidence_mode: EvidenceMode::TrustedGradingFallback {
            min_samples: MIN_EVIDENCE_SAMPLES,
            max_observed_samples: 0,
        },
        selected: None,
        alternatives: Vec::new(),
        rejected,
        zero_candidate_reason: Some(reason),
    }
}

fn evaluate_candidate<'a>(
    request: &ResourceRoutingRequest,
    candidate: &'a ResourceCandidate,
    pool_map: &BTreeMap<&str, QuotaFreshness>,
    required_grade: SkillGrade,
    now_ms: i64,
) -> Result<EvaluatedCandidate<'a>, Vec<FilterReason>> {
    let mut errors = Vec::new();
    let engine = candidate.preset.driver_id().driver.to_string();
    let grade = check_preset_and_policy_filters(
        request,
        candidate,
        &engine,
        required_grade,
        now_ms,
        &mut errors,
    );
    check_node_admission(
        request,
        &candidate.node,
        &engine,
        &candidate.preset.model_label,
        &mut errors,
    );
    let effective_grade = grade.unwrap_or(required_grade);
    let expected_passes_bps = estimate_quality(
        &candidate.peer_evidence,
        effective_grade,
        candidate.preset.state,
    )
    .2;
    let (billing, quota, per_pass_cash, base_opp) = resolve_billing_and_quota(
        request,
        &candidate.billing,
        pool_map,
        expected_passes_bps,
        &mut errors,
    );
    let estimate = estimate_delivery(candidate, effective_grade, per_pass_cash, base_opp, quota);
    check_budget(
        request,
        &billing,
        per_pass_cash,
        estimate.cost.incremental_cash_micro_usd,
        &mut errors,
    );
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(EvaluatedCandidate {
        candidate,
        engine,
        grade: effective_grade,
        billing,
        quota,
        estimate,
    })
}

fn check_preset_and_policy_filters(
    request: &ResourceRoutingRequest,
    candidate: &ResourceCandidate,
    engine: &str,
    required_grade: SkillGrade,
    now_ms: i64,
    errors: &mut Vec<FilterReason>,
) -> Option<SkillGrade> {
    if !candidate.preset.state.is_routable() {
        errors.push(FilterReason::PresetNotRoutable {
            state: candidate.preset.state,
        });
    }
    let grade = candidate.preset.routing_grade();
    match grade {
        None if candidate.preset.state.is_routable() => {
            errors.push(FilterReason::PresetUngraded {});
        }
        Some(g) if g < required_grade => errors.push(FilterReason::GradeBelowRequired {
            grade: g,
            required: required_grade,
        }),
        _ => {}
    }
    if let Some(until) = candidate.preset.cooling_until_ms.filter(|&u| u > now_ms) {
        errors.push(FilterReason::PresetCooling {
            cooling_until_ms: until,
        });
    }
    if !candidate.preset.allows_urgency(request.urgency) {
        errors.push(FilterReason::AsyncOnlyRestricted {});
    }
    if let PermissionState::Denied { reason } = &candidate.permission {
        errors.push(FilterReason::PermissionDenied {
            reason: reason.clone(),
        });
    }
    if let Some(lock) = &request.lock
        && !lock.matches(candidate, engine)
    {
        errors.push(FilterReason::LockedMismatch {
            locked_target: lock.describe(),
        });
    }
    for cap in &request.required_capabilities {
        if !candidate.capabilities.tags.iter().any(|t| t == cap) {
            errors.push(FilterReason::MissingCapability {
                capability: cap.clone(),
            });
        }
    }
    if request.min_context_tokens > 0
        && candidate.capabilities.max_context_tokens < request.min_context_tokens
    {
        errors.push(FilterReason::MissingCapability {
            capability: format!(
                "context_tokens>={} (has {})",
                request.min_context_tokens, candidate.capabilities.max_context_tokens
            ),
        });
    }
    let scope_ok = if candidate.allowed_data_scopes.is_empty() {
        request.data_scope == DataScope::Public
    } else {
        candidate.allowed_data_scopes.contains(&request.data_scope)
    };
    if !scope_ok {
        errors.push(FilterReason::DataScopeDisallowed {
            required_scope: request.data_scope,
        });
    }
    grade
}

fn check_budget(
    request: &ResourceRoutingRequest,
    billing: &EffectiveBilling,
    per_pass_cash: Option<u64>,
    incremental_cash: u64,
    errors: &mut Vec<FilterReason>,
) {
    if !matches!(
        billing,
        EffectiveBilling::PayPerUse {} | EffectiveBilling::PaidOverflow { .. }
    ) {
        return;
    }
    match request.budget.paid_mode {
        PaidMode::SubscriptionOnly {} => errors.push(FilterReason::PaidDisallowed {}),
        PaidMode::AllowPaidUpToCap {} | PaidMode::AllowPaidUnbounded {} => {
            let require_priced = matches!(request.budget.paid_mode, PaidMode::AllowPaidUpToCap {})
                || request.budget.max_incremental_cash_micro_usd.is_some();
            if require_priced && per_pass_cash.is_none() {
                errors.push(FilterReason::UnpricedPaidBlocked {});
            } else if let Some(cap) = request.budget.max_incremental_cash_micro_usd
                && incremental_cash > cap
            {
                errors.push(FilterReason::OverBudget {
                    estimated_incremental_micro_usd: incremental_cash,
                    limit_micro_usd: cap,
                });
            }
        }
    }
}

fn check_node_admission(
    request: &ResourceRoutingRequest,
    node: &NodeResourceSnapshot,
    engine: &str,
    model: &str,
    errors: &mut Vec<FilterReason>,
) {
    let push_node = |errors: &mut Vec<FilterReason>, reason: NodeBlockReason| {
        errors.push(FilterReason::NodeUnavailable { reason });
    };
    match node.health {
        NodeHealthState::Ready {} => {}
        NodeHealthState::Offline {} => push_node(errors, NodeBlockReason::Offline {}),
        NodeHealthState::Drained {} => push_node(errors, NodeBlockReason::Drained {}),
        NodeHealthState::Degraded {} => push_node(errors, NodeBlockReason::Degraded {}),
    }
    if node.capacity_slots == 0 || !node.supported_engines.iter().any(|e| e == engine) {
        push_node(
            errors,
            NodeBlockReason::EngineUnsupported {
                engine: engine.to_string(),
            },
        );
    }
    if !model.is_empty()
        && let Some(allowed) = node.engine_models.get(engine)
        && !allowed.is_empty()
        && !allowed.iter().any(|m| m == model)
    {
        push_node(
            errors,
            NodeBlockReason::ModelUnsupported {
                engine: engine.to_string(),
                model: model.to_string(),
            },
        );
    }
    if node.free_slots == 0
        && matches!(request.busy_node_policy, BusyNodePolicy::RequireFreeSlot {})
    {
        push_node(errors, NodeBlockReason::NoFreeSlots {});
    }
    if let Some(limit_secs) = request.max_queue_wait_secs
        && node.estimated_queue_wait_secs > limit_secs
    {
        push_node(
            errors,
            NodeBlockReason::QueueWaitExceeded {
                estimated_secs: node.estimated_queue_wait_secs,
                limit_secs,
            },
        );
    }
    if request.min_node_mem_mb > 0 && node.mem_available_mb < request.min_node_mem_mb {
        push_node(
            errors,
            NodeBlockReason::InsufficientMemory {
                available_mb: node.mem_available_mb,
                required_mb: request.min_node_mem_mb,
            },
        );
    }
    match &request.sandbox {
        SandboxRequirement::UnattendedNamespace {}
            if !matches!(node.isolation, NodeIsolation::Namespace {}) =>
        {
            push_node(
                errors,
                NodeBlockReason::SandboxMismatch {
                    detail: "unattended task requires namespace sandbox".to_string(),
                },
            );
        }
        SandboxRequirement::AttendedNode { node_name } if node.node_name != *node_name => {
            push_node(
                errors,
                NodeBlockReason::SandboxMismatch {
                    detail: format!("attended task pinned to node {node_name}"),
                },
            );
        }
        _ => {}
    }
    for label in &request.required_node_labels {
        if !node.labels.iter().any(|l| l == label) {
            push_node(
                errors,
                NodeBlockReason::MissingLabel {
                    label: label.clone(),
                },
            );
        }
    }
}

fn required_pool_units(unit_cost_units: u64, expected_passes_bps: u64) -> u64 {
    unit_cost_units
        .max(1)
        .saturating_mul(expected_passes_bps)
        .div_ceil(BPS_SCALE)
        .max(1)
}

fn resolve_billing_and_quota(
    request: &ResourceRoutingRequest,
    billing: &BillingSpec,
    pool_map: &BTreeMap<&str, QuotaFreshness>,
    expected_passes_bps: u64,
    errors: &mut Vec<FilterReason>,
) -> (EffectiveBilling, QuotaFreshness, Option<u64>, u64) {
    let require_fresh = matches!(request.quota_guard, QuotaGuard::RequireFreshQuota {});
    let lookup = |pool_id: &str| {
        pool_map
            .get(pool_id)
            .copied()
            .unwrap_or(QuotaFreshness::Unknown {
                stale_age_secs: None,
            })
    };
    match billing {
        BillingSpec::PayPerUse {
            per_pass_cash_micro_usd,
        } => (
            EffectiveBilling::PayPerUse {},
            QuotaFreshness::NotApplicable {},
            *per_pass_cash_micro_usd,
            0,
        ),
        BillingSpec::Subscription {
            pool_id,
            unit_cost_units,
            base_opportunity_micro_usd,
        } => resolve_subscription_pool(
            pool_id,
            required_pool_units(*unit_cost_units, expected_passes_bps),
            *base_opportunity_micro_usd,
            lookup(pool_id),
            require_fresh,
            errors,
        ),
        BillingSpec::HybridOverflow {
            pool_id,
            unit_cost_units,
            base_opportunity_micro_usd,
            overflow_per_pass_cash_micro_usd,
        } => {
            let quota = lookup(pool_id);
            let required_units = required_pool_units(*unit_cost_units, expected_passes_bps);
            match quota {
                QuotaFreshness::Fresh {
                    remaining_units, ..
                } if remaining_units >= required_units => (
                    EffectiveBilling::Subscription {
                        pool_id: pool_id.clone(),
                    },
                    quota,
                    Some(0),
                    *base_opportunity_micro_usd,
                ),
                QuotaFreshness::Unknown { stale_age_secs } => {
                    if require_fresh {
                        errors.push(FilterReason::QuotaUnknownBlocked {
                            pool_id: pool_id.clone(),
                            stale_age_secs,
                        });
                    }
                    (
                        EffectiveBilling::PaidOverflow {
                            pool_id: pool_id.clone(),
                        },
                        quota,
                        *overflow_per_pass_cash_micro_usd,
                        0,
                    )
                }
                QuotaFreshness::Exhausted { .. }
                | QuotaFreshness::Fresh { .. }
                | QuotaFreshness::NotApplicable {} => (
                    EffectiveBilling::PaidOverflow {
                        pool_id: pool_id.clone(),
                    },
                    quota,
                    *overflow_per_pass_cash_micro_usd,
                    0,
                ),
            }
        }
    }
}

fn resolve_subscription_pool(
    pool_id: &str,
    required_units: u64,
    base_opportunity_micro_usd: u64,
    quota: QuotaFreshness,
    require_fresh: bool,
    errors: &mut Vec<FilterReason>,
) -> (EffectiveBilling, QuotaFreshness, Option<u64>, u64) {
    match quota {
        QuotaFreshness::Fresh {
            remaining_units,
            resets_in_secs,
            ..
        } if remaining_units < required_units => {
            errors.push(FilterReason::QuotaPoolExhausted {
                pool_id: pool_id.to_string(),
                resets_in_secs,
            });
        }
        QuotaFreshness::Exhausted { resets_in_secs } => {
            errors.push(FilterReason::QuotaPoolExhausted {
                pool_id: pool_id.to_string(),
                resets_in_secs,
            });
        }
        QuotaFreshness::Unknown { stale_age_secs } if require_fresh => {
            errors.push(FilterReason::QuotaUnknownBlocked {
                pool_id: pool_id.to_string(),
                stale_age_secs,
            });
        }
        _ => {}
    }
    (
        EffectiveBilling::Subscription {
            pool_id: pool_id.to_string(),
        },
        quota,
        Some(0),
        base_opportunity_micro_usd,
    )
}

fn estimate_delivery(
    candidate: &ResourceCandidate,
    grade: SkillGrade,
    per_pass_cash: Option<u64>,
    base_opportunity_micro_usd: u64,
    quota: QuotaFreshness,
) -> DeliveryEstimate {
    let stats = &candidate.peer_evidence;
    let sufficient = stats.is_sufficient();
    let (first_pass_bps, clean_pass_bps, expected_passes_bps, evidence) =
        estimate_quality(stats, grade, candidate.preset.state);
    let time = estimate_time(
        stats,
        sufficient,
        grade,
        &candidate.node,
        clean_pass_bps,
        expected_passes_bps,
    );

    let per_pass_cash_micro_usd = per_pass_cash.unwrap_or(0);
    let incremental_cash_micro_usd =
        per_pass_cash_micro_usd.saturating_mul(expected_passes_bps) / BPS_SCALE;
    let opp_raw = base_opportunity_micro_usd.saturating_mul(expected_passes_bps) / BPS_SCALE;
    let subscription_opportunity_micro_usd =
        opp_raw.saturating_mul(opportunity_multiplier_bps(quota)) / BPS_SCALE;
    let auto_objective_micro_usd = incremental_cash_micro_usd
        .saturating_add(subscription_opportunity_micro_usd)
        .saturating_add(
            time.total_expected_secs
                .saturating_mul(AUTO_TIME_VALUE_MICRO_USD_PER_SEC),
        );

    DeliveryEstimate {
        first_pass_bps,
        clean_pass_bps,
        expected_passes_bps,
        time,
        cost: DeliveryCostEstimate {
            per_pass_cash_micro_usd,
            incremental_cash_micro_usd,
            subscription_opportunity_micro_usd,
            auto_objective_micro_usd,
            effect_loss: 0,
        },
        evidence,
    }
}

fn estimate_quality(
    peer: &PeerTaskStats,
    grade: SkillGrade,
    preset_state: PresetState,
) -> (u32, u32, u64, CandidateEvidenceSource) {
    if peer.is_sufficient() {
        let fp = peer.first_pass_bps().unwrap_or(8_500);
        let clean_fp = peer.clean_pass_bps().unwrap_or(fp);
        let fail_bps = BPS_SCALE.saturating_sub(u64::from(clean_fp));
        let obs_extra = peer.total_rework_rounds.saturating_mul(BPS_SCALE)
            / u64::from(peer.judged_samples.max(1));
        let extra = obs_extra.max(fail_bps).min(MAX_EXTRA_REWORK_BPS);
        return (
            fp,
            clean_fp,
            BPS_SCALE.saturating_add(extra),
            CandidateEvidenceSource::PeerEmpirical {
                judged_samples: peer.judged_samples,
                infra_fault_excluded: peer.infra_fault_samples,
            },
        );
    }
    let prior_fp: u32 = match (grade, preset_state) {
        (SkillGrade::L3, PresetState::Active) => 9_000,
        (SkillGrade::L2, PresetState::Active) => 8_500,
        (SkillGrade::L1, PresetState::Active) => 8_000,
        _ => 7_000,
    };
    let extra = BPS_SCALE.saturating_sub(u64::from(prior_fp));
    (
        prior_fp,
        prior_fp,
        BPS_SCALE.saturating_add(extra),
        CandidateEvidenceSource::TrustedGradingPrior {
            judged_samples: peer.judged_samples,
            infra_fault_excluded: peer.infra_fault_samples,
        },
    )
}

fn estimate_time(
    stats: &PeerTaskStats,
    sufficient: bool,
    grade: SkillGrade,
    node: &NodeResourceSnapshot,
    first_pass_bps: u32,
    expected_passes_bps: u64,
) -> DeliveryTimeEstimate {
    let default_exec = match grade {
        SkillGrade::L1 => 90,
        SkillGrade::L2 => 180,
        SkillGrade::L3 => 300,
    };
    let default_prep = match node.warm_base {
        WarmBaseState::Warm {} => 15,
        WarmBaseState::Cold {} => 60,
    };
    let queue_secs =
        node.estimated_queue_wait_secs
            .max(if sufficient { stats.avg_queue_secs } else { 0 });
    let prep_secs = if sufficient && stats.avg_prep_secs > 0 {
        match node.warm_base {
            WarmBaseState::Warm {} => (stats.avg_prep_secs / 2).max(5),
            WarmBaseState::Cold {} => stats.avg_prep_secs,
        }
    } else {
        default_prep
    };
    let exec_secs = if sufficient && stats.avg_exec_secs > 0 {
        stats.avg_exec_secs
    } else {
        default_exec
    };
    let verify_secs = if sufficient && stats.avg_verify_secs > 0 {
        stats.avg_verify_secs
    } else {
        60
    };
    let fail_bps = BPS_SCALE.saturating_sub(u64::from(first_pass_bps));
    let extra_passes_bps = expected_passes_bps.saturating_sub(BPS_SCALE);
    let expected_rework_secs = if sufficient && stats.avg_rework_secs_when_reworked > 0 {
        stats.avg_rework_secs_when_reworked.saturating_mul(fail_bps) / BPS_SCALE
    } else {
        exec_secs
            .saturating_add(verify_secs)
            .saturating_mul(extra_passes_bps)
            / BPS_SCALE
    };
    let total_expected_secs = queue_secs
        .saturating_add(prep_secs)
        .saturating_add(exec_secs)
        .saturating_add(verify_secs)
        .saturating_add(expected_rework_secs);
    DeliveryTimeEstimate {
        queue_secs,
        prep_secs,
        exec_secs,
        verify_secs,
        expected_rework_secs,
        total_expected_secs,
    }
}

fn opportunity_multiplier_bps(quota: QuotaFreshness) -> u64 {
    match quota {
        QuotaFreshness::NotApplicable {} | QuotaFreshness::Exhausted { .. } => 0,
        QuotaFreshness::Unknown { .. } => 12_500,
        QuotaFreshness::Fresh {
            remaining_units,
            total_units,
            resets_in_secs,
        } => {
            if let Some(resets) = resets_in_secs
                && resets <= NEAR_RESET_SECS
            {
                return (1_000 + (resets.saturating_mul(2_000) / NEAR_RESET_SECS)).min(3_000);
            }
            let rem_bps = remaining_units.saturating_mul(BPS_SCALE) / total_units.max(1);
            if rem_bps >= 5_000 {
                10_000
            } else if rem_bps >= 2_000 {
                13_000
            } else {
                18_000
            }
        }
    }
}

/// Format micro-USD as `$X.XXXX`.
pub fn format_usd(micro_usd: u64) -> String {
    format!(
        "${}.{:04}",
        micro_usd / 1_000_000,
        (micro_usd % 1_000_000) / 100
    )
}

/// Format basis points as `XX.X%`.
pub fn format_bps(bps: u32) -> String {
    format!("{}.{}%", bps / 100, (bps % 100) / 10)
}

#[cfg(test)]
#[path = "resource_router_tests.rs"]
mod model_admission_tests;
