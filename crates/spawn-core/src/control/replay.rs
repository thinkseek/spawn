//! Pure RSI episode replay ([`replay_task_episodes`]): records folded in
//! order into task episodes.

use crate::mission::TaskState;

use super::episode::TaskEpisode;
use super::episode_parts::{EpisodeOutcome, EpisodeStage};
use super::episode_views::EpisodeClosure;
use super::kind::ControlRecordKind;
use super::mission_records::MissionClosedRecord;
use super::record::ControlRecord;
use super::replay_state::{
    MissionMeta, MissionTrackState, ReplayState, ResidentTrackState, close_episode,
    task_may_continue,
};
use super::task_assigned::TaskAssignedRecord;
use super::vocab::{AcceptMode, MissionCloseState};
use super::wire::GradeWire;

/// Replay an ordered slice of `(event_seq, recorded_at_ms, ControlRecord)`
/// entries into deterministic [`TaskEpisode`] projections matching SQL
/// `spawn_control_apply` & `spawn_task_spans`.
pub fn replay_task_episodes(records: &[(i64, i64, ControlRecord)]) -> Vec<TaskEpisode> {
    let mut state = ReplayState::default();
    state.apply_all(records);
    state.into_episodes()
}

impl ReplayState {
    /// Fold `records`, `(event_seq, recorded_at_ms, record)` in stream
    /// order, one by one ([`Self::apply`]).
    pub fn apply_all(&mut self, records: &[(i64, i64, ControlRecord)]) {
        for (seq, at_ms, record) in records {
            self.apply(*seq, *at_ms, record);
        }
    }

    /// The episodes folded so far, ordered by assignment (`assigned_seq`,
    /// then task id).
    pub fn into_episodes(self) -> Vec<TaskEpisode> {
        let mut out: Vec<TaskEpisode> = self.episodes.into_values().collect();
        out.sort_by_key(|ep| (ep.assigned_seq, ep.task_id));
        out
    }

    /// Fold one record, the one at `seq` recorded at `at_ms`, as SQL
    /// `spawn_control_apply` folds it into the task tables.
    pub fn apply(&mut self, seq: i64, at_ms: i64, record: &ControlRecord) {
        self.through_seq = self.through_seq.max(seq);
        match record {
            ControlRecord::MissionAdded(r) => {
                self.missions.insert(r.id, MissionMeta::default());
            }
            ControlRecord::MissionConfigured(r) => {
                let meta = self.missions.entry(r.id).or_default();
                meta.gated = r.gate.is_some();
                meta.accept = r.accept.unwrap_or(AcceptMode::Review);
            }
            ControlRecord::MissionClosed(r) => self.on_mission_closed(seq, at_ms, r),
            ControlRecord::ResidentProposed(r) => {
                self.residents
                    .entry(format!("agent_resident_{}", r.name))
                    .or_insert(ResidentTrackState::Proposed);
            }
            ControlRecord::ResidentApproved(r) => {
                self.residents.insert(
                    format!("agent_resident_{}", r.name),
                    ResidentTrackState::Approved,
                );
            }
            ControlRecord::ResidentRetired(r) => self.on_resident_retired(seq, at_ms, &r.name),
            ControlRecord::TaskAssigned(r) => self.on_task_assigned(seq, at_ms, r),
            ControlRecord::TaskDelivered(r) => self.on_task_delivered(seq, at_ms, r),
            ControlRecord::TaskReported(r) => self.on_task_reported(seq, at_ms, r),
            ControlRecord::TaskReviewed(r) => self.on_task_reviewed(seq, at_ms, r),
            ControlRecord::TaskRerouted(r) => self.on_task_rerouted(seq, at_ms, r),
            ControlRecord::TaskRestarted(r) => self.on_task_restarted(seq, at_ms, r),
            ControlRecord::TaskStolen(r) => self.on_task_stolen(seq, at_ms, r),
            ControlRecord::TaskGated(r) => self.on_task_gated(seq, at_ms, r),
            ControlRecord::TaskLanded(r) => self.on_task_landed(seq, at_ms, r.id),
            ControlRecord::TaskAborted(r) => self.on_task_aborted(seq, at_ms, r),
            ControlRecord::TaskOverBudget(r) => self.on_task_over_budget(seq, at_ms, r),
            ControlRecord::TaskCancelled(r) => self.on_task_cancelled(seq, at_ms, r),
            ControlRecord::TaskReportUnfinished(r) => {
                self.record_stage(r.id, seq, at_ms, record.kind());
            }
            ControlRecord::TaskForkFailed(r) => self.record_stage(r.id, seq, at_ms, record.kind()),
            ControlRecord::TaskShadowGated(r) => self.record_stage(r.id, seq, at_ms, record.kind()),
            ControlRecord::TaskHeld(r) => self.record_stage(r.id, seq, at_ms, record.kind()),
            ControlRecord::TaskReleased(r) => self.record_stage(r.id, seq, at_ms, record.kind()),
            ControlRecord::LegacyImported(r) => self.on_legacy_imported(seq, at_ms, r),
            // A contract or a drift is a stage of its task, as SQL's
            // `spawn_task_stages` lists every task record, and moves nothing
            // else, its `updated_at_ms` included: both fold into the
            // `coord_*` tables, never into `mission_tasks`. A decision names
            // no task.
            ControlRecord::TaskContracted(r) => self.push_stage(r.id, seq, at_ms, record.kind()),
            ControlRecord::TaskDrifted(r) => self.push_stage(r.id, seq, at_ms, record.kind()),
            // Follow-up ledger records (`follow_up.set/cancelled/told`) fold
            // into `spawn_follow_ups` in SQL; the pure task-episode replay
            // keeps no follow-up state, so they intentionally take the
            // wildcard no-op below, like the other non-episode records.
            _ => {}
        }
    }

    /// A stage of task `task_id` that moves it: its `updated_at_ms` too.
    fn record_stage(&mut self, task_id: i64, seq: i64, at_ms: i64, kind: ControlRecordKind) {
        if let Some(ep) = self.episodes.get_mut(&task_id) {
            ep.updated_at_ms = at_ms;
        }
        self.push_stage(task_id, seq, at_ms, kind);
    }

    /// A stage of task `task_id`, and nothing else.
    fn push_stage(&mut self, task_id: i64, seq: i64, at_ms: i64, kind: ControlRecordKind) {
        if let Some(ep) = self.episodes.get_mut(&task_id) {
            ep.stages.push(EpisodeStage {
                event_seq: seq,
                at_ms,
                kind,
            });
        }
    }

    fn on_mission_closed(&mut self, seq: i64, at_ms: i64, r: &MissionClosedRecord) {
        let meta = self.missions.entry(r.id).or_default();
        meta.state = match r.state {
            MissionCloseState::Done => MissionTrackState::Done,
            MissionCloseState::Dropped => MissionTrackState::Dropped,
        };
        let meta_copy = *meta;
        for ep in self.episodes.values_mut() {
            if ep.mission_id != r.id {
                continue;
            }
            let resident = self.residents.get(&ep.agent_id).copied();
            if !task_may_continue(ep.state, meta_copy, resident) && ep.state != TaskState::Cancelled
            {
                close_episode(
                    ep,
                    seq,
                    at_ms,
                    EpisodeClosure::Cancelled {
                        by: None,
                        reason: None,
                    },
                );
            }
        }
    }

    fn on_resident_retired(&mut self, seq: i64, at_ms: i64, name: &str) {
        let agent_id = format!("agent_resident_{name}");
        self.residents
            .insert(agent_id.clone(), ResidentTrackState::Retired);
        for ep in self.episodes.values_mut() {
            if ep.agent_id != agent_id {
                continue;
            }
            let meta = self
                .missions
                .get(&ep.mission_id)
                .copied()
                .unwrap_or_default();
            if !task_may_continue(ep.state, meta, Some(ResidentTrackState::Retired))
                && ep.state != TaskState::Cancelled
            {
                close_episode(
                    ep,
                    seq,
                    at_ms,
                    EpisodeClosure::Cancelled {
                        by: None,
                        reason: None,
                    },
                );
            }
        }
    }

    fn on_task_assigned(&mut self, seq: i64, at_ms: i64, r: &TaskAssignedRecord) {
        let meta = self.missions.entry(r.mission_id).or_default();
        if meta.state == MissionTrackState::Open {
            meta.state = MissionTrackState::Active;
        }
        let first_preset_id = r.first_preset_id.clone().or_else(|| r.preset_id.clone());
        let ep = TaskEpisode {
            task_id: r.id,
            mission_id: r.mission_id,
            kind: r.kind,
            agent_id: r.agent_id.clone(),
            session_id: r.session_id.clone(),
            brief: r.brief.clone(),
            created_by: r.created_by.clone(),
            objective: r.objective,
            scenario: r.scenario.clone(),
            model: r.model.clone().unwrap_or_else(|| "default".to_string()),
            difficulty: r.difficulty.unwrap_or(GradeWire::L2),
            preset_id: r.preset_id.clone(),
            first_preset_id,
            engine: r.engine.clone(),
            model_label: r.model_label.clone(),
            pinned: r.pinned.unwrap_or(false),
            reissue_of: r.reissue_of,
            continues: r.continues,
            reassign_of: r.reassign_of,
            state: TaskState::Assigned,
            outcome: EpisodeOutcome::InFlight,
            rework: 0,
            quality_rejections: r.quality_rejections.unwrap_or(0),
            reroutes: 0,
            restarts: 0,
            steals: 0,
            deliveries: 0,
            reports: 0,
            last_command_id: None,
            last_remote_job: None,
            last_report: None,
            last_report_commit: None,
            review_note: None,
            base: None,
            candidate: None,
            metric: None,
            last_gate_verdict: None,
            review_sync_points: Vec::new(),
            gate_verdicts: Vec::new(),
            terminal_by: None,
            terminal_reason: None,
            assigned_seq: seq,
            assigned_at_ms: at_ms,
            delivered_at_ms: None,
            closed_seq: None,
            closed_at_ms: None,
            updated_at_ms: at_ms,
            stages: vec![EpisodeStage {
                event_seq: seq,
                at_ms,
                kind: ControlRecordKind::TaskAssigned,
            }],
        };
        self.episodes.insert(r.id, ep);
    }
}
