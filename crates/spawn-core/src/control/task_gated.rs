//! The `task.gated` payload ([`TaskGatedRecord`]) and the verdict it reads.

use serde::{Deserialize, Serialize};

use super::error::{ControlRecordError, invariant_err};
use super::kind::ControlRecordKind;
use super::vocab::{GateVerdict, GateVerdictClass};

/// Host-fault-only optional flags flattened onto [`TaskGatedRecord`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostFaultFlags {
    /// Whether this gate failure raised an operator alert.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alert: Option<bool>,
    /// Whether the candidate was parked on failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked: Option<bool>,
}

record_struct! {
    /// Payload for `task.gated`.
    pub struct TaskGatedRecord {
        id: i64,
        verdict: GateVerdict,
        opt revision: u32,
        opt class: GateVerdictClass,
        opt base: String,
        opt candidate: String,
        opt log: String,
        opt metric: String,
        opt note: String,
        opt reason: String,
        opt refusal_kind: String,
        opt judging: String,
        opt evidence: String,
        opt backoff_ms: i64,
        opt due_ms: i64,
        opt escalate: bool,
        opt scenarios: u32,
        opt scenario_names: Vec<String>,
        opt pushed: String,
        opt scope: String,
        opt memory_high: u64,
        opt memory_max: u64,
        opt oom_kills: u64,
        opt memory_peak: u64,
        #[serde(flatten, default)]
        host_flags: HostFaultFlags,
        opt sensitive: Vec<String>,
    }
}

/// What a `task.gated` record says, one variant per verdict.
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

/// When a host fault is judged again.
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

    /// Whose the verdict is, as `spawn_integrator_record` (`schema.sql`).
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
    /// What the record says ([`GateOutcome`]).
    pub fn outcome(&self) -> Result<GateOutcome<'_>, ControlRecordError> {
        let kind = ControlRecordKind::TaskGated.as_str();
        let escalate = self.escalate.unwrap_or(false);
        let note = self.note.as_deref();
        let outcome = match self.verdict {
            GateVerdict::Accepted => GateOutcome::Accepted {
                candidate: self.candidate.as_deref(),
                metric: self.metric.as_deref(),
            },
            GateVerdict::Rejected => GateOutcome::Rejected { note },
            GateVerdict::Conflict => GateOutcome::Conflict { note },
            GateVerdict::Incompatible => GateOutcome::Incompatible { note },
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
                parked: self.host_flags.parked.unwrap_or(false),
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
                ("parked", self.host_flags.parked.is_some()),
                ("alert", self.host_flags.alert.is_some()),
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
