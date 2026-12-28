//! The replay's fold of a legacy import.

use serde_json::Value;

use crate::mission::TaskState;

use super::episode::TaskEpisode;
use super::episode_parts::EpisodeOutcome;
use super::episode_views::EpisodeClosedAt;
use super::legacy_records::{LegacyImportedRecord, LegacyTable};
use super::replay_state::{MissionMeta, MissionTrackState, ReplayState, ResidentTrackState};
use super::vocab::{AcceptMode, TaskKind};
use super::wire::GradeWire;

impl ReplayState {
    pub(super) fn on_legacy_imported(&mut self, seq: i64, at_ms: i64, r: &LegacyImportedRecord) {
        match r.table {
            LegacyTable::MissionMissions => self.import_legacy_mission(&r.row),
            LegacyTable::MissionResidents => self.import_legacy_resident(&r.row),
            LegacyTable::MissionTasks => self.import_legacy_task(seq, at_ms, &r.row),
        }
    }

    fn import_legacy_mission(&mut self, row: &Value) {
        let Some(id) = row.get("id").and_then(Value::as_i64) else {
            return;
        };
        let state = match row.get("state").and_then(Value::as_str) {
            Some("active") => MissionTrackState::Active,
            Some("done") => MissionTrackState::Done,
            Some("dropped") => MissionTrackState::Dropped,
            _ => MissionTrackState::Open,
        };
        let accept = match row.get("accept").and_then(Value::as_str) {
            Some("gate") => AcceptMode::Gate,
            _ => AcceptMode::Review,
        };
        self.missions.insert(
            id,
            MissionMeta {
                gated: row.get("gate").is_some_and(|g| !g.is_null()),
                accept,
                state,
            },
        );
    }

    fn import_legacy_resident(&mut self, row: &Value) {
        let Some(agent_id) = row.get("agent_id").and_then(Value::as_str) else {
            return;
        };
        let st = match row.get("state").and_then(Value::as_str) {
            Some("approved") => ResidentTrackState::Approved,
            Some("retired") => ResidentTrackState::Retired,
            _ => ResidentTrackState::Proposed,
        };
        self.residents.insert(agent_id.to_string(), st);
    }

    fn import_legacy_task(&mut self, seq: i64, at_ms: i64, row: &Value) {
        let Some(id) = row.get("id").and_then(Value::as_i64) else {
            return;
        };
        let Some(mission_id) = row.get("mission_id").and_then(Value::as_i64) else {
            return;
        };
        let state = legacy_opt_str(row, "state")
            .and_then(|s| s.parse::<TaskState>().ok())
            .unwrap_or(TaskState::Assigned);
        let gated = self.missions.get(&mission_id).is_some_and(|m| m.gated);
        let outcome = match state {
            TaskState::Landed => EpisodeOutcome::Landed,
            TaskState::Cancelled => EpisodeOutcome::Cancelled,
            TaskState::Accepted if !gated => EpisodeOutcome::Accepted,
            _ => EpisodeOutcome::InFlight,
        };
        let ep = build_legacy_episode(seq, at_ms, id, mission_id, state, outcome, row);
        self.episodes.insert(id, ep);
    }
}

fn legacy_opt_str(row: &Value, key: &str) -> Option<String> {
    row.get(key).and_then(Value::as_str).map(str::to_string)
}

fn legacy_opt_u32(row: &Value, key: &str) -> Option<u32> {
    row.get(key)
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
}

fn build_legacy_episode(
    seq: i64,
    at_ms: i64,
    id: i64,
    mission_id: i64,
    state: TaskState,
    outcome: EpisodeOutcome,
    row: &Value,
) -> TaskEpisode {
    let kind = match row.get("kind").and_then(Value::as_str) {
        Some("resident") => TaskKind::Resident,
        _ => TaskKind::Ephemeral,
    };
    let difficulty = row
        .get("difficulty")
        .and_then(Value::as_i64)
        .and_then(GradeWire::from_rank)
        .unwrap_or(GradeWire::L2);
    let preset_id = legacy_opt_str(row, "preset_id");
    let first_preset_id = legacy_opt_str(row, "first_preset_id").or_else(|| preset_id.clone());
    let updated_at_ms = row
        .get("updated_at_ms")
        .and_then(Value::as_i64)
        .unwrap_or(at_ms);
    let delivered_at_ms = row.get("delivered_at_ms").and_then(Value::as_i64);
    let last_report = legacy_opt_str(row, "report");
    let closed_at = (outcome != EpisodeOutcome::InFlight).then_some(EpisodeClosedAt {
        seq,
        at_ms: updated_at_ms,
    });
    TaskEpisode {
        task_id: id,
        mission_id,
        kind,
        agent_id: legacy_opt_str(row, "agent_id").unwrap_or_default(),
        session_id: legacy_opt_str(row, "session_id").unwrap_or_default(),
        brief: legacy_opt_str(row, "brief").unwrap_or_default(),
        created_by: legacy_opt_str(row, "created_by"),
        objective: row
            .get("objective")
            .and_then(Value::as_i64)
            .and_then(|n| i32::try_from(n).ok()),
        scenario: legacy_opt_str(row, "scenario"),
        model: legacy_opt_str(row, "model").unwrap_or_else(|| "default".to_string()),
        difficulty,
        preset_id,
        first_preset_id,
        engine: legacy_opt_str(row, "engine"),
        model_label: legacy_opt_str(row, "model_label"),
        pinned: row.get("pinned").and_then(Value::as_bool).unwrap_or(false),
        reissue_of: row.get("reissue_of").and_then(Value::as_i64),
        continues: row.get("continues").and_then(Value::as_i64),
        reassign_of: row.get("reassign_of").and_then(Value::as_i64),
        state,
        outcome,
        rework: legacy_opt_u32(row, "revisions").unwrap_or(0),
        quality_rejections: legacy_opt_u32(row, "quality_rejections").unwrap_or(0),
        reroutes: 0,
        restarts: 0,
        steals: 0,
        deliveries: u32::from(delivered_at_ms.is_some()),
        reports: u32::from(last_report.is_some()),
        last_command_id: row.get("command_id").and_then(Value::as_i64),
        last_remote_job: None,
        last_report,
        last_report_commit: None,
        review_note: legacy_opt_str(row, "review_note"),
        base: legacy_opt_str(row, "base"),
        candidate: legacy_opt_str(row, "candidate"),
        metric: legacy_opt_str(row, "metric"),
        last_gate_verdict: None,
        review_sync_points: Vec::new(),
        gate_verdicts: Vec::new(),
        terminal_by: None,
        terminal_reason: None,
        assigned_seq: seq,
        assigned_at_ms: row
            .get("created_at_ms")
            .and_then(Value::as_i64)
            .unwrap_or(at_ms),
        first_delivered_at_ms: delivered_at_ms,
        delivered_at_ms,
        closed_seq: closed_at.map(|c| c.seq),
        closed_at_ms: closed_at.map(|c| c.at_ms),
        updated_at_ms,
        stages: Vec::new(),
    }
}
