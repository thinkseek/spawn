#![cfg(test)]

use serde_json::json;

use crate::mission::TaskState;

use super::{
    EpisodeOutcome, GateVerdict, GradeWire, gated_mission_stream, parse_stream,
    replay_task_episodes,
};

#[test]
fn replay_review_mission_tracks_sync_points_rework_reroutes_and_restart() {
    let stream = parse_stream(&[
        (
            1,
            100,
            json!({"type": "mission.added", "id": 1, "text": "review", "sources": []}),
        ),
        (
            2,
            110,
            json!({"type": "task.assigned", "id": 10, "mission_id": 1, "kind": "ephemeral", "agent_id": "agent_a", "session_id": "session_a", "brief": "task A", "model": "cheap", "created_by": "human", "difficulty": "l1", "preset_id": "cheap-l1"}),
        ),
        (
            3,
            120,
            json!({"type": "task.delivered", "id": 10, "command_id": 1}),
        ),
        (
            4,
            130,
            json!({"type": "task.reported", "id": 10, "report": "v0"}),
        ),
        (
            5,
            135,
            json!({"type": "task.reviewed", "id": 10, "accepted": true, "note": "stale", "revision": 99}),
        ),
        (
            6,
            140,
            json!({"type": "task.reviewed", "id": 10, "accepted": false, "note": "needs tests", "revision": 0}),
        ),
        (
            7,
            145,
            json!({"type": "task.rerouted", "id": 10, "preset_id": "neon-l2", "model": "default", "from_preset_id": "cheap-l1", "revision": 1, "routed_difficulty": "l2"}),
        ),
        (
            8,
            150,
            json!({"type": "task.delivered", "id": 10, "command_id": 2}),
        ),
        (
            9,
            160,
            json!({"type": "task.restarted", "task": 10, "session_id": "session_a", "agent_id": "agent_a"}),
        ),
        (
            10,
            170,
            json!({"type": "task.reported", "id": 10, "report": "v1"}),
        ),
        (
            11,
            180,
            json!({"type": "task.reviewed", "id": 10, "accepted": true, "note": "", "revision": 1}),
        ),
    ]);

    let episodes = replay_task_episodes(&stream);
    assert_eq!(episodes.len(), 1);
    let ep10 = &episodes[0];
    assert_eq!(ep10.task_id, 10);
    assert_eq!(ep10.state, TaskState::Accepted);
    assert_eq!(ep10.outcome, EpisodeOutcome::Accepted);
    assert_eq!(ep10.rework, 1);
    assert_eq!(ep10.quality_rejections, 1);
    assert_eq!(ep10.reroutes, 1);
    assert_eq!(ep10.restarts, 1);
    assert_eq!(ep10.first_preset_id.as_deref(), Some("cheap-l1"));
    assert_eq!(ep10.preset_id.as_deref(), Some("neon-l2"));
    assert_eq!(ep10.difficulty, GradeWire::L1);
    assert_eq!(ep10.review_sync_points.len(), 2);
    assert!(!ep10.review_sync_points[0].accepted);
    assert_eq!(ep10.review_sync_points[0].revision, 0);
    assert!(ep10.review_sync_points[1].accepted);
    assert_eq!(ep10.review_sync_points[1].revision, 1);
}

#[test]
fn replay_gated_mission_tracks_steal_verdicts_and_landing() {
    let stream = gated_mission_stream();
    let episodes = replay_task_episodes(&stream);
    assert_eq!(episodes.len(), 1);
    assert_eq!(episodes[0].state, TaskState::Landed);
    assert_eq!(episodes[0].outcome, EpisodeOutcome::Landed);
    assert_eq!(episodes[0].steals, 1);
    assert_eq!(episodes[0].agent_id, "agent_resident_w2");
    assert_eq!(episodes[0].rework, 2);
    assert_eq!(episodes[0].quality_rejections, 1);
    assert_eq!(episodes[0].last_gate_verdict, Some(GateVerdict::Accepted));
    assert_eq!(episodes[0].gate_verdicts.len(), 4);
}

#[test]
fn replay_tracks_over_budget_yield_and_mission_drop_closure() {
    let stream = parse_stream(&[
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
            370,
            json!({"type": "task.assigned", "id": 21, "mission_id": 2, "kind": "ephemeral", "agent_id": "agent_w_21", "session_id": "session_w_21", "brief": "over", "created_by": "spawn-integrate", "objective": 6}),
        ),
        (
            4,
            380,
            json!({"type": "task.delivered", "id": 21, "command_id": 6}),
        ),
        (
            5,
            390,
            json!({"type": "task.over_budget", "id": 21, "reason": "tool cap"}),
        ),
        (
            6,
            400,
            json!({"type": "task.assigned", "id": 22, "mission_id": 2, "kind": "ephemeral", "agent_id": "agent_w_22", "session_id": "session_w_22", "brief": "yield", "continues": 21, "created_by": "spawn-integrate", "objective": 6}),
        ),
        (
            7,
            410,
            json!({"type": "task.cancelled", "id": 22, "by": "spawn-integrate", "yielded": true}),
        ),
        (
            8,
            420,
            json!({"type": "task.assigned", "id": 23, "mission_id": 2, "kind": "ephemeral", "agent_id": "agent_w_23", "session_id": "session_w_23", "brief": "open at drop", "created_by": "human"}),
        ),
        (
            9,
            430,
            json!({"type": "mission.closed", "id": 2, "state": "dropped", "summary": "drop"}),
        ),
    ]);

    let episodes = replay_task_episodes(&stream);
    assert_eq!(episodes.len(), 3);
    assert_eq!(episodes[0].state, TaskState::Cancelled);
    assert_eq!(episodes[0].outcome, EpisodeOutcome::OverBudget);
    assert_eq!(episodes[1].state, TaskState::Cancelled);
    assert_eq!(episodes[1].outcome, EpisodeOutcome::Rejected);
    assert_eq!(episodes[1].continues, Some(21));
    assert_eq!(episodes[2].state, TaskState::Cancelled);
    assert_eq!(episodes[2].outcome, EpisodeOutcome::Cancelled);
}

#[test]
fn replay_task_restarted_matches_sql_fold_for_local_and_remote_redispatch() {
    let stream = parse_stream(&[
        (
            1,
            100,
            json!({"type": "mission.added", "id": 1, "text": "m", "sources": ["/tmp/r"]}),
        ),
        (
            2,
            110,
            json!({"type": "task.assigned", "id": 31, "mission_id": 1, "kind": "ephemeral", "agent_id": "agent_w_31", "session_id": "session_w_31", "brief": "local"}),
        ),
        (
            3,
            120,
            json!({"type": "task.delivered", "id": 31, "command_id": 1}),
        ),
        (
            4,
            130,
            json!({"type": "task.restarted", "task": 31, "session_id": "session_w_31", "agent_id": "agent_w_31", "execution_id": "exec-1", "n": 1}),
        ),
        (
            5,
            140,
            json!({"type": "task.assigned", "id": 32, "mission_id": 1, "kind": "ephemeral", "agent_id": "agent_w_32", "session_id": "session_w_32", "brief": "remote-first"}),
        ),
        (
            6,
            150,
            json!({"type": "task.delivered", "id": 32, "command_id": 2}),
        ),
        (
            7,
            160,
            json!({"type": "task.restarted", "task": 32, "session_id": "session_w_32", "agent_id": "agent_w_32", "redispatch": true, "remote": true, "old_remote_job": "agent-dead-1", "mission_id": 1, "revisions": 0, "n": 1}),
        ),
        (
            8,
            170,
            json!({"type": "task.assigned", "id": 33, "mission_id": 1, "kind": "ephemeral", "agent_id": "agent_w_33", "session_id": "session_w_33", "brief": "remote-revise"}),
        ),
        (
            9,
            180,
            json!({"type": "task.delivered", "id": 33, "command_id": 3}),
        ),
        (
            10,
            190,
            json!({"type": "task.restarted", "task": 33, "session_id": "session_w_33", "agent_id": "agent_w_33", "redispatch": true, "remote": true, "old_remote_job": "agent-dead-2", "mission_id": 1, "revisions": 2, "n": 1}),
        ),
    ]);

    let episodes = replay_task_episodes(&stream);
    assert_eq!(episodes.len(), 3);
    assert_eq!(episodes[0].state, TaskState::Delivered);
    assert_eq!(episodes[0].restarts, 1);
    assert_eq!(episodes[1].state, TaskState::Assigned);
    assert_eq!(episodes[1].restarts, 1);
    assert_eq!(episodes[2].state, TaskState::Revise);
    assert_eq!(episodes[2].restarts, 1);
}
