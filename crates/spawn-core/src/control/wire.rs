//! Wire scalars the payloads share: the grade rank ([`GradeWire`]) and the
//! serde readers for optional fields.

use std::fmt;

use serde::de::Error as DeError;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// Wire grade rank (`l1`..`l3`) carried on task assignments, reroutes, and
/// grading records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GradeWire {
    /// Entry-level deterministic tier (`"l1"`, rank `1`).
    L1 = 1,
    /// Standard mainline tier (`"l2"`, rank `2`).
    L2 = 2,
    /// Strategic decision / highest-capability tier (`"l3"`, rank `3`).
    L3 = 3,
}

impl GradeWire {
    /// Wire name (`"l1"`, `"l2"`, or `"l3"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::L1 => "l1",
            Self::L2 => "l2",
            Self::L3 => "l3",
        }
    }

    /// Integer rank (`1..=3`), matching `mission_tasks.difficulty`.
    #[must_use]
    pub const fn rank(self) -> i16 {
        self as i16
    }

    /// Parse either `"l1".."l3"` or historical numeric `"1".."3"`.
    fn parse_wire(raw: &str) -> Option<Self> {
        match raw {
            "l1" | "1" => Some(Self::L1),
            "l2" | "2" => Some(Self::L2),
            "l3" | "3" => Some(Self::L3),
            _ => None,
        }
    }

    /// Construct from an integer rank (`1..=3`).
    pub const fn from_rank(rank: i64) -> Option<Self> {
        match rank {
            1 => Some(Self::L1),
            2 => Some(Self::L2),
            3 => Some(Self::L3),
            _ => None,
        }
    }
}

impl fmt::Display for GradeWire {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub(super) fn deserialize_opt_grade_wire<'de, D>(
    deserializer: D,
) -> Result<Option<GradeWire>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<Value>::deserialize(deserializer)?;
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => GradeWire::parse_wire(&text)
            .map(Some)
            .ok_or_else(|| D::Error::custom(format!("invalid wire grade {text:?}"))),
        Some(Value::Number(num)) => num
            .as_i64()
            .and_then(GradeWire::from_rank)
            .map(Some)
            .ok_or_else(|| D::Error::custom(format!("invalid numeric grade {num}"))),
        Some(other) => Err(D::Error::custom(format!(
            "expected grade wire, got {other}"
        ))),
    }
}

/// A field that is present reads as `Some`, `null` included (`Some(Value::Null)`);
/// only an absent one (through `#[serde(default)]`) is `None`. A round trip
/// writes `"field": null` back.
pub(super) fn deserialize_present_value<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

/// Deserialize an optional list of `i64` IDs accepting either JSON integers
/// (`[1, 2]`, e.g. from `spawn_integrator_record`) or base-10 integer strings
/// (`["1", "2"]`, e.g. from `spawn_source_moved` via `jsonb_array_elements_text`).
pub(super) fn deserialize_opt_vec_i64<'de, D>(deserializer: D) -> Result<Option<Vec<i64>>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<Vec<Value>>::deserialize(deserializer)?;
    let Some(items) = raw else {
        return Ok(None);
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let id = match item {
            Value::Number(num) => num.as_i64().ok_or_else(|| {
                D::Error::custom(format!("expected integer mission id, got {num}"))
            })?,
            Value::String(text) => text.trim().parse::<i64>().map_err(|_| {
                D::Error::custom(format!("expected integer string mission id, got {text:?}"))
            })?,
            other => {
                return Err(D::Error::custom(format!(
                    "expected integer or numeric string id, got {other}"
                )));
            }
        };
        out.push(id);
    }
    Ok(Some(out))
}
