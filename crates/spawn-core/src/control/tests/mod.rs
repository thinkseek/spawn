#![cfg(test)]

use serde_json::{Value, json};

use crate::mission::TaskState;

use super::backup_drill_records::{ControllersDrillOutcome, DrillOutcome};
use super::episode::TaskEpisode;
use super::episode_parts::{
    EPISODE_KIND, EpisodeObjective, EpisodeOutcome, EpisodePredecessor, EpisodeRouting,
    EpisodeStage, GateSyncPoint, InFlightState,
};
use super::episode_views::{
    EpisodeClosedAt, EpisodeClosure, EpisodeDelivery, EpisodeGate, EpisodeLifecycle, EpisodeReport,
};
use super::error::{ControlRecordError, invariant_err};
use super::grading::{GradingRecord, GradingRecordKind};
use super::kind::ControlRecordKind;
use super::record::{CompatControlRecord, ControlRecord};
use super::replay::replay_task_episodes;
use super::task_assigned::TaskOrigin;
use super::task_gated::{GateOutcome, HostRetry, TaskGatedRecord};
use super::vocab::{GateVerdict, GateVerdictClass, TaskKind};
use super::wire::GradeWire;

mod checkpoint;
mod coord_records;
mod drills;
mod episode_parts;
mod episode_views;
mod episodes;
mod follow_up_records;
mod gate_verdicts;
mod records;
mod replay;
mod task_assigned;

fn parse_stream(entries: &[(i64, i64, Value)]) -> Vec<(i64, i64, ControlRecord)> {
    entries
        .iter()
        .map(|(s, t, v)| (*s, *t, ControlRecord::from_value(v).expect("parse")))
        .collect()
}

fn gated_mission_stream() -> Vec<(i64, i64, ControlRecord)> {
    parse_stream(&[
        (
            1,
            200,
            json!({"type": "mission.added", "id": 2, "text": "gated", "sources": ["/tmp/r"]}),
        ),
        (
            2,
            210,
            json!({"type": "mission.configured", "id": 2, "gate": "/tmp/g.sh", "accept": "gate"}),
        ),
        (
            3,
            220,
            json!({"type": "resident.proposed", "name": "w1", "charter": "c", "pool": "p"}),
        ),
        (4, 225, json!({"type": "resident.approved", "name": "w1"})),
        (
            5,
            230,
            json!({"type": "resident.proposed", "name": "w2", "charter": "c", "pool": "p"}),
        ),
        (6, 235, json!({"type": "resident.approved", "name": "w2"})),
        (
            7,
            240,
            json!({"type": "task.assigned", "id": 20, "mission_id": 2, "kind": "resident", "agent_id": "agent_resident_w1", "session_id": "session_resident_w1", "brief": "gated task", "created_by": "spawn-integrate", "objective": 5}),
        ),
        (
            8,
            250,
            json!({"type": "task.stolen", "id": 20, "from_session": "session_resident_w1", "from_agent": "agent_resident_w1", "to_session": "session_resident_w2", "to_agent": "agent_resident_w2", "pool": "p", "by": "spawn-dispatch"}),
        ),
        (
            9,
            260,
            json!({"type": "task.delivered", "id": 20, "command_id": 3}),
        ),
        (
            10,
            270,
            json!({"type": "task.reported", "id": 20, "report": "g0", "commit": "c0"}),
        ),
        (
            11,
            280,
            json!({"type": "task.gated", "id": 20, "verdict": "host_fault", "revision": 0, "base": "b0"}),
        ),
        (
            12,
            290,
            json!({"type": "task.gated", "id": 20, "verdict": "rejected", "revision": 0, "note": "fail"}),
        ),
        (
            13,
            300,
            json!({"type": "task.delivered", "id": 20, "command_id": 4}),
        ),
        (
            14,
            310,
            json!({"type": "task.reported", "id": 20, "report": "g1", "commit": "c1"}),
        ),
        (
            15,
            320,
            json!({"type": "task.gated", "id": 20, "verdict": "conflict", "revision": 1, "note": "rebase"}),
        ),
        (
            16,
            330,
            json!({"type": "task.delivered", "id": 20, "command_id": 5}),
        ),
        (
            17,
            340,
            json!({"type": "task.reported", "id": 20, "report": "g2", "commit": "c2"}),
        ),
        (
            18,
            350,
            json!({"type": "task.gated", "id": 20, "verdict": "accepted", "revision": 2, "base": "b0", "candidate": "c2"}),
        ),
        (
            19,
            360,
            json!({"type": "task.landed", "id": 20, "from": "b0", "to": "b1"}),
        ),
    ])
}

/// A `task.gated` record, parsed loosely (as replay reads the log).
fn gated(value: Value) -> TaskGatedRecord {
    let mut value = value;
    value["type"] = json!("task.gated");
    match ControlRecord::from_value(&value).expect("parse") {
        ControlRecord::TaskGated(record) => *record,
        other => panic!("not task.gated: {other:?}"),
    }
}

fn base_episode() -> TaskEpisode {
    TaskEpisode {
        task_id: 1,
        mission_id: 1,
        kind: TaskKind::Ephemeral,
        agent_id: "agent_a".to_string(),
        session_id: "session_a".to_string(),
        brief: "task brief".to_string(),
        created_by: None,
        objective: None,
        scenario: None,
        model: "default".to_string(),
        difficulty: GradeWire::L2,
        preset_id: None,
        first_preset_id: None,
        engine: None,
        model_label: None,
        pinned: false,
        reissue_of: None,
        continues: None,
        reassign_of: None,
        state: TaskState::Assigned,
        outcome: EpisodeOutcome::InFlight,
        rework: 0,
        quality_rejections: 0,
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
        assigned_seq: 1,
        assigned_at_ms: 100,
        delivered_at_ms: None,
        closed_seq: None,
        closed_at_ms: None,
        updated_at_ms: 100,
        stages: vec![EpisodeStage {
            event_seq: 1,
            at_ms: 100,
            kind: ControlRecordKind::TaskAssigned,
        }],
    }
}

fn assert_episode_err<T: std::fmt::Debug>(result: Result<T, ControlRecordError>, snippet: &str) {
    let err = result.expect_err(snippet);
    assert_eq!(
        err,
        invariant_err(
            EPISODE_KIND,
            match &err {
                ControlRecordError::Invariant { message, .. } => message.clone(),
                other => panic!("expected Invariant error, got {other:?}"),
            }
        )
    );
    assert!(err.to_string().contains(snippet), "{err} ~ {snippet}");
}
