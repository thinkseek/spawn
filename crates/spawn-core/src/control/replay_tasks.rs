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

/// Whether a `task.gated` `rejected` verdict is a landing, verifier, or
/// broken-base infrastructure refusal rather than an agent code-quality defect.
#[must_use]
pub fn is_gate_infra_refusal(
    refusal_kind: Option<&str>,
    reason: Option<&str>,
    note: Option<&str>,
) -> bool {
    if refusal_kind == Some("landing_infra") {
        return true;
    }
    [reason, note].into_iter().flatten().any(|text| {
        let r = text.trim_start();
        r.starts_with("verify_chain refused")
            || r.starts_with("verify_chain: ")
            || r.starts_with("graft quarantine rejected")
            || r.starts_with("base does not build")
    })
}

/// Whether a rejected `task.reviewed` record is a non-quality protocol/handoff
/// refusal (`quality: false`, or `remote-report-refused` with `quality` omitted/null).
#[must_use]
pub fn is_non_quality_review(quality: Option<bool>, by: Option<&str>) -> bool {
    quality == Some(false) || (quality.is_none() && by == Some("remote-report-refused"))
}

fn stage(ep: &mut TaskEpisode, seq: i64, at_ms: i64, kind: ControlRecordKind) {
    ep.stages.push(EpisodeStage {
        event_seq: seq,
        at_ms,
        kind,
    });
}

impl ReplayState {
    fn on_episode(
        &mut self,
        id: i64,
        seq: i64,
        at_ms: i64,
        kind: ControlRecordKind,
        f: impl FnOnce(&mut TaskEpisode),
    ) {
        if let Some(ep) = self.episodes.get_mut(&id) {
            f(ep);
            ep.updated_at_ms = at_ms;
            stage(ep, seq, at_ms, kind);
        }
    }

    fn close_on_episode(
        &mut self,
        id: i64,
        seq: i64,
        at_ms: i64,
        kind: ControlRecordKind,
        closure: EpisodeClosure<'_>,
    ) {
        if let Some(ep) = self.episodes.get_mut(&id) {
            match closure {
                EpisodeClosure::Aborted { reason } => ep.review_note = reason.map(str::to_string),
                EpisodeClosure::OverBudget { reason } => ep.review_note = Some(reason.to_string()),
                _ => {}
            }
            close_episode(ep, seq, at_ms, closure);
            stage(ep, seq, at_ms, kind);
        }
    }

    pub(super) fn on_task_delivered(&mut self, seq: i64, at_ms: i64, r: &TaskDeliveredRecord) {
        self.on_episode(r.id, seq, at_ms, ControlRecordKind::TaskDelivered, |ep| {
            ep.state = TaskState::Delivered;
            ep.deliveries += 1;
            ep.last_command_id = r.command_id;
            ep.last_remote_job.clone_from(&r.remote_job);
            let first = ep.first_delivered_at_ms().unwrap_or(at_ms);
            ep.first_delivered_at_ms = Some(first);
            ep.delivered_at_ms = Some(at_ms);
        });
    }

    pub(super) fn on_task_reported(&mut self, seq: i64, at_ms: i64, r: &TaskReportedRecord) {
        self.on_episode(r.id, seq, at_ms, ControlRecordKind::TaskReported, |ep| {
            ep.state = TaskState::Reported;
            ep.reports += 1;
            ep.last_report = Some(r.report.clone());
            ep.last_report_commit.clone_from(&r.commit);
        });
    }

    pub(super) fn on_task_reviewed(&mut self, seq: i64, at_ms: i64, r: &TaskReviewedRecord) {
        let Some(ep) = self.episodes.get_mut(&r.id) else {
            return;
        };
        stage(ep, seq, at_ms, ControlRecordKind::TaskReviewed);
        if r.revision.is_some_and(|expected| ep.rework != expected) {
            return;
        }
        ep.review_sync_points.push(ReviewSyncPoint {
            event_seq: seq,
            at_ms,
            revision: ep.rework,
            accepted: r.accepted,
            note: r.note.clone(),
        });
        ep.updated_at_ms = at_ms;
        if r.accepted {
            if self.missions.get(&ep.mission_id).is_some_and(|m| m.gated) {
                ep.state = TaskState::Accepted;
            } else {
                close_episode(ep, seq, at_ms, EpisodeClosure::Accepted);
            }
        } else {
            ep.state = TaskState::Revise;
            ep.review_note.clone_from(&r.note);
            ep.rework += 1;
            if !is_non_quality_review(r.quality, r.by.as_deref()) {
                ep.quality_rejections += 1;
            }
        }
    }

    pub(super) fn on_task_rerouted(&mut self, seq: i64, at_ms: i64, r: &TaskReroutedRecord) {
        self.on_episode(r.id, seq, at_ms, ControlRecordKind::TaskRerouted, |ep| {
            ep.preset_id = Some(r.preset_id.clone());
            ep.model.clone_from(&r.model);
            ep.reroutes += 1;
        });
    }

    pub(super) fn on_task_restarted(&mut self, seq: i64, at_ms: i64, r: &TaskRestartedRecord) {
        self.on_episode(r.task, seq, at_ms, ControlRecordKind::TaskRestarted, |ep| {
            if let Some(next_state) = r.reset_state(i64::from(ep.revisions())) {
                ep.state = next_state;
            }
            ep.restarts += 1;
        });
    }

    pub(super) fn on_task_stolen(&mut self, seq: i64, at_ms: i64, r: &TaskStolenRecord) {
        self.on_episode(r.id, seq, at_ms, ControlRecordKind::TaskStolen, |ep| {
            ep.session_id.clone_from(&r.to_session);
            ep.agent_id.clone_from(&r.to_agent);
            ep.steals += 1;
        });
    }

    pub(super) fn on_task_gated(&mut self, seq: i64, at_ms: i64, r: &TaskGatedRecord) {
        let Some(ep) = self.episodes.get_mut(&r.id) else {
            return;
        };
        stage(ep, seq, at_ms, ControlRecordKind::TaskGated);
        if r.revision.is_some_and(|expected| ep.rework != expected) {
            return;
        }
        let Ok(outcome) = r.outcome() else {
            return;
        };
        let accept_mode = self
            .missions
            .get(&ep.mission_id)
            .map_or(AcceptMode::Review, |m| m.accept);
        ep.gate_verdicts.push(GateSyncPoint {
            event_seq: seq,
            at_ms,
            revision: ep.rework,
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
        apply_gate_verdict(ep, outcome, accept_mode, r);
    }

    pub(super) fn on_task_landed(&mut self, seq: i64, at_ms: i64, task_id: i64) {
        self.close_on_episode(
            task_id,
            seq,
            at_ms,
            ControlRecordKind::TaskLanded,
            EpisodeClosure::Landed,
        );
    }

    pub(super) fn on_task_aborted(&mut self, seq: i64, at_ms: i64, r: &TaskAbortedRecord) {
        self.close_on_episode(
            r.id,
            seq,
            at_ms,
            ControlRecordKind::TaskAborted,
            EpisodeClosure::Aborted {
                reason: r.reason.as_deref(),
            },
        );
    }

    pub(super) fn on_task_over_budget(&mut self, seq: i64, at_ms: i64, r: &TaskOverBudgetRecord) {
        self.close_on_episode(
            r.id,
            seq,
            at_ms,
            ControlRecordKind::TaskOverBudget,
            EpisodeClosure::OverBudget { reason: &r.reason },
        );
    }

    pub(super) fn on_task_cancelled(&mut self, seq: i64, at_ms: i64, r: &TaskCancelledRecord) {
        let (by, reason) = (r.by.as_deref(), r.reason.as_deref());
        let closure = if r.yielded == Some(true) {
            EpisodeClosure::Rejected { by, reason }
        } else {
            EpisodeClosure::Cancelled { by, reason }
        };
        self.close_on_episode(r.id, seq, at_ms, ControlRecordKind::TaskCancelled, closure);
    }
}

fn apply_gate_verdict(
    ep: &mut TaskEpisode,
    outcome: GateOutcome<'_>,
    accept_mode: AcceptMode,
    record: &TaskGatedRecord,
) {
    match outcome {
        GateOutcome::Accepted { candidate, metric } => {
            ep.state = TaskState::Landing;
            ep.candidate = candidate.map(str::to_string);
            if let Some(metric) = metric {
                ep.metric = Some(metric.to_string());
            }
        }
        GateOutcome::Rejected { note }
        | GateOutcome::Conflict { note }
        | GateOutcome::Incompatible { note } => {
            ep.state = TaskState::Revise;
            ep.candidate = None;
            ep.review_note = note.map(str::to_string);
            ep.rework += 1;
            if matches!(outcome, GateOutcome::Rejected { .. })
                && !is_gate_infra_refusal(
                    record.refusal_kind.as_deref(),
                    record.reason.as_deref(),
                    record.note.as_deref(),
                )
            {
                ep.quality_rejections += 1;
            }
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
