//! Agent grading (docs/agent-grading.md): which graded preset a task runs
//! on, chosen by how hard the task is and how well each preset has proven
//! itself, and how that proof moves.
//!
//! The words are chosen so none of them already means something else in
//! Spawn (docs/agent-grading.md, "Naming"):
//!
//! - a [`GradedPreset`] is one entry of the grading catalog
//!   (`grading_presets`), named by its `preset_id`. It is not a
//!   [`ModelProfile`]: it *maps to* one (`model_profile`), the switch the
//!   dispatcher already knows (`default` or `cheap`). Its `engine_label`
//!   picks the worker's engine when it names a registered driver
//!   ([`GradedPreset::driver_id`]), and its `model_label` then reaches that
//!   engine as its model (`model_label` on the start command, agy's
//!   `--model`); a label that names no driver stays a label for people,
//!   and the worker runs on Claude Code (`label_only`).
//! - a [`SkillGrade`] is what a preset has proven it can do (`l1` to `l3`);
//!   a [`TaskDifficulty`] is what a task needs (`l1` to `l3`). Both travel
//!   as `l1`..`l3` on every record and every JSON answer, and are stored as
//!   their rank, 1 to 3.
//!
//! Every rule here is pure and integer-only: the store reads the facts
//! (the catalog, a task's quality rejections, a preset's recent outcomes
//! from `mission_tasks`) and records what these functions decide.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::control::GateVerdict;
use crate::event::ModelProfile;

pub mod friction_analyst;
pub mod resource_replay;
pub mod resource_router;

/// The rolling window of a preset's outcomes calibration reads: its
/// latest closed tasks at one difficulty, newest first.
pub const CALIBRATION_WINDOW: usize = 10;

/// Calibration demotes only once the window holds this many outcomes.
pub const DEMOTE_MIN_TOTAL: u32 = 5;

/// ...and when fewer than this percent of them passed first time.
pub const DEMOTE_BELOW_PERCENT: u32 = 60;

/// Calibration restores only once the window holds this many outcomes.
pub const RESTORE_MIN_TOTAL: u32 = 8;

/// ...and when at least this percent of them passed first time. Between
/// the two bounds ([60 %, 90 %)) a preset holds its grade: the band keeps
/// a grade from flapping on one outcome.
pub const RESTORE_AT_PERCENT: u32 = 90;

/// The longest `preset_id`.
const PRESET_ID_MAX: usize = 64;

/// What a preset has proven it can do: `l1` (simple, well-specified
/// work) to `l3` (the hardest). Ordered: `L1 < L2 < L3`.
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

    /// Wire name: `l1`, `l2` or `l3`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::L1 => "l1",
            Self::L2 => "l2",
            Self::L3 => "l3",
        }
    }

    /// Parse a wire name.
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|grade| grade.as_str() == text)
    }

    /// The stored rank, 1 to 3.
    pub fn rank(self) -> i16 {
        self as i16
    }

    /// The grade of a stored rank.
    pub fn from_rank(rank: i64) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|grade| i64::from(grade.rank()) == rank)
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

    /// The difficulty of the same rank: the tasks calibration reads for a
    /// preset at this grade.
    pub fn difficulty(self) -> TaskDifficulty {
        match self {
            Self::L1 => TaskDifficulty::L1,
            Self::L2 => TaskDifficulty::L2,
            Self::L3 => TaskDifficulty::L3,
        }
    }
}

impl fmt::Display for SkillGrade {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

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

    /// Wire name: `l1`, `l2` or `l3`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::L1 => "l1",
            Self::L2 => "l2",
            Self::L3 => "l3",
        }
    }

    /// Parse a wire name.
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|difficulty| difficulty.as_str() == text)
    }

    /// The stored rank (`mission_tasks.difficulty`), 1 to 3.
    pub fn rank(self) -> i16 {
        self as i16
    }

    /// The difficulty of a stored rank.
    pub fn from_rank(rank: i64) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|difficulty| i64::from(difficulty.rank()) == rank)
    }

    /// The least grade a preset needs to be given the task.
    pub fn required_grade(self) -> SkillGrade {
        match self {
            Self::L1 => SkillGrade::L1,
            Self::L2 => SkillGrade::L2,
            Self::L3 => SkillGrade::L3,
        }
    }

    /// The difficulty a task's rework is routed at once it has been sent
    /// back for its quality `quality_rejections` times (a review's
    /// `revise`, a gate's `rejected`; never a merge conflict or an
    /// incompatible head): rework that keeps failing on quality goes to a
    /// stronger grade. `l1` steps up to `l2` at the first and to `l3` at
    /// the third; `l2` to `l3` at the second; `l3` stays.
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

impl fmt::Display for TaskDifficulty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Where a graded preset stands (`grading_presets.state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PresetState {
    /// Registered and not graded yet (or its only grade, a locked one,
    /// was unlocked): never routed.
    Unexamined,
    /// Onboarded and at its onboarded grade (or enabled on a locked one).
    Active,
    /// Routed, at a grade below its onboarded one (calibration demoted it).
    Demoted,
    /// Never routed: failed onboarding's `l1`, calibration's `l1`, or a
    /// person disabled it.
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

    /// Wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unexamined => "unexamined",
            Self::Active => "active",
            Self::Demoted => "demoted",
            Self::Disabled => "disabled",
        }
    }

    /// Parse a wire name.
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|state| state.as_str() == text)
    }

    /// Whether a task may be routed to a preset in this state.
    pub fn is_routable(self) -> bool {
        matches!(self, Self::Active | Self::Demoted)
    }
}

impl fmt::Display for PresetState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Whether `text` is a `preset_id`: `[a-z0-9][a-z0-9_-]{0,63}`.
pub fn is_preset_id(text: &str) -> bool {
    let bytes = text.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= PRESET_ID_MAX
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

/// One entry of the grading catalog: a `grading_presets` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GradedPreset {
    /// Its name, [`is_preset_id`].
    pub preset_id: String,
    /// The engine it stands for (`claude`, `agy`, ...): the worker's
    /// engine when it names a registered driver, else a label for people
    /// ([`GradedPreset::driver_id`]).
    pub engine_label: String,
    /// The model it stands for, as the engine names it: what an engine
    /// told its model at launch runs (agy's `--model`); a label for people
    /// otherwise.
    pub model_label: String,
    /// The [`ModelProfile`] the dispatcher starts its worker on: in phase 1
    /// the only part of a preset that reaches a worker.
    pub model_profile: ModelProfile,
    /// The named execution profile it stands for (phase 2, any
    /// [`ExecutionProfile`] name: `opus-max`, `local-qwen`, ...), run on
    /// `model_profile`. None (left out of every record and answer): the
    /// preset's profile is its `model_profile`'s name, as in phase 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_profile: Option<ExecutionProfile>,
    /// Lower is cheaper; ties broken by `preset_id`.
    pub cost_rank: u32,
    /// Current lifecycle state of the preset (`probation`, `active`, `demoted`, `disabled`).
    pub state: PresetState,
    /// The grade its onboarding exams proved; none before onboarding, or
    /// when it failed `l1`.
    pub onboarded_grade: Option<SkillGrade>,
    /// The grade calibration keeps it at: its onboarded grade, or lower.
    pub calibrated_grade: Option<SkillGrade>,
    /// A person's grade for it: routing reads it before the calibrated
    /// one, and calibration leaves the preset alone while it is set.
    pub locked_grade: Option<SkillGrade>,
    /// When its calibration window starts: the last change of its
    /// calibrated or locked grade, or of its state to a routed one.
    /// Calibration reads only the tasks assigned since.
    pub window_start_ms: i64,
    /// Creation timestamp in Unix epoch milliseconds.
    pub created_at_ms: i64,
    /// Last modification timestamp in Unix epoch milliseconds.
    pub updated_at_ms: i64,
    /// The `grading.recorded` event that last changed it.
    pub last_event: i64,
    /// Until when routing skips it (a `preset.cooling` record: a
    /// quota-exhausted engine's account): None means never cooled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooling_until_ms: Option<i64>,
}

/// The engine a preset's worker runs ([`GradedPreset::driver_id`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct PresetDriver {
    /// A registered driver's id (`claude`, `agy`): the start command's
    /// `engine`.
    pub driver: &'static str,
    /// The preset's `engine_label` names no registered driver: the worker
    /// runs on Claude Code ([`crate::driver::DEFAULT`]), and the labels are
    /// for people only.
    pub label_only: bool,
}

/// The engine a preset whose `engine_label` is `engine_label` runs
/// ([`GradedPreset::driver_id`]): delivery reads it from a task row, which
/// carries the label, not the whole preset.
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
    /// `engine_label` when that names a registered driver, else Claude Code
    /// with `label_only`. Driver ids equal Herdr's agent kinds. Pure: it
    /// never reads whether the host can run the engine (delivery does, and
    /// makes no start for an engine the host cannot run).
    pub fn driver_id(&self) -> PresetDriver {
        preset_driver(&self.engine_label)
    }

    /// The grade routing reads: none unless the state is routed, else the
    /// locked grade if set, else the calibrated one.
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
    /// passed).
    pub fn is_cooling_at(&self, now_ms: i64) -> bool {
        self.cooling_until_ms.is_some_and(|until| until > now_ms)
    }

    /// The name of the profile it runs as: its [`ExecutionProfile`], else
    /// its `model_profile`'s wire name (`default` or `cheap`).
    pub fn profile_name(&self) -> &str {
        self.execution_profile
            .as_ref()
            .map_or_else(|| self.model_profile.as_str(), ExecutionProfile::as_str)
    }
}

/// Whether some routable preset of `catalog` is graded for `difficulty`:
/// what an unflagged `spawn task assign` needs before it routes through
/// the catalog at the default `l2` (docs/agent-grading.md, "Assigning").
pub fn catalog_covers(catalog: &[GradedPreset], difficulty: TaskDifficulty) -> bool {
    let required = difficulty.required_grade();
    catalog
        .iter()
        .filter_map(GradedPreset::routing_grade)
        .any(|grade| grade >= required)
}

/// Role of a tier in the top-down 3-tier grading stack:
/// `T3` (`top-decision`, strategic & L2 escalation fallback),
/// `T2` (`mainline`, default strong supervisor/execution mainline),
/// `T1` (`mechanical-offload`, strictly deterministic cheap offload).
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

    /// Wire name: `top-decision`, `mainline`, or `mechanical-offload`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TopDecision => "top-decision",
            Self::Mainline => "mainline",
            Self::MechanicalOffload => "mechanical-offload",
        }
    }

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

impl fmt::Display for TopDownTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Wire tier-role name for a routing grade (`top-decision`, `mainline`, or
/// `mechanical-offload`), when graded.
pub fn tier_role(grade: Option<SkillGrade>) -> Option<&'static str> {
    grade.map(|g| TopDownTier::from_grade(g).as_str())
}

/// Default T3 (`l3`) strategic decision & L2 escalation preset id.
pub const TOPDOWN_L3_PRESET_ID: &str = "topdown-l3-fable";
const TOPDOWN_L3_ENGINE_LABEL: &str = "claude";
const TOPDOWN_L3_MODEL_LABEL: &str = "claude-fable-5-2";
const TOPDOWN_L3_EXECUTION_PROFILE: &str = "fable-5-2";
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
const TOPDOWN_L1_MODEL_LABEL: &str = "deepseek-v4";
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

/// The default top-down stack: `T3` (`claude-fable-5-2`) and `T2`
/// (`gemini-pro-orchestrator-neon`), plus `T1` (`deepseek-v4` or
/// `l1_model_label`, e.g. `deepseek-v4.1-flash` / `kimi`) when
/// `include_l1` is true.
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

/// Top-down difficulty resolution for an unflagged assignment:
/// - route at `classified` when the catalog covers it;
/// - when `classified` is `l1` and no `l1` preset is routable, fall back
///   upward to `l2` when covered;
/// - **never** silently downgrade `l3` to `l2` when `l3` is uncovered (`None`).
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

/// Whether `classified` may be offloaded to an active `l1` preset: strictly
/// deterministic `l1` with no positive risk/scope signals and an [`PresetState::Active`]
/// preset graded `l1`.
pub fn can_offload_to_l1(classified: &DifficultyClassification, catalog: &[GradedPreset]) -> bool {
    classified.difficulty == TaskDifficulty::L1
        && classified.score <= 0
        && !classified.signals.iter().any(|signal| signal.points > 0)
        && catalog.iter().any(|preset| {
            preset.state == PresetState::Active && preset.routing_grade() == Some(SkillGrade::L1)
        })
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
    /// ([`route_with_reprobe`]) over the minimum-sufficient one.
    #[serde(default, skip_serializing_if = "is_false")]
    pub reprobe: bool,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde's skip_serializing_if passes a reference
fn is_false(value: &bool) -> bool {
    !*value
}

impl RoutingDecision {
    /// Whether quality rejections stepped the task up to a harder
    /// difficulty.
    pub fn stepped_up(&self) -> bool {
        self.routed_difficulty != self.difficulty
    }
}

/// Why no preset was chosen. A named preset that cannot take the task is
/// an error, and so is a catalog with nothing strong enough; only an
/// unflagged `spawn task assign` falls back, and says so.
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
    /// person's hold) and routing does not give it a task before it ends.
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
/// `quality_rejections` times, runs on. Named (`explicit_preset`): that
/// preset, if it is in the catalog, routable and graded at least what the
/// routed difficulty requires, else an error. Otherwise the
/// minimum-sufficient preset: of the routable presets graded at least
/// that, the least by (grade, cost rank, preset id).
pub fn route_preset(
    difficulty: TaskDifficulty,
    quality_rejections: u32,
    explicit_preset: Option<&str>,
    catalog: &[GradedPreset],
) -> Result<RoutingDecision, RoutingError> {
    route_preset_at(difficulty, quality_rejections, explicit_preset, catalog, 0)
}

/// [`route_preset`] at `now_ms`: a preset cooling then
/// ([`GradedPreset::is_cooling_at`]) is never routed, named or not, so a
/// quota-exhausted preset's tasks fall through to the next sufficient one
/// and recover once its cooldown ends.
pub fn route_preset_at(
    difficulty: TaskDifficulty,
    quality_rejections: u32,
    explicit_preset: Option<&str>,
    catalog: &[GradedPreset],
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
    catalog
        .iter()
        .filter(|preset| !preset.is_cooling_at(now_ms))
        .filter_map(|preset| Some((preset, preset.routing_grade()?)))
        .filter(|(_, grade)| *grade >= required)
        .min_by(|(a, a_grade), (b, b_grade)| {
            a_grade
                .cmp(b_grade)
                .then((a.state != PresetState::Active).cmp(&(b.state != PresetState::Active)))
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
    /// `l1` did not.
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
/// every grade up to G has at least one case and every case at or below G
/// passed. A grade with no case, or with one failure, stops the climb
/// there. Without `l1`, the preset is disabled.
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
/// when the work was not at fault. Every bucket names one recorded
/// condition; none is a guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "bucket", rename_all = "snake_case")]
pub enum FrictionBucket {
    /// A remote handoff refused for its draft alone (a `task.reviewed`
    /// send-back with `quality: false` and no `refusal_kind: "classifier_trip"`),
    /// or one whose `refusal_kind` the record does not name.
    HandoffSchemaReject {},
    /// A queued remote job no node could admit for the data it names (a
    /// `missing_label` blocker). Issue #678 closed the miss; the bucket
    /// stays for the record it was measured over.
    DataAffinityMiss {},
    /// The landing lease or the patch cap, not the work: a gate's
    /// `conflict` or `incompatible` against a base another patch holds.
    LeaseOrPatchCap {},
    /// A prompt a safety classifier stopped before it reached the agent (a
    /// `task.reviewed` send-back with `quality: false` and
    /// `refusal_kind: "classifier_trip"`).
    PromptSafetyTrip {},
    /// The controller's own host: a gate's `host_fault`, `no_room` or
    /// `aborted`, which never judged the work.
    ControllerHostFault {},
    /// An infrastructure retry or jitter: a delivery, resume or retry spent
    /// on the system's own timing, not on a judgment of the work.
    InfraRetryJitter {},
}

impl FrictionBucket {
    /// Every bucket, in the order the reports list them: the tie-break of
    /// a Top-N list whose counts are equal.
    pub const ALL: [Self; 6] = [
        Self::HandoffSchemaReject {},
        Self::DataAffinityMiss {},
        Self::LeaseOrPatchCap {},
        Self::PromptSafetyTrip {},
        Self::ControllerHostFault {},
        Self::InfraRetryJitter {},
    ];

    /// The bucket's wire name (`handoff_schema_reject`, ...): the string
    /// its serde tag carries.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HandoffSchemaReject {} => "handoff_schema_reject",
            Self::DataAffinityMiss {} => "data_affinity_miss",
            Self::LeaseOrPatchCap {} => "lease_or_patch_cap",
            Self::PromptSafetyTrip {} => "prompt_safety_trip",
            Self::ControllerHostFault {} => "controller_host_fault",
            Self::InfraRetryJitter {} => "infra_retry_jitter",
        }
    }
}

/// Why one attempt failed, by responsibility: the agent's work, or the
/// system around it. Exactly one of the two, never both.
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
    /// attributes nothing: `accepted` judged nothing, and `stale` is main
    /// moving under the run, which is neither the work's nor the system's.
    pub fn of_gate_verdict(verdict: GateVerdict) -> Option<Self> {
        let friction = |bucket| Some(Self::SystemFriction { bucket });
        match verdict {
            GateVerdict::Accepted | GateVerdict::Stale => None,
            GateVerdict::Rejected => Some(Self::AgentQuality {}),
            GateVerdict::Conflict | GateVerdict::Incompatible => {
                friction(FrictionBucket::LeaseOrPatchCap {})
            }
            GateVerdict::Aborted | GateVerdict::NoRoom | GateVerdict::HostFault => {
                friction(FrictionBucket::ControllerHostFault {})
            }
        }
    }

    /// [`Self::of_gate_verdict`] for a verdict's wire name; `None` for a
    /// name the vocabulary does not hold, so an unreadable record
    /// attributes nothing rather than guessing.
    pub fn of_gate_verdict_name(name: &str) -> Option<Self> {
        GateVerdict::parse(name).and_then(Self::of_gate_verdict)
    }

    /// What a `task.reviewed` send-back attributes. `quality: false` says
    /// the record itself refused the work before judging it, so the
    /// system's book takes it: `refusal_kind: "classifier_trip"` names a
    /// safety classifier's trip ([`FrictionBucket::PromptSafetyTrip`]), and
    /// `"draft_only"` or an absent kind names the handoff draft alone
    /// ([`FrictionBucket::HandoffSchemaReject`]). A judged send-back
    /// (absent, which every other record is, or `true`) is the work's. An
    /// acceptance attributes nothing.
    pub fn of_review(
        accepted: bool,
        quality: Option<bool>,
        refusal_kind: Option<&str>,
    ) -> Option<Self> {
        match (accepted, quality) {
            (true, _) => None,
            (false, Some(false)) => Some(Self::SystemFriction {
                bucket: if refusal_kind == Some("classifier_trip") {
                    FrictionBucket::PromptSafetyTrip {}
                } else {
                    FrictionBucket::HandoffSchemaReject {}
                },
            }),
            (false, _) => Some(Self::AgentQuality {}),
        }
    }
}

/// What a task proved on its work alone: the agent's book, immune to every
/// system friction the task met along the way.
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
    /// sample for calibration.
    Unjudged {},
}

impl AgentTaskVerdict {
    /// Whether the record judged the work at all. Only these are samples
    /// ([`calibrate_preset`]); an [`Self::Unjudged`] task never enters its
    /// denominator.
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
/// system friction it met. Neither ever stands in for the other, so a task
/// that hit the system and then passed still counts as a first pass.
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
    /// is the agent's, a system friction is kept beside it, and a task the
    /// record never judged (`reached_judgment` false, no quality rejection)
    /// is [`AgentTaskVerdict::Unjudged`].
    ///
    /// A task judged on its work and charged a friction is
    /// [`AgentTaskVerdict::FirstPass`] *and* carries its incidents: the
    /// orthogonality this type exists for.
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
/// where it came from. It never mixes in what the agents' book says.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrictionSummary {
    /// Every friction incident counted.
    pub incidents: u64,
    /// Tasks that met at least one incident.
    pub affected_tasks: u64,
    /// Of those, the tasks the record judged: the tax's numerator, so a
    /// task nobody judged neither dilutes the tax nor inflates it.
    pub judged_affected_tasks: u64,
    /// The incidents' wasted time, summed.
    pub wasted_secs: u64,
    /// Tasks the record judged ([`AgentTaskVerdict::is_judged`]): the tax's
    /// denominator.
    pub judged_tasks: u64,
    /// The buckets, most incidents first, at most [`FRICTION_TOP_N`] of
    /// them (fewer when fewer met any friction).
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
    /// that task was judged, with `judged_tasks` given separately: a reader
    /// that counts a whole record's judged tasks itself (some met no
    /// friction, so they name no incident) passes its own total here.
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
    /// thousandths, rounded half away from zero; `None` with no judged
    /// task. Integer only, like every rule here.
    pub fn tax_milli(&self) -> Option<i64> {
        let judged = i64::try_from(self.judged_tasks).ok()?;
        if judged == 0 {
            return None;
        }
        let affected = i64::try_from(self.judged_affected_tasks).ok()?;
        Some((affected * 2000 + judged) / (2 * judged))
    }
}

/// One closed task of a preset, as calibration reads it: what its work
/// proved, on the agent's book alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskOutcomeSample {
    /// Task identifier included in the calibration window.
    pub task_id: i64,
    /// The task's verdict on its work: a system friction it met on the way
    /// leaves this [`AgentTaskVerdict::FirstPass`].
    pub verdict: AgentTaskVerdict,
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
    /// for a hold.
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

/// Move a preset's calibrated grade on its recent outcomes (newest first;
/// only the first [`CALIBRATION_WINDOW`] judged ones): integer arithmetic
/// only.
///
/// An [`AgentTaskVerdict::Unjudged`] outcome is no sample at all: a task
/// the record cancelled for the system's or a person's reasons never judged
/// the preset's work, so it enters neither the count nor the denominator,
/// and a preset whose window is all frictions holds.
///
/// - a preset with a locked grade, an unrouted one, or one with no
///   calibrated grade holds;
/// - with at least [`DEMOTE_MIN_TOTAL`] outcomes of which fewer than
///   [`DEMOTE_BELOW_PERCENT`] % passed first time, it is demoted one grade
///   (disabled at `l1`);
/// - below its onboarded grade, with at least [`RESTORE_MIN_TOTAL`]
///   outcomes of which at least [`RESTORE_AT_PERCENT`] % passed first time,
///   it is restored one grade;
/// - otherwise it holds.
pub fn calibrate_preset(
    preset: &GradedPreset,
    recent_outcomes: &[TaskOutcomeSample],
) -> CalibrationDecision {
    let hold = |reason: &str| CalibrationDecision::Hold {
        reason: reason.to_string(),
    };
    if preset.locked_grade.is_some() {
        return hold("grade locked");
    }
    if !preset.state.is_routable() {
        return hold(preset.state.as_str());
    }
    let Some(calibrated) = preset.calibrated_grade else {
        return hold("ungraded");
    };
    let window: Vec<&TaskOutcomeSample> = recent_outcomes
        .iter()
        .filter(|sample| sample.verdict.is_judged())
        .take(CALIBRATION_WINDOW)
        .collect();
    // The window is at most CALIBRATION_WINDOW long: both counts fit.
    let total = u32::try_from(window.len()).unwrap_or(u32::MAX);
    let first_pass = u32::try_from(
        window
            .iter()
            .filter(|sample| sample.verdict.first_pass())
            .count(),
    )
    .unwrap_or(u32::MAX);
    if total >= DEMOTE_MIN_TOTAL && first_pass * 100 < total * DEMOTE_BELOW_PERCENT {
        return match calibrated.demote() {
            Some(to_grade) => CalibrationDecision::Demote {
                from_grade: calibrated,
                to_grade,
                first_pass,
                total,
            },
            None => CalibrationDecision::Disable {
                from_grade: calibrated,
                first_pass,
                total,
            },
        };
    }
    if let Some(onboarded) = preset.onboarded_grade
        && calibrated < onboarded
        && total >= RESTORE_MIN_TOTAL
        && first_pass * 100 >= total * RESTORE_AT_PERCENT
        && let Some(to_grade) = calibrated.promote()
    {
        return CalibrationDecision::Restore {
            from_grade: calibrated,
            to_grade,
            first_pass,
            total,
        };
    }
    if total < DEMOTE_MIN_TOTAL {
        return hold("too few outcomes");
    }
    hold("within band")
}

/// The longest [`ExecutionProfile`] name.
pub const EXECUTION_PROFILE_MAX: usize = 64;

/// A named execution profile a graded preset stands for (phase 2): any
/// name of [`is_preset_id`]'s shape, so a catalog tells apart as many
/// runtimes as it names, not two. It travels as its bare name, like a
/// [`ModelProfile`]; the two phase-1 names (`default`, `cheap`) are the
/// [`ModelProfile`]s themselves and are never stored as one (a preset
/// named on them keeps `execution_profile` null, exactly as in phase 1).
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

impl fmt::Display for ExecutionProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The profile a preset registers as, from `spawn grade register`'s
/// `--model-profile` (the runtime switch, `default` or `cheap`) and
/// `--execution-profile` (any name): `(model_profile, execution_profile)`.
/// A builtin name given as the execution profile is that model profile
/// (and must agree with `--model-profile` when both are given); any other
/// name runs on `--model-profile`, `default` unless given.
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
/// classification so a recorded one says which rules decided it.
pub const CLASSIFIER_RULES: &str = "brief-v3";

/// A classification's score at or above which a task is `l3`.
pub const CLASSIFY_L3_AT: i32 = 4;

/// A classification's score at or below which a task is `l1` (only when
/// no risk marker matched, see [`classify_difficulty`]).
pub const CLASSIFY_L1_AT: i32 = -2;

/// The longest brief [`classify_difficulty`] may call `l1`.
pub const CLASSIFY_L1_MAX_CHARS: usize = 400;

/// One rule of [`classify_difficulty`] that matched: its name, the points
/// it gave and what it matched. The evidence is the rule's own vocabulary
/// (a keyword of its list, a count): never free text of the brief, so a
/// recorded classification carries nothing the brief's masking would hide.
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
    /// default `l2`, exactly as an unflagged phase-1 assignment.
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

/// Security markers: a token starting with one of these.
const SECURITY_STEMS: &[&str] = &[
    "security",
    "vulnerab",
    "exploit",
    "cve-",
    "authenticat",
    "authoriz",
    "credential",
    "password",
    "privilege",
    "injection",
    "csrf",
    "xss",
    "sandbox",
    "secret",
];

const SECURITY_PHRASES: &[&str] = &[
    "安全", "凭据", "密钥", "权限", "沙箱", "鉴权", "认证", "提权", "漏洞", "注入",
];

/// Migration markers: a token starting with one of these, or a phrase.
const MIGRATION_STEMS: &[&str] = &["migrat", "schema", "backfill", "refold"];
const MIGRATION_PHRASES: &[&str] = &[
    "alter table",
    "data loss",
    "breaking change",
    "迁移",
    "数据库表",
    "不可逆",
    "破坏性变更",
];

/// Strategic / architectural markers (`+3`, cancelling low-risk).
const ARCHITECTURE_PHRASES: &[&str] = &[
    "architecture",
    "architectural",
    "rfc",
    "adr",
    "protocol",
    "consensus",
    "threat model",
    "key rotation",
    "重大决策",
    "架构设计",
    "架构重构",
    "核心架构",
    "协议设计",
    "分级重构",
    "全局重构",
    "顶层设计",
    "共识",
];

/// Concurrency markers.
const CONCURRENCY_STEMS: &[&str] = &["deadlock", "concurren", "transaction", "atomic"];
const CONCURRENCY_PHRASES: &[&str] = &[
    "race condition",
    "advisory lock",
    "并发",
    "死锁",
    "竞态",
    "锁顺序",
    "原子性",
];

/// Cross-cutting markers.
const CROSS_CUTTING_STEMS: &[&str] = &["refactor", "redesign", "architect", "rewrite"];
const CROSS_CUTTING_PHRASES: &[&str] = &[
    "across crates",
    "every crate",
    "backwards compat",
    "架构重构",
    "全局重构",
    "分级重构",
    "跨模块",
    "跨crate",
    "全局改造",
];

/// Multi-step markers.
const MULTI_STEP_STEMS: &[&str] = &["multi-step", "end-to-end", "phase", "pipeline"];

/// Low-risk markers (`brief-v3`): mechanical, repetitive or tagging work
/// only, where the result is decided by the request and not by judgement.
/// Semantic writing (`wording`, `readme`, `docstring`, "docs only") is not
/// one, and neither is `one-line`, which says nothing about determinism.
/// A generic verb or noun (`comment`, `rename`, `bump`) also names real
/// engineering work ("add comment support", "rename it and update every
/// caller", "bump tokio and fix whatever breaks"), so none of those is one.
/// These count wherever they stand.
const LOW_RISK_STEMS: &[&str] = &[
    "typo",
    "spelling",
    "formatting",
    "whitespace",
    "rustfmt",
    "mechanical",
    "repetitive",
];
const LOW_RISK_PHRASES: &[&str] = &[
    "cargo fmt",
    "registry entry",
    "拼写",
    "错别字",
    "格式化",
    "排版",
    "注释",
    "重命名",
];

/// Tagging markers that count only as the brief's first word, in the
/// imperative form that names the work: exactly `tag` or `label` ("Tag the
/// open tasks", "Label the stale issues", the next word one of
/// [`DETERMINERS`], so "Tag matching is case-sensitive" is a report and
/// "Tag release v1.2" is not counted), or a word starting `bulk-`
/// ("Bulk-label ..."). A plural or a noun phrase there is the subject of a
/// report ("Labels vanish after a restart", "Bulk import fails"), and
/// anywhere else they name a thing the work is about ("fix the crash in
/// tag matching"). Only the first line is read: a later line's "Tag the
/// release" is one step of larger work.
const LOW_RISK_LEAD_WORDS: &[&str] = &["tag", "label"];
const LOW_RISK_LEAD_PREFIX: &str = "bulk-";

/// `regenerat*` is a marker only when its object is a generated artifact
/// ("regenerate the fixtures", "regenerate the golden snapshots"): the
/// next word, past a determiner, starts with one of these. Never for a
/// value the code makes ("regenerate the session token and update the
/// snapshot test").
const REGENERATE_STEM: &str = "regenerat";
const GENERATED_ARTIFACT_STEMS: &[&str] =
    &["fixture", "snapshot", "lockfile", "golden", "generated"];
const DETERMINERS: &[&str] = &[
    "the", "a", "an", "all", "its", "their", "our", "this", "these",
];

/// Words that cancel the low-risk rule: words that widen a change past a
/// small one, authoring words (writing that needs judgement), words naming
/// code to build, and words naming a defect, performance or behaviour.
const BROADENING_STEMS: &[&str] = &[
    // Widening.
    "every",
    "whatever",
    "caller",
    "implement",
    "support",
    "feature",
    // Authoring.
    "writ",
    "rewrit",
    "draft",
    "document",
    "explain",
    "explan",
    "describ",
    "summar",
    "clarif",
    "reword",
    "rephras",
    "comment",
    // Code to build.
    "filter",
    "render",
    "pars",
    "endpoint",
    "api",
    "display",
    // Defect, performance, behaviour.
    "bug",
    "crash",
    "debug",
    "hang",
    "cause",
    "speed",
    "optimi",
    "perf",
    "slow",
    "retry",
    "validat",
    "dedup",
    "automat",
    "handl",
    // A defect reported subject-first ("Tags are lost on reload").
    "fail",
    "lost",
    "lose",
    "wrong",
    "missing",
    "vanish",
    "broke",
    "corrupt",
    // Destructive or mutating verbs cancelling low-risk mechanical offload.
    "delete",
    "remove",
    "drop",
    "replace",
    "change",
    "redesign",
];
const BROADENING_PHRASES: &[&str] = &[
    "删除", "移除", "修复", "实现", "设计", "重构", "优化", "修改", "新增", "逻辑", "架构",
];

/// File extensions a path token ends with.
const PATH_EXTENSIONS: &[&str] = &[
    ".rs", ".sql", ".ts", ".tsx", ".md", ".sh", ".toml", ".json", ".py", ".yml", ".yaml",
];

/// The keywords of `stems` (prefixes of a word) and `phrases` (anywhere
/// in the text) that `words` / `text` hold, each once, in list order.
fn matched(words: &[&str], text: &str, stems: &[&str], phrases: &[&str]) -> Vec<String> {
    stems
        .iter()
        .filter(|stem| words.iter().any(|word| word.starts_with(*stem)))
        .chain(phrases.iter().filter(|phrase| text.contains(*phrase)))
        .map(|keyword| (*keyword).to_string())
        .collect()
}

/// How many lines of `text` are enumerated steps: starting `- `, `* `, or
/// a number of at most two digits and `.` or `)`.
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

/// How many distinct file paths `tokens` name: a token with a known
/// extension, or with a `/` and a letter.
fn named_paths(tokens: &[&str]) -> usize {
    let mut paths: Vec<&str> = tokens
        .iter()
        .copied()
        .filter(|token| {
            PATH_EXTENSIONS.iter().any(|ext| token.ends_with(ext))
                || (token.contains('/') && token.bytes().any(|b| b.is_ascii_alphabetic()))
        })
        .collect();
    paths.sort_unstable();
    paths.dedup();
    paths.len()
}

/// How many distinct crates `tokens` name: the segment after `crates/`
/// in a path, or a `spawn-<name>` token, `spawn-` dropped either way.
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

/// The tokens of a lowercased `text`: runs of letters, digits, `_`, `-`,
/// `.` and `/`, trimmed of `.`, `-` and `/` at either end.
fn tokenize(text: &str) -> Vec<&str> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/')))
        .map(|token| token.trim_matches(|c: char| matches!(c, '.' | '-' | '/')))
        .filter(|token| !token.is_empty())
        .collect()
}

/// `tokens` split at `/`, so a keyword is read in every path segment.
fn path_words<'a>(tokens: &[&'a str]) -> Vec<&'a str> {
    tokens
        .iter()
        .flat_map(|token| token.split('/'))
        .filter(|word| !word.is_empty())
        .collect()
}

/// The `low_risk` evidence: [`LOW_RISK_STEMS`] and [`LOW_RISK_PHRASES`]
/// anywhere, a [`LOW_RISK_LEAD_WORDS`] or [`LOW_RISK_LEAD_PREFIX`] word as
/// the brief's first word, and `regenerat*` whose object is a
/// [`GENERATED_ARTIFACT_STEMS`] word.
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

/// The difficulty a task's brief (and objective, if the caller appends
/// it) reads as: a deterministic, integer-only rule-set over its structure
/// and wording, every matched rule kept as evidence ([`CLASSIFIER_RULES`]).
///
/// Points, summed:
/// - `security` +4: a security marker (auth, credential, injection, ...);
/// - `migration` +4: a schema or data migration (migrat*, schema, alter
///   table, backfill, data loss, ...);
/// - `architecture` +3: strategic/architectural decisions (architecture,
///   rfc, adr, protocol, consensus, threat model, key rotation, 重大决策, ...);
/// - `concurrency` +2: a race, deadlock, transaction, ...;
/// - `cross_cutting` +2: a refactor, redesign, rewrite, ...;
/// - `multi_step` +1 for three or more enumerated steps (lines starting
///   `1.`, `2)`, `-` or `*`), +1 more from six, +1 for a multi-step marker;
/// - `file_scope` +1 from three distinct file paths named, +2 from six;
/// - `crate_scope` +1 from two distinct crates named (`crates/<name>` or a
///   `spawn-<name>` token), +2 from three;
/// - `long_brief` +1 above 2000 characters;
/// - `low_risk` -2: a mechanical marker (typo*, spelling*, formatting*,
///   whitespace*, rustfmt*, mechanical*, repetitive*, "cargo fmt",
///   "registry entry", Chinese mechanical markers anywhere; `tag` or
///   `label` only as the brief's first word followed by a determiner,
///   `bulk-*` only as its first word; regenerat* only when its object is
///   a generated artifact: fixture*, snapshot*, lockfile*, golden*,
///   generated*), only when no `security`, `migration`, `architecture` or
///   `concurrency` rule matched and no broadening word is there.
///
/// `l3` from [`CLASSIFY_L3_AT`]; `l1` at or below [`CLASSIFY_L1_AT`] when
/// no risk rule matched, at most one file is named and the brief is at
/// most [`CLASSIFY_L1_MAX_CHARS`] characters; `l2` otherwise, and for a
/// brief no rule matched.
pub fn classify_difficulty(brief: &str) -> DifficultyClassification {
    let text = brief.to_ascii_lowercase();
    let tokens = tokenize(&text);
    // Keywords are read in every path segment too: `sql/schema.sql` names
    // the schema.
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
    let architecture = matched(&words, &text, &[], ARCHITECTURE_PHRASES);
    let concurrency = matched(&words, &text, CONCURRENCY_STEMS, CONCURRENCY_PHRASES);
    let risky = !(security.is_empty()
        && migration.is_empty()
        && architecture.is_empty()
        && concurrency.is_empty());
    add("security", 4, security);
    add("migration", 4, migration);
    add("architecture", 3, architecture);
    add("concurrency", 2, concurrency);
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
    let files = named_paths(&tokens);
    add(
        "file_scope",
        match files {
            0..=2 => 0,
            3..=5 => 1,
            _ => 2,
        },
        vec![format!("{files} paths")],
    );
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
    add(
        "long_brief",
        i32::from(chars > 2000),
        vec![format!("{chars} chars")],
    );
    if !risky && matched(&words, &text, BROADENING_STEMS, BROADENING_PHRASES).is_empty() {
        add("low_risk", -2, low_risk_markers(&words, &text));
    }
    let score: i32 = signals.iter().map(|signal| signal.points).sum();
    let difficulty = if score >= CLASSIFY_L3_AT {
        TaskDifficulty::L3
    } else if score <= CLASSIFY_L1_AT && !risky && files <= 1 && chars <= CLASSIFY_L1_MAX_CHARS {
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

/// How long a routable preset may go without a task first assigned to it
/// at its calibrated grade before the anti-starvation re-probe gives it
/// one, by default: 6 hours.
pub const REPROBE_INTERVAL_MS: i64 = 6 * 60 * 60 * 1000;

/// When a preset last had a task first assigned to it at one difficulty
/// (`mission_tasks.first_preset_id`, `difficulty`, `created_at_ms`).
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
/// locked (calibration leaves a locked preset alone, so probing it proves
/// nothing), and no task first assigned to it at its calibrated grade's
/// difficulty for `interval_ms`, counted from the later of that last
/// assignment and its window's start (a preset just onboarded, enabled or
/// regraded is never due at once). A demoted preset losing every task at
/// its new grade to a cheaper one, or one graded above every task it is
/// given, is what this finds.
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

/// [`route_preset`] for an unflagged assignment (never a named preset,
/// never a rework), with the anti-starvation re-probe: when some preset
/// graded exactly for `difficulty` (so the task lands in its calibration
/// window) is due a re-probe ([`reprobe_due`]), the task goes to it
/// instead of the minimum-sufficient one: the longest-starved first, then
/// by cost rank and id. Bounded: once given the task, a preset is not due
/// again for `interval_ms`, so each starved preset takes at most one task
/// per interval, and every other task routes as [`route_preset`] says.
pub fn route_with_reprobe(
    difficulty: TaskDifficulty,
    catalog: &[GradedPreset],
    activity: &[PresetActivity],
    now_ms: i64,
    interval_ms: i64,
) -> Result<RoutingDecision, RoutingError> {
    let base = route_preset_at(difficulty, 0, None, catalog, now_ms)?;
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
/// alone. A merge `conflict` or an `incompatible` head (fleet concurrency),
/// a `host_fault`, `no_room` or `aborted` (the host could not judge it,
/// or a timeout), `stale` (nothing was judged) and `accepted` never count,
/// and never step a task's rework up.
pub fn is_quality_rejection(verdict: &str) -> bool {
    verdict == "rejected"
}

/// Minimum calibration window duration (in days) before PV5 durability signals
/// switch from shadow observation into calibration decisions.
pub const PV5_MIN_WINDOW_DAYS: u64 = 28;

/// Minimum closed outcome samples required before calibration acts (aligned with
/// [`DEMOTE_MIN_TOTAL`]).
pub const PV5_MIN_SAMPLES: u64 = 5;

/// Number of milliseconds in one whole UTC day (`86_400_000`).
pub const PV5_DAY_MS: i64 = 86_400_000;

/// Per-tier count of closed calibration outcome samples collected inside active
/// preset windows (`l1`, `l2`, `l3`).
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
/// pair read from `mission_tasks` for PV5 readiness reporting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pv5SampleSummary {
    /// Preset identifier (`mission_tasks.first_preset_id`).
    pub preset_id: String,
    /// Task difficulty bucket.
    pub difficulty: TaskDifficulty,
    /// Total closed outcomes in the preset's calibration window.
    pub total: u64,
    /// First-pass closed outcomes (`state in ('landed', 'accepted')` and zero
    /// quality rejections).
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
/// `spawn grade status --json` and `GET /api/grading`.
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
    /// `samples_collected >= min_samples`.
    pub ready_to_calibrate: bool,
    /// Baseline window start timestamp in Unix epoch milliseconds, if any.
    pub window_start_ms: Option<i64>,
    /// Per-tier closed sample counts (`l1`, `l2`, `l3`).
    pub tier_samples: Pv5TierSamples,
    /// Per-preset breakdown sorted by `(preset_id, difficulty)`.
    pub per_preset: Vec<Pv5PresetSample>,
}

/// Evaluates pure PV5 28-day calibration window readiness from the current
/// catalog, aggregated window samples, and wall clock `now_ms`.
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
