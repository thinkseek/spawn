//! The serve watermark (`PostgresStore::serve_watermark`): zero on an empty
//! store, and each part follows its own table, so `spawn serve` can tell a
//! kept board answer still holds. A worker's heartbeat and usage events
//! move no part.
//!
//! A real database is required (`SPAWN_TEST_DATABASE_URL`).

use postgres::Client;
use spawn_core::event::{ArtifactRef, CheckpointReason, EventKind, NewEvent, Source};
use spawn_core::id::{AgentId, BranchName, CommitId, SessionId};
use spawn_core::port::EventLog;
use spawn_postgres::ServeWatermark;

mod common;
use common::{admin, store};

#[test]
fn each_part_follows_its_own_table() {
    let (store, schema) = store("serve_watermark");
    assert_eq!(
        store.serve_watermark().expect("read"),
        ServeWatermark::default()
    );

    store
        .append(NewEvent {
            agent_id: AgentId::new("agent_mark").expect("agent"),
            session_id: SessionId::new("session_mark").expect("session"),
            execution_id: None,
            source: Source::Bridge,
            source_event_id: Some("mark:1".to_string()),
            kind: EventKind::ArtifactCommitted {
                reason: CheckpointReason::TurnStopped,
                artifact: ArtifactRef {
                    project: "missions".to_string(),
                    branch: BranchName::new("agent_mark").expect("branch"),
                    commit: CommitId::new(format!("{:040x}", 1)).expect("commit"),
                },
                files: Vec::new(),
            },
        })
        .expect("append");
    let events = store.serve_watermark().expect("read");
    assert!(events.session_events_max_id > 0);
    assert_eq!(events.control_seq, 0);
    assert_eq!(events.triage_max_ms, 0);

    let mut owner = admin(&schema);
    owner
        .batch_execute(
            "insert into spawn_attention_triage (target, state, at_ms) values ('a', 'settled', 11);
             insert into mission_feature_maps (mission_id, head_commit, registry_path, updated_at_ms)
                 values (1, 'c', 'r', 22);
             insert into mission_feature_attestations (mission_id, commit, statement, signature, at_ms)
                 values (1, 'c', 's', 'g', 33);
             insert into mission_feature_runtime_probes
                 (mission_id, target_kind, target, commit, status, source, detail, observed_at_ms, expires_at_ms)
                 values (1, 'route', '/api/features', 'c', 'healthy', 'probe', null, 37, 99);
             insert into spawn_node_state (name, last_beat_ms, spec_at_ms, degraded_at_ms)
                 values ('n1', 40, 44, null), ('n2', null, null, 7);",
        )
        .expect("seed");
    assert_eq!(
        store.serve_watermark().expect("read"),
        ServeWatermark {
            control_seq: 0,
            session_events_max_id: events.session_events_max_id,
            triage_max_ms: 11,
            feature_maps_max_ms: 22,
            attestations_max_ms: 33,
            runtime_probes_max_ms: 37,
            node_state_max_ms: 44,
        }
    );
    owner
        .batch_execute("update spawn_node_state set degraded_at_ms = 55 where name = 'n2'")
        .expect("degrade");
    assert_eq!(store.serve_watermark().expect("read").node_state_max_ms, 55);
}

/// Append one event named `name` to `session`, next in its sequence.
fn event(owner: &mut Client, session: &str, name: &str) {
    owner
        .execute(
            "insert into spawn_events (agent_id, session_id, execution_id, source,
                                       source_event_id, kind, session_seq, recorded_at_ms)
             values ('agent_' || $1, $1, null, 'bridge', null,
                     jsonb_build_object('name', $2::text, 'detail', '{}'::jsonb),
                     (select coalesce(max(session_seq), 0) + 1 from spawn_events
                       where session_id = $1), 1000)",
            &[&session, &name],
        )
        .expect("append");
}

#[test]
fn heartbeat_and_usage_events_move_no_part() {
    let (store, schema) = store("serve_watermark_rate");
    let mut owner = admin(&schema);
    event(&mut owner, "session_worker", "turn.stopped");
    let before = store.serve_watermark().expect("read");
    assert!(before.session_events_max_id > 0);
    for name in [
        "agent.observed",
        "model.usage",
        "tool.started",
        "tool.completed",
    ] {
        event(&mut owner, "session_worker", name);
        assert_eq!(store.serve_watermark().expect("read"), before, "{name}");
    }
}

#[test]
fn session_events_move_only_the_session_part() {
    let (store, schema) = store("serve_watermark_session");
    let mut owner = admin(&schema);
    for name in ["observation.recorded", "screen.observed", "turn.stopped"] {
        let before = store.serve_watermark().expect("read");
        event(&mut owner, "session_worker", name);
        let after = store.serve_watermark().expect("read");
        assert!(
            after.session_events_max_id > before.session_events_max_id,
            "{name}"
        );
        assert_eq!(after.control_seq, before.control_seq, "{name}");
        assert_eq!(after.control_seq, 0, "{name}");
    }
}

#[test]
fn control_events_move_both_parts() {
    let (store, schema) = store("serve_watermark_control");
    let mut owner = admin(&schema);
    event(&mut owner, "session_worker", "turn.stopped");
    let before = store.serve_watermark().expect("read");
    event(&mut owner, "session_control", "node.recorded");
    let after = store.serve_watermark().expect("read");
    assert_eq!(after.control_seq, before.control_seq + 1);
    assert!(after.session_events_max_id > before.session_events_max_id);
    event(&mut owner, "session_control", "node.recorded");
    assert_eq!(
        store.serve_watermark().expect("read").control_seq,
        after.control_seq + 1
    );
}
