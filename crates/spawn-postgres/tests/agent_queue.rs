//! Consolidated agent-queue, waiting-step, message-due, and zombie-execution contract matrix
//! (objectives 015/045, Issue #15, Wave-AR AR-4C): `spawn_human_agent_queue` CRUD/replay/lease/RBAC,
//! `command.step` waiting pass-through & release fencing, `alert_messages_since` due timing, and
//! `open_execution` zombie guard & bridge recovery.

use std::sync::Arc;
use std::time::{Duration, Instant};

use postgres::Client;
use serde_json::{Value, json};
use spawn_core::agent_events::EventFidelity;
use spawn_core::agent_queue::{
    AgentLedgerEventInput, AgentQueueMode, AgentQueueStatus, resolve_terminal_ledger_identity,
};
use spawn_core::bridge::{Bridge, BridgeConfig};
use spawn_core::command::{CommandAction, Outcome, Submission};
use spawn_core::event::{
    CommandStep, ENGINE, EndCause, EventKind, GlobalPosition, ModelProfile, NewEvent, Source,
};
use spawn_core::id::{
    AgentId, CommandId, ExecutionId, IdempotencyKey, Principal, SessionId, WorkspaceId,
};
use spawn_core::memory::MemoryStore;
use spawn_core::port::{CommandQueue, EventLog};
use spawn_core::time::SystemClock;
use spawn_core::tui::{TerminalAddress, TerminalOrigin};
use spawn_postgres::{
    AgentQueueEnqueueParams, AgentQueueError, ConnectOptions, PostgresStore, role_url_with_passfile,
};

mod common;
use common::{admin, schema_url, store};

fn login_store(schema: &str, base: &str) -> PostgresStore {
    let u = role_url_with_passfile(&schema_url(schema), base, None).unwrap();
    PostgresStore::connect_with_options(&u, &ConnectOptions::default()).unwrap()
}

#[test]
fn agent_queue_crud_replay_claim_complete_events_ingest_and_rbac() {
    let (_owner, schema) = store("ar4c_queue_matrix");
    let human = login_store(&schema, "spawn_human");
    let reader = login_store(&schema, "spawn_reader");
    let addr = TerminalAddress::parse("n1/t7").unwrap();
    let id = resolve_terminal_ledger_identity(&addr, &TerminalOrigin::External {});

    let p = |key: &'static str, mode: AgentQueueMode, text: &'static str| AgentQueueEnqueueParams {
        terminal: &addr,
        identity: &id,
        key,
        mode,
        text,
        claim_now: false,
        is_live: true,
        lease_ms: None,
    };
    let (i1, rep) = human
        .agent_queue_enqueue(&p("k-1", AgentQueueMode::Queue, "first"))
        .unwrap();
    assert!(!rep && i1.status == AgentQueueStatus::Queued);
    assert_eq!(
        human
            .agent_queue_enqueue(&p("k-1", AgentQueueMode::Queue, "first"))
            .unwrap(),
        (i1.clone(), true)
    );
    assert!(matches!(
        human.agent_queue_enqueue(&p("k-1", AgentQueueMode::Queue, "mutated")),
        Err(AgentQueueError::Conflict(_))
    ));

    let (i2, _) = human
        .agent_queue_enqueue(&p("k-2", AgentQueueMode::Queue, "second"))
        .unwrap();
    assert_agent_queue_lifecycle(&human, &reader, &addr, i1.id, i2.id, i2.revision);

    // Events ingest rejects non-AgentObserved kinds + non-human RBAC denial.
    let bad = [AgentLedgerEventInput {
        source_event_id: "bad-1".into(),
        kind: EventKind::MessageReceived {},
    }];
    assert!(matches!(
        human.agent_events_ingest(&addr, &id, EventFidelity::ScreenOnly, None, &bad),
        Err(AgentQueueError::InvalidInput(_))
    ));
    let obs = [AgentLedgerEventInput {
        source_event_id: "ev-1".into(),
        kind: EventKind::AgentObserved {
            terminal_address: addr.to_string(),
            managed_session_id: None,
            native_session_id: None,
            engine: Some(ENGINE.into()),
            fidelity: "session_enriched".into(),
            origins: vec![],
            event_kind: "assistant_message".into(),
            summary: Some("hi".into()),
            observed_at_ms: None,
            metadata: json!({}),
        },
    }];
    assert_eq!(
        human
            .agent_events_ingest(&addr, &id, EventFidelity::SessionEnriched, None, &obs)
            .unwrap()
            .inserted,
        1
    );
    assert_eq!(
        human
            .agent_events_ingest(&addr, &id, EventFidelity::SessionEnriched, None, &obs)
            .unwrap()
            .inserted,
        0
    );
    assert!(
        reader
            .agent_queue_enqueue(&p("k-r", AgentQueueMode::Queue, "no"))
            .is_err()
    );
}

fn assert_agent_queue_lifecycle(
    human: &PostgresStore,
    reader: &PostgresStore,
    addr: &TerminalAddress,
    i1_id: i64,
    i2_id: i64,
    i2_rev: i32,
) {
    let edited = human
        .agent_queue_edit(addr, i2_id, "second-edited")
        .unwrap();
    assert!(edited.revision > i2_rev && edited.text == "second-edited");
    let (_, ordered) = human.agent_queue_reorder(addr, i2_id, Some(i1_id)).unwrap();
    assert_eq!(ordered[0].id, i2_id);
    assert_eq!(
        reader.list_agent_queue(addr, false, 50).unwrap().items[0].id,
        i2_id
    );

    // Claim head -> requeue -> claim -> complete; completed row never returns to queued.
    let claimed = human.agent_queue_claim_head(addr).unwrap().unwrap();
    assert_eq!(
        (claimed.id, claimed.status),
        (i2_id, AgentQueueStatus::Delivering)
    );
    assert_eq!(
        human.agent_queue_requeue(addr, i2_id).unwrap().status,
        AgentQueueStatus::Queued
    );
    let _claimed2 = human.agent_queue_claim_head(addr).unwrap().unwrap();
    let done = human
        .agent_queue_complete(addr, i2_id, true, Some("delivered"), None)
        .unwrap();
    assert_eq!(done.status, AgentQueueStatus::Delivered);
    assert!(human.agent_queue_requeue(addr, i2_id).is_err());
    assert_eq!(
        human.agent_queue_cancel(addr, i1_id).unwrap().status,
        AgentQueueStatus::Cancelled
    );
    assert_eq!(reader.count_open_agent_queue(addr).unwrap(), 0);
}

#[test]
fn waiting_input_passthrough_release_fence_and_message_due_timing() {
    let (store, schema) = store("waiting_due_matrix");
    let mut db = admin(&schema);
    let (agent, sess) = (
        AgentId::new("agent_resident_w").unwrap(),
        SessionId::new("session_resident_w").unwrap(),
    );
    let sub = |key: &str, action: CommandAction| {
        store
            .submit(
                &Principal::new("human").unwrap(),
                &Submission {
                    agent_id: agent.clone(),
                    session_id: sess.clone(),
                    idempotency_key: IdempotencyKey::new(key).unwrap(),
                    action,
                },
            )
            .unwrap()
    };

    let c1 = sub(
        "in-1",
        CommandAction::Input {
            text: "wait".into(),
            tags: vec![],
        },
    );
    let c2 = sub("stop-1", CommandAction::Stop {});
    let l1 = store.claim("w1", Duration::from_mins(1)).unwrap().unwrap();
    assert_eq!(l1.command_id, c1);
    assert!(store.claim("w2", Duration::from_mins(1)).unwrap().is_none());

    store
        .append(NewEvent {
            agent_id: agent.clone(),
            session_id: sess.clone(),
            execution_id: None,
            source: Source::Bridge,
            source_event_id: Some(format!("cmd_{}:waiting", c1.0)),
            kind: EventKind::CommandStepped {
                command_id: c1,
                step: CommandStep::Waiting,
                workspace: None,
            },
        })
        .unwrap();
    store.release(&l1, Duration::from_mins(1)).unwrap();
    let l2 = store.claim("w2", Duration::from_mins(1)).unwrap().unwrap();
    assert_eq!(l2.command_id, c2);
    store.finish(&l2, &Outcome::Succeeded).unwrap();

    // Message due timing: held input behind running turn is not due until BOUND after turn ends.
    let t0: i64 = 1_790_000_000_000;
    let bound: i64 = 120_000;
    let add_ev = |db: &mut Client, src: &str, name: &str, det: &Value, at: i64| {
        db.execute("insert into spawn_events (agent_id,session_id,execution_id,source,source_event_id,kind,session_seq,recorded_at_ms) values ('agent_due','session_due','exec_1',$1,null,jsonb_build_object('name',$2::text,'detail',$3::jsonb),(select coalesce(max(session_seq),0)+1 from spawn_events where session_id='session_due'),$4)", &[&src, &name, det, &at]).unwrap();
    };
    let add_in = |db: &mut Client, key: &str, at: i64, fin: Option<i64>| -> i64 {
        let st = if fin.is_some() { "finished" } else { "pending" };
        db.query_one("insert into spawn_commands (principal,idempotency_key,agent_id,session_id,action,state,succeeded,error,created_at_ms,finished_at_ms) values ('bb',$1,'agent_due','session_due','{\"type\":\"input\",\"text\":\"hi\"}',$2,$3,null,$4,$5) returning id", &[&key, &st, &fin.map(|_| true), &at, &fin]).unwrap().get(0)
    };
    let earlier = add_in(&mut db, "e0", t0 - 1000, Some(t0 - 1000));
    add_ev(
        &mut db,
        "claude",
        "message.taken",
        &json!({"command_id": earlier}),
        t0,
    );
    add_ev(
        &mut db,
        "bridge",
        "screen.observed",
        &json!({"state": "busy", "evidence": "Channeling"}),
        t0 + 1_000,
    );
    let held = add_in(&mut db, "held-1", t0 + 5_000, None);
    let msg_at = |db: &mut Client, now: i64| -> Value {
        db.query_one("select spawn_command_message(c.id,c.session_id,c.action,c.state,c.succeeded,c.created_at_ms,c.finished_at_ms,$2,$3,$4) from spawn_commands c where c.id=$1", &[&held, &bound, &t0, &now]).unwrap().get(0)
    };
    assert_eq!(msg_at(&mut db, t0 + 10_000)["not_taken"], json!(false));
    add_ev(
        &mut db,
        "claude",
        "turn.stopped",
        &json!({"input_tokens": null, "output_tokens": null}),
        t0 + 10_000,
    );
    assert_eq!(
        msg_at(&mut db, t0 + 10_000 + bound + 1)["due_ms"],
        json!(t0 + 10_000 + bound)
    );
}

#[test]
fn zombie_open_execution_is_detected_and_closed_by_bridge() {
    let (store_val, _schema) = store("zombie_matrix");
    let store = Arc::new(store_val);
    let (agent, sess) = (
        AgentId::new("agent_supervisor").unwrap(),
        SessionId::new("session_supervisor").unwrap(),
    );
    let exec = ExecutionId::for_command(CommandId(1));

    store
        .append(NewEvent {
            agent_id: agent.clone(),
            session_id: sess.clone(),
            execution_id: Some(exec.clone()),
            source: Source::Bridge,
            source_event_id: Some("start-1".into()),
            kind: EventKind::ExecutionStarted {
                engine: ENGINE.into(),
                workspace: WorkspaceId::new("local:/tmp/z").unwrap(),
                command_id: CommandId(1),
                fork: None,
                model: ModelProfile::Default,
                transcript_from: None,
                launch: None,
            },
        })
        .unwrap();
    assert_eq!(
        store
            .open_execution(&sess)
            .unwrap()
            .unwrap()
            .event
            .execution_id,
        Some(exec)
    );

    assert!(
        store
            .append(NewEvent {
                agent_id: agent.clone(),
                session_id: sess.clone(),
                execution_id: Some(ExecutionId::for_command(CommandId(2))),
                source: Source::Bridge,
                source_event_id: Some("start-2".into()),
                kind: EventKind::ExecutionStarted {
                    engine: ENGINE.into(),
                    workspace: WorkspaceId::new("local:/tmp/z").unwrap(),
                    command_id: CommandId(2),
                    fork: None,
                    model: ModelProfile::Default,
                    transcript_from: None,
                    launch: None,
                },
            })
            .is_err()
    );

    let host = Arc::new(MemoryStore::new("zombie", Arc::new(SystemClock)));
    store
        .submit(
            &Principal::new("human").unwrap(),
            &Submission {
                agent_id: agent,
                session_id: sess.clone(),
                idempotency_key: IdempotencyKey::new("stop-z").unwrap(),
                action: CommandAction::Stop {},
            },
        )
        .unwrap();
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        host.clone(),
        host,
        BridgeConfig::new("zombie"),
    );
    bridge.recover().unwrap();
    bridge.tick().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while (bridge.ends_pending() || bridge.starts_pending()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
        bridge.tick().unwrap();
    }
    assert!(store.open_execution(&sess).unwrap().is_none());
    let ended = store.read_global(GlobalPosition(0), 50).unwrap();
    assert!(ended.iter().any(|e| matches!(
        e.event.kind,
        EventKind::ExecutionEnded {
            cause: EndCause::Lost | EndCause::Stopped | EndCause::Exited,
            ..
        }
    )));
}
