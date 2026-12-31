//! The sibling [`GradingRecord`] ADT (`grading.recorded` `preset.*` stream).

use serde_json::Value;

use super::error::ControlRecordError;
use super::validate::{extract_record_type, reject_extra};

record_struct! {
    /// Payload for `preset.registered`.
    pub struct PresetRegisteredRecord {
        preset_id: String,
        engine_label: String,
        model_label: String,
        model_profile: String,
        cost_rank: i32,
        opt execution_profile: String,
    }
}

record_struct! {
    /// Payload for `preset.onboarded`.
    pub struct PresetOnboardedRecord {
        preset_id: String,
        from_state: String,
        to_state: String,
        opt_grade_null to_grade,
        passed: u32,
        total: u32,
        vec failed_cases: Value,
        suite: Value,
    }
}

record_struct! {
    /// Payload for `preset.regraded`.
    pub struct PresetRegradedRecord {
        preset_id: String,
        decision: String,
        opt_grade_null from_grade,
        opt_grade_null to_grade,
        from_state: String,
        to_state: String,
        first_pass: u32,
        total: u32,
    }
}

record_struct! {
    /// Payload for `preset.grade_locked`.
    pub struct PresetGradeLockedRecord {
        preset_id: String,
        opt_grade_null from_grade,
        opt_grade_null to_grade,
        from_state: String,
        to_state: String,
    }
}

record_struct! {
    /// Payload for `preset.state_changed`.
    pub struct PresetStateChangedRecord {
        preset_id: String,
        from_state: String,
        to_state: String,
    }
}

record_struct! {
    /// Payload for `preset.cooling`.
    pub struct PresetCoolingRecord {
        preset_id: String,
        opt cooling_until_ms: i64,
        opt reason: String,
    }
}

record_struct! {
    /// Payload for `preset.urgency_changed`.
    pub struct PresetUrgencyChangedRecord {
        preset_id: String,
        from_async_only: bool,
        to_async_only: bool,
    }
}

tagged_record_enum! {
    kind: GradingRecordKind (7),
    record: GradingRecord,
    variants: {
        PresetRegistered("preset.registered") => PresetRegisteredRecord,
        PresetOnboarded("preset.onboarded") => Box<PresetOnboardedRecord>,
        PresetRegraded("preset.regraded") => Box<PresetRegradedRecord>,
        PresetGradeLocked("preset.grade_locked") => PresetGradeLockedRecord,
        PresetStateChanged("preset.state_changed") => PresetStateChangedRecord,
        PresetCooling("preset.cooling") => PresetCoolingRecord,
        PresetUrgencyChanged("preset.urgency_changed") => PresetUrgencyChangedRecord,
    }
}

impl GradingRecord {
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
            Self::PresetUrgencyChanged(r) => &r.extra,
        };
        reject_extra(record.kind_str(), extra)?;
        Ok(record)
    }
}
