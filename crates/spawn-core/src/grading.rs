//! Agent grading (docs/agent-grading.md): which graded preset a task runs

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::control::GateVerdict;
use crate::event::ModelProfile;

/// Cairn-generated zero-unsafe preset calibration hysteresis kernel
/// (`spec/cairn/grading_calibration.ca`, `spec/cairn/grading_calibration.proof.json`).
#[allow(missing_docs, clippy::match_same_arms)]
#[rustfmt::skip]
pub mod calibration_verified;
pub mod friction_analyst;
pub mod resource_replay;
pub mod resource_router;

/// The rolling window of a preset's outcomes calibration reads: its
pub const CALIBRATION_WINDOW: usize = 10;

/// Calibration demotes only once the window holds this many outcomes.
pub const DEMOTE_MIN_TOTAL: u32 = 5;

/// ...and when fewer than this percent of them passed first time.
pub const DEMOTE_BELOW_PERCENT: u32 = 60;

/// Calibration restores only once the window holds this many outcomes.
pub const RESTORE_MIN_TOTAL: u32 = 8;

/// ...and when at least this percent of them passed first time. Between
pub const RESTORE_AT_PERCENT: u32 = 90;

/// Default per-preset in-flight concurrency soft cap before automatic routing
/// spills overflow assignments to the next-cheapest eligible preset in the
/// same grade (`SPAWN_PRESET_SOFT_CAP`, `0` disables spreading).
pub const DEFAULT_PRESET_SOFT_CAP: usize = 8;

const PRESET_ID_MAX: usize = 64;

/// What a preset has proven it can do: `l1` (simple, well-specified
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SkillGrade {
    /// Entry tier (`l1`): deterministic, low-risk single-file tasks.
    L1 = 1,
    /// Standard mainline tier (`l2`): general implementation and debugging tasks.
    L2 = 2,
    /// Strategic tier (`l3`): highest-complexity architecture, security, and recovery tasks.
    L3 = 3,
}

impl SkillGrade {
    /// Every grade, lowest first.
    pub const ALL: [Self; 3] = [Self::L1, Self::L2, Self::L3];
    /// The stored rank, 1 to 3.
    pub fn rank(self) -> i16 {
        self as i16
    }
    /// The grade of a stored rank.
    pub fn from_rank(rank: i64) -> Option<Self> {
        Self::ALL.into_iter().find(|g| i64::from(g.rank()) == rank)
    }
    /// One grade lower; none below `l1`.
    pub fn demote(self) -> Option<Self> {
        match self {
            Self::L1 => None,
            Self::L2 => Some(Self::L1),
            Self::L3 => Some(Self::L2),
        }
    }
    /// One grade higher; none above `l3`.
    pub fn promote(self) -> Option<Self> {
        match self {
            Self::L1 => Some(Self::L2),
            Self::L2 => Some(Self::L3),
            Self::L3 => None,
        }
    }
    /// The difficulty of the same rank.
    pub fn difficulty(self) -> TaskDifficulty {
        match self {
            Self::L1 => TaskDifficulty::L1,
            Self::L2 => TaskDifficulty::L2,
            Self::L3 => TaskDifficulty::L3,
        }
    }
}

impl_str_enum!(SkillGrade, parse { L1 => "l1", L2 => "l2", L3 => "l3" });
impl_display_as_str!(
    SkillGrade,
    TaskDifficulty,
    TaskUrgency,
    PresetState,
    TopDownTier,
    ExecutionProfile
);

/// Waiting mode of a task: `interactive` (foreground) vs `async` (background/batch).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum TaskUrgency {
    /// Foreground caller waiting; latency and SLA compliance dominate.
    #[default]
    Interactive,
    /// Deferred/batch task; preserves scarce fast pools for interactive work.
    Async,
}

impl_str_enum!(TaskUrgency, parse { Interactive => "interactive", Async => "async" });

/// What a task needs: `l1` to `l3`, `l2` unless the assigner says.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum TaskDifficulty {
    /// Simple, bounded work eligible for `l1` presets.
    L1 = 1,
    /// Standard task difficulty; default when omitted.
    #[default]
    L2 = 2,
    /// Complex, cross-cutting, or high-risk work requiring `l3`.
    L3 = 3,
}

impl TaskDifficulty {
    /// Every difficulty, easiest first.
    pub const ALL: [Self; 3] = [Self::L1, Self::L2, Self::L3];
    /// The stored rank (`mission_tasks.difficulty`), 1 to 3.
    pub fn rank(self) -> i16 {
        self as i16
    }
    /// The difficulty of a stored rank.
    pub fn from_rank(rank: i64) -> Option<Self> {
        Self::ALL.into_iter().find(|d| i64::from(d.rank()) == rank)
    }
    /// The least grade a preset needs to be given the task.
    pub fn required_grade(self) -> SkillGrade {
        match self {
            Self::L1 => SkillGrade::L1,
            Self::L2 => SkillGrade::L2,
            Self::L3 => SkillGrade::L3,
        }
    }
    /// The difficulty a task's rework is routed at after quality rejections.
    #[must_use]
    pub fn for_rework(self, quality_rejections: u32) -> Self {
        match self {
            Self::L1 if quality_rejections >= 3 => Self::L3,
            Self::L1 if quality_rejections >= 1 => Self::L2,
            Self::L2 if quality_rejections >= 2 => Self::L3,
            other => other,
        }
    }
}

impl_str_enum!(TaskDifficulty, parse { L1 => "l1", L2 => "l2", L3 => "l3" });

/// Where a graded preset stands (`grading_presets.state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PresetState {
    /// Registered and not graded yet (or its only grade, a locked one,
    Unexamined,
    /// Onboarded and at its onboarded grade (or enabled on a locked one).
    Active,
    /// Routed, at a grade below its onboarded one (calibration demoted it).
    Demoted,
    /// Never routed: failed onboarding's `l1`, calibration's `l1`, or a
    Disabled,
}

impl PresetState {
    /// Every state, in the order of the SQL check.
    pub const ALL: [Self; 4] = [
        Self::Unexamined,
        Self::Active,
        Self::Demoted,
        Self::Disabled,
    ];
    /// Whether a task may be routed to a preset in this state.
    pub fn is_routable(self) -> bool {
        matches!(self, Self::Active | Self::Demoted)
    }
}

impl_str_enum!(PresetState, parse {
    Unexamined => "unexamined",
    Active => "active",
    Demoted => "demoted",
    Disabled => "disabled",
});

/// Whether `text` is a `preset_id`: `[a-z0-9][a-z0-9_-]{0,63}`.
pub fn is_preset_id(text: &str) -> bool {
    crate::node_proto::codec::is_bounded_id(text, PRESET_ID_MAX)
}

/// One entry of the grading catalog: a `grading_presets` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GradedPreset {
    /// Its name, [`is_preset_id`].
    pub preset_id: String,
    /// The engine it stands for (`claude`, `agy`, ...): the worker's
    pub engine_label: String,
    /// The model it stands for, as the engine names it: what an engine
    pub model_label: String,
    /// The [`ModelProfile`] the dispatcher starts its worker on: in phase 1
    pub model_profile: ModelProfile,
    /// The named execution profile it stands for (phase 2, any
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_profile: Option<ExecutionProfile>,
    /// Lower is cheaper; ties broken by `preset_id`.
    pub cost_rank: u32,
    /// Current lifecycle state of the preset (`probation`, `active`, `demoted`, `disabled`).
    pub state: PresetState,
    /// The grade its onboarding exams proved; none before onboarding, or
    pub onboarded_grade: Option<SkillGrade>,
    /// The grade calibration keeps it at: its onboarded grade, or lower.
    pub calibrated_grade: Option<SkillGrade>,
    /// A person's grade for it: routing reads it before the calibrated
    pub locked_grade: Option<SkillGrade>,
    /// When its calibration window starts: the last change of its
    pub window_start_ms: i64,
    /// Creation timestamp in Unix epoch milliseconds.
    pub created_at_ms: i64,
    /// Last modification timestamp in Unix epoch milliseconds.
    pub updated_at_ms: i64,
    /// The `grading.recorded` event that last changed it.
    pub last_event: i64,
    /// Until when routing skips it (a `preset.cooling` record: a
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooling_until_ms: Option<i64>,
    /// When `true`, routing skips this preset for [`TaskUrgency::Interactive`] tasks
    /// (it remains eligible for [`TaskUrgency::Async`] tasks).
    #[serde(default)]
    pub async_only: bool,
}

/// The engine a preset's worker runs ([`GradedPreset::driver_id`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct PresetDriver {
    /// A registered driver's id (`claude`, `agy`): the start command's
    pub driver: &'static str,
    /// The preset's `engine_label` names no registered driver: the worker
    pub label_only: bool,
}

/// The engine a preset whose `engine_label` is `engine_label` runs
pub fn preset_driver(engine_label: &str) -> PresetDriver {
    match crate::driver::driver(engine_label) {
        Some(driver) => PresetDriver {
            driver: driver.id(),
            label_only: false,
        },
        None => PresetDriver {
            driver: crate::driver::DEFAULT,
            label_only: true,
        },
    }
}

impl GradedPreset {
    /// The engine its worker runs (design 7.1, "the one link"): its
    pub fn driver_id(&self) -> PresetDriver {
        preset_driver(&self.engine_label)
    }

    /// The grade routing reads: none unless the state is routed, else the
    pub fn routing_grade(&self) -> Option<SkillGrade> {
        if self.state.is_routable() {
            self.locked_grade.or(self.calibrated_grade)
        } else {
            None
        }
    }

    /// Whether routing may give it a task: a routed state and a grade.
    pub fn is_routable(&self) -> bool {
        self.routing_grade().is_some()
    }

    /// Whether routing skips it at `now_ms` (its `cooling_until_ms` has not
    pub fn is_cooling_at(&self, now_ms: i64) -> bool {
        self.cooling_until_ms.is_some_and(|until| until > now_ms)
    }

    /// Whether routing permits this preset for a task with `urgency`.
    pub fn allows_urgency(&self, urgency: TaskUrgency) -> bool {
        !self.async_only || urgency == TaskUrgency::Async
    }

    /// The name of the profile it runs as: its [`ExecutionProfile`], else
    pub fn profile_name(&self) -> &str {
        self.execution_profile
            .as_ref()
            .map_or_else(|| self.model_profile.as_str(), ExecutionProfile::as_str)
    }
}

/// Whether some routable preset of `catalog` is graded for `difficulty`.
pub fn catalog_covers(catalog: &[GradedPreset], difficulty: TaskDifficulty) -> bool {
    let required = difficulty.required_grade();
    catalog
        .iter()
        .filter_map(GradedPreset::routing_grade)
        .any(|grade| grade >= required)
}

/// Role of a tier in the top-down 3-tier grading stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TopDownTier {
    /// Deterministic low-cost mechanical offload tier (`T1` / `l1`).
    MechanicalOffload = 1,
    /// Standard mainline supervisor and execution tier (`T2` / `l2`).
    Mainline = 2,
    /// Strategic decision and escalation fallback tier (`T3` / `l3`).
    TopDecision = 3,
}

impl TopDownTier {
    /// Every tier in top-down order (`T3`, `T2`, `T1`).
    pub const ALL: [Self; 3] = [Self::TopDecision, Self::Mainline, Self::MechanicalOffload];
    /// Corresponding skill grade.
    pub fn grade(self) -> SkillGrade {
        match self {
            Self::TopDecision => SkillGrade::L3,
            Self::Mainline => SkillGrade::L2,
            Self::MechanicalOffload => SkillGrade::L1,
        }
    }
    /// Tier role corresponding to a [`SkillGrade`].
    pub fn from_grade(grade: SkillGrade) -> Self {
        match grade {
            SkillGrade::L3 => Self::TopDecision,
            SkillGrade::L2 => Self::Mainline,
            SkillGrade::L1 => Self::MechanicalOffload,
        }
    }
}

impl_str_enum!(TopDownTier, as_str {
    TopDecision => "top-decision",
    Mainline => "mainline",
    MechanicalOffload => "mechanical-offload",
});

/// Wire tier-role name for a routing grade (`top-decision`, `mainline`, or
pub fn tier_role(grade: Option<SkillGrade>) -> Option<&'static str> {
    grade.map(|g| TopDownTier::from_grade(g).as_str())
}

/// Default T3 (`l3`) strategic decision & L2 escalation preset id.
pub const TOPDOWN_L3_PRESET_ID: &str = "topdown-l3-neon";
const TOPDOWN_L3_ENGINE_LABEL: &str = "agy";
const TOPDOWN_L3_MODEL_LABEL: &str = "gemini-pro-orchestrator-neon";
const TOPDOWN_L3_EXECUTION_PROFILE: &str = "neon-top";
const TOPDOWN_L3_COST_RANK: u32 = 30;

/// Default T2 (`l2`) strong mainline supervisor/execution preset id.
pub const TOPDOWN_L2_PRESET_ID: &str = "topdown-l2-neon";
const TOPDOWN_L2_ENGINE_LABEL: &str = "agy";
const TOPDOWN_L2_MODEL_LABEL: &str = "gemini-pro-orchestrator-neon";
const TOPDOWN_L2_EXECUTION_PROFILE: &str = "neon-mainline";
const TOPDOWN_L2_COST_RANK: u32 = 20;

/// Default T1 (`l1`) controlled deterministic mechanical offload preset id.
pub const TOPDOWN_L1_PRESET_ID: &str = "topdown-l1-mechanical";
const TOPDOWN_L1_ENGINE_LABEL: &str = "claude";
const TOPDOWN_L1_MODEL_LABEL: &str = "passthrough/deepseek-v4-1-flash-261214";
const TOPDOWN_L1_EXECUTION_PROFILE: &str = "mechanical-l1";
const TOPDOWN_L1_COST_RANK: u32 = 10;

/// Specification for one preset seeded by `spawn grade init-topdown`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopDownPresetSpec {
    /// Unique preset identifier matching [`is_preset_id`].
    pub preset_id: &'static str,
    /// Top-down hierarchy tier represented by this preset.
    pub tier: TopDownTier,
    /// Runtime engine label (for example `claude` or `agy`).
    pub engine_label: &'static str,
    /// Model identifier passed to the underlying engine.
    pub model_label: String,
    /// Default model cost/capability profile.
    pub model_profile: ModelProfile,
    /// Named execution profile string passed during seeding.
    pub execution_profile: &'static str,
    /// Relative routing cost tiebreaker (lower is preferred).
    pub cost_rank: u32,
    /// Initial [`SkillGrade`] assigned at seed time.
    pub initial_grade: SkillGrade,
    /// Whether seeding locks the initial grade against calibration changes.
    pub lock_initial_grade: bool,
}

/// The default top-down stack: `T3` (`gemini-pro-orchestrator-neon`) and `T2`
pub fn topdown_default_stack(
    include_l1: bool,
    l1_model_label: Option<&str>,
) -> Vec<TopDownPresetSpec> {
    let mut stack = vec![
        TopDownPresetSpec {
            preset_id: TOPDOWN_L3_PRESET_ID,
            tier: TopDownTier::TopDecision,
            engine_label: TOPDOWN_L3_ENGINE_LABEL,
            model_label: TOPDOWN_L3_MODEL_LABEL.to_string(),
            model_profile: ModelProfile::Default,
            execution_profile: TOPDOWN_L3_EXECUTION_PROFILE,
            cost_rank: TOPDOWN_L3_COST_RANK,
            initial_grade: SkillGrade::L3,
            lock_initial_grade: true,
        },
        TopDownPresetSpec {
            preset_id: TOPDOWN_L2_PRESET_ID,
            tier: TopDownTier::Mainline,
            engine_label: TOPDOWN_L2_ENGINE_LABEL,
            model_label: TOPDOWN_L2_MODEL_LABEL.to_string(),
            model_profile: ModelProfile::Default,
            execution_profile: TOPDOWN_L2_EXECUTION_PROFILE,
            cost_rank: TOPDOWN_L2_COST_RANK,
            initial_grade: SkillGrade::L2,
            lock_initial_grade: true,
        },
    ];
    if include_l1 {
        let model = l1_model_label
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .unwrap_or(TOPDOWN_L1_MODEL_LABEL)
            .to_string();
        stack.push(TopDownPresetSpec {
            preset_id: TOPDOWN_L1_PRESET_ID,
            tier: TopDownTier::MechanicalOffload,
            engine_label: TOPDOWN_L1_ENGINE_LABEL,
            model_label: model,
            model_profile: ModelProfile::Cheap,
            execution_profile: TOPDOWN_L1_EXECUTION_PROFILE,
            cost_rank: TOPDOWN_L1_COST_RANK,
            initial_grade: SkillGrade::L1,
            lock_initial_grade: false,
        });
    }
    stack
}

/// Top-down difficulty resolution for an unflagged assignment.
pub fn resolve_routing_difficulty(
    catalog: &[GradedPreset],
    classified: TaskDifficulty,
) -> Option<TaskDifficulty> {
    if catalog_covers(catalog, classified) {
        Some(classified)
    } else if classified == TaskDifficulty::L1 && catalog_covers(catalog, TaskDifficulty::L2) {
        Some(TaskDifficulty::L2)
    } else {
        None
    }
}

/// Where a task goes ([`route_preset`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingDecision {
    /// Selected preset identifier.
    pub preset_id: String,
    /// The preset's [`ModelProfile`], which the task's `model` takes.
    pub model_profile: ModelProfile,
    /// The preset's engine label, when non-empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_label: Option<String>,
    /// The preset's model label, when non-empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_label: Option<String>,
    /// The task's own difficulty, as assigned.
    pub difficulty: TaskDifficulty,
    /// The difficulty routed at: stepped up for its quality rejections.
    pub routed_difficulty: TaskDifficulty,
    /// Minimum [`SkillGrade`] required at `routed_difficulty`.
    pub required_grade: SkillGrade,
    /// The chosen preset's routing grade.
    pub preset_grade: SkillGrade,
    /// Cost rank of the selected preset.
    pub cost_rank: u32,
    /// Whether the assigner named the preset.
    pub explicit: bool,
    /// The preset's named [`ExecutionProfile`], when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_profile: Option<ExecutionProfile>,
    /// Whether the anti-starvation re-probe chose the preset
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reprobe: bool,
}

/// Why no preset was chosen. A named preset that cannot take the task is
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RoutingError {
    /// Named preset is absent from the catalog.
    #[error("preset {preset_id} is not in the grading catalog")]
    UnknownPreset {
        /// Requested preset identifier.
        preset_id: String,
    },
    /// Named preset exists but is in a non-routable state (`probation` or `disabled`).
    #[error("preset {preset_id} is {state}: only an active or demoted preset is routed")]
    NotRoutable {
        /// Requested preset identifier.
        preset_id: String,
        /// Preset's current non-routable state.
        state: PresetState,
    },
    /// Named preset is active/demoted but lacks a calibrated or locked grade.
    #[error("preset {preset_id} has no grade: onboard it or lock its grade first")]
    Ungraded {
        /// Requested preset identifier.
        preset_id: String,
    },
    /// Named preset's routing grade is below the required threshold for the routed difficulty.
    #[error(
        "preset {preset_id} is graded {grade}, below the {required} a task routed at {routed_difficulty} needs"
    )]
    BelowRequired {
        /// Requested preset identifier.
        preset_id: String,
        /// Actual routing grade of `preset_id`.
        grade: SkillGrade,
        /// Minimum grade required by the routed difficulty.
        required: SkillGrade,
        /// Stepped difficulty used for routing.
        routed_difficulty: TaskDifficulty,
    },
    /// Named preset is cooling (a quota-exhausted engine's account, or a
    #[error("preset {preset_id} is cooling until {cooling_until_ms} ms: routing skips it")]
    Cooling {
        /// Requested preset identifier.
        preset_id: String,
        /// When its cooldown ends, in Unix epoch milliseconds.
        cooling_until_ms: i64,
    },
    /// No routable preset in the catalog satisfies the required grade.
    #[error(
        "no routable preset is graded {required} or above (a task routed at {routed_difficulty})"
    )]
    NoSufficientPreset {
        /// Minimum grade required.
        required: SkillGrade,
        /// Stepped difficulty used for routing.
        routed_difficulty: TaskDifficulty,
    },
}

/// The preset a task of `difficulty`, sent back for its quality
pub fn route_preset(
    difficulty: TaskDifficulty,
    quality_rejections: u32,
    explicit_preset: Option<&str>,
    catalog: &[GradedPreset],
) -> Result<RoutingDecision, RoutingError> {
    route_preset_at(difficulty, quality_rejections, explicit_preset, catalog, 0)
}

/// [`route_preset`] at `now_ms`: a preset cooling then
pub fn route_preset_at(
    difficulty: TaskDifficulty,
    quality_rejections: u32,
    explicit_preset: Option<&str>,
    catalog: &[GradedPreset],
    now_ms: i64,
) -> Result<RoutingDecision, RoutingError> {
    route_preset_balanced_at(
        difficulty,
        quality_rejections,
        explicit_preset,
        catalog,
        (&BTreeMap::new(), 0),
        now_ms,
    )
}

/// [`route_preset_at`] with in-flight concurrency load spreading: when
/// `soft_cap > 0` and no explicit preset is locked, presets are grouped into
/// saturation buckets (`in_flight / soft_cap`) before sorting by `cost_rank`,
/// so bursts spill cleanly across peer presets instead of tripping one
/// upstream's per-user RPM cap.
pub fn route_preset_balanced_at(
    difficulty: TaskDifficulty,
    quality_rejections: u32,
    explicit_preset: Option<&str>,
    catalog: &[GradedPreset],
    (in_flight, soft_cap): (&BTreeMap<String, usize>, usize),
    now_ms: i64,
) -> Result<RoutingDecision, RoutingError> {
    let routed_difficulty = difficulty.for_rework(quality_rejections);
    let required = routed_difficulty.required_grade();
    let decide = |preset: &GradedPreset, grade: SkillGrade, explicit: bool| RoutingDecision {
        preset_id: preset.preset_id.clone(),
        model_profile: preset.model_profile,
        engine_label: (!preset.engine_label.is_empty()).then(|| preset.engine_label.clone()),
        model_label: (!preset.model_label.is_empty()).then(|| preset.model_label.clone()),
        difficulty,
        routed_difficulty,
        required_grade: required,
        preset_grade: grade,
        cost_rank: preset.cost_rank,
        explicit,
        execution_profile: preset.execution_profile.clone(),
        reprobe: false,
    };
    if let Some(name) = explicit_preset {
        let preset = catalog
            .iter()
            .find(|preset| preset.preset_id == name)
            .ok_or_else(|| RoutingError::UnknownPreset {
                preset_id: name.to_string(),
            })?;
        if !preset.state.is_routable() {
            return Err(RoutingError::NotRoutable {
                preset_id: name.to_string(),
                state: preset.state,
            });
        }
        if let Some(until) = preset.cooling_until_ms.filter(|until| *until > now_ms) {
            return Err(RoutingError::Cooling {
                preset_id: name.to_string(),
                cooling_until_ms: until,
            });
        }
        let grade = preset
            .routing_grade()
            .ok_or_else(|| RoutingError::Ungraded {
                preset_id: name.to_string(),
            })?;
        if grade < required {
            return Err(RoutingError::BelowRequired {
                preset_id: name.to_string(),
                grade,
                required,
                routed_difficulty,
            });
        }
        return Ok(decide(preset, grade, true));
    }
    let bucket = |id: &str| {
        in_flight
            .get(id)
            .copied()
            .unwrap_or(0)
            .checked_div(soft_cap)
            .unwrap_or(0)
    };
    catalog
        .iter()
        .filter(|preset| !preset.is_cooling_at(now_ms))
        .filter_map(|preset| Some((preset, preset.routing_grade()?)))
        .filter(|(_, grade)| *grade >= required)
        .min_by(|(a, a_grade), (b, b_grade)| {
            a_grade
                .cmp(b_grade)
                .then((a.state != PresetState::Active).cmp(&(b.state != PresetState::Active)))
                .then(bucket(&a.preset_id).cmp(&bucket(&b.preset_id)))
                .then(a.cost_rank.cmp(&b.cost_rank))
                .then_with(|| a.preset_id.cmp(&b.preset_id))
        })
        .map(|(preset, grade)| decide(preset, grade, false))
        .ok_or(RoutingError::NoSufficientPreset {
            required,
            routed_difficulty,
        })
}

/// One onboarding exam case's result (evals/onboarding/).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExamCaseResult {
    /// Unique identifier of the onboarding exam case.
    pub case_id: String,
    /// The grade the case examines (its directory's `l<n>-` prefix).
    pub grade: SkillGrade,
    /// Whether the preset passed this exam case.
    pub passed: bool,
}

/// What onboarding decides ([`evaluate_onboarding`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnboardingVerdict {
    /// The highest grade every case at or below which passed; none when
    pub onboarded_grade: Option<SkillGrade>,
    /// `active` with a grade, `disabled` without.
    pub state: PresetState,
    /// Count of exam cases passed.
    pub passed: u32,
    /// Total count of exam cases evaluated.
    pub total: u32,
    /// The cases that failed, in the order given.
    pub failed_cases: Vec<String>,
}

/// The grade a preset's exam results prove: the highest grade G such that
pub fn evaluate_onboarding(results: &[ExamCaseResult]) -> OnboardingVerdict {
    let mut onboarded_grade = None;
    for grade in SkillGrade::ALL {
        let mut at_grade = results.iter().filter(|result| result.grade == grade);
        let mut any = false;
        let all_passed = at_grade.all(|result| {
            any = true;
            result.passed
        });
        if !(any && all_passed) {
            break;
        }
        onboarded_grade = Some(grade);
    }
    let passed = results.iter().filter(|result| result.passed).count();
    OnboardingVerdict {
        onboarded_grade,
        state: if onboarded_grade.is_some() {
            PresetState::Active
        } else {
            PresetState::Disabled
        },
        passed: u32::try_from(passed).unwrap_or(u32::MAX),
        total: u32::try_from(results.len()).unwrap_or(u32::MAX),
        failed_cases: results
            .iter()
            .filter(|result| !result.passed)
            .map(|result| result.case_id.clone())
            .collect(),
    }
}

/// A closed class of system friction: what stood in the way of an attempt
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "bucket", rename_all = "snake_case")]
pub enum FrictionBucket {
    /// A remote handoff refused for its draft alone (a `task.reviewed`
    HandoffSchemaReject {},
    /// The landing lease, stale base, landing-infra refusal, or patch cap.
    LeaseOrPatchCap {},
    /// A prompt a safety classifier stopped before it reached the agent (a
    PromptSafetyTrip {},
    /// The controller's own host: a gate's `host_fault`, `no_room` or
    ControllerHostFault {},
    /// A task drifted under an advancing base or stalled while running.
    DriftAndStall {},
}

impl FrictionBucket {
    /// Every bucket, in the order the reports list them: the tie-break of
    pub const ALL: [Self; 5] = [
        Self::HandoffSchemaReject {},
        Self::LeaseOrPatchCap {},
        Self::PromptSafetyTrip {},
        Self::ControllerHostFault {},
        Self::DriftAndStall {},
    ];

    /// The bucket's wire name (`handoff_schema_reject`, ...): the string
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HandoffSchemaReject {} => "handoff_schema_reject",
            Self::LeaseOrPatchCap {} => "lease_or_patch_cap",
            Self::PromptSafetyTrip {} => "prompt_safety_trip",
            Self::ControllerHostFault {} => "controller_host_fault",
            Self::DriftAndStall {} => "drift_and_stall",
        }
    }
}

/// Why one attempt failed, by responsibility: the agent's work, or the
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AttemptFailureKind {
    /// The work was judged and sent back for its quality.
    AgentQuality {},
    /// The attempt met a recorded system friction.
    SystemFriction {
        /// The friction's closed class.
        bucket: FrictionBucket,
    },
}

impl AttemptFailureKind {
    /// What a `task.gated` verdict attributes the run to, or `None` when it
    pub fn of_gate_verdict(verdict: GateVerdict) -> Option<Self> {
        let friction = |bucket| Some(Self::SystemFriction { bucket });
        match verdict {
            GateVerdict::Accepted => None,
            GateVerdict::Rejected => Some(Self::AgentQuality {}),
            GateVerdict::Conflict | GateVerdict::Incompatible | GateVerdict::Stale => {
                friction(FrictionBucket::LeaseOrPatchCap {})
            }
            GateVerdict::Aborted | GateVerdict::NoRoom | GateVerdict::HostFault => {
                friction(FrictionBucket::ControllerHostFault {})
            }
        }
    }

    /// What a `task.gated` event attributes the run to, separating landing-infra refusals from quality.
    pub fn of_gate_event(
        verdict: &str,
        refusal_kind: Option<&str>,
        reason: Option<&str>,
    ) -> Option<Self> {
        Self::of_gate_event_with_note(verdict, refusal_kind, reason, None)
    }

    /// [`Self::of_gate_event`] checking both `reason` and `note` for infra refusals.
    pub fn of_gate_event_with_note(
        verdict: &str,
        refusal_kind: Option<&str>,
        reason: Option<&str>,
        note: Option<&str>,
    ) -> Option<Self> {
        let parsed = GateVerdict::parse(verdict)?;
        if parsed == GateVerdict::Rejected
            && crate::control::is_gate_infra_refusal(refusal_kind, reason, note)
        {
            return Some(Self::SystemFriction {
                bucket: FrictionBucket::LeaseOrPatchCap {},
            });
        }
        Self::of_gate_verdict(parsed)
    }

    /// What a `task.reviewed` send-back attributes. `quality: false` says
    pub fn of_review_by(
        accepted: bool,
        quality: Option<bool>,
        refusal_kind: Option<&str>,
        by: Option<&str>,
    ) -> Option<Self> {
        if accepted {
            return None;
        }
        if crate::control::is_non_quality_review(quality, by) {
            return Some(Self::SystemFriction {
                bucket: if refusal_kind == Some("classifier_trip") {
                    FrictionBucket::PromptSafetyTrip {}
                } else {
                    FrictionBucket::HandoffSchemaReject {}
                },
            });
        }
        Some(Self::AgentQuality {})
    }
}

/// What a task proved on its work alone: the agent's book, immune to every
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum AgentTaskVerdict {
    /// No quality rejection, though the task may have met frictions.
    FirstPass {},
    /// At least one quality rejection.
    Reworked {
        /// How many the record counted.
        quality_rejections: u32,
    },
    /// Cancelled by the system or a person, never judged on its work: no
    Unjudged {},
}

impl AgentTaskVerdict {
    /// Whether the record judged the work at all. Only these are samples
    pub fn is_judged(self) -> bool {
        !matches!(self, Self::Unjudged {})
    }

    /// Whether it passed first time: 0 quality rejections.
    pub fn first_pass(self) -> bool {
        matches!(self, Self::FirstPass {})
    }
}

/// One system friction a task met: its class and what it wasted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrictionIncident {
    /// The friction's closed class.
    pub bucket: FrictionBucket,
    /// What it cost, in seconds.
    pub wasted_secs: u64,
}

/// One task's two orthogonal ledgers: what its work proved, and every
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskDualLedger {
    /// Task identifier.
    pub task_id: i64,
    /// The agent's book.
    pub agent: AgentTaskVerdict,
    /// The system's book: 0..N incidents, kept beside the agent's verdict.
    pub frictions: Vec<FrictionIncident>,
}

impl TaskDualLedger {
    /// A task's two ledgers from what its records say: a quality rejection
    pub fn classify(
        task_id: i64,
        quality_rejections: u32,
        frictions: Vec<FrictionIncident>,
        reached_judgment: bool,
    ) -> Self {
        let agent = if quality_rejections > 0 {
            AgentTaskVerdict::Reworked { quality_rejections }
        } else if reached_judgment {
            AgentTaskVerdict::FirstPass {}
        } else {
            AgentTaskVerdict::Unjudged {}
        };
        Self {
            task_id,
            agent,
            frictions,
        }
    }
}

/// How many buckets a friction Top-N list names.
pub const FRICTION_TOP_N: usize = 5;

/// One bucket's share of the system's book.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrictionBucketTotal {
    /// The bucket these counts are of.
    pub bucket: FrictionBucket,
    /// How many incidents of it.
    pub incidents: u64,
    /// How many tasks met at least one of it.
    pub affected_tasks: u64,
    /// The incidents' wasted time, summed.
    pub wasted_secs: u64,
}

/// The system's book, aggregated over a set of tasks: what it cost and
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrictionSummary {
    /// Every friction incident counted.
    pub incidents: u64,
    /// Tasks that met at least one incident.
    pub affected_tasks: u64,
    /// Of those, the tasks the record judged: the tax's numerator, so a
    pub judged_affected_tasks: u64,
    /// The incidents' wasted time, summed.
    pub wasted_secs: u64,
    /// Tasks the record judged ([`AgentTaskVerdict::is_judged`]): the tax's
    pub judged_tasks: u64,
    /// The buckets, most incidents first, at most [`FRICTION_TOP_N`] of
    pub top: Vec<FrictionBucketTotal>,
}

impl FrictionSummary {
    /// The ledgers' friction book, aggregated; `top_n` buckets are listed.
    pub fn from_ledgers(ledgers: &[TaskDualLedger], top_n: usize) -> Self {
        let incidents = ledgers.iter().flat_map(|ledger| {
            ledger
                .frictions
                .iter()
                .map(|incident| (ledger.task_id, *incident, ledger.agent.is_judged()))
        });
        let judged_tasks = ledgers
            .iter()
            .filter(|ledger| ledger.agent.is_judged())
            .count();
        Self::from_incidents(
            incidents,
            u64::try_from(judged_tasks).unwrap_or(u64::MAX),
            top_n,
        )
    }

    /// The book over incidents that each name the task they hit and whether
    pub fn from_incidents(
        incidents: impl IntoIterator<Item = (i64, FrictionIncident, bool)>,
        judged_tasks: u64,
        top_n: usize,
    ) -> Self {
        let mut summary = Self {
            judged_tasks,
            ..Self::default()
        };
        let mut totals: BTreeMap<FrictionBucket, (u64, BTreeSet<i64>, u64)> = BTreeMap::new();
        let mut affected: BTreeSet<i64> = BTreeSet::new();
        let mut judged_affected: BTreeSet<i64> = BTreeSet::new();
        for (task_id, incident, judged) in incidents {
            summary.incidents = summary.incidents.saturating_add(1);
            summary.wasted_secs = summary.wasted_secs.saturating_add(incident.wasted_secs);
            affected.insert(task_id);
            if judged {
                judged_affected.insert(task_id);
            }
            let total = totals.entry(incident.bucket).or_default();
            total.0 = total.0.saturating_add(1);
            total.1.insert(task_id);
            total.2 = total.2.saturating_add(incident.wasted_secs);
        }
        let count = |tasks: &BTreeSet<i64>| u64::try_from(tasks.len()).unwrap_or(u64::MAX);
        summary.affected_tasks = count(&affected);
        summary.judged_affected_tasks = count(&judged_affected);
        let mut top: Vec<FrictionBucketTotal> = totals
            .into_iter()
            .map(
                |(bucket, (incidents, tasks, wasted_secs))| FrictionBucketTotal {
                    bucket,
                    incidents,
                    affected_tasks: count(&tasks),
                    wasted_secs,
                },
            )
            .collect();
        top.sort_by(|left, right| {
            right
                .incidents
                .cmp(&left.incidents)
                .then(left.bucket.cmp(&right.bucket))
        });
        top.truncate(top_n);
        summary.top = top;
        summary
    }

    /// The share of judged tasks that met at least one friction, in
    pub fn tax_milli(&self) -> Option<i64> {
        let judged = i64::try_from(self.judged_tasks).ok()?;
        if judged == 0 {
            return None;
        }
        let affected = i64::try_from(self.judged_affected_tasks).ok()?;
        let numerator = i128::from(affected)
            .saturating_mul(2000)
            .saturating_add(i128::from(judged));
        let denominator = i128::from(judged).saturating_mul(2);
        i64::try_from(numerator / denominator).ok()
    }
}

/// One closed task of a preset, as calibration reads it: what its work
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskOutcomeSample {
    /// Task identifier included in the calibration window.
    pub task_id: i64,
    /// The task's verdict on its work: a system friction it met on the way
    pub verdict: AgentTaskVerdict,
    /// Whether the task timed out / hit budget before clean exit.
    #[serde(default)]
    pub timed_out: bool,
    /// Observed execution duration in seconds, if closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec_secs: Option<u64>,
}

/// What calibration decides for one preset ([`calibrate_preset`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "lowercase")]
pub enum CalibrationDecision {
    /// Nothing changes.
    Hold {
        /// Explanation why calibration kept the current grade/state.
        reason: String,
    },
    /// One grade lower.
    Demote {
        /// Preset's calibrated grade prior to demotion.
        from_grade: SkillGrade,
        /// Lower grade after demotion.
        to_grade: SkillGrade,
        /// First-pass task count in the evaluation window.
        first_pass: u32,
        /// Total task count in the evaluation window.
        total: u32,
    },
    /// One grade back up toward its onboarded grade.
    Restore {
        /// Preset's lower calibrated grade prior to restoration.
        from_grade: SkillGrade,
        /// Restored higher grade.
        to_grade: SkillGrade,
        /// First-pass task count in the evaluation window.
        first_pass: u32,
        /// Total task count in the evaluation window.
        total: u32,
    },
    /// Failing at `l1`: no longer routed.
    Disable {
        /// Grade held before disabling.
        from_grade: SkillGrade,
        /// First-pass task count in the evaluation window.
        first_pass: u32,
        /// Total task count in the evaluation window.
        total: u32,
    },
}

impl CalibrationDecision {
    /// The preset's calibrated grade and state after the decision; none
    pub fn outcome(&self, preset: &GradedPreset) -> Option<(SkillGrade, PresetState)> {
        match self {
            Self::Hold { .. } => None,
            Self::Demote { to_grade, .. } => Some((*to_grade, PresetState::Demoted)),
            Self::Restore { to_grade, .. } => Some((
                *to_grade,
                if preset.onboarded_grade == Some(*to_grade) {
                    PresetState::Active
                } else {
                    PresetState::Demoted
                },
            )),
            Self::Disable { from_grade, .. } => Some((*from_grade, PresetState::Disabled)),
        }
    }
}

fn to_verified_calibration_grade(
    grade: SkillGrade,
) -> calibration_verified::SpawnGradingCalibrationSkillGrade {
    match grade {
        SkillGrade::L1 => calibration_verified::SpawnGradingCalibrationSkillGrade::L1,
        SkillGrade::L2 => calibration_verified::SpawnGradingCalibrationSkillGrade::L2,
        SkillGrade::L3 => calibration_verified::SpawnGradingCalibrationSkillGrade::L3,
    }
}

fn to_verified_onboarded_grade(
    grade: Option<SkillGrade>,
) -> calibration_verified::SpawnGradingCalibrationOnboardedGrade {
    match grade {
        None => calibration_verified::SpawnGradingCalibrationOnboardedGrade::None,
        Some(SkillGrade::L1) => {
            calibration_verified::SpawnGradingCalibrationOnboardedGrade::OnboardedL1
        }
        Some(SkillGrade::L2) => {
            calibration_verified::SpawnGradingCalibrationOnboardedGrade::OnboardedL2
        }
        Some(SkillGrade::L3) => {
            calibration_verified::SpawnGradingCalibrationOnboardedGrade::OnboardedL3
        }
    }
}

/// Move a preset's calibrated grade on its recent outcomes (newest first;
pub fn calibrate_preset(
    preset: &GradedPreset,
    recent_outcomes: &[TaskOutcomeSample],
) -> CalibrationDecision {
    use calibration_verified::{
        SpawnGradingCalibrationCalibrationAction as Action,
        SpawnGradingCalibrationPresetEligibility as Eligibility,
        SpawnGradingCalibrationSkillGrade as VGrade,
        spawn_grading_calibration_classify_eligibility,
        spawn_grading_calibration_decide_calibration, spawn_grading_calibration_is_tail_breach,
        spawn_grading_calibration_p80_rank_index,
    };

    let hold = |reason: &str| CalibrationDecision::Hold {
        reason: reason.to_string(),
    };
    let eligibility = spawn_grading_calibration_classify_eligibility(
        preset.locked_grade.is_some(),
        preset.state.is_routable(),
        preset.calibrated_grade.is_some(),
    );
    let v_calibrated = preset
        .calibrated_grade
        .map_or(VGrade::L1, to_verified_calibration_grade);
    let v_onboarded = to_verified_onboarded_grade(preset.onboarded_grade);

    let (total, clean_pass, timeout_count, tail_breach) = if eligibility == Eligibility::Eligible {
        let window: Vec<&TaskOutcomeSample> = recent_outcomes
            .iter()
            .filter(|sample| sample.verdict.is_judged())
            .take(CALIBRATION_WINDOW)
            .collect();
        let total = u32::try_from(window.len()).unwrap_or(u32::MAX);
        let clean_pass = u32::try_from(
            window
                .iter()
                .filter(|sample| sample.verdict.first_pass() && !sample.timed_out)
                .count(),
        )
        .unwrap_or(u32::MAX);
        let timeout_count = window.iter().filter(|sample| sample.timed_out).count();
        let mut execs: Vec<u64> = window.iter().filter_map(|s| s.exec_secs).collect();
        execs.sort_unstable();
        let exec_count_i64 = i64::try_from(execs.len()).unwrap_or(i64::MAX);
        let p80_exec = (!execs.is_empty()).then(|| {
            let idx = usize::try_from(spawn_grading_calibration_p80_rank_index(exec_count_i64))
                .unwrap_or(0);
            execs[idx.min(execs.len() - 1)]
        });
        let tail_breach = p80_exec.is_some_and(|secs| {
            spawn_grading_calibration_is_tail_breach(
                v_calibrated,
                exec_count_i64,
                i64::try_from(secs).unwrap_or(i64::MAX),
            )
        });
        (total, clean_pass, timeout_count, tail_breach)
    } else {
        (0, 0, 0, false)
    };

    match spawn_grading_calibration_decide_calibration(
        eligibility,
        v_calibrated,
        v_onboarded,
        i64::from(total),
        i64::from(clean_pass),
        i64::try_from(timeout_count).unwrap_or(i64::MAX),
        tail_breach,
    ) {
        Action::HoldLocked => hold("grade locked"),
        Action::HoldNotRoutable => hold(preset.state.as_str()),
        Action::HoldUngraded => hold("ungraded"),
        Action::HoldTooFew => hold("too few outcomes"),
        Action::HoldWithinBand => hold("within band"),
        Action::Demote => {
            let from_grade = preset.calibrated_grade.unwrap_or(SkillGrade::L2);
            let to_grade = from_grade.demote().unwrap_or(SkillGrade::L1);
            CalibrationDecision::Demote {
                from_grade,
                to_grade,
                first_pass: clean_pass,
                total,
            }
        }
        Action::Disable => {
            let from_grade = preset.calibrated_grade.unwrap_or(SkillGrade::L1);
            CalibrationDecision::Disable {
                from_grade,
                first_pass: clean_pass,
                total,
            }
        }
        Action::Restore => {
            let from_grade = preset.calibrated_grade.unwrap_or(SkillGrade::L1);
            let to_grade = from_grade.promote().unwrap_or(from_grade);
            CalibrationDecision::Restore {
                from_grade,
                to_grade,
                first_pass: clean_pass,
                total,
            }
        }
    }
}

/// A named execution profile a graded preset stands for (phase 2): any
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ExecutionProfile(String);

impl ExecutionProfile {
    /// The profile named `text`, when it is a name: `[a-z0-9][a-z0-9_-]{0,63}`.
    pub fn parse(text: &str) -> Option<Self> {
        is_preset_id(text).then(|| Self(text.to_string()))
    }

    /// Its name.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The [`ModelProfile`] of the same name, for `default` and `cheap`.
    pub fn builtin(&self) -> Option<ModelProfile> {
        ModelProfile::parse(&self.0)
    }
}

impl TryFrom<String> for ExecutionProfile {
    type Error = String;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        Self::parse(&text).ok_or_else(|| {
            format!("an execution profile is [a-z0-9][a-z0-9_-]{{0,63}}, not {text}")
        })
    }
}

impl From<ExecutionProfile> for String {
    fn from(profile: ExecutionProfile) -> Self {
        profile.0
    }
}

impl From<ModelProfile> for ExecutionProfile {
    fn from(profile: ModelProfile) -> Self {
        Self(profile.as_str().to_string())
    }
}

/// The profile a preset registers as, from `spawn grade register`'s
pub fn registered_profile(
    model_profile: Option<&str>,
    execution_profile: Option<&str>,
) -> Result<(ModelProfile, Option<ExecutionProfile>), String> {
    let model = model_profile
        .map(|text| {
            ModelProfile::parse(text)
                .ok_or_else(|| format!("--model-profile is default or cheap, not {text}"))
        })
        .transpose()?;
    let Some(text) = execution_profile else {
        return Ok((model.unwrap_or_default(), None));
    };
    let named = ExecutionProfile::parse(text).ok_or_else(|| {
        format!("--execution-profile is a name [a-z0-9][a-z0-9_-]{{0,63}}, not {text}")
    })?;
    match (named.builtin(), model) {
        (Some(builtin), Some(model)) if builtin != model => Err(format!(
            "--execution-profile {text} is the {text} model profile, not --model-profile {model}",
            model = model.as_str()
        )),
        (Some(builtin), _) => Ok((builtin, None)),
        (None, model) => Ok((model.unwrap_or_default(), Some(named))),
    }
}

/// The version of [`classify_difficulty`]'s rules, carried on every
pub const CLASSIFIER_RULES: &str = "brief-v5";

/// A classification's score at or above which a task is `l3`.
pub const CLASSIFY_L3_AT: i32 = 4;

/// A classification's score at or below which a task is `l1` (only when
pub const CLASSIFY_L1_AT: i32 = -2;

/// The longest brief [`classify_difficulty`] may call `l1`.
pub const CLASSIFY_L1_MAX_CHARS: usize = 1500;

/// One rule of [`classify_difficulty`] that matched: its name, the points
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClassificationSignal {
    /// Stable identifier of the matched classification rule.
    pub rule: String,
    /// Signed score contribution added by `rule`.
    pub points: i32,
    /// Structured rule-owned evidence tokens (never free brief text).
    pub evidence: Vec<String>,
}

/// What [`classify_difficulty`] decided, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DifficultyClassification {
    /// Classified task difficulty (`l1`, `l2`, or `l3`).
    pub difficulty: TaskDifficulty,
    /// Net score accumulated across all matched signals.
    pub score: i32,
    /// `CLASSIFIER_RULES`.
    pub rules: String,
    /// Every rule that matched, in the rule-set's order.
    pub signals: Vec<ClassificationSignal>,
}

impl DifficultyClassification {
    /// Whether any rule matched: a brief no rule says anything of is the
    pub fn has_signal(&self) -> bool {
        !self.signals.is_empty()
    }

    /// One line for a person: `l3 (score 5: security +4 [auth]; ...)`.
    pub fn rationale(&self) -> String {
        if self.signals.is_empty() {
            return format!("{} (no signal: the default)", self.difficulty);
        }
        let parts: Vec<String> = self
            .signals
            .iter()
            .map(|signal| {
                format!(
                    "{} {:+} [{}]",
                    signal.rule,
                    signal.points,
                    signal.evidence.join(", ")
                )
            })
            .collect();
        format!(
            "{} (score {}: {})",
            self.difficulty,
            self.score,
            parts.join("; ")
        )
    }
}

const SECURITY_STEMS: &[&str] = &[
    "vulnerab",
    "exploit",
    "cve-",
    "unauthenticat",
    "credential",
    "password",
    "privilege",
    "injection",
    "csrf",
    "xss",
    "sandbox",
    "rbac",
    "mtls",
    "secret",
];

const SECURITY_PHRASES: &[&str] = &[
    "auth bypass",
    "authentication bypass",
    "authorization bypass",
    "bypass hmac",
    "auth middleware",
    "security audit",
    "privilege escalation",
    "authorization flaw",
    "account takeover",
    "session fixation",
    "red-team",
    "red team",
    "threat model",
    "key rotation",
    "sandbox escape",
    "symlink escape",
    "凭据",
    "凭证代理",
    "密钥",
    "权限模型",
    "沙箱",
    "鉴权",
    "认证绕过",
    "会话固定",
    "账号接管",
    "提权",
    "越权",
    "漏洞",
    "注入",
    "逃逸",
    "红队",
    "对抗安全",
    "信任边界",
    "威胁建模",
];
const MIGRATION_STEMS: &[&str] = &["backfill", "refold"];
const MIGRATION_PHRASES: &[&str] = &[
    "alter table",
    "schema migration",
    "database migration",
    "data loss",
    "data-loss",
    "breaking change",
    "zero-downtime",
    "wire protocol",
    "wire-protocol",
    "backwards compat",
    "crash-safe",
    "object-db",
    "object database",
    "reflog",
    "redos",
    "catastrophic backtracking",
    "catastrophic-backtracking",
    "数据库迁移",
    "数据库表",
    "平滑迁移",
    "数据丢失",
    "丢 commit",
    "误删",
    "不可逆",
    "破坏性变更",
    "线协议",
    "零停机",
    "零中断",
    "热升级",
    "断电崩溃",
    "指数回溯",
];
const ARCHITECTURE_PHRASES: &[&str] = &[
    "architecture redesign",
    "cross-crate",
    "every crate",
    "distributed consensus",
    "consensus protocol",
    "consensus fence",
    "raft consensus",
    "distributed consistency",
    "distributed transaction",
    "jepsen",
    "fault injection",
    "soundness",
    "unsound",
    "miscompil",
    "compiler backend",
    "compiler back end",
    "unsat",
    "smt-lib",
    "incremental solver",
    "bitwuzla",
    "formal proof",
    "formal liveness",
    "formal bmc",
    "formal verification",
    "machine-checked proof",
    "progress and preservation",
    "coq proof",
    "coq ",
    "lean 4",
    "in lean",
    "用 lean",
    "isabelle",
    "starvation-freedom",
    "regret",
    "contextual bandit",
    "multi-armed bandit",
    "上下文 bandit",
    "形式化证明",
    "机器检查证明",
    "重大决策",
    "架构设计",
    "架构重构",
    "核心架构",
    "动态路由架构",
    "协议设计",
    "分级重构",
    "全局重构",
    "顶层设计",
    "重新设计",
    "跨 crate",
    "跨crate",
    "共识",
    "分布式一致性",
    "故障注入",
    "健全性",
    "编译器核心",
    "编译器后端",
    "翻译器",
    "求解器",
    "形式化建模",
    "反饥饿",
    "原型验证",
];
const CONCURRENCY_STEMS: &[&str] = &["deadlock"];
const CONCURRENCY_PHRASES: &[&str] = &[
    "race condition",
    "data race",
    "advisory lock",
    "advisory-lock",
    "lock-free",
    "lock free",
    "weak memory",
    "memory ordering",
    "memory-ordering",
    "split-brain",
    "raft",
    "figure 8",
    "epoch-based",
    "epoch based",
    "tsan",
    "loom model",
    "死锁",
    "竞态",
    "数据竞争",
    "锁顺序",
    "无锁",
    "脑裂",
    "分区恢复",
    "旧任期",
    "并发抢占",
    "内存可见性",
    "aba",
];
const CROSS_CUTTING_STEMS: &[&str] = &["redesign"];
const CROSS_CUTTING_PHRASES: &[&str] = &["across crates", "跨模块", "全局改造"];
const MULTI_STEP_STEMS: &[&str] = &["multi-step", "end-to-end"];
const LOW_RISK_STEMS: &[&str] = &[
    "typo",
    "spelling",
    "formatting",
    "whitespace",
    "rustfmt",
    "mechanical",
    "repetitive",
    "unused",
    "rename",
    "boilerplate",
    "template",
    "copyright",
    "badge",
    "anchor",
    "grep",
];
const LOW_RISK_PHRASES: &[&str] = &[
    "cargo fmt",
    "registry entry",
    "dead code",
    "dead feature",
    "dead link",
    "broken link",
    "heading anchor",
    "trailing whitespace",
    "batch-rename",
    "default timeout",
    "feature flag",
    "aria-label",
    "viewbox",
    "--version",
    "拼写",
    "错别字",
    "格式化",
    "排版",
    "注释",
    "重命名",
    "机械",
    "照搬",
    "模板",
    "逐一",
    "批量",
    "白名单",
    "文案",
    "按钮",
    "版本号",
    "默认",
    "死链",
    "尾逗号",
    "查一下",
    "看下",
    "列给我看",
    "列出来",
    "巡检",
    "检查全仓",
    "清理",
    "替换成",
    "修正成",
    "改成",
    "补一个",
    "补全",
    "统一补上",
    "统一加上",
    "退出码常量",
];
const LOW_RISK_LEAD_WORDS: &[&str] =
    &["tag", "label", "list", "scan", "delete", "remove", "update"];
const LOW_RISK_LEAD_PREFIX: &str = "bulk-";
const REGENERATE_STEM: &str = "regenerat";
const GENERATED_ARTIFACT_STEMS: &[&str] =
    &["fixture", "snapshot", "lockfile", "golden", "generated"];
const DETERMINERS: &[&str] = &[
    "the", "a", "an", "all", "its", "their", "our", "this", "these",
];
const ENGINEERING_STEMS: &[&str] = &[
    "implement",
    "parser",
    "lexer",
    "codec",
    "algorithm",
    "benchmark",
    "playwright",
    "fuzz",
    "bugfix",
    "panic",
    "crash",
    "streaming",
    "pathfinder",
    "optimizer",
    "normalizer",
    "trimmer",
    "prometheus",
    "caching",
    "cache",
    "subcommand",
];
const ENGINEERING_PHRASES: &[&str] = &[
    "write a",
    "build a",
    "build an",
    "state machine",
    "property test",
    "regression test",
    "e2e",
    "contrast audit",
    "replay analysis",
    "bug",
    "won't compile",
    "build is red",
    "编译失败",
    "实现",
    "编写",
    "引擎",
    "解析器",
    "编解码",
    "算法",
    "压测",
    "基准",
    "回放评估",
    "统计工具",
    "端到端",
    "回归测试",
    "契约测试",
    "状态机",
    "定位",
    "排查",
    "修复",
    "修掉",
    "崩溃",
    "空指针",
    "折线图",
    "图表",
    "缓存",
    "翻译成",
    "迁移成",
    "对齐器",
    "无头试玩",
    "通关回放",
    "子命令",
    "列表接口",
    "聚合",
    "并发锁",
    "轮询",
    "cairn",
    ".ca",
];

fn matched(words: &[&str], text: &str, stems: &[&str], phrases: &[&str]) -> Vec<String> {
    stems
        .iter()
        .filter(|stem| words.iter().any(|word| word.starts_with(*stem)))
        .chain(phrases.iter().filter(|phrase| text.contains(*phrase)))
        .map(|keyword| (*keyword).to_string())
        .collect()
}

fn enumerated_steps(text: &str) -> usize {
    text.lines()
        .map(str::trim_start)
        .filter(|line| {
            line.starts_with("- ")
                || line.starts_with("* ")
                || line.split_once(['.', ')']).is_some_and(|(number, _)| {
                    !number.is_empty()
                        && number.len() <= 2
                        && number.bytes().all(|b| b.is_ascii_digit())
                })
        })
        .count()
}

fn named_crates(tokens: &[&str]) -> usize {
    let mut crates: Vec<&str> = tokens
        .iter()
        .filter_map(|token| {
            token
                .split('/')
                .collect::<Vec<_>>()
                .windows(2)
                .find(|pair| pair[0] == "crates")
                .map(|pair| pair[1])
                .or_else(|| {
                    token
                        .strip_prefix("spawn-")
                        .filter(|rest| !rest.is_empty() && !rest.contains(['/', '.']))
                        .map(|_| *token)
                })
        })
        .map(|name| name.strip_prefix("spawn-").unwrap_or(name))
        .filter(|name| !name.is_empty())
        .collect();
    crates.sort_unstable();
    crates.dedup();
    crates.len()
}

fn tokenize(text: &str) -> Vec<&str> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/')))
        .map(|token| token.trim_matches(|c: char| matches!(c, '.' | '-' | '/')))
        .filter(|token| !token.is_empty())
        .collect()
}

fn path_words<'a>(tokens: &[&'a str]) -> Vec<&'a str> {
    tokens
        .iter()
        .flat_map(|token| token.split('/'))
        .filter(|word| !word.is_empty())
        .collect()
}

fn low_risk_markers(words: &[&str], text: &str) -> Vec<String> {
    let mut markers = matched(words, text, LOW_RISK_STEMS, LOW_RISK_PHRASES);
    if let Some(lead) = words.first() {
        if LOW_RISK_LEAD_WORDS.contains(lead)
            && words.get(1).is_some_and(|next| DETERMINERS.contains(next))
        {
            markers.push((*lead).to_string());
        } else if lead.starts_with(LOW_RISK_LEAD_PREFIX) {
            markers.push("bulk".to_string());
        }
    }
    let regenerates_an_artifact = words.iter().enumerate().any(|(at, word)| {
        word.starts_with(REGENERATE_STEM)
            && words[at + 1..]
                .iter()
                .find(|next| !DETERMINERS.contains(next))
                .is_some_and(|object| {
                    GENERATED_ARTIFACT_STEMS
                        .iter()
                        .any(|stem| object.starts_with(stem))
                })
    });
    if regenerates_an_artifact {
        markers.push(REGENERATE_STEM.to_string());
    }
    markers
}

const MECHANICAL_OVERRIDE_PHRASES: &[&str] = &[
    "typo",
    "spelling",
    "broken link",
    "dead link",
    "trailing whitespace",
    "badge",
    "错别字",
    "拼写错误",
    "死链",
    "尾逗号",
    "徽章",
];
const ASYNC_TECH_IDIOMS: &[&str] = &[
    "interactive/async",
    "sync/async",
    "async runtime",
    "async/await",
    "async fn",
    "async io",
    "async i/o",
    "tokio async",
    "batch size",
    "batch norm",
];
const ASYNC_URGENCY_TOKENS: &str = "overnight|nightly|background|non-urgent|scheduled|batch|async|no rush|tonight|tomorrow|before end of day|by eod|this week|next cycle|to scratch|offline|periodic|idle compute|今晚|明早|明天|后台|不急|不着急|异步|定期|巡检|下班前|今天之内|今日内|本周|空闲|夜间|离线|不用盯着|不用实时|下个周期|批跑|批量|队列|scratch";
const INTERACTIVE_OVERRIDE: &str = "incident|production alert|sev0|sev1|sev-1|outage|service is down|is down|getting 500|500s|urgent now|immediately|right now|blocking deploys|blocking the release|blocking release|fix it now|fix this first|线上报警|正在报警|生产故障|故障|挂了|发版被卡|被卡住|优先处理|立刻|马上|立即|现在就要|现在处理|现在需要|等着测|要联调|照着配|今天测试要用";

/// Result of deterministic Layer-0 two-axis classification with confidence gating
/// for Layer-0 -> Layer-2 (`SemanticAxisClassifier` LLM) cascade escalation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FastPathAxis {
    /// Compiled deterministic difficulty prediction (`brief-v5`).
    pub difficulty: TaskDifficulty,
    /// Compiled deterministic urgency prediction.
    pub urgency: TaskUrgency,
    /// Whether the compiled prediction has high margin and can skip online LLM inference.
    pub high_confidence: bool,
    /// Machine-readable reason (`"clear_l1"`, `"clear_l2"`, `"clear_l3"`, or escalation reason).
    pub reason: &'static str,
}

fn classify_urgency_signals(brief: &str) -> (TaskUrgency, bool) {
    let mut text = brief.to_ascii_lowercase().replace("not urgent", "");
    for idiom in ASYNC_TECH_IDIOMS {
        text = text.replace(idiom, "");
    }
    let overridden = INTERACTIVE_OVERRIDE.split('|').any(|p| text.contains(p));
    let deferred = ASYNC_URGENCY_TOKENS.split('|').any(|p| text.contains(p));
    let urg = if deferred && !overridden {
        TaskUrgency::Async
    } else {
        TaskUrgency::Interactive
    };
    (urg, !(deferred && overridden))
}

/// Classify whether a task brief is foreground [`TaskUrgency::Interactive`] (default)
/// or deferred [`TaskUrgency::Async`].
pub fn classify_urgency(brief: &str) -> TaskUrgency {
    classify_urgency_signals(brief).0
}

/// The difficulty a task's brief (and objective, if the caller appends
pub fn classify_difficulty(brief: &str) -> DifficultyClassification {
    let text = brief.to_ascii_lowercase();
    let tokens = tokenize(&text);
    let words = path_words(&tokens);
    let mut signals = Vec::new();
    let mut add = |rule: &str, points: i32, evidence: Vec<String>| {
        if points != 0 && !evidence.is_empty() {
            signals.push(ClassificationSignal {
                rule: rule.to_string(),
                points,
                evidence,
            });
        }
    };
    let security = matched(&words, &text, SECURITY_STEMS, SECURITY_PHRASES);
    let migration = matched(&words, &text, MIGRATION_STEMS, MIGRATION_PHRASES);
    let mut architecture = matched(&words, &text, &[], ARCHITECTURE_PHRASES);
    // Standalone greenfield solver/compiler toys (e.g. "写一个 SAT 求解器") stay L2 unless
    // modifying a production compiler/verifier backend or proving formal soundness.
    if architecture == ["求解器"] && !text.contains("cairnc") && !text.contains("增量") {
        architecture.clear();
    }
    let concurrency = matched(&words, &text, CONCURRENCY_STEMS, CONCURRENCY_PHRASES);
    let risky = !(security.is_empty()
        && migration.is_empty()
        && architecture.is_empty()
        && concurrency.is_empty());
    add("security", 4, security);
    add("migration", 4, migration);
    add("architecture", 4, architecture);
    add("concurrency", 4, concurrency);
    add(
        "cross_cutting",
        2,
        matched(&words, &text, CROSS_CUTTING_STEMS, CROSS_CUTTING_PHRASES),
    );
    let steps = enumerated_steps(&text);
    let mut step_evidence = Vec::new();
    let mut step_points = 0;
    if steps >= 3 {
        step_points += if steps >= 6 { 2 } else { 1 };
        step_evidence.push(format!("{steps} steps"));
    }
    let markers = matched(&words, &text, MULTI_STEP_STEMS, &[]);
    if !markers.is_empty() {
        step_points += 1;
        step_evidence.extend(markers);
    }
    add("multi_step", step_points, step_evidence);
    let crate_count = named_crates(&tokens);
    add(
        "crate_scope",
        match crate_count {
            0 | 1 => 0,
            2 => 1,
            _ => 2,
        },
        vec![format!("{crate_count} crates")],
    );
    let chars = brief.chars().count();
    let mechanical_only = !risky && MECHANICAL_OVERRIDE_PHRASES.iter().any(|p| text.contains(p));
    let mut eng = matched(&words, &text, ENGINEERING_STEMS, ENGINEERING_PHRASES);
    if mechanical_only {
        eng.retain(|e| e != "修复" && e != "修掉");
    }
    if !eng.is_empty() {
        add("engineering", 1, eng.clone());
    }
    if !risky && eng.is_empty() {
        let low = low_risk_markers(&words, &text);
        if !low.is_empty() {
            add("low_risk", -2, low);
            // Pure mechanical tasks stay L1 even when repeated across files/crates.
            signals.retain(|s| s.rule != "cross_cutting");
        }
    }
    let score: i32 = signals.iter().map(|signal| signal.points).sum();
    let difficulty = if score >= CLASSIFY_L3_AT {
        TaskDifficulty::L3
    } else if score <= CLASSIFY_L1_AT && !risky && chars <= CLASSIFY_L1_MAX_CHARS {
        TaskDifficulty::L1
    } else {
        TaskDifficulty::L2
    };
    DifficultyClassification {
        difficulty,
        score,
        rules: CLASSIFIER_RULES.to_string(),
        signals,
    }
}

/// Evaluate compiled Layer-0 rules and decide whether margin is high enough to skip Layer-2 LLM.
#[must_use]
pub fn classify_axes_fast_path(brief: &str) -> FastPathAxis {
    let dc = classify_difficulty(brief);
    let (urgency, urg_clear) = classify_urgency_signals(brief);
    if !urg_clear {
        return FastPathAxis {
            difficulty: dc.difficulty,
            urgency,
            high_confidence: false,
            reason: "urgency_conflict",
        };
    }
    let has_rule = |r: &str| dc.signals.iter().any(|s| s.rule == r);
    let (high_confidence, reason) = match dc.difficulty {
        TaskDifficulty::L3 => {
            let text = brief.to_ascii_lowercase();
            let mech_cue = MECHANICAL_OVERRIDE_PHRASES.iter().any(|p| text.contains(p));
            if dc.score >= CLASSIFY_L3_AT && !mech_cue {
                (true, "clear_l3")
            } else {
                (false, "l3_with_mechanical_cue")
            }
        }
        TaskDifficulty::L1 => {
            if dc.score <= CLASSIFY_L1_AT && has_rule("low_risk") {
                (true, "clear_l1")
            } else {
                (false, "borderline_l1")
            }
        }
        TaskDifficulty::L2 => {
            if dc.signals.is_empty() {
                (false, "no_signal_default")
            } else if dc.score >= 2 {
                (false, "borderline_l2_l3")
            } else if has_rule("engineering") && dc.score == 1 {
                (true, "clear_l2")
            } else {
                (false, "mixed_signals")
            }
        }
    };
    FastPathAxis {
        difficulty: dc.difficulty,
        urgency,
        high_confidence,
        reason,
    }
}

/// How long a routable preset may go without a task first assigned to it
pub const REPROBE_INTERVAL_MS: i64 = 6 * 60 * 60 * 1000;

/// When a preset last had a task first assigned to it at one difficulty
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetActivity {
    /// Preset identifier.
    pub preset_id: String,
    /// Task difficulty bucket.
    pub difficulty: TaskDifficulty,
    /// Epoch milliseconds when a task was last first-assigned to `preset_id` at `difficulty`.
    pub last_assigned_ms: i64,
}

/// Whether `preset` is due a re-probe at `now_ms`: routable, its grade not
pub fn reprobe_due(
    preset: &GradedPreset,
    activity: &[PresetActivity],
    now_ms: i64,
    interval_ms: i64,
) -> bool {
    if preset.locked_grade.is_some() || !preset.state.is_routable() {
        return false;
    }
    let Some(grade) = preset.calibrated_grade else {
        return false;
    };
    let last = activity
        .iter()
        .filter(|seen| seen.preset_id == preset.preset_id && seen.difficulty == grade.difficulty())
        .map(|seen| seen.last_assigned_ms)
        .max()
        .unwrap_or(i64::MIN)
        .max(preset.window_start_ms);
    now_ms.saturating_sub(last) >= interval_ms.max(1)
}

/// Every preset of `catalog` due a re-probe ([`reprobe_due`]), by id.
pub fn reprobe_plan(
    catalog: &[GradedPreset],
    activity: &[PresetActivity],
    now_ms: i64,
    interval_ms: i64,
) -> Vec<String> {
    catalog
        .iter()
        .filter(|preset| reprobe_due(preset, activity, now_ms, interval_ms))
        .map(|preset| preset.preset_id.clone())
        .collect()
}

/// [`route_preset`] with in-flight preset load spreading and reprobe.
pub fn route_with_reprobe_balanced(
    difficulty: TaskDifficulty,
    catalog: &[GradedPreset],
    activity: &[PresetActivity],
    load: (&BTreeMap<String, usize>, usize),
    now_ms: i64,
    interval_ms: i64,
) -> Result<RoutingDecision, RoutingError> {
    let base = route_preset_balanced_at(difficulty, 0, None, catalog, load, now_ms)?;
    let required = difficulty.required_grade();
    let last = |preset: &GradedPreset| {
        activity
            .iter()
            .filter(|seen| seen.preset_id == preset.preset_id && seen.difficulty == difficulty)
            .map(|seen| seen.last_assigned_ms)
            .max()
            .unwrap_or(i64::MIN)
            .max(preset.window_start_ms)
    };
    let probe = catalog
        .iter()
        .filter(|preset| {
            preset.preset_id != base.preset_id
                && !preset.is_cooling_at(now_ms)
                && preset.calibrated_grade == Some(required)
                && reprobe_due(preset, activity, now_ms, interval_ms)
        })
        .min_by(|a, b| {
            last(a)
                .cmp(&last(b))
                .then(a.cost_rank.cmp(&b.cost_rank))
                .then_with(|| a.preset_id.cmp(&b.preset_id))
        });
    Ok(match probe {
        Some(preset) => RoutingDecision {
            preset_id: preset.preset_id.clone(),
            model_profile: preset.model_profile,
            engine_label: (!preset.engine_label.is_empty()).then(|| preset.engine_label.clone()),
            model_label: (!preset.model_label.is_empty()).then(|| preset.model_label.clone()),
            preset_grade: required,
            cost_rank: preset.cost_rank,
            execution_profile: preset.execution_profile.clone(),
            reprobe: true,
            ..base
        },
        None => base,
    })
}

/// Whether a gate's verdict sends a task back for its quality: `rejected`
pub fn is_quality_rejection(verdict: &str) -> bool {
    verdict == "rejected"
}

/// Minimum calibration window duration (in days) before PV5 durability signals
pub const PV5_MIN_WINDOW_DAYS: u64 = 28;

/// Minimum closed outcome samples required before calibration acts (aligned with
pub const PV5_MIN_SAMPLES: u64 = 5;

/// Number of milliseconds in one whole UTC day (`86_400_000`).
pub const PV5_DAY_MS: i64 = 86_400_000;

/// Per-tier count of closed calibration outcome samples collected inside active
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pv5TierSamples {
    /// Samples for `l1` (`mechanical-offload`) tasks.
    pub l1: u64,
    /// Samples for `l2` (`mainline`) tasks.
    pub l2: u64,
    /// Samples for `l3` (`top-decision`) tasks.
    pub l3: u64,
}

impl Pv5TierSamples {
    /// Accumulates `count` samples into the bucket matching `difficulty`.
    pub fn add(&mut self, difficulty: TaskDifficulty, count: u64) {
        match difficulty {
            TaskDifficulty::L1 => self.l1 = self.l1.saturating_add(count),
            TaskDifficulty::L2 => self.l2 = self.l2.saturating_add(count),
            TaskDifficulty::L3 => self.l3 = self.l3.saturating_add(count),
        }
    }

    /// Total samples across all tiers.
    pub fn total(&self) -> u64 {
        self.l1.saturating_add(self.l2).saturating_add(self.l3)
    }
}

/// Aggregated calibration window sample counts for a `(preset_id, difficulty)`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pv5SampleSummary {
    /// Preset identifier (`mission_tasks.first_preset_id`).
    pub preset_id: String,
    /// Task difficulty bucket.
    pub difficulty: TaskDifficulty,
    /// Total closed outcomes in the preset's calibration window.
    pub total: u64,
    /// First-pass closed outcomes (`state in ('landed', 'accepted')` and zero
    pub first_pass: u64,
    /// Earliest `created_at_ms` among matching sample rows.
    pub earliest_at_ms: Option<i64>,
    /// Latest `updated_at_ms` among matching sample rows.
    pub latest_at_ms: Option<i64>,
}

/// Per-preset sample breakdown exposed inside [`Pv5CalibrationWindow`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pv5PresetSample {
    /// Preset identifier.
    pub preset_id: String,
    /// Task difficulty bucket (`l1`, `l2`, `l3`).
    pub difficulty: TaskDifficulty,
    /// Top-down tier role (`mechanical-offload`, `mainline`, or `top-decision`).
    pub tier_role: String,
    /// Total closed outcomes in the preset's window.
    pub total: u64,
    /// First-pass outcomes in the preset's window.
    pub first_pass: u64,
}

/// Read-only PV5 28-day calibration window readiness snapshot exposed by
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pv5CalibrationWindow {
    /// Total closed calibration samples collected across all tiers.
    pub samples_collected: u64,
    /// Whole days elapsed since `window_start_ms` (`0` when empty or skewed).
    pub window_days_elapsed: u64,
    /// Minimum window duration in days required for PV5 (`28`).
    pub min_window_days: u64,
    /// Minimum closed sample count required before calibration demotes (`5`).
    pub min_samples: u64,
    /// True once both `window_days_elapsed >= min_window_days` and
    pub ready_to_calibrate: bool,
    /// Baseline window start timestamp in Unix epoch milliseconds, if any.
    pub window_start_ms: Option<i64>,
    /// Per-tier closed sample counts (`l1`, `l2`, `l3`).
    pub tier_samples: Pv5TierSamples,
    /// Per-preset breakdown sorted by `(preset_id, difficulty)`.
    pub per_preset: Vec<Pv5PresetSample>,
}

/// Evaluates pure PV5 28-day calibration window readiness from the current
pub fn evaluate_pv5_window(
    catalog: &[GradedPreset],
    samples: &[Pv5SampleSummary],
    now_ms: i64,
) -> Pv5CalibrationWindow {
    let mut tier_samples = Pv5TierSamples::default();
    let mut per_preset: Vec<Pv5PresetSample> = samples
        .iter()
        .map(|sample| {
            tier_samples.add(sample.difficulty, sample.total);
            Pv5PresetSample {
                preset_id: sample.preset_id.clone(),
                difficulty: sample.difficulty,
                tier_role: TopDownTier::from_grade(sample.difficulty.required_grade())
                    .as_str()
                    .to_string(),
                total: sample.total,
                first_pass: sample.first_pass,
            }
        })
        .collect();
    per_preset.sort_by(|a, b| {
        a.preset_id
            .cmp(&b.preset_id)
            .then(a.difficulty.cmp(&b.difficulty))
    });

    let samples_collected = tier_samples.total();
    let window_start_ms = catalog
        .iter()
        .filter(|preset| preset.is_routable())
        .map(|preset| preset.window_start_ms)
        .min()
        .or_else(|| catalog.iter().map(|preset| preset.window_start_ms).min())
        .or_else(|| {
            samples
                .iter()
                .filter_map(|sample| sample.earliest_at_ms)
                .min()
        });
    let window_days_elapsed = window_start_ms.map_or(0, |start| {
        let elapsed_ms = now_ms.saturating_sub(start).max(0);
        u64::try_from(elapsed_ms / PV5_DAY_MS).unwrap_or(0)
    });
    let ready_to_calibrate =
        window_days_elapsed >= PV5_MIN_WINDOW_DAYS && samples_collected >= PV5_MIN_SAMPLES;

    Pv5CalibrationWindow {
        samples_collected,
        window_days_elapsed,
        min_window_days: PV5_MIN_WINDOW_DAYS,
        min_samples: PV5_MIN_SAMPLES,
        ready_to_calibrate,
        window_start_ms,
        tier_samples,
        per_preset,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topdown_default_stack_uses_live_defaults() {
        let stack = topdown_default_stack(true, None);
        let summary: Vec<_> = stack
            .iter()
            .map(|s| {
                (
                    s.preset_id,
                    s.engine_label,
                    s.model_label.as_str(),
                    s.execution_profile,
                    s.tier,
                    s.initial_grade,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                (
                    "topdown-l3-neon",
                    "agy",
                    "gemini-pro-orchestrator-neon",
                    "neon-top",
                    TopDownTier::TopDecision,
                    SkillGrade::L3,
                ),
                (
                    "topdown-l2-neon",
                    "agy",
                    "gemini-pro-orchestrator-neon",
                    "neon-mainline",
                    TopDownTier::Mainline,
                    SkillGrade::L2,
                ),
                (
                    "topdown-l1-mechanical",
                    "claude",
                    "passthrough/deepseek-v4-1-flash-261214",
                    "mechanical-l1",
                    TopDownTier::MechanicalOffload,
                    SkillGrade::L1,
                ),
            ]
        );
    }

    fn sample_l2(id: &str, rank: u32) -> GradedPreset {
        GradedPreset {
            preset_id: id.into(),
            engine_label: "claude".into(),
            model_label: format!("model/{id}"),
            model_profile: ModelProfile::Default,
            cost_rank: rank,
            execution_profile: None,
            state: PresetState::Active,
            onboarded_grade: Some(SkillGrade::L3),
            calibrated_grade: Some(SkillGrade::L3),
            locked_grade: Some(SkillGrade::L2),
            window_start_ms: 1_000,
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
            last_event: 1,
            cooling_until_ms: None,
            async_only: false,
        }
    }

    #[test]
    fn balanced_routing_spills_past_soft_cap_in_cost_order() {
        let catalog = vec![
            sample_l2("seed", 1),
            sample_l2("volc", 2),
            sample_l2("fw", 7),
        ];
        let mut inflight = BTreeMap::new();
        let mut picked = Vec::new();
        for _ in 0..7 {
            let d = route_preset_balanced_at(
                TaskDifficulty::L2,
                0,
                None,
                &catalog,
                (&inflight, 3),
                5_000,
            )
            .expect("route");
            *inflight.entry(d.preset_id.clone()).or_insert(0) += 1;
            picked.push(d.preset_id);
        }
        assert_eq!(
            picked,
            ["seed", "seed", "seed", "volc", "volc", "volc", "fw"]
        );
        // Explicit preset lock still honors the named preset past soft cap.
        let locked = route_preset_balanced_at(
            TaskDifficulty::L2,
            0,
            Some("seed"),
            &catalog,
            (&inflight, 3),
            5_000,
        )
        .expect("explicit");
        assert_eq!(locked.preset_id, "seed");
    }

    #[test]
    fn route_with_reprobe_balanced_spills_locked_presets_by_in_flight() {
        let catalog = vec![sample_l2("seed", 1), sample_l2("volc", 2)];
        let inflight = BTreeMap::from([("seed".to_string(), 3)]);
        let d = route_with_reprobe_balanced(
            TaskDifficulty::L2,
            &catalog,
            &[],
            (&inflight, 3),
            10_000,
            3_000,
        )
        .expect("balanced route");
        assert_eq!(d.preset_id, "volc");
        assert!(!d.reprobe);
    }

    #[test]
    fn reprobe_due_skips_locked_and_unroutable_presets() {
        let interval = 3_600_000;
        let now = 10_000_000;
        let locked = sample_l2("locked", 1);
        assert!(!reprobe_due(&locked, &[], now, interval));

        let mut unlocked = sample_l2("unlocked", 2);
        unlocked.locked_grade = None;
        assert!(reprobe_due(&unlocked, &[], now, interval));
        let recent = [PresetActivity {
            preset_id: "unlocked".into(),
            difficulty: TaskDifficulty::L3,
            last_assigned_ms: now - interval + 1,
        }];
        assert!(!reprobe_due(&unlocked, &recent, now, interval));
        let due = [PresetActivity {
            preset_id: "unlocked".into(),
            difficulty: TaskDifficulty::L3,
            last_assigned_ms: now - interval,
        }];
        assert!(reprobe_due(&unlocked, &due, now, interval));

        let mut demoted = unlocked.clone();
        demoted.state = PresetState::Demoted;
        assert!(reprobe_due(&demoted, &[], now, interval));

        for state in [PresetState::Disabled, PresetState::Unexamined] {
            let mut inactive = unlocked.clone();
            inactive.state = state;
            assert!(!reprobe_due(&inactive, &[], now, interval));
        }

        let mut ungraded = unlocked;
        ungraded.calibrated_grade = None;
        assert!(!reprobe_due(&ungraded, &[], now, interval));
    }

    #[test]
    fn verified_calibration_sla_p80_and_guards() {
        use calibration_verified::{
            SpawnGradingCalibrationCalibrationAction as Action,
            SpawnGradingCalibrationOnboardedGrade as OGrade,
            SpawnGradingCalibrationPresetEligibility as Eligibility,
            SpawnGradingCalibrationSkillGrade as VGrade,
            spawn_grading_calibration_classify_eligibility,
            spawn_grading_calibration_decide_calibration, spawn_grading_calibration_is_tail_breach,
            spawn_grading_calibration_p80_rank_index, spawn_grading_calibration_tier_sla_secs,
        };

        assert_eq!(spawn_grading_calibration_tier_sla_secs(VGrade::L1), 360);
        assert_eq!(spawn_grading_calibration_tier_sla_secs(VGrade::L2), 540);
        assert_eq!(spawn_grading_calibration_tier_sla_secs(VGrade::L3), 780);
        assert_eq!(spawn_grading_calibration_p80_rank_index(0), 0);
        assert_eq!(spawn_grading_calibration_p80_rank_index(1), 0);
        assert_eq!(spawn_grading_calibration_p80_rank_index(5), 3);
        assert_eq!(spawn_grading_calibration_p80_rank_index(10), 7);
        assert!(!spawn_grading_calibration_is_tail_breach(
            VGrade::L1,
            4,
            999
        ));
        assert!(!spawn_grading_calibration_is_tail_breach(
            VGrade::L1,
            5,
            360
        ));
        assert!(spawn_grading_calibration_is_tail_breach(VGrade::L1, 5, 361));
        assert!(spawn_grading_calibration_is_tail_breach(VGrade::L2, 5, 541));
        assert!(spawn_grading_calibration_is_tail_breach(VGrade::L3, 5, 781));

        // Guard precedence: locked > not routable > ungraded.
        assert_eq!(
            spawn_grading_calibration_classify_eligibility(true, false, false),
            Eligibility::Locked
        );
        assert_eq!(
            spawn_grading_calibration_classify_eligibility(false, false, false),
            Eligibility::NotRoutable
        );
        assert_eq!(
            spawn_grading_calibration_classify_eligibility(false, true, false),
            Eligibility::Ungraded
        );
        assert_eq!(
            spawn_grading_calibration_classify_eligibility(false, true, true),
            Eligibility::Eligible
        );
        for (elig, want) in [
            (Eligibility::Locked, Action::HoldLocked),
            (Eligibility::NotRoutable, Action::HoldNotRoutable),
            (Eligibility::Ungraded, Action::HoldUngraded),
        ] {
            assert_eq!(
                spawn_grading_calibration_decide_calibration(
                    elig,
                    VGrade::L1,
                    OGrade::OnboardedL3,
                    10,
                    0,
                    10,
                    true,
                ),
                want
            );
        }
    }

    #[test]
    fn verified_calibration_exhaustive_deadband_and_saturation() {
        use calibration_verified::{
            SpawnGradingCalibrationCalibrationAction as Action,
            SpawnGradingCalibrationOnboardedGrade as OGrade,
            SpawnGradingCalibrationPresetEligibility as Eligibility,
            SpawnGradingCalibrationSkillGrade as VGrade,
            spawn_grading_calibration_at_restore_percent,
            spawn_grading_calibration_below_demote_percent,
            spawn_grading_calibration_decide_calibration,
        };

        let grades = [VGrade::L1, VGrade::L2, VGrade::L3];
        let onboarded_cases = [
            (OGrade::None, None),
            (OGrade::OnboardedL1, Some(0)),
            (OGrade::OnboardedL2, Some(1)),
            (OGrade::OnboardedL3, Some(2)),
        ];
        for calibrated in grades {
            for (onboarded, onboarded_rank) in onboarded_cases {
                for total in 0_i64..=10 {
                    for clean_pass in 0_i64..=total {
                        let below = clean_pass * 100 < total * i64::from(DEMOTE_BELOW_PERCENT);
                        let restore_pct = clean_pass * 100 >= total * i64::from(RESTORE_AT_PERCENT);
                        assert_eq!(
                            spawn_grading_calibration_below_demote_percent(clean_pass, total),
                            total > 0 && below
                        );
                        assert_eq!(
                            spawn_grading_calibration_at_restore_percent(clean_pass, total),
                            total > 0 && restore_pct
                        );
                        for timeout_count in [0_i64, 1] {
                            for tail_breach in [false, true] {
                                let got = spawn_grading_calibration_decide_calibration(
                                    Eligibility::Eligible,
                                    calibrated,
                                    onboarded,
                                    total,
                                    clean_pass,
                                    timeout_count,
                                    tail_breach,
                                );
                                if total < i64::from(DEMOTE_MIN_TOTAL) {
                                    assert_eq!(got, Action::HoldTooFew);
                                } else if below || tail_breach {
                                    let want = if calibrated == VGrade::L1 {
                                        Action::Disable
                                    } else {
                                        Action::Demote
                                    };
                                    assert_eq!(got, want);
                                } else if !restore_pct {
                                    // Deadband [60%, 90%) never demotes, disables, or restores.
                                    assert_eq!(got, Action::HoldWithinBand);
                                } else if total < i64::from(RESTORE_MIN_TOTAL)
                                    || onboarded_rank.is_none_or(|rank| calibrated.as_i32() >= rank)
                                    || timeout_count != 0
                                {
                                    assert_eq!(got, Action::HoldWithinBand);
                                } else {
                                    assert_eq!(got, Action::Restore);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn calibrate_preset_enforces_deadband_guards_and_restore_rules() {
        let samples = |total: usize, clean: usize, timed_out: usize, secs: u64| {
            (0..total)
                .map(|i| TaskOutcomeSample {
                    task_id: i64::try_from(i).expect("idx"),
                    verdict: if i < clean + timed_out {
                        AgentTaskVerdict::FirstPass {}
                    } else {
                        AgentTaskVerdict::Reworked {
                            quality_rejections: 1,
                        }
                    },
                    timed_out: i < timed_out,
                    exec_secs: Some(secs),
                })
                .collect::<Vec<_>>()
        };
        let mut p = sample_l2("cal", 1);
        p.locked_grade = None;
        p.calibrated_grade = Some(SkillGrade::L2);
        p.onboarded_grade = Some(SkillGrade::L3);

        // Deadband at 60% and 80% holds within band.
        assert_eq!(
            calibrate_preset(&p, &samples(10, 6, 0, 100)),
            CalibrationDecision::Hold {
                reason: "within band".into()
            }
        );
        assert_eq!(
            calibrate_preset(&p, &samples(10, 8, 0, 100)),
            CalibrationDecision::Hold {
                reason: "within band".into()
            }
        );
        // 7/7 (100%) still holds because RESTORE_MIN_TOTAL = 8.
        assert_eq!(
            calibrate_preset(&p, &samples(7, 7, 0, 100)),
            CalibrationDecision::Hold {
                reason: "within band".into()
            }
        );
        // 9/10 with 1 timeout blocks restore.
        assert_eq!(
            calibrate_preset(&p, &samples(10, 9, 1, 100)),
            CalibrationDecision::Hold {
                reason: "within band".into()
            }
        );
        // 9/10 with 0 timeouts restores L2 -> L3.
        assert_eq!(
            calibrate_preset(&p, &samples(10, 9, 0, 100)),
            CalibrationDecision::Restore {
                from_grade: SkillGrade::L2,
                to_grade: SkillGrade::L3,
                first_pass: 9,
                total: 10,
            }
        );
        // Failing at L1 disables instead of demoting.
        p.calibrated_grade = Some(SkillGrade::L1);
        assert_eq!(
            calibrate_preset(&p, &samples(5, 2, 0, 100)),
            CalibrationDecision::Disable {
                from_grade: SkillGrade::L1,
                first_pass: 2,
                total: 5,
            }
        );
        // Guard checks return exact legacy reason strings.
        p.state = PresetState::Disabled;
        assert_eq!(
            calibrate_preset(&p, &samples(5, 0, 0, 100)),
            CalibrationDecision::Hold {
                reason: "disabled".into()
            }
        );
    }

    #[test]
    fn async_only_defaults_false_and_urgency_changed_record_roundtrips() {
        let mut legacy_json = serde_json::to_value(sample_l2("legacy", 1)).unwrap();
        legacy_json.as_object_mut().unwrap().remove("async_only");
        let parsed: GradedPreset = serde_json::from_value(legacy_json).unwrap();
        assert!(!parsed.async_only);
        assert!(parsed.allows_urgency(TaskUrgency::Interactive));
        assert!(parsed.allows_urgency(TaskUrgency::Async));

        let mut restricted = parsed;
        restricted.async_only = true;
        let wire = serde_json::to_value(&restricted).unwrap();
        assert_eq!(wire["async_only"], serde_json::json!(true));
        assert!(!restricted.allows_urgency(TaskUrgency::Interactive));
        assert!(restricted.allows_urgency(TaskUrgency::Async));

        let ev = serde_json::json!({
            "type": "preset.urgency_changed",
            "preset_id": "legacy",
            "from_async_only": false,
            "to_async_only": true,
        });
        let rec = crate::control::GradingRecord::from_value_strict(&ev).unwrap();
        assert_eq!(
            rec.kind(),
            crate::control::GradingRecordKind::PresetUrgencyChanged
        );
        assert_eq!(serde_json::to_value(&rec).unwrap(), ev);

        let extra = serde_json::json!({
            "type": "preset.urgency_changed",
            "preset_id": "legacy",
            "from_async_only": false,
            "to_async_only": true,
            "unexpected": 1,
        });
        assert!(crate::control::GradingRecord::from_value_strict(&extra).is_err());
    }

    #[test]
    fn fast_path_gates_clear_briefs_and_escalates_ambiguous_or_conflicting_signals() {
        let l1 = classify_axes_fast_path("Fix typo in README copyright badge");
        assert_eq!(l1.difficulty, TaskDifficulty::L1);
        assert_eq!(l1.urgency, TaskUrgency::Interactive);
        assert!(l1.high_confidence);
        assert_eq!(l1.reason, "clear_l1");

        let l2 = classify_axes_fast_path("Write a streaming CSV parser with property tests");
        assert_eq!(l2.difficulty, TaskDifficulty::L2);
        assert!(l2.high_confidence);
        assert_eq!(l2.reason, "clear_l2");

        let l3 = classify_axes_fast_path("Audit sandbox escape and auth bypass overnight");
        assert_eq!(l3.difficulty, TaskDifficulty::L3);
        assert_eq!(l3.urgency, TaskUrgency::Async);
        assert!(l3.high_confidence);
        assert_eq!(l3.reason, "clear_l3");

        let zero = classify_axes_fast_path("Adjust quarterly billing reconciliation behavior");
        assert!(!zero.high_confidence);
        assert_eq!(zero.reason, "no_signal_default");

        let l3_mech = classify_axes_fast_path("Fix typo in sandbox auth bypass docs");
        assert!(!l3_mech.high_confidence);
        assert_eq!(l3_mech.reason, "l3_with_mechanical_cue");

        let urg_conflict =
            classify_axes_fast_path("Production outage 500s right now, run batch check overnight");
        assert!(!urg_conflict.high_confidence);
        assert_eq!(urg_conflict.reason, "urgency_conflict");
    }
}
