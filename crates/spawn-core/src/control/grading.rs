//! The sibling [`GradingRecord`] ADT (`grading.recorded` `preset.*` stream,
//! 6 variants).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::error::ControlRecordError;
use super::validate::{extract_record_type, reject_extra};
use super::wire::{GradeWire, deserialize_opt_grade_wire};

/// Payload for `preset.registered`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PresetRegisteredRecord {
    /// Registered preset identifier.
    pub preset_id: String,
    /// Runtime engine label (e.g. `claude`, `agy`).
    pub engine_label: String,
    /// Model identifier passed to the engine.
    pub model_label: String,
    /// Default model cost/capability profile name.
    pub model_profile: String,
    /// Relative routing cost tiebreaker.
    pub cost_rank: i32,
    /// Optional named execution profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_profile: Option<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `preset.onboarded`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PresetOnboardedRecord {
    /// Onboarded preset identifier.
    pub preset_id: String,
    /// Preset lifecycle state prior to onboarding.
    pub from_state: String,
    /// Resulting preset lifecycle state (`active` or `disabled`).
    pub to_state: String,
    /// Proved grade rank (`None` when onboarding failed `l1`).
    #[serde(default, deserialize_with = "deserialize_opt_grade_wire")]
    pub to_grade: Option<GradeWire>,
    /// Number of onboarding exam cases passed.
    pub passed: u32,
    /// Total number of onboarding exam cases executed.
    pub total: u32,
    /// Failed exam case IDs or descriptors.
    #[serde(default)]
    pub failed_cases: Vec<Value>,
    /// Structured onboarding exam suite summary JSON.
    pub suite: Value,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `preset.regraded`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PresetRegradedRecord {
    /// Regraded preset identifier.
    pub preset_id: String,
    /// Calibration decision (`demote`, `restore`, etc.).
    pub decision: String,
    /// Grade rank before regrading.
    #[serde(default, deserialize_with = "deserialize_opt_grade_wire")]
    pub from_grade: Option<GradeWire>,
    /// Grade rank after regrading.
    #[serde(default, deserialize_with = "deserialize_opt_grade_wire")]
    pub to_grade: Option<GradeWire>,
    /// Lifecycle state before regrading.
    pub from_state: String,
    /// Lifecycle state after regrading.
    pub to_state: String,
    /// First-pass task successes observed in the calibration window.
    pub first_pass: u32,
    /// Total tasks evaluated in the calibration window.
    pub total: u32,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `preset.grade_locked`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PresetGradeLockedRecord {
    /// Locked/unlocked preset identifier.
    pub preset_id: String,
    /// Previous grade rank before lock change.
    #[serde(default, deserialize_with = "deserialize_opt_grade_wire")]
    pub from_grade: Option<GradeWire>,
    /// Target locked grade rank (`None` when unlocking).
    #[serde(default, deserialize_with = "deserialize_opt_grade_wire")]
    pub to_grade: Option<GradeWire>,
    /// Previous preset lifecycle state.
    pub from_state: String,
    /// New preset lifecycle state.
    pub to_state: String,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `preset.state_changed`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PresetStateChangedRecord {
    /// Preset identifier whose state changed.
    pub preset_id: String,
    /// Previous lifecycle state.
    pub from_state: String,
    /// New lifecycle state.
    pub to_state: String,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `preset.cooling`: a runtime cooldown (the integrator's quota
/// fallback, or a person's hold) ending at `cooling_until_ms`; null ends it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PresetCoolingRecord {
    /// Preset identifier whose cooldown this is.
    pub preset_id: String,
    /// When the cooldown ends, Unix epoch milliseconds; `None` ends it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooling_until_ms: Option<i64>,
    /// Why it was cooled (`quota_exhausted`, ...), when said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Discriminant for every `grading.recorded` variant in `spawn_grading_apply`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum GradingRecordKind {
    /// `preset.registered` record.
    PresetRegistered,
    /// `preset.onboarded` record.
    PresetOnboarded,
    /// `preset.regraded` record.
    PresetRegraded,
    /// `preset.grade_locked` record.
    PresetGradeLocked,
    /// `preset.state_changed` record.
    PresetStateChanged,
    /// `preset.cooling` record.
    PresetCooling,
}

impl GradingRecordKind {
    /// Every `GradingRecordKind` (6 variants).
    pub const ALL: [Self; 6] = [
        Self::PresetRegistered,
        Self::PresetOnboarded,
        Self::PresetRegraded,
        Self::PresetGradeLocked,
        Self::PresetStateChanged,
        Self::PresetCooling,
    ];

    /// Exact SQL `'type'` wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PresetRegistered => "preset.registered",
            Self::PresetOnboarded => "preset.onboarded",
            Self::PresetRegraded => "preset.regraded",
            Self::PresetGradeLocked => "preset.grade_locked",
            Self::PresetStateChanged => "preset.state_changed",
            Self::PresetCooling => "preset.cooling",
        }
    }

    /// Parse a SQL `'type'` wire name.
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == raw)
    }
}

/// Strongly-typed ADT covering every `grading.recorded` (`preset.*`) record
/// folded by `spawn_grading_apply` in `schema.sql`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum GradingRecord {
    /// `preset.registered` grading record.
    #[serde(rename = "preset.registered")]
    PresetRegistered(PresetRegisteredRecord),
    /// `preset.onboarded` grading record.
    #[serde(rename = "preset.onboarded")]
    PresetOnboarded(Box<PresetOnboardedRecord>),
    /// `preset.regraded` grading record.
    #[serde(rename = "preset.regraded")]
    PresetRegraded(Box<PresetRegradedRecord>),
    /// `preset.grade_locked` grading record.
    #[serde(rename = "preset.grade_locked")]
    PresetGradeLocked(PresetGradeLockedRecord),
    /// `preset.state_changed` grading record.
    #[serde(rename = "preset.state_changed")]
    PresetStateChanged(PresetStateChangedRecord),
    /// `preset.cooling` grading record.
    #[serde(rename = "preset.cooling")]
    PresetCooling(PresetCoolingRecord),
}

impl GradingRecord {
    /// Every `'type'` wire name in `GradingRecord`, pinned against `schema.sql`.
    pub const ALL_KINDS: &'static [&'static str] = &[
        "preset.registered",
        "preset.onboarded",
        "preset.regraded",
        "preset.grade_locked",
        "preset.state_changed",
        "preset.cooling",
    ];

    /// Strong kind enum for this record.
    pub const fn kind(&self) -> GradingRecordKind {
        match self {
            Self::PresetRegistered(_) => GradingRecordKind::PresetRegistered,
            Self::PresetOnboarded(_) => GradingRecordKind::PresetOnboarded,
            Self::PresetRegraded(_) => GradingRecordKind::PresetRegraded,
            Self::PresetGradeLocked(_) => GradingRecordKind::PresetGradeLocked,
            Self::PresetStateChanged(_) => GradingRecordKind::PresetStateChanged,
            Self::PresetCooling(_) => GradingRecordKind::PresetCooling,
        }
    }

    /// SQL `'type'` string for this record.
    pub(super) const fn kind_str(&self) -> &'static str {
        self.kind().as_str()
    }

    /// Deserialize a `Value` into a strongly-typed [`GradingRecord`].
    pub fn from_value(value: &Value) -> Result<Self, ControlRecordError> {
        let kind = extract_record_type(value)?;
        if GradingRecordKind::parse(kind).is_none() {
            return Err(ControlRecordError::UnknownKind(kind.to_string()));
        }
        serde_json::from_value(value.clone()).map_err(|err| ControlRecordError::Deserialize {
            kind: kind.to_string(),
            message: err.to_string(),
        })
    }

    /// Deserialize and verify closed-schema (`extra.is_empty()`) invariants.
    pub fn from_value_strict(value: &Value) -> Result<Self, ControlRecordError> {
        let record = Self::from_value(value)?;
        let extra = match &record {
            Self::PresetRegistered(r) => &r.extra,
            Self::PresetOnboarded(r) => &r.extra,
            Self::PresetRegraded(r) => &r.extra,
            Self::PresetGradeLocked(r) => &r.extra,
            Self::PresetStateChanged(r) => &r.extra,
            Self::PresetCooling(r) => &r.extra,
        };
        reject_extra(record.kind_str(), extra)?;
        Ok(record)
    }

    /// Serialize to `serde_json::Value`.
    pub fn to_value(&self) -> Result<Value, ControlRecordError> {
        serde_json::to_value(self).map_err(|err| ControlRecordError::Serialize(err.to_string()))
    }
}
