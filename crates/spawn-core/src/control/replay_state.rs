//! The replay's state per mission, resident and task, and the closure rules
//! it applies.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::mission::TaskState;

use super::episode::TaskEpisode;
use super::episode_views::EpisodeClosure;
use super::vocab::AcceptMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum MissionTrackState {
    Open,
    Active,
    Done,
    Dropped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MissionMeta {
    pub(super) gated: bool,
    pub(super) accept: AcceptMode,
    pub(super) state: MissionTrackState,
}

impl Default for MissionMeta {
    fn default() -> Self {
        Self {
            gated: false,
            accept: AcceptMode::Review,
            state: MissionTrackState::Open,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ResidentTrackState {
    Proposed,
    Approved,
    Retired,
}

/// The replay's fold of the control stream so far: each mission's and
/// resident's state as the closure rules read it, and each task's episode.
/// Built by [`ReplayState::apply`] record by record (what
/// [`replay_task_episodes`](super::replay_task_episodes) does from empty),
/// it can be saved after any record ([`ReplayState::checkpoint`]) and
/// continued from there ([`ReplayState::resume`]) with the same result as
/// folding the whole stream.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayState {
    /// The highest record seq folded; 0 before any.
    pub(super) through_seq: i64,
    pub(super) missions: BTreeMap<i64, MissionMeta>,
    pub(super) residents: BTreeMap<String, ResidentTrackState>,
    pub(super) episodes: BTreeMap<i64, TaskEpisode>,
}

pub(super) fn close_episode(
    ep: &mut TaskEpisode,
    seq: i64,
    at_ms: i64,
    closure: EpisodeClosure<'_>,
) {
    ep.state = closure.task_state();
    ep.outcome = closure.outcome();
    match closure {
        EpisodeClosure::Landed | EpisodeClosure::Accepted => {}
        EpisodeClosure::Rejected { by, reason } | EpisodeClosure::Cancelled { by, reason } => {
            if ep.terminal_by.is_none() {
                ep.terminal_by = by.map(str::to_string);
            }
            if ep.terminal_reason.is_none() {
                ep.terminal_reason = reason.map(str::to_string);
            }
        }
        EpisodeClosure::Aborted { reason } => {
            ep.terminal_reason = reason.map(str::to_string);
        }
        EpisodeClosure::OverBudget { reason } => {
            ep.terminal_reason = Some(reason.to_string());
        }
    }
    ep.updated_at_ms = at_ms;
    ep.closed_seq.get_or_insert(seq);
    ep.closed_at_ms.get_or_insert(at_ms);
}

/// Closure rule matching SQL `spawn_task_may_continue` (`schema.sql`).
pub(super) const fn task_may_continue(
    state: TaskState,
    mission: MissionMeta,
    resident: Option<ResidentTrackState>,
) -> bool {
    let resident_retired = matches!(resident, Some(ResidentTrackState::Retired));
    let mission_open = matches!(
        mission.state,
        MissionTrackState::Open | MissionTrackState::Active
    );
    match state {
        TaskState::Cancelled | TaskState::Landed => true,
        TaskState::Accepted if !mission.gated => true,
        _ if mission_open && !resident_retired => true,
        TaskState::Accepted | TaskState::Landing
            if mission.gated && !matches!(mission.state, MissionTrackState::Dropped) =>
        {
            true
        }
        TaskState::Delivered | TaskState::Reported
            if mission.gated
                && matches!(mission.state, MissionTrackState::Done)
                && !resident_retired =>
        {
            true
        }
        _ => false,
    }
}
