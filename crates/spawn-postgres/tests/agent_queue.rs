//! PostgreSQL contract tests for Wave-AR `AR-4C` persistent global agent queue
//! (`spawn_human_agent_queue`) and idempotent event ledger ingest
//! (`spawn_human_agent_events_ingest`).

use std::collections::BTreeSet;

use postgres::error::SqlState;
use serde_json::json;
use spawn_core::agent_events::{
    EventFidelity, EventOrigin, FusedAgentEvent, FusedEventKind, FusedEventsReport,
    SessionDiscoveryStatus, SummaryInput, summarize_agent_observability,
};
use spawn_core::agent_queue::{
    AgentLedgerEventInput, AgentQueueMode, AgentQueueStatus, build_ledger_batch,
    resolve_terminal_ledger_identity,
};
use spawn_core::event::{ENGINE, EventKind, NewEvent, Source};
use spawn_core::id::{AgentId, SessionId};
use spawn_core::port::{AgentStatus, EventLog};
use spawn_core::redact::REDACTED;
use spawn_core::tui::{TerminalAddress, TerminalOrigin};
use spawn_postgres::{
    AgentQueueEnqueueParams, AgentQueueError, ConnectOptions, PostgresStore, role_url_with_passfile,
};

mod common;
use common::{as_login, schema_url, store};

fn login_store(schema: &str, base: &str) -> PostgresStore {
    let url = role_url_with_passfile(&schema_url(schema), base, None).expect("role url");
    PostgresStore::connect_with_options(&url, &ConnectOptions::default()).expect("connect role")
}

fn enqueue_params<'a>(
    terminal: &'a TerminalAddress,
    identity: &'a spawn_core::agent_queue::AgentLedgerIdentity,
    key: &'a str,
    mode: AgentQueueMode,
    text: &'a str,
    claim_now: bool,
) -> AgentQueueEnqueueParams<'a> {
    AgentQueueEnqueueParams {
        terminal,
        identity,
        key,
        mode,
        text,
        claim_now,
        is_live: true,
    }
}

#[test]
fn enqueue_replay_edit_reorder_and_cancel() {
    let (_owner, schema) = store("ar4c_queue_edit_reorder");
    let human = login_store(&schema, "spawn_human");
    let reader = login_store(&schema, "spawn_reader");
    let addr = TerminalAddress::parse("n1/t7").expect("addr");
    let identity = resolve_terminal_ledger_identity(&addr, &TerminalOrigin::External);

    let (first, replayed) = human
        .agent_queue_enqueue(&enqueue_params(
            &addr,
            &identity,
            "k-1",
            AgentQueueMode::Queue,
            "first queued message",
            false,
        ))
        .expect("enqueue 1");
    assert!(!replayed);
    assert_eq!(first.status, AgentQueueStatus::Queued);

    let (replay_item, was_replay) = human
        .agent_queue_enqueue(&enqueue_params(
            &addr,
            &identity,
            "k-1",
            AgentQueueMode::Queue,
            "first queued message",
            false,
        ))
        .expect("replay");
    assert!(was_replay);
    assert_eq!(replay_item.id, first.id);

    let err = human
        .agent_queue_enqueue(&enqueue_params(
            &addr,
            &identity,
            "k-1",
            AgentQueueMode::Queue,
            "mutated body",
            false,
        ))
        .expect_err("key reuse conflict");
    assert!(matches!(err, AgentQueueError::Conflict(_)));

    let (second, _) = human
        .agent_queue_enqueue(&enqueue_params(
            &addr,
            &identity,
            "k-2",
            AgentQueueMode::Queue,
            "second message",
            false,
        ))
        .expect("enqueue 2");
    let (third, _) = human
        .agent_queue_enqueue(&enqueue_params(
            &addr,
            &identity,
            "k-3",
            AgentQueueMode::Queue,
            "third message",
            false,
        ))
        .expect("enqueue 3");

    let edited = human
        .agent_queue_edit(&addr, second.id, "second edited message")
        .expect("edit");
    assert!(edited.revision > second.revision);

    let (_moved, ordered) = human
        .agent_queue_reorder(&addr, third.id, Some(first.id))
        .expect("reorder front");
    let ids: Vec<i64> = ordered.iter().map(|i| i.id).collect();
    assert_eq!(ids, vec![third.id, first.id, second.id]);

    let (_tail, ordered_tail) = human
        .agent_queue_reorder(&addr, third.id, None)
        .expect("reorder tail");
    let tail_ids: Vec<i64> = ordered_tail.iter().map(|i| i.id).collect();
    assert_eq!(tail_ids, vec![first.id, second.id, third.id]);

    let cancelled = human.agent_queue_cancel(&addr, third.id).expect("cancel");
    assert_eq!(cancelled.status, AgentQueueStatus::Cancelled);

    let open = reader
        .list_agent_queue(&addr, false, 20)
        .expect("open list");
    assert_eq!(open.queued_count, 2);
    assert_eq!(open.count, 2);
}

#[test]
fn promote_claim_head_requeue_complete_and_redacted_audit() {
    let (owner, schema) = store("ar4c_queue_promote_audit");
    let human = login_store(&schema, "spawn_human");
    let reader = login_store(&schema, "spawn_reader");
    let addr = TerminalAddress::parse("n1/t8").expect("addr");
    let identity = resolve_terminal_ledger_identity(&addr, &TerminalOrigin::External);

    let (first, _) = human
        .agent_queue_enqueue(&enqueue_params(
            &addr,
            &identity,
            "p-1",
            AgentQueueMode::Queue,
            "run with PGPASSWORD=super_secret_pw",
            false,
        ))
        .expect("enqueue 1");
    let (second, _) = human
        .agent_queue_enqueue(&enqueue_params(
            &addr,
            &identity,
            "p-2",
            AgentQueueMode::Queue,
            "promote with token=ghp_0123456789abcdefghij012345",
            false,
        ))
        .expect("enqueue 2");

    let promoted = human
        .agent_queue_promote(&addr, second.id)
        .expect("promote");
    assert_eq!(promoted.status, AgentQueueStatus::Delivering);
    assert_eq!(promoted.mode, AgentQueueMode::Steer);
    assert!(matches!(
        human.agent_queue_promote(&addr, second.id),
        Err(AgentQueueError::Conflict(_))
    ));
    let done = human
        .agent_queue_complete(&addr, second.id, true, Some("steered"), None)
        .expect("complete promoted");
    assert_eq!(done.status, AgentQueueStatus::Delivered);

    let head = human
        .agent_queue_claim_head(&addr, &identity)
        .expect("claim head")
        .expect("first head");
    assert_eq!(head.id, first.id);
    let requeued = human.agent_queue_requeue(&addr, first.id).expect("requeue");
    assert_eq!(requeued.status, AgentQueueStatus::Queued);
    let head2 = human
        .agent_queue_claim_head(&addr, &identity)
        .expect("claim head again")
        .expect("first head");
    let failed = human
        .agent_queue_complete(
            &addr,
            head2.id,
            false,
            Some("failed"),
            Some("failed sk-ant-secret0123456789abcdef"),
        )
        .expect("fail item");
    assert_eq!(failed.status, AgentQueueStatus::Failed);

    let list = reader
        .list_agent_queue(&addr, true, 20)
        .expect("reader list");
    assert_eq!(list.queued_count, 0);
    assert_eq!(list.count, 2);

    let all_events = owner
        .read_global(spawn_core::event::GlobalPosition::default(), 100)
        .expect("read global");
    let queue_events: Vec<_> = all_events
        .iter()
        .filter(|e| matches!(e.event.kind, EventKind::AgentQueueUpdated { .. }))
        .collect();
    assert!(queue_events.len() >= 5);
    let dumped = serde_json::to_string(&queue_events).expect("serialize events");
    assert!(!dumped.contains("super_secret_pw"));
    assert!(!dumped.contains("ghp_012345"));
    assert!(!dumped.contains("sk-ant-secret"));
    assert!(dumped.contains(REDACTED));
}

#[test]
fn events_ingest_is_idempotent_honors_managed_sessions_and_rejects_bad_kinds() {
    let (owner, schema) = store("ar4c_events_ingest");
    let human = login_store(&schema, "spawn_human");

    owner
        .append(NewEvent {
            agent_id: AgentId::new("agent_worker_9").expect("agent"),
            session_id: SessionId::new("session_worker_9").expect("session"),
            execution_id: None,
            source: Source::Claude,
            source_event_id: Some("seed-1".to_string()),
            kind: EventKind::MessageReceived,
        })
        .expect("seed session");

    let addr = TerminalAddress::parse("t4").expect("addr");
    let origin = TerminalOrigin::SpawnManaged {
        owner_session: "session_worker_9".to_string(),
        terminal_name: "spawn-w9".to_string(),
        workspace: None,
    };
    let identity = resolve_terminal_ledger_identity(&addr, &origin);
    let events = vec![FusedAgentEvent {
        canonical_key: "tool:t1:started".to_string(),
        timestamp_ms: Some(1_700_000_000_000),
        fidelity: EventFidelity::SessionEnriched,
        origins: BTreeSet::from([EventOrigin::NativeSession, EventOrigin::HerdrPty]),
        kind: FusedEventKind::ToolStarted {
            tool_call_id: Some("t1".to_string()),
            tool_name: "Bash".to_string(),
            summary: "curl -H 'Authorization: Bearer my_secret_bearer_token' https://x".to_string(),
        },
        session_id: Some("native-w9".to_string()),
        terminal_address: None,
    }];
    let summary = summarize_agent_observability(&SummaryInput {
        events: &events,
        is_live: true,
        agent_status: AgentStatus::Working,
        active_rule: None,
        has_osc_signal: true,
        process_tree: None,
        discovery_status: SessionDiscoveryStatus::NoLivePid,
        now_ms: Some(1_700_000_000_100),
    });
    let report = FusedEventsReport {
        address: "t4".to_string(),
        engine: Some(ENGINE.to_string()),
        session: None,
        fidelity: EventFidelity::SessionEnriched,
        summary,
        process_tree: None,
        latest_key: Some("tool:t1:started".to_string()),
        cursor_reset: false,
        count: 1,
        truncated: false,
        events,
    };
    let batch = build_ledger_batch(&report, &addr, 50);
    let first = human
        .agent_events_ingest(
            &addr,
            &identity,
            report.fidelity,
            report.latest_key.clone(),
            &batch,
        )
        .expect("ingest batch");
    assert_eq!(first.agent_id, "agent_worker_9");
    assert_eq!(first.session_id, "session_worker_9");
    assert_eq!(first.inserted, 1);
    assert_eq!(first.deduplicated, 0);

    let second = human
        .agent_events_ingest(&addr, &identity, report.fidelity, report.latest_key, &batch)
        .expect("re-ingest idempotent");
    assert_eq!(second.inserted, 0);
    assert_eq!(second.deduplicated, 1);

    let bad = vec![AgentLedgerEventInput {
        source_event_id: "bad-1".to_string(),
        kind: EventKind::MessageReceived,
    }];
    assert!(matches!(
        human.agent_events_ingest(&addr, &identity, EventFidelity::ScreenOnly, None, &bad),
        Err(AgentQueueError::InvalidInput(_))
    ));

    let log = owner
        .read_global(spawn_core::event::GlobalPosition::default(), 50)
        .expect("read global");
    let obs = log
        .iter()
        .find(|e| matches!(e.event.kind, EventKind::AgentObserved { .. }))
        .expect("persisted agent.observed");
    let wire = serde_json::to_string(&obs.event.kind).expect("serialize");
    assert!(!wire.contains("my_secret_bearer_token"));
    assert!(wire.contains(REDACTED));
}

#[test]
fn non_human_roles_cannot_call_agent_queue_or_events_ingest() {
    let (_owner, schema) = store("ar4c_roles_guard");
    for role in ["spawn_reader", "spawn_supervisor", "spawn_node_gateway"] {
        let mut client = as_login(&schema, role);
        let q_err = client
            .query_one(
                "select spawn_human_agent_queue('enqueue', 't1', $1)",
                &[&json!({"fallback_agent":"agent_a","fallback_session":"session_a","key":"k1","mode":"queue","body":"hi"})],
            )
            .expect_err("denied queue");
        assert_eq!(q_err.code(), Some(&SqlState::INSUFFICIENT_PRIVILEGE));

        let e_err = client
            .query_one(
                "select spawn_human_agent_events_ingest('t1', $1)",
                &[&json!({"fallback_agent":"agent_a","fallback_session":"session_a","events":[]})],
            )
            .expect_err("denied ingest");
        assert_eq!(e_err.code(), Some(&SqlState::INSUFFICIENT_PRIVILEGE));
    }
}
