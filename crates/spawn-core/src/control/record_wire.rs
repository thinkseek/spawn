//! Reading and writing a [`ControlRecord`](super::ControlRecord).

use std::collections::BTreeSet;

use serde_json::Value;

use super::error::ControlRecordError;
use super::kind::ControlRecordKind;
use super::record::{CompatControlRecord, ControlRecord};
use super::validate::{extract_record_type, normalize_legacy_json, validate_control_record_strict};

impl ControlRecord {
    /// Deserialize a `Value` into a strongly-typed [`ControlRecord`].
    pub fn from_value(value: &Value) -> Result<Self, ControlRecordError> {
        let kind = extract_record_type(value)?;
        if ControlRecordKind::parse(kind).is_none() {
            return Err(ControlRecordError::UnknownKind(kind.to_string()));
        }
        serde_json::from_value(value.clone()).map_err(|err| ControlRecordError::Deserialize {
            kind: kind.to_string(),
            message: err.to_string(),
        })
    }

    /// Parse with [`Self::from_value`] and enforce closed-schema & SQL domain invariants.
    pub fn from_value_strict(value: &Value) -> Result<Self, ControlRecordError> {
        let record = Self::from_value(value)?;
        validate_control_record_strict(&record)?;
        Ok(record)
    }

    /// Legacy- and forward-compatible parser normalizing older string-encoded integer fields.
    pub fn from_value_compat(value: &Value) -> Result<CompatControlRecord, ControlRecordError> {
        let kind = extract_record_type(value)?;
        if ControlRecordKind::parse(kind).is_none() {
            return Ok(CompatControlRecord::Unknown {
                kind: kind.to_string(),
                payload: value.clone(),
            });
        }
        let normalized = normalize_legacy_json(value);
        Ok(CompatControlRecord::Known(Box::new(Self::from_value(
            &normalized,
        )?)))
    }

    /// Serialize to `serde_json::Value` preserving the exact wire format.
    pub fn to_value(&self) -> Result<Value, ControlRecordError> {
        serde_json::to_value(self).map_err(|err| ControlRecordError::Serialize(err.to_string()))
    }
}

/// Helper for tests & tooling verifying [`ControlRecord::ALL_KINDS`].
pub fn control_kind_set() -> BTreeSet<&'static str> {
    ControlRecord::ALL_KINDS.iter().copied().collect()
}
