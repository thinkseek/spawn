#![cfg(test)]
use super::super::Monitor;
use super::super::cli::judge_each;
use super::settings;
use serde_json::json;
use spawn_core::event::{ENGINE, EndCause, EventKind, ModelProfile, NewEvent, SessionSeq, Source};
use spawn_core::id::{AgentId, CommandId, ExecutionId, SessionId, WorkspaceId};
use spawn_core::observation::{Confidence, Observation, SemanticState};
use spawn_core::port::EventLog;

#[test]
fn alerts_judge_each_and_batched_sql_start_step_through_postgres_contract() {
    let schema = spawn_postgres::testing::TestSchema::new("alerts_store_s36b");
    let store = schema.store();

    for key in ["k:1", "k:2"] {
        store
            .alert_record(&json!({
                "type": "alert.fired", "key": key, "kind": "memory_low",
                "subject": "host", "evidence": {}, "text": "t", "notice": false,
            }))
            .unwrap();
    }
    let keys = |xs: &[&str]| xs.iter().map(ToString::to_string).collect::<Vec<_>>();
    let mut said = Vec::new();
    assert_eq!(
        judge_each(
            &store,
            &keys(&["k:1", "missing:key", "k:2"]),
            "stale",
            &mut |l| said.push(l)
        ),
        1
    );
    assert!(said[0].is_ok() && said[1].is_err() && said[2].is_ok());

    // Wave S2A batched SQL end-to-end: Monitor::start (`alert_startup` + `alert_changes`) and
    // Monitor::check (`alert_changes` + `alert_periodic`) run cleanly over real execution lifecycle.
    let agent = AgentId::new("agent_st_1").unwrap();
    let session = SessionId::new("session_st_1").unwrap();
    let exec = ExecutionId::new("exec_st_1").unwrap();
    store
        .append(NewEvent {
            agent_id: agent.clone(),
            session_id: session.clone(),
            execution_id: Some(exec.clone()),
            source: Source::Bridge,
            source_event_id: Some("st-1".into()),
            kind: EventKind::ExecutionStarted {
                engine: ENGINE.into(),
                workspace: WorkspaceId::new("1:/ws").unwrap(),
                command_id: CommandId(1),
                fork: None,
                model: ModelProfile::Default,
                transcript_from: None,
                launch: None,
            },
        })
        .unwrap();
    let mut obs = Observation::basic(
        SemanticState::Unknown,
        None,
        SessionSeq(1),
        Confidence::new(1.0).unwrap(),
        "jev",
    );
    obs.stuck = Some(0.95);
    store
        .append(NewEvent {
            agent_id: agent.clone(),
            session_id: session.clone(),
            execution_id: Some(exec.clone()),
            source: Source::Observer,
            source_event_id: Some("st-2".into()),
            kind: EventKind::ObservationRecorded { observation: obs },
        })
        .unwrap();

    let mut mon = Monitor::with(settings());
    let mut lines = Vec::new();
    mon.start(&store, &mut lines).unwrap();
    let _ = mon.check(&store);

    store
        .append(NewEvent {
            agent_id: agent,
            session_id: session,
            execution_id: Some(exec),
            source: Source::Bridge,
            source_event_id: Some("st-3".into()),
            kind: EventKind::ExecutionEnded {
                cause: EndCause::Stopped,
                exit_code: None,
                signal: None,
                evidence: None,
            },
        })
        .unwrap();
    let _ = mon.check(&store);
    assert!(
        store
            .open_alert_rows_of(&["agent_stuck"])
            .unwrap()
            .is_empty()
    );
}
