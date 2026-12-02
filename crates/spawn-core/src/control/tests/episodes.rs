#![cfg(test)]

use serde_json::json;

use super::{
    ControlRecord, ControlRecordKind, EpisodeClosedAt, EpisodeClosure, EpisodeDelivery,
    EpisodeGate, EpisodeLifecycle, EpisodeObjective, EpisodePredecessor, EpisodeReport,
    EpisodeRouting, EpisodeStage, GateVerdict, InFlightState, TaskEpisode, gated_mission_stream,
    parse_stream, replay_task_episodes,
};

fn replay_sample_stream() -> Vec<(i64, i64, ControlRecord)> {
    parse_stream(&[
        (
            1,
            100,
            json!({"type": "mission.added", "id": 1, "text": "m", "sources": []}),
        ),
        (
            2,
            110,
            json!({"type": "task.assigned", "id": 10, "mission_id": 1, "kind": "ephemeral",
                   "agent_id": "agent_a", "session_id": "session_a", "brief": "review task",
                   "created_by": "human", "objective": 3, "scenario": "/s.sh",
                   "preset_id": "cheap-l1"}),
        ),
        (
            3,
            120,
            json!({"type": "task.delivered", "id": 10, "command_id": 1}),
        ),
        (
            4,
            130,
            json!({"type": "task.reported", "id": 10, "report": "v0", "commit": "sha0"}),
        ),
        (
            5,
            140,
            json!({"type": "task.reviewed", "id": 10, "accepted": false, "note": "fix"}),
        ),
        (
            6,
            145,
            json!({"type": "task.rerouted", "id": 10, "preset_id": "neon-l2", "model": "default"}),
        ),
        (
            7,
            150,
            json!({"type": "task.delivered", "id": 10, "command_id": 2}),
        ),
        (
            8,
            160,
            json!({"type": "task.restarted", "task": 10, "session_id": "session_a", "agent_id": "agent_a"}),
        ),
        (
            9,
            170,
            json!({"type": "task.reported", "id": 10, "report": "v1", "commit": "sha1"}),
        ),
        (
            10,
            180,
            json!({"type": "task.reviewed", "id": 10, "accepted": true, "note": ""}),
        ),
        (
            11,
            190,
            json!({"type": "task.assigned", "id": 11, "mission_id": 1, "kind": "ephemeral",
                   "agent_id": "agent_b", "session_id": "session_b", "brief": "reissued",
                   "reissue_of": 10}),
        ),
        (
            12,
            200,
            json!({"type": "task.aborted", "id": 11, "reason": "gate timeout"}),
        ),
        (
            13,
            210,
            json!({"type": "task.assigned", "id": 12, "mission_id": 1, "kind": "ephemeral",
                   "agent_id": "agent_c", "session_id": "session_c", "brief": "reassigned",
                   "reassign_of": 11}),
        ),
        (
            14,
            220,
            json!({"type": "task.assigned", "id": 13, "mission_id": 1, "kind": "ephemeral",
                   "agent_id": "agent_d", "session_id": "session_d", "brief": "over"}),
        ),
        (
            15,
            230,
            json!({"type": "task.over_budget", "id": 13, "reason": "tool_calls"}),
        ),
        (
            16,
            240,
            json!({"type": "task.assigned", "id": 14, "mission_id": 1, "kind": "ephemeral",
                   "agent_id": "agent_e", "session_id": "session_e", "brief": "cont",
                   "continues": 13, "objective": 4}),
        ),
        (
            17,
            250,
            json!({"type": "task.cancelled", "id": 14, "by": "spawn-integrate", "yielded": true, "reason": "exhausted"}),
        ),
    ])
}

fn assert_episode_wire_round_trip(ep: &TaskEpisode) {
    let value = serde_json::to_value(ep).expect("to_value");
    let text = serde_json::to_string(ep).expect("to_string");
    let obj = value.as_object().expect("json object");
    assert_eq!(obj.len(), 47, "exact 47-key TaskEpisode wire contract");
    let back: TaskEpisode = serde_json::from_str(&text).expect("round-trip");
    assert_eq!(&back, ep);
}

#[test]
fn replayed_episodes_read_through_closed_views_and_wire_round_trip() {
    let episodes = replay_task_episodes(&replay_sample_stream());
    assert_eq!(episodes.len(), 5);
    let v10 = episodes[0].view().expect("ep10 view");
    assert_eq!(episodes[0].revisions(), 1);
    assert_eq!(v10.predecessor, None);
    assert_eq!(
        v10.objective,
        Some(EpisodeObjective {
            index: 3,
            scenario: Some("/s.sh")
        })
    );
    assert_eq!(
        v10.routing,
        EpisodeRouting::Routed {
            current: "neon-l2",
            first: "cheap-l1",
            reroutes: 1
        }
    );
    assert!(v10.lifecycle.is_closed());
    assert_eq!(
        v10.delivery,
        EpisodeDelivery::Delivered {
            command_id: Some(2),
            at_ms: 150,
            count: 2
        }
    );
    assert_eq!(
        v10.report,
        EpisodeReport::Submitted {
            text: "v1",
            commit: Some("sha1"),
            count: 2
        }
    );
    assert_eq!(v10.gate, EpisodeGate::Ungated);

    let v11 = episodes[1].view().expect("ep11 view");
    assert_eq!(
        v11.predecessor,
        Some(EpisodePredecessor::Reissue { of: 10 })
    );
    assert!(matches!(
        v11.lifecycle,
        EpisodeLifecycle::Closed {
            closure: EpisodeClosure::Aborted {
                reason: Some("gate timeout")
            },
            ..
        }
    ));

    let v12 = episodes[2].view().expect("ep12 view");
    assert_eq!(
        v12.predecessor,
        Some(EpisodePredecessor::Reassign { of: 11 })
    );
    assert_eq!(
        v12.lifecycle,
        EpisodeLifecycle::InFlight(InFlightState::Assigned)
    );
    assert_eq!(v12.delivery, EpisodeDelivery::Pending);
    assert_eq!(v12.report, EpisodeReport::None);

    let v14 = episodes[4].view().expect("ep14 view");
    assert_eq!(
        v14.predecessor,
        Some(EpisodePredecessor::Continuation { of: 13 })
    );
    assert_eq!(
        v14.lifecycle.closed_at(),
        Some(EpisodeClosedAt {
            seq: 17,
            at_ms: 250
        })
    );

    let gated = replay_task_episodes(&gated_mission_stream());
    let vg = gated[0].view().expect("gated view");
    assert_eq!(vg.gate.last_verdict(), Some(GateVerdict::Accepted));
    assert_eq!(vg.gate.base(), Some("b0"));
    assert_eq!(vg.gate.candidate(), Some("c2"));
    assert_eq!(vg.gate.metric(), None);
    assert!(matches!(vg.gate, EpisodeGate::Judged { count: 4, .. }));

    for ep in episodes.iter().chain(gated.iter()) {
        assert_episode_wire_round_trip(ep);
    }
}

fn legacy_sample_stream() -> Vec<(i64, i64, ControlRecord)> {
    parse_stream(&[
        (
            1,
            10,
            json!({"type": "legacy.imported", "table": "mission_missions",
                   "row": {"id": 1, "state": "active", "accept": "review", "gate": null}}),
        ),
        (
            2,
            11,
            json!({"type": "legacy.imported", "table": "mission_missions",
                   "row": {"id": 2, "state": "active", "accept": "gate", "gate": "/g"}}),
        ),
        (
            3,
            20,
            json!({"type": "legacy.imported", "table": "mission_tasks",
                   "row": {"id": 100, "mission_id": 1, "state": "delivered",
                           "command_id": 42, "created_at_ms": 15, "updated_at_ms": 18}}),
        ),
        (
            4,
            30,
            json!({"type": "legacy.imported", "table": "mission_tasks",
                   "row": {"id": 101, "mission_id": 1, "state": "landed",
                           "delivered_at_ms": 150, "report": "big",
                           "base": "b0", "candidate": "c0", "metric": "5/5",
                           "preset_id": "mid", "created_at_ms": 100, "updated_at_ms": 200}}),
        ),
        (
            5,
            40,
            json!({"type": "legacy.imported", "table": "mission_tasks",
                   "row": {"id": 102, "mission_id": 1, "state": "accepted",
                           "preset_id": "mid", "first_preset_id": "small",
                           "created_at_ms": 100, "updated_at_ms": 210}}),
        ),
        (
            6,
            50,
            json!({"type": "legacy.imported", "table": "mission_tasks",
                   "row": {"id": 103, "mission_id": 2, "state": "accepted",
                           "created_at_ms": 100, "updated_at_ms": 220}}),
        ),
        (
            7,
            60,
            json!({"type": "task.reviewed", "id": 103, "accepted": true, "note": ""}),
        ),
    ])
}

#[test]
fn legacy_imported_episodes_read_through_closed_views() {
    let episodes = replay_task_episodes(&legacy_sample_stream());
    assert_eq!(episodes.len(), 4);

    let v100 = episodes[0].view().expect("legacy cmd-only");
    assert_eq!(
        v100.delivery,
        EpisodeDelivery::LegacyCommandOnly { command_id: 42 }
    );
    assert_eq!(v100.delivery.command_id(), Some(42));
    assert_eq!(v100.delivery.delivered_at_ms(), None);
    assert_eq!(v100.delivery.count(), 0);
    assert_eq!(
        v100.lifecycle,
        EpisodeLifecycle::InFlight(InFlightState::Delivered)
    );

    let v101 = episodes[1].view().expect("legacy scorecard-shaped landed");
    assert_eq!(
        v101.delivery,
        EpisodeDelivery::Delivered {
            command_id: None,
            at_ms: 150,
            count: 1
        }
    );
    assert_eq!(v101.delivery.command_id(), None);
    assert_eq!(v101.delivery.delivered_at_ms(), Some(150));
    assert_eq!(
        v101.gate,
        EpisodeGate::LegacySnapshot {
            base: Some("b0"),
            candidate: Some("c0"),
            metric: Some("5/5")
        }
    );
    assert_eq!(
        v101.routing,
        EpisodeRouting::Routed {
            current: "mid",
            first: "mid",
            reroutes: 0
        }
    );

    let v102 = episodes[2].view().expect("legacy ungated accepted");
    assert_eq!(v102.routing.first(), Some("small"));
    assert!(matches!(
        v102.lifecycle,
        EpisodeLifecycle::Closed {
            closure: EpisodeClosure::Accepted,
            ..
        }
    ));
    assert_eq!(
        episodes[3].view().expect("legacy gated accepted").lifecycle,
        EpisodeLifecycle::InFlight(InFlightState::Accepted)
    );

    let mut after_review = episodes[1].clone();
    after_review.stages.push(EpisodeStage {
        event_seq: 99,
        at_ms: 300,
        kind: ControlRecordKind::TaskReviewed,
    });
    assert_eq!(
        after_review.delivery(),
        Ok(EpisodeDelivery::Delivered {
            command_id: None,
            at_ms: 150,
            count: 1
        })
    );
}

const REMOTE_JOB: &str = "agent-111111111111-k3x9q2ma";

/// AR-5C: a task delivered to an agent on a node names its job instead of
/// a command, and is read so in every mode; a delivery naming neither, or
/// both, is refused in every mode.
#[test]
fn a_remote_delivery_names_its_job_and_is_read_in_every_mode() {
    let remote = json!({"type": "task.delivered", "id": 10, "remote_job": REMOTE_JOB});
    let strict = ControlRecord::from_value_strict(&remote).expect("strict");
    let ControlRecord::TaskDelivered(record) = &strict else {
        panic!("{strict:?}");
    };
    assert_eq!(
        record.delivery(),
        Ok(crate::control::TaskDelivery::Remote(REMOTE_JOB))
    );
    assert_eq!(record.command_id, None);
    assert_eq!(strict.to_value().expect("the wire"), remote);
    let compat = ControlRecord::from_value_compat(&remote).expect("compat");
    assert!(matches!(compat, super::CompatControlRecord::Known(_)));
    let local = json!({"type": "task.delivered", "id": 10, "command_id": "7"});
    let compat = ControlRecord::from_value_compat(&local).expect("a legacy command id");
    assert!(matches!(compat, super::CompatControlRecord::Known(_)));
    for bad in [
        json!({"type": "task.delivered", "id": 10}),
        json!({"type": "task.delivered", "id": 10, "command_id": 7, "remote_job": REMOTE_JOB}),
        json!({"type": "task.delivered", "id": 10, "remote_job": " "}),
    ] {
        assert!(ControlRecord::from_value(&bad).is_err(), "{bad}");
        assert!(ControlRecord::from_value_strict(&bad).is_err(), "{bad}");
        assert!(ControlRecord::from_value_compat(&bad).is_err(), "{bad}");
    }
}

/// A task delivered to a node, sent back, and delivered to its session
/// here: each delivery is read as the one it was.
#[test]
fn an_episode_delivered_to_a_node_reads_its_job_and_then_its_command() {
    let mut entries = vec![
        (
            1,
            100,
            json!({"type": "mission.added", "id": 1, "text": "m", "sources": []}),
        ),
        (
            2,
            110,
            json!({"type": "task.assigned", "id": 10, "mission_id": 1, "kind": "ephemeral",
                   "agent_id": "agent_a", "session_id": "session_a", "brief": "remote task",
                   "created_by": "human"}),
        ),
        (
            3,
            120,
            json!({"type": "task.delivered", "id": 10, "remote_job": REMOTE_JOB}),
        ),
    ];
    let episodes = replay_task_episodes(&parse_stream(&entries));
    let view = episodes[0].view().expect("a remote delivery's view");
    let delivered = EpisodeDelivery::Delivered {
        command_id: None,
        at_ms: 120,
        count: 1,
    };
    assert_eq!(view.delivery, delivered);
    assert_eq!(episodes[0].last_remote_job.as_deref(), Some(REMOTE_JOB));
    entries.extend([
        (
            4,
            130,
            json!({"type": "task.reported", "id": 10, "report": "v0", "commit": "sha0"}),
        ),
        (
            5,
            140,
            json!({"type": "task.reviewed", "id": 10, "accepted": false, "note": "fix"}),
        ),
        (
            6,
            150,
            json!({"type": "task.delivered", "id": 10, "command_id": 7}),
        ),
    ]);
    let episodes = replay_task_episodes(&parse_stream(&entries));
    let view = episodes[0].view().expect("a local delivery's view");
    let delivered = EpisodeDelivery::Delivered {
        command_id: Some(7),
        at_ms: 150,
        count: 2,
    };
    assert_eq!(view.delivery, delivered);
    assert_eq!(episodes[0].last_remote_job, None);
    // Not vacuous: an episode delivered with neither is refused.
    let mut neither = episodes[0].clone();
    neither.last_command_id = None;
    assert!(neither.delivery().is_err());
    let mut both = episodes[0].clone();
    both.last_remote_job = Some(REMOTE_JOB.to_string());
    assert!(both.delivery().is_err());
}
