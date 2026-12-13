//! The replay's fold of task records after assignment.

use crate::mission::TaskState;

use super::episode::TaskEpisode;
use super::episode_parts::{EpisodeStage, GateSyncPoint, ReviewSyncPoint};
use super::episode_views::EpisodeClosure;
use super::kind::ControlRecordKind;
use super::replay_state::{ReplayState, close_episode};
use super::task_gated::{GateOutcome, TaskGatedRecord};
use super::task_records::{
    TaskAbortedRecord, TaskCancelledRecord, TaskDeliveredRecord, TaskOverBudgetRecord,
    TaskReroutedRecord, TaskRestartedRecord, TaskReviewedRecord, TaskStolenRecord,
};
use super::task_reported::TaskReportedRecord;
use super::vocab::AcceptMode;

impl ReplayState {
    pub(super) fn on_task_delivered(&mut self, seq: i64, at_ms: i64, r: &TaskDeliveredRecord) {
        if let Some(ep) = self.episodes.get_mut(&r.id) {
            ep.state = TaskState::Delivered;
            ep.deliveries += 1;
            // The latest delivery is one of the two: a command here, or a
            // remote agent job.
            ep.last_command_id = r.command_id;
            ep.last_remote_job.clone_from(&r.remote_job);
            ep.delivered_at_ms = Some(at_ms);
            ep.updated_at_ms = at_ms;
            ep.stages.push(EpisodeStage {
                event_seq: seq,
                at_ms,
                kind: ControlRecordKind::TaskDelivered,
            });
        }
    }

    pub(super) fn on_task_reported(&mut self, seq: i64, at_ms: i64, r: &TaskReportedRecord) {
        if let Some(ep) = self.episodes.get_mut(&r.id) {
            ep.state = TaskState::Reported;
            ep.reports += 1;
            ep.last_report = Some(r.report.clone());
            ep.last_report_commit.clone_from(&r.commit);
            ep.updated_at_ms = at_ms;
            ep.stages.push(EpisodeStage {
                event_seq: seq,
                at_ms,
                kind: ControlRecordKind::TaskReported,
            });
        }
    }

    pub(super) fn on_task_reviewed(&mut self, seq: i64, at_ms: i64, r: &TaskReviewedRecord) {
        let Some(ep) = self.episodes.get_mut(&r.id) else {
            return;
        };
        ep.stages.push(EpisodeStage {
            event_seq: seq,
            at_ms,
            kind: ControlRecordKind::TaskReviewed,
        });
        if let Some(expected_rev) = r.revision
            && ep.rework != expected_rev
        {
            return;
        }
        let reviewed_revision = ep.rework;
        ep.review_sync_points.push(ReviewSyncPoint {
            event_seq: seq,
            at_ms,
            revision: reviewed_revision,
            accepted: r.accepted,
            note: r.note.clone(),
        });
        ep.updated_at_ms = at_ms;
        if r.accepted {
            let gated = self.missions.get(&ep.mission_id).is_some_and(|m| m.gated);
            if gated {
                ep.state = TaskState::Accepted;
            } else {
                close_episode(ep, seq, at_ms, EpisodeClosure::Accepted);
            }
        } else {
            ep.state = TaskState::Revise;
            ep.review_note.clone_from(&r.note);
            ep.rework += 1;
            if r.quality != Some(false) {
                ep.quality_rejections += 1;
            }
        }
    }

    pub(super) fn on_task_rerouted(&mut self, seq: i64, at_ms: i64, r: &TaskReroutedRecord) {
        if let Some(ep) = self.episodes.get_mut(&r.id) {
            ep.preset_id = Some(r.preset_id.clone());
            ep.model.clone_from(&r.model);
            ep.reroutes += 1;
            ep.updated_at_ms = at_ms;
            ep.stages.push(EpisodeStage {
                event_seq: seq,
                at_ms,
                kind: ControlRecordKind::TaskRerouted,
            });
        }
    }

    pub(super) fn on_task_restarted(&mut self, seq: i64, at_ms: i64, r: &TaskRestartedRecord) {
        if let Some(ep) = self.episodes.get_mut(&r.task) {
            if let Some(next_state) = r.reset_state(i64::from(ep.revisions())) {
                ep.state = next_state;
            }
            ep.restarts += 1;
            ep.updated_at_ms = at_ms;
            ep.stages.push(EpisodeStage {
                event_seq: seq,
                at_ms,
                kind: ControlRecordKind::TaskRestarted,
            });
        }
    }

    pub(super) fn on_task_stolen(&mut self, seq: i64, at_ms: i64, r: &TaskStolenRecord) {
        if let Some(ep) = self.episodes.get_mut(&r.id) {
            ep.session_id.clone_from(&r.to_session);
            ep.agent_id.clone_from(&r.to_agent);
            ep.steals += 1;
            ep.updated_at_ms = at_ms;
            ep.stages.push(EpisodeStage {
                event_seq: seq,
                at_ms,
                kind: ControlRecordKind::TaskStolen,
            });
        }
    }

    pub(super) fn on_task_gated(&mut self, seq: i64, at_ms: i64, r: &TaskGatedRecord) {
        let Some(ep) = self.episodes.get_mut(&r.id) else {
            return;
        };
        ep.stages.push(EpisodeStage {
            event_seq: seq,
            at_ms,
            kind: ControlRecordKind::TaskGated,
        });
        if let Some(expected_rev) = r.revision
            && ep.rework != expected_rev
        {
            return;
        }
        // A record the strict parser refuses (no writer made one) moves
        // nothing: it is a stage, never a verdict.
        let Ok(outcome) = r.outcome() else {
            return;
        };
        let accept_mode = self
            .missions
            .get(&ep.mission_id)
            .map_or(AcceptMode::Review, |m| m.accept);
        let judged_revision = ep.rework;
        ep.gate_verdicts.push(GateSyncPoint {
            event_seq: seq,
            at_ms,
            revision: judged_revision,
            verdict: outcome.verdict(),
            class: r.class,
            base: r.base.clone(),
            candidate: r.candidate.clone(),
            note: r.note.clone(),
        });
        if let Some(base) = &r.base {
            ep.base = Some(base.clone());
        }
        ep.last_gate_verdict = Some(outcome.verdict());
        ep.updated_at_ms = at_ms;
        apply_gate_verdict(ep, outcome, accept_mode);
    }

    pub(super) fn on_task_landed(&mut self, seq: i64, at_ms: i64, task_id: i64) {
        if let Some(ep) = self.episodes.get_mut(&task_id) {
            close_episode(ep, seq, at_ms, EpisodeClosure::Landed);
            ep.stages.push(EpisodeStage {
                event_seq: seq,
                at_ms,
                kind: ControlRecordKind::TaskLanded,
            });
        }
    }

    pub(super) fn on_task_aborted(&mut self, seq: i64, at_ms: i64, r: &TaskAbortedRecord) {
        if let Some(ep) = self.episodes.get_mut(&r.id) {
            ep.review_note.clone_from(&r.reason);
            close_episode(
                ep,
                seq,
                at_ms,
                EpisodeClosure::Aborted {
                    reason: r.reason.as_deref(),
                },
            );
            ep.stages.push(EpisodeStage {
                event_seq: seq,
                at_ms,
                kind: ControlRecordKind::TaskAborted,
            });
        }
    }

    pub(super) fn on_task_over_budget(&mut self, seq: i64, at_ms: i64, r: &TaskOverBudgetRecord) {
        if let Some(ep) = self.episodes.get_mut(&r.id) {
            ep.review_note = Some(r.reason.clone());
            close_episode(
                ep,
                seq,
                at_ms,
                EpisodeClosure::OverBudget { reason: &r.reason },
            );
            ep.stages.push(EpisodeStage {
                event_seq: seq,
                at_ms,
                kind: ControlRecordKind::TaskOverBudget,
            });
        }
    }

    pub(super) fn on_task_cancelled(&mut self, seq: i64, at_ms: i64, r: &TaskCancelledRecord) {
        if let Some(ep) = self.episodes.get_mut(&r.id) {
            let closure = if r.yielded == Some(true) {
                EpisodeClosure::Rejected {
                    by: r.by.as_deref(),
                    reason: r.reason.as_deref(),
                }
            } else {
                EpisodeClosure::Cancelled {
                    by: r.by.as_deref(),
                    reason: r.reason.as_deref(),
                }
            };
            close_episode(ep, seq, at_ms, closure);
            ep.stages.push(EpisodeStage {
                event_seq: seq,
                at_ms,
                kind: ControlRecordKind::TaskCancelled,
            });
        }
    }
}

fn apply_gate_verdict(ep: &mut TaskEpisode, outcome: GateOutcome<'_>, accept_mode: AcceptMode) {
    match outcome {
        GateOutcome::Accepted { candidate, metric } => {
            ep.state = TaskState::Landing;
            ep.candidate = candidate.map(str::to_string);
            if let Some(metric) = metric {
                ep.metric = Some(metric.to_string());
            }
        }
        GateOutcome::Rejected { note } => {
            ep.state = TaskState::Revise;
            ep.candidate = None;
            ep.review_note = note.map(str::to_string);
            ep.rework += 1;
            ep.quality_rejections += 1;
        }
        GateOutcome::Conflict { note } | GateOutcome::Incompatible { note } => {
            ep.state = TaskState::Revise;
            ep.candidate = None;
            ep.review_note = note.map(str::to_string);
            ep.rework += 1;
        }
        GateOutcome::Stale => {
            ep.state = match accept_mode {
                AcceptMode::Gate => TaskState::Reported,
                AcceptMode::Review => TaskState::Accepted,
            };
            ep.candidate = None;
        }
        GateOutcome::Aborted | GateOutcome::NoRoom { .. } | GateOutcome::HostFault { .. } => {}
    }
}
