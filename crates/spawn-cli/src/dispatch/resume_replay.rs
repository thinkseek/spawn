//! The one-resume rule against a real PostgreSQL event log (`dispatch_facts` -> `decide`).

#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::sync::Arc;
use std::time::Duration;

use spawn_core::command::{CommandAction, Outcome, Submission};
use spawn_core::event::{ENGINE, EndCause, EventKind, ModelProfile, NewEvent, Source};
use spawn_core::id::{AgentId, ExecutionId, IdempotencyKey, Principal, SessionId, WorkspaceId};
use spawn_core::port::{CommandQueue, EventLog};

use super::{DISPATCHER, Facts, Why, decide};

#[test]
fn one_resume_rule_against_real_postgres_log_contract() {
    let schema = spawn_postgres::testing::TestSchema::new("resume_replay_s36b");
    let store = Arc::new(schema.store());
    let agent = AgentId::new("agent_worker_rr").unwrap();
    let session = SessionId::new("session_worker_rr").unwrap();
    let ws = WorkspaceId::new("1:/ws").unwrap();

    let c1 = store
        .submit(
            &Principal::new("human").unwrap(),
            &Submission {
                agent_id: agent.clone(),
                session_id: session.clone(),
                idempotency_key: IdempotencyKey::new("rr-start-1").unwrap(),
                action: CommandAction::Start {
                    engine: ENGINE.into(),
                    prompt: "work".into(),
                    parent_session_id: None,
                    from: None,
                    model: None,
                    charter: None,
                    model_label: None,
                },
            },
        )
        .unwrap();
    let claimed = store.claim("b1", Duration::from_mins(1)).unwrap().unwrap();
    assert_eq!(claimed.command_id, c1);
    let exec = ExecutionId::for_command(c1);
    store
        .append(NewEvent {
            agent_id: agent.clone(),
            session_id: session.clone(),
            execution_id: Some(exec.clone()),
            source: Source::Bridge,
            source_event_id: Some("rr-s1".into()),
            kind: EventKind::ExecutionStarted {
                engine: ENGINE.into(),
                workspace: ws,
                command_id: c1,
                fork: None,
                model: ModelProfile::Default,
                transcript_from: None,
                launch: None,
            },
        })
        .unwrap();
    store.finish(&claimed, &Outcome::Succeeded).unwrap();
    store
        .append(NewEvent {
            agent_id: agent,
            session_id: session,
            execution_id: Some(exec),
            source: Source::Bridge,
            source_event_id: Some("rr-e1".into()),
            kind: EventKind::ExecutionEnded {
                cause: EndCause::Lost,
                exit_code: None,
                signal: None,
                evidence: None,
            },
        })
        .unwrap();

    let rows: Vec<Facts> = serde_json::from_value(store.dispatch_facts().unwrap()).unwrap();
    let plan = decide(&rows, false, super::now_ms(), "spawn");
    assert_eq!(plan.orders.len(), 1, "{plan:?}");
    assert!(matches!(
        plan.orders[0].action,
        CommandAction::Resume { .. }
    ));
    let principal = Principal::new(DISPATCHER).unwrap();
    super::submit(&store, &principal, plan.orders[0].clone(), None).unwrap();

    let r_claim = store.claim("b1", Duration::from_mins(1)).unwrap().unwrap();
    store
        .finish(
            &r_claim,
            &Outcome::Failed("pane never became ready, last state Unknown".into()),
        )
        .unwrap();
    let rows2: Vec<Facts> = serde_json::from_value(store.dispatch_facts().unwrap()).unwrap();
    let plan2 = decide(&rows2, false, super::now_ms(), "spawn");
    assert!(plan2.orders.is_empty());
    assert!(plan2.pending.iter().any(|e| e.why == Why::ResumeFailed));
}
