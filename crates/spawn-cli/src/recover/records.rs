//! The recovery's own records (`execution.interrupted`,
//! `execution.cleared`) and its commands, as the store returns them.

use serde::{Deserialize, Deserializer, de};
use serde_json::Value;

use super::names::CauseExt;
use super::{Cause, Path};

/// Coupled `(path, due_ms)` contract enforced by `spawn_host_record`:
/// `final` never carries a numeric `due_ms`; every revival path (`resume`,
/// `handoff`, `wait`) requires a `due_ms`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecoverySchedule {
    Resume { due_ms: i64 },
    Handoff { due_ms: i64 },
    Wait { due_ms: i64 },
    Final,
}

impl RecoverySchedule {
    pub(crate) fn path(self) -> Path {
        match self {
            Self::Resume { .. } => Path::Resume,
            Self::Handoff { .. } => Path::Handoff,
            Self::Wait { .. } => Path::Wait,
            Self::Final => Path::Final,
        }
    }

    pub(crate) fn due_ms(self) -> Option<i64> {
        match self {
            Self::Resume { due_ms } | Self::Handoff { due_ms } | Self::Wait { due_ms } => {
                Some(due_ms)
            }
            Self::Final => None,
        }
    }
}

/// Schedule parsed from a persisted `execution.interrupted` record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecordedSchedule {
    Explicit(RecoverySchedule),
    /// Historical record that omitted `path`, or a historical 2026-11-08
    /// non-`final` record (`4492e363..47717497`) written before
    /// `spawn_host_record` required numeric `due_ms`.
    Legacy {
        path: Option<Path>,
        due_ms: Option<i64>,
    },
}

/// A parsed `execution.interrupted` record from the control stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Interrupted {
    pub(crate) event_id: i64,
    pub(crate) at_ms: i64,
    pub(crate) cause: Cause,
    pub(crate) schedule: RecordedSchedule,
    pub(crate) attempt: u32,
    pub(crate) fact_event_id: i64,
    pub(crate) evidence: Value,
}

impl Interrupted {
    pub(crate) fn explicit_path(&self) -> Option<Path> {
        match self.schedule {
            RecordedSchedule::Explicit(schedule) => Some(schedule.path()),
            RecordedSchedule::Legacy { path, .. } => path,
        }
    }

    /// The way back recorded for this interruption, or its cause's own path
    /// when a legacy record omitted `path` (GitHub #76).
    pub(crate) fn effective_path(&self) -> Path {
        match self.schedule {
            RecordedSchedule::Explicit(schedule) => schedule.path(),
            RecordedSchedule::Legacy { path, .. } => path.unwrap_or_else(|| self.cause.path()),
        }
    }

    pub(crate) fn due_ms(&self) -> Option<i64> {
        match self.schedule {
            RecordedSchedule::Explicit(schedule) => schedule.due_ms(),
            RecordedSchedule::Legacy { due_ms, .. } => due_ms,
        }
    }

    /// Whether this interruption is a cancelled task's Stop (`task_cancelled`
    /// in evidence): its revival must not tell the worker to continue.
    pub(crate) fn is_cancelled_stop(&self) -> bool {
        self.cause == Cause::Stopped && self.evidence["task_cancelled"].as_bool() == Some(true)
    }
}

/// A record the recovery wrote about the execution (`execution.interrupted`
/// or `execution.cleared`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Recorded {
    Interrupted(Interrupted),
    Cleared { event_id: i64, at_ms: i64 },
}

#[derive(Deserialize)]
struct RawRecorded {
    event_id: i64,
    #[serde(default)]
    at_ms: i64,
    record: Value,
}

#[derive(Deserialize)]
struct RawInterruptedPayload {
    cause: Cause,
    #[serde(default)]
    path: Option<Path>,
    attempt: u32,
    #[serde(default)]
    due_ms: Option<i64>,
    #[serde(default)]
    fact_event_id: i64,
    #[serde(default)]
    evidence: Value,
}

impl<'de> Deserialize<'de> for Recorded {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawRecorded::deserialize(deserializer)?;
        let Some(record_type) = raw.record.get("type").and_then(Value::as_str) else {
            return Err(de::Error::custom(
                "recovery record is missing string field `type`",
            ));
        };
        match record_type {
            "execution.cleared" => Ok(Self::Cleared {
                event_id: raw.event_id,
                at_ms: raw.at_ms,
            }),
            "execution.interrupted" => {
                let payload: RawInterruptedPayload =
                    serde_json::from_value(raw.record).map_err(de::Error::custom)?;
                if payload.attempt < 1 {
                    return Err(de::Error::custom(
                        "execution.interrupted requires attempt >= 1",
                    ));
                }
                let schedule = match (payload.path, payload.due_ms) {
                    (Some(Path::Final), None) => {
                        RecordedSchedule::Explicit(RecoverySchedule::Final)
                    }
                    (Some(Path::Final), Some(_)) => {
                        return Err(de::Error::custom(
                            "final execution.interrupted cannot carry due_ms",
                        ));
                    }
                    (Some(Path::Resume), Some(due_ms)) => {
                        RecordedSchedule::Explicit(RecoverySchedule::Resume { due_ms })
                    }
                    (Some(Path::Handoff), Some(due_ms)) => {
                        RecordedSchedule::Explicit(RecoverySchedule::Handoff { due_ms })
                    }
                    (Some(Path::Wait), Some(due_ms)) => {
                        RecordedSchedule::Explicit(RecoverySchedule::Wait { due_ms })
                    }
                    (Some(path), None) => RecordedSchedule::Legacy {
                        path: Some(path),
                        due_ms: None,
                    },
                    (None, due_ms) => RecordedSchedule::Legacy { path: None, due_ms },
                };
                Ok(Self::Interrupted(Interrupted {
                    event_id: raw.event_id,
                    at_ms: raw.at_ms,
                    cause: payload.cause,
                    schedule,
                    attempt: payload.attempt,
                    fact_event_id: payload.fact_event_id,
                    evidence: payload.evidence,
                }))
            }
            other => Err(de::Error::custom(format!(
                "unexpected recovery record type `{other}`"
            ))),
        }
    }
}

/// Lifecycle outcome of a recovery command in `spawn_commands`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SentOutcome {
    Pending,
    Cancelled { finished_at_ms: i64 },
    Succeeded { finished_at_ms: i64 },
    Failed { finished_at_ms: i64 },
}

impl SentOutcome {
    pub(crate) fn is_failed(self) -> bool {
        matches!(self, Self::Failed { .. })
    }

    pub(crate) fn finished_at_ms(self) -> Option<i64> {
        match self {
            Self::Pending => None,
            Self::Cancelled { finished_at_ms }
            | Self::Succeeded { finished_at_ms }
            | Self::Failed { finished_at_ms } => Some(finished_at_ms),
        }
    }
}

/// A command into the session (the recovery's, or anyone's).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sent {
    pub(crate) key: String,
    pub(crate) created_at_ms: i64,
    pub(crate) outcome: SentOutcome,
}

#[derive(Deserialize)]
struct RawSent {
    key: String,
    #[serde(default)]
    created_at_ms: i64,
    #[serde(default)]
    finished_at_ms: Option<i64>,
    #[serde(default)]
    succeeded: Option<bool>,
}

impl<'de> Deserialize<'de> for Sent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawSent::deserialize(deserializer)?;
        let outcome = match (raw.finished_at_ms, raw.succeeded) {
            (None, None) => SentOutcome::Pending,
            (None, Some(_)) => {
                return Err(de::Error::custom(
                    "pending command cannot carry a succeeded outcome without finished_at_ms",
                ));
            }
            (Some(finished_at_ms), None) => SentOutcome::Cancelled { finished_at_ms },
            (Some(finished_at_ms), Some(true)) => SentOutcome::Succeeded { finished_at_ms },
            (Some(finished_at_ms), Some(false)) => SentOutcome::Failed { finished_at_ms },
        };
        Ok(Self {
            key: raw.key,
            created_at_ms: raw.created_at_ms,
            outcome,
        })
    }
}
