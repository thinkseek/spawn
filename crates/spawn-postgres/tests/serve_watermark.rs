//! The serve watermark (`PostgresStore::serve_watermark`): zero on an empty
//! store, and each part follows its own table, so `spawn serve` can tell a
//! kept board answer still holds.
//!
//! A real database is required (`SPAWN_TEST_DATABASE_URL`).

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
    assert!(events.events_max_id > 0);
    assert_eq!(events.triage_max_ms, 0);

    let mut owner = admin(&schema);
    owner
        .batch_execute(
            "insert into spawn_attention_triage (target, state, at_ms) values ('a', 'settled', 11);
             insert into mission_feature_maps (mission_id, head_commit, registry_path, updated_at_ms)
                 values (1, 'c', 'r', 22);
             insert into mission_feature_attestations (mission_id, commit, statement, signature, at_ms)
                 values (1, 'c', 's', 'g', 33);
             insert into spawn_node_state (name, last_beat_ms, spec_at_ms, degraded_at_ms)
                 values ('n1', 40, 44, null), ('n2', null, null, 7);",
        )
        .expect("seed");
    assert_eq!(
        store.serve_watermark().expect("read"),
        ServeWatermark {
            events_max_id: events.events_max_id,
            triage_max_ms: 11,
            feature_maps_max_ms: 22,
            attestations_max_ms: 33,
            node_state_max_ms: 44,
        }
    );
    owner
        .batch_execute("update spawn_node_state set degraded_at_ms = 55 where name = 'n2'")
        .expect("degrade");
    assert_eq!(store.serve_watermark().expect("read").node_state_max_ms, 55);
}
