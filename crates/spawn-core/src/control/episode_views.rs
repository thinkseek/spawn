//! The closed views of an episode: closure, lifecycle, delivery, report
//! and gate.

use crate::mission::TaskState;

use super::episode_parts::{EpisodeOutcome, GateSyncPoint, InFlightState};
use super::vocab::GateVerdict;

/// Closing sequence number and timestamp paired once an episode leaves flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EpisodeClosedAt {
    /// Control event sequence number (or import sequence) of closure.
    pub seq: i64,
    /// Closure timestamp in Unix epoch milliseconds.
    pub at_ms: i64,
}

/// Terminal closure variant pairing outcome, terminal [`TaskState`], actor,
/// and reason without contradictory combinations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpisodeClosure<'a> {
    /// Gated task landed onto the mission's target branch (`task.landed`).
    Landed,
    /// Review-only task accepted (`task.reviewed` `accepted: true`).
    Accepted,
    /// Cancelled with explicit yield / objective exhaustion (`yielded: true`).
    Rejected {
        /// Actor credited with closing/yielding the task, if recorded.
        by: Option<&'a str>,
        /// Reason recorded on the yield cancellation, if any.
        reason: Option<&'a str>,
    },
    /// Aborted due to budget overrun/stale limit with work dropped (`task.aborted`).
    Aborted {
        /// Optional abort explanation recorded on `task.aborted`.
        reason: Option<&'a str>,
    },
    /// Ended over budget with branch work kept for continuation (`task.over_budget`).
    OverBudget {
        /// Budget limit reason (`tool_calls`, `elapsed_ms`, etc.).
        reason: &'a str,
    },
    /// Explicitly cancelled or closed by mission/resident closure rule.
    Cancelled {
        /// Actor credited with cancelling the task, if recorded.
        by: Option<&'a str>,
        /// Optional cancellation reason.
        reason: Option<&'a str>,
    },
}

impl<'a> EpisodeClosure<'a> {
    /// Terminal [`TaskState`] implied by this closure.
    #[must_use]
    pub const fn task_state(self) -> TaskState {
        match self {
            Self::Landed => TaskState::Landed,
            Self::Accepted => TaskState::Accepted,
            Self::Rejected { .. }
            | Self::Aborted { .. }
            | Self::OverBudget { .. }
            | Self::Cancelled { .. } => TaskState::Cancelled,
        }
    }

    /// Corresponding [`EpisodeOutcome`] discriminant.
    #[must_use]
    pub const fn outcome(self) -> EpisodeOutcome {
        match self {
            Self::Landed => EpisodeOutcome::Landed,
            Self::Accepted => EpisodeOutcome::Accepted,
            Self::Rejected { .. } => EpisodeOutcome::Rejected,
            Self::Aborted { .. } => EpisodeOutcome::Aborted,
            Self::OverBudget { .. } => EpisodeOutcome::OverBudget,
            Self::Cancelled { .. } => EpisodeOutcome::Cancelled,
        }
    }

    /// Actor credited with closure, when present.
    #[must_use]
    pub const fn by(self) -> Option<&'a str> {
        match self {
            Self::Rejected { by, .. } | Self::Cancelled { by, .. } => by,
            Self::Landed | Self::Accepted | Self::Aborted { .. } | Self::OverBudget { .. } => None,
        }
    }

    /// Closure reason text, when present.
    #[must_use]
    pub const fn reason(self) -> Option<&'a str> {
        match self {
            Self::Rejected { reason, .. }
            | Self::Aborted { reason }
            | Self::Cancelled { reason, .. } => reason,
            Self::OverBudget { reason } => Some(reason),
            Self::Landed | Self::Accepted => None,
        }
    }
}

/// Closed-set lifecycle view unifying `state`, `outcome`, `closed_seq`,
/// `closed_at_ms`, `terminal_by`, and `terminal_reason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpisodeLifecycle<'a> {
    /// Still open with no closure timestamp or terminal metadata.
    InFlight(InFlightState),
    /// Closed with matching `closed_at` coordinates and typed [`EpisodeClosure`].
    Closed {
        /// Sequence and timestamp at which the episode closed.
        closed_at: EpisodeClosedAt,
        /// Terminal closure cause and attribution.
        closure: EpisodeClosure<'a>,
    },
}

impl EpisodeLifecycle<'_> {
    /// Replayed [`TaskState`] implied by this lifecycle state.
    #[must_use]
    pub const fn task_state(self) -> TaskState {
        match self {
            Self::InFlight(state) => state.as_task_state(),
            Self::Closed { closure, .. } => closure.task_state(),
        }
    }

    /// High-level [`EpisodeOutcome`] implied by this lifecycle state.
    #[must_use]
    pub const fn outcome(self) -> EpisodeOutcome {
        match self {
            Self::InFlight(_) => EpisodeOutcome::InFlight,
            Self::Closed { closure, .. } => closure.outcome(),
        }
    }

    /// Closing coordinates if closed.
    #[must_use]
    pub const fn closed_at(self) -> Option<EpisodeClosedAt> {
        match self {
            Self::InFlight(_) => None,
            Self::Closed { closed_at, .. } => Some(closed_at),
        }
    }

    /// Whether the episode has reached a terminal closed state.
    #[must_use]
    pub const fn is_closed(self) -> bool {
        matches!(self, Self::Closed { .. })
    }
}

/// Closed-set delivery view pairing `deliveries`, `last_command_id`, and
/// `delivered_at_ms`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpisodeDelivery {
    /// Not yet delivered (`deliveries == 0`, no command ID, no timestamp).
    Pending,
    /// Historical `legacy.imported` row from before `delivered_at_ms` existed
    /// (`deliveries == 0`, `last_command_id: Some`, `delivered_at_ms: None`).
    LegacyCommandOnly {
        /// Command identifier recorded on the legacy row.
        command_id: i64,
    },
    /// Delivered at least once (`deliveries >= 1`, `delivered_at_ms: Some`).
    /// `command_id` is `Some` after a replayed `task.delivered` to a session on
    /// this host, `None` after one to an agent on a node (the episode's
    /// `last_remote_job` names its job) and on imported legacy rows that
    /// omitted it.
    Delivered {
        /// Most recent delivered command identifier, when recorded.
        command_id: Option<i64>,
        /// Latest delivery timestamp in Unix epoch milliseconds.
        at_ms: i64,
        /// Total `task.delivered` transitions observed (always `>= 1`).
        count: u32,
    },
}

impl EpisodeDelivery {
    /// Delivered command identifier, if recorded.
    #[must_use]
    pub const fn command_id(self) -> Option<i64> {
        match self {
            Self::Pending => None,
            Self::LegacyCommandOnly { command_id } => Some(command_id),
            Self::Delivered { command_id, .. } => command_id,
        }
    }

    /// Delivery timestamp in Unix epoch milliseconds, if delivered.
    #[must_use]
    pub const fn delivered_at_ms(self) -> Option<i64> {
        match self {
            Self::Pending | Self::LegacyCommandOnly { .. } => None,
            Self::Delivered { at_ms, .. } => Some(at_ms),
        }
    }

    /// Recorded delivery transition count.
    #[must_use]
    pub const fn count(self) -> u32 {
        match self {
            Self::Pending | Self::LegacyCommandOnly { .. } => 0,
            Self::Delivered { count, .. } => count,
        }
    }
}

/// Closed-set report submission view pairing `reports`, `last_report`, and
/// `last_report_commit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpisodeReport<'a> {
    /// No report submitted (`reports == 0`, no text, no commit).
    None,
    /// At least one report submitted (`reports >= 1`, `last_report: Some`).
    Submitted {
        /// Latest completion report text.
        text: &'a str,
        /// Candidate commit SHA carried on the latest report, if any.
        commit: Option<&'a str>,
        /// Total `task.reported` submissions observed (always `>= 1`).
        count: u32,
    },
}

impl<'a> EpisodeReport<'a> {
    /// Submitted report text, if any.
    #[must_use]
    pub const fn text(self) -> Option<&'a str> {
        match self {
            Self::None => None,
            Self::Submitted { text, .. } => Some(text),
        }
    }

    /// Candidate commit SHA carried on the latest report, if any.
    #[must_use]
    pub const fn commit(self) -> Option<&'a str> {
        match self {
            Self::None => None,
            Self::Submitted { commit, .. } => commit,
        }
    }

    /// Count of report submissions observed.
    #[must_use]
    pub const fn count(self) -> u32 {
        match self {
            Self::None => 0,
            Self::Submitted { count, .. } => count,
        }
    }
}

/// Closed-set gate evaluation view pairing `last_gate_verdict`, `gate_verdicts`,
/// `base`, `candidate`, and `metric`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpisodeGate<'a> {
    /// No gate verdict or legacy gate artifacts recorded.
    Ungated,
    /// Gate artifact fields carried from a `legacy.imported` row with no
    /// `task.gated` checkpoint history (`gate_verdicts` empty).
    LegacySnapshot {
        /// Baseline commit SHA imported from `mission_tasks`.
        base: Option<&'a str>,
        /// Candidate commit SHA imported from `mission_tasks`.
        candidate: Option<&'a str>,
        /// Gate metric string imported from `mission_tasks`.
        metric: Option<&'a str>,
    },
    /// At least one `task.gated` checkpoint judged on this episode.
    Judged {
        /// Most recent gate verdict checkpoint.
        last: &'a GateSyncPoint,
        /// Latest baseline commit SHA retained on the episode.
        base: Option<&'a str>,
        /// Active passing candidate commit SHA (`None` unless awaiting landing / landed).
        candidate: Option<&'a str>,
        /// Latest gate metric emitted on an `accepted` verdict.
        metric: Option<&'a str>,
        /// Total gate verdict checkpoints recorded.
        count: usize,
    },
}

impl<'a> EpisodeGate<'a> {
    /// Most recent gate verdict, if judged via `task.gated`.
    #[must_use]
    pub const fn last_verdict(self) -> Option<GateVerdict> {
        match self {
            Self::Ungated | Self::LegacySnapshot { .. } => None,
            Self::Judged { last, .. } => Some(last.verdict),
        }
    }

    /// Baseline commit SHA recorded by the gate, if any.
    #[must_use]
    pub const fn base(self) -> Option<&'a str> {
        match self {
            Self::Ungated => None,
            Self::LegacySnapshot { base, .. } | Self::Judged { base, .. } => base,
        }
    }

    /// Candidate commit SHA retained by the gate, if any.
    #[must_use]
    pub const fn candidate(self) -> Option<&'a str> {
        match self {
            Self::Ungated => None,
            Self::LegacySnapshot { candidate, .. } | Self::Judged { candidate, .. } => candidate,
        }
    }

    /// Metric string recorded by the gate, if any.
    #[must_use]
    pub const fn metric(self) -> Option<&'a str> {
        match self {
            Self::Ungated => None,
            Self::LegacySnapshot { metric, .. } | Self::Judged { metric, .. } => metric,
        }
    }
}
