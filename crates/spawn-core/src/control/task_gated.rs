//! The `task.gated` payload ([`TaskGatedRecord`]) and the verdict it reads
//! as ([`GateOutcome`]).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::error::{ControlRecordError, invariant_err};
use super::kind::ControlRecordKind;
use super::vocab::{GateVerdict, GateVerdictClass};

/// Payload for `task.gated`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskGatedRecord {
    /// Gated task ID.
    pub id: i64,
    /// Gate outcome verdict.
    pub verdict: GateVerdict,
    /// Optional report revision tested by this gate run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u32>,
    /// Optional verdict classification (`code`, `infrastructure`, `superseded`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<GateVerdictClass>,
    /// Baseline commit SHA used by the gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// Candidate commit SHA tested by the gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<String>,
    /// Path or reference to the gate runner log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
    /// Numeric or summary metric string emitted by the gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metric: Option<String>,
    /// Human/gate summary note explaining rejection or failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Optional judging identifier if judge assisted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judging: Option<String>,
    /// Optional structured evidence excerpt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
    /// Retry backoff duration in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backoff_ms: Option<i64>,
    /// Next retry due timestamp in Unix epoch milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_ms: Option<i64>,
    /// Whether this gate failure escalated the task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalate: Option<bool>,
    /// Whether this gate failure raised an operator alert.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alert: Option<bool>,
    /// Count of scenarios executed in the gate run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scenarios: Option<u32>,
    /// Names of scenarios executed in the gate run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scenario_names: Option<Vec<String>>,
    /// Remote ref or push outcome note when gate pushed results.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pushed: Option<String>,
    /// Whether the candidate was parked on failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked: Option<bool>,
    /// Sensitive paths or rules flagged during gating.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensitive: Option<Vec<String>>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// What a `task.gated` record says, one variant per verdict: the record's
/// loose fields read once, so a class that is not its verdict's, or a host
/// fault's retry on another verdict, has no value.
///
/// The ledger keeps [`TaskGatedRecord`]'s wire fields unchanged (an
/// append-only log is never rewritten); this is the one reading of them.
/// A field a variant does not carry says nothing more about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateOutcome<'a> {
    /// The gate passed the candidate: it may land.
    Accepted {
        /// The candidate commit the gate judged.
        candidate: Option<&'a str>,
        /// The gate's metric.
        metric: Option<&'a str>,
    },
    /// The work failed its checks (a code fault).
    Rejected {
        /// Why, for the worker.
        note: Option<&'a str>,
    },
    /// The work conflicts with main (a code fault).
    Conflict {
        /// Why, for the worker.
        note: Option<&'a str>,
    },
    /// The work is incompatible with the baseline (a code fault).
    Incompatible {
        /// Why, for the worker.
        note: Option<&'a str>,
    },
    /// The gate stopped before it could judge (infrastructure).
    Aborted,
    /// The host had no room to judge (infrastructure).
    NoRoom {
        /// This shortage was escalated to the supervisor.
        escalate: bool,
    },
    /// The host could not judge (infrastructure); judged again later.
    HostFault {
        /// When it is judged again; none on a record from before backoffs.
        retry: Option<HostRetry>,
        /// This fault was escalated to the supervisor.
        escalate: bool,
        /// It parked the task (the load-sensitive bound).
        parked: bool,
    },
    /// Newer work or a newer main superseded the candidate.
    Stale,
}

/// When a host fault is judged again: `backoff_ms` after its record, at
/// `due_ms` (which the store writes as the record's time plus the backoff).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostRetry {
    /// The wait, in milliseconds.
    pub backoff_ms: i64,
    /// When the wait ends, in Unix epoch milliseconds, once the store wrote it.
    pub due_ms: Option<i64>,
}

impl GateOutcome<'_> {
    /// The verdict this outcome is.
    pub const fn verdict(self) -> GateVerdict {
        match self {
            Self::Accepted { .. } => GateVerdict::Accepted,
            Self::Rejected { .. } => GateVerdict::Rejected,
            Self::Conflict { .. } => GateVerdict::Conflict,
            Self::Incompatible { .. } => GateVerdict::Incompatible,
            Self::Aborted => GateVerdict::Aborted,
            Self::NoRoom { .. } => GateVerdict::NoRoom,
            Self::HostFault { .. } => GateVerdict::HostFault,
            Self::Stale => GateVerdict::Stale,
        }
    }

    /// Whose the verdict is, as `spawn_integrator_record` (`schema.sql`)
    /// pins it: the work's, the host's, or no one's (superseded).
    pub const fn class(self) -> GateVerdictClass {
        match self {
            Self::Accepted { .. }
            | Self::Rejected { .. }
            | Self::Conflict { .. }
            | Self::Incompatible { .. } => GateVerdictClass::Code,
            Self::Aborted | Self::NoRoom { .. } | Self::HostFault { .. } => {
                GateVerdictClass::Infrastructure
            }
            Self::Stale => GateVerdictClass::Superseded,
        }
    }
}

impl TaskGatedRecord {
    /// What the record says ([`GateOutcome`]). Refuses only what no writer
    /// ever recorded (`spawn_integrator_record` and the integrator, read
    /// through their history): a `class` that is not its verdict's (a record
    /// from before classes names none, and reads as its verdict's); a host
    /// fault's own field (`backoff_ms`, `due_ms`, `parked`, `alert`) on
    /// another verdict; a `due_ms` without its `backoff_ms`; a negative
    /// `backoff_ms`.
    pub fn outcome(&self) -> Result<GateOutcome<'_>, ControlRecordError> {
        let kind = ControlRecordKind::TaskGated.as_str();
        let escalate = self.escalate.unwrap_or(false);
        let outcome = match self.verdict {
            GateVerdict::Accepted => GateOutcome::Accepted {
                candidate: self.candidate.as_deref(),
                metric: self.metric.as_deref(),
            },
            GateVerdict::Rejected => GateOutcome::Rejected {
                note: self.note.as_deref(),
            },
            GateVerdict::Conflict => GateOutcome::Conflict {
                note: self.note.as_deref(),
            },
            GateVerdict::Incompatible => GateOutcome::Incompatible {
                note: self.note.as_deref(),
            },
            GateVerdict::Aborted => GateOutcome::Aborted,
            GateVerdict::NoRoom => GateOutcome::NoRoom { escalate },
            GateVerdict::Stale => GateOutcome::Stale,
            GateVerdict::HostFault => GateOutcome::HostFault {
                retry: match (self.backoff_ms, self.due_ms) {
                    (Some(backoff_ms), _) if backoff_ms < 0 => {
                        return Err(invariant_err(kind, "`backoff_ms` must not be negative"));
                    }
                    (Some(backoff_ms), due_ms) => Some(HostRetry { backoff_ms, due_ms }),
                    (None, Some(_)) => {
                        return Err(invariant_err(kind, "`due_ms` without `backoff_ms`"));
                    }
                    (None, None) => None,
                },
                escalate,
                parked: self.parked.unwrap_or(false),
            },
        };
        if let Some(class) = self.class
            && class != outcome.class()
        {
            return Err(invariant_err(
                kind,
                format!(
                    "verdict `{}` expects class `{}`, not `{class:?}`",
                    self.verdict.as_str(),
                    serde_json::to_string(&outcome.class()).unwrap_or_default()
                ),
            ));
        }
        if !matches!(outcome, GateOutcome::HostFault { .. }) {
            let host_fields = [
                ("backoff_ms", self.backoff_ms.is_some()),
                ("due_ms", self.due_ms.is_some()),
                ("parked", self.parked.is_some()),
                ("alert", self.alert.is_some()),
            ];
            if let Some((field, _)) = host_fields.iter().find(|(_, set)| *set) {
                return Err(invariant_err(
                    kind,
                    format!(
                        "`{field}` belongs to a host_fault verdict, not `{}`",
                        self.verdict.as_str()
                    ),
                ));
            }
        }
        Ok(outcome)
    }
}
