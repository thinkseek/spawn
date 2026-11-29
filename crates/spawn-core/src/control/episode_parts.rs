//! The parts of a replayed episode: its outcome, sync points, stages,
//! predecessor, objective, routing and in-flight state.

use serde::{Deserialize, Serialize};

use crate::mission::TaskState;

use super::kind::ControlRecordKind;
use super::task_assigned::TaskOrigin;
use super::vocab::{GateVerdict, GateVerdictClass};

/// Terminal or active attribution outcome of a replayed [`TaskEpisode`](super::TaskEpisode).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EpisodeOutcome {
    /// Gated task landed onto the mission's target branch (`task.landed`).
    Landed,
    /// Review-only task accepted (`task.reviewed` `accepted: true`).
    Accepted,
    /// Task or objective rejected/exhausted via yield (`task.cancelled` `yielded: true`).
    Rejected,
    /// Aborted due to budget overrun/stale limit with work dropped (`task.aborted`).
    Aborted,
    /// Ended over budget with branch work kept for continuation (`task.over_budget`).
    OverBudget,
    /// Explicitly cancelled or closed by closure rule (`task.cancelled`).
    Cancelled,
    /// Still open (`assigned`, `delivered`, `reported`, `revise`, gated `accepted`, `landing`).
    InFlight,
}

/// Synchronized review checkpoint recorded against a specific report revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSyncPoint {
    /// Event sequence number of the `task.reviewed` record.
    pub event_seq: i64,
    /// Event timestamp in Unix epoch milliseconds.
    pub at_ms: i64,
    /// Report revision reviewed.
    pub revision: u32,
    /// Whether the review accepted (`true`) or requested revisions (`false`).
    pub accepted: bool,
    /// Optional reviewer feedback note.
    pub note: Option<String>,
}

/// Gate verdict checkpoint recorded during episode replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateSyncPoint {
    /// Event sequence number of the `task.gated` record.
    pub event_seq: i64,
    /// Event timestamp in Unix epoch milliseconds.
    pub at_ms: i64,
    /// Report revision tested by the gate.
    pub revision: u32,
    /// Integrator gate verdict.
    pub verdict: GateVerdict,
    /// Verdict responsibility class (`code`, `infrastructure`, `superseded`).
    pub class: Option<GateVerdictClass>,
    /// Baseline commit SHA used by the gate.
    pub base: Option<String>,
    /// Candidate commit SHA tested by the gate.
    pub candidate: Option<String>,
    /// Optional verdict explanation note.
    pub note: Option<String>,
}

/// Ordered control record timeline entry on an episode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpisodeStage {
    /// Control event sequence number.
    pub event_seq: i64,
    /// Event timestamp in Unix epoch milliseconds.
    pub at_ms: i64,
    /// Strong kind discriminant of the control record.
    pub kind: ControlRecordKind,
}

pub(super) const EPISODE_KIND: &str = "task.episode";

/// Which earlier task a [`TaskEpisode`](super::TaskEpisode) continues, reissues, or reassigns from:
/// the episode's three mutually exclusive predecessor lineage fields read once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpisodePredecessor {
    /// Re-issued in place of undelivered task `of`.
    Reissue {
        /// Original task ID that was re-issued.
        of: i64,
    },
    /// Delivered work of task `of` taken over by a fresh per-task worker.
    Reassign {
        /// Original task ID that was reassigned.
        of: i64,
    },
    /// Continues the work of overrun task `of` on the same objective.
    Continuation {
        /// Prior task ID whose work this episode continues.
        of: i64,
    },
}

impl EpisodePredecessor {
    /// The predecessor task identifier.
    #[must_use]
    pub const fn of(self) -> i64 {
        match self {
            Self::Reissue { of } | Self::Reassign { of } | Self::Continuation { of } => of,
        }
    }

    /// Map a parsed [`TaskOrigin`] to its episode predecessor (`New` and
    /// `Duplicate` have no sequential predecessor on [`TaskEpisode`](super::TaskEpisode)).
    #[must_use]
    pub const fn from_task_origin(origin: TaskOrigin) -> Option<Self> {
        match origin {
            TaskOrigin::New | TaskOrigin::Duplicate { .. } => None,
            TaskOrigin::Reissue { of } => Some(Self::Reissue { of }),
            TaskOrigin::Reassign { of } => Some(Self::Reassign { of }),
            TaskOrigin::Continuation { of } => Some(Self::Continuation { of }),
        }
    }
}

/// Objective index and optional scenario targeted by an objective episode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EpisodeObjective<'a> {
    /// Numeric objective index within the mission.
    pub index: i32,
    /// Scenario path/name targeted for this objective, if specified.
    pub scenario: Option<&'a str>,
}

/// Preset routing attribution state read from `preset_id`, `first_preset_id`,
/// and `reroutes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpisodeRouting<'a> {
    /// Assigned without the grading preset catalog and never rerouted.
    Unrouted,
    /// Routed through the grading preset catalog (`first_preset_id` recorded).
    Routed {
        /// Currently attributed preset identifier.
        current: &'a str,
        /// Initial preset identifier first assigned to the episode.
        first: &'a str,
        /// Number of `task.rerouted` step-up transitions observed.
        reroutes: u32,
    },
}

impl<'a> EpisodeRouting<'a> {
    /// Currently attributed preset identifier, if routed.
    #[must_use]
    pub const fn current(self) -> Option<&'a str> {
        match self {
            Self::Unrouted => None,
            Self::Routed { current, .. } => Some(current),
        }
    }

    /// Initial preset identifier first assigned, if routed.
    #[must_use]
    pub const fn first(self) -> Option<&'a str> {
        match self {
            Self::Unrouted => None,
            Self::Routed { first, .. } => Some(first),
        }
    }

    /// Count of `task.rerouted` step-up transitions observed.
    #[must_use]
    pub const fn reroutes(self) -> u32 {
        match self {
            Self::Unrouted => 0,
            Self::Routed { reroutes, .. } => reroutes,
        }
    }
}

/// Non-terminal lifecycle states permitted while [`EpisodeOutcome::InFlight`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InFlightState {
    /// Assigned, waiting for first delivery (`task.assigned`).
    Assigned,
    /// Delivered to worker (`task.delivered`).
    Delivered,
    /// Worker completion report submitted (`task.reported`).
    Reported,
    /// Sent back by reviewer or gate for rework (`task.reviewed` / `task.gated`).
    Revise,
    /// Accepted by reviewer on a gated mission, awaiting gate judging.
    Accepted,
    /// Passed gate, waiting to land onto the mission's target branch.
    Landing,
}

impl InFlightState {
    /// Underlying [`TaskState`].
    #[must_use]
    pub const fn as_task_state(self) -> TaskState {
        match self {
            Self::Assigned => TaskState::Assigned,
            Self::Delivered => TaskState::Delivered,
            Self::Reported => TaskState::Reported,
            Self::Revise => TaskState::Revise,
            Self::Accepted => TaskState::Accepted,
            Self::Landing => TaskState::Landing,
        }
    }

    /// Convert a [`TaskState`] if it represents an in-flight task.
    #[must_use]
    pub const fn from_task_state(state: TaskState) -> Option<Self> {
        match state {
            TaskState::Assigned => Some(Self::Assigned),
            TaskState::Delivered => Some(Self::Delivered),
            TaskState::Reported => Some(Self::Reported),
            TaskState::Revise => Some(Self::Revise),
            TaskState::Accepted => Some(Self::Accepted),
            TaskState::Landing => Some(Self::Landing),
            TaskState::Landed | TaskState::Cancelled => None,
        }
    }
}
