//! Why a control or grading record does not parse ([`ControlRecordError`]),
//! and the invariant violation a reader reports.

use thiserror::Error;

/// Error returned when parsing or strictly validating a control/grading record.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ControlRecordError {
    /// Input JSON value was not an object.
    #[error("control record must be a JSON object")]
    NotAnObject,
    /// JSON object lacked a string `"type"` field.
    #[error("control record is missing string field `type`")]
    MissingType,
    /// `"type"` named a record kind unknown to this schema version.
    #[error("unknown control record type `{0}`")]
    UnknownKind(String),
    /// Typed serde decoding failed for the identified record kind.
    #[error("invalid payload for `{kind}`: {message}")]
    Deserialize {
        /// Parsed `"type"` name.
        kind: String,
        /// Serde error explanation.
        message: String,
    },
    /// Decoded record violated a SQL/domain invariant under strict parsing.
    #[error("invariant violation for `{kind}`: {message}")]
    Invariant {
        /// Parsed `"type"` name.
        kind: String,
        /// Violated invariant description.
        message: String,
    },
    /// Closed-schema record carried unknown keys in strict mode.
    #[error("unexpected extra fields for fixed-schema `{kind}`: {fields:?}")]
    UnexpectedFields {
        /// Parsed `"type"` name.
        kind: String,
        /// Sorted unexpected top-level field keys.
        fields: Vec<String>,
    },
    /// Failed to serialize a control/grading record back to JSON.
    #[error("failed to serialize control record: {0}")]
    Serialize(String),
}

pub(super) fn invariant_err(kind: &str, message: impl Into<String>) -> ControlRecordError {
    ControlRecordError::Invariant {
        kind: kind.to_string(),
        message: message.into(),
    }
}
