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
use common::{admin, as_login, schema_url, store};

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
        lease_ms: None,
    }
}

#[test]
fn enqueue_replay_edit_reorder_and_cancel() {
    let (_owner, schema) = store("ar4c_queue_edit_reorder");
    let human = login_store(&schema, "spawn_human");
    let reader = login_store(&schema, "spawn_reader");
    let addr = TerminalAddress::parse("n1/t7").expect("addr");
    let identity = resolve_terminal_ledger_identity(&addr, &TerminalOrigin::External {});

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
    let identity = resolve_terminal_ledger_identity(&addr, &TerminalOrigin::External {});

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
        .agent_queue_claim_head(&addr)
        .expect("claim head")
        .expect("first head");
    assert_eq!(head.id, first.id);
    let requeued = human.agent_queue_requeue(&addr, first.id).expect("requeue");
    assert_eq!(requeued.status, AgentQueueStatus::Queued);
    let head2 = human
        .agent_queue_claim_head(&addr)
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

fn sample_observed_report() -> FusedEventsReport {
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
        discovery_status: SessionDiscoveryStatus::NoLivePid {},
        now_ms: Some(1_700_000_000_100),
    });
    FusedEventsReport {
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
    }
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
            kind: EventKind::MessageReceived {},
        })
        .expect("seed session");

    let addr = TerminalAddress::parse("t4").expect("addr");
    let origin = TerminalOrigin::SpawnManaged {
        owner_session: "session_worker_9".to_string(),
        terminal_name: "spawn-w9".to_string(),
        workspace: None,
    };
    let identity = resolve_terminal_ledger_identity(&addr, &origin);
    let report = sample_observed_report();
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
    assert!(first.agent_id.starts_with("agent_term_"), "{first:?}");
    assert!(first.session_id.starts_with("session_term_"), "{first:?}");
    assert_eq!((first.inserted, first.deduplicated), (1, 0));

    let second = human
        .agent_events_ingest(&addr, &identity, report.fidelity, report.latest_key, &batch)
        .expect("re-ingest idempotent");
    assert_eq!((second.inserted, second.deduplicated), (0, 1));

    let bad = vec![AgentLedgerEventInput {
        source_event_id: "bad-1".to_string(),
        kind: EventKind::MessageReceived {},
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
    match &obs.event.kind {
        EventKind::AgentObserved {
            managed_session_id, ..
        } => assert_eq!(managed_session_id.as_deref(), Some("session_worker_9")),
        other => panic!("unexpected kind: {other:?}"),
    }
    let worker_events = log
        .iter()
        .filter(|e| e.event.session_id.as_str() == "session_worker_9")
        .count();
    assert_eq!(worker_events, 1);
    let wire = serde_json::to_string(&obs.event.kind).expect("serialize");
    assert!(!wire.contains("my_secret_bearer_token") && wire.contains(REDACTED));
}

#[test]
fn managed_session_metadata_and_observer_session_isolation() {
    let (owner, schema) = store("ar4c_managed_meta");
    let human = login_store(&schema, "spawn_human");
    owner
        .append(NewEvent {
            agent_id: AgentId::new("agent_w11").expect("agent"),
            session_id: SessionId::new("session_w11").expect("session"),
            execution_id: None,
            source: Source::Claude,
            source_event_id: Some("seed-w11".to_string()),
            kind: EventKind::MessageReceived {},
        })
        .expect("seed worker");

    let addr = TerminalAddress::parse("t-managed").expect("addr");
    let valid_origin = TerminalOrigin::SpawnManaged {
        owner_session: "session_w11".to_string(),
        terminal_name: "w11".to_string(),
        workspace: None,
    };
    let valid_id = resolve_terminal_ledger_identity(&addr, &valid_origin);
    let (queued, _) = human
        .agent_queue_enqueue(&enqueue_params(
            &addr,
            &valid_id,
            "meta-valid",
            AgentQueueMode::Queue,
            "hello managed",
            false,
        ))
        .expect("enqueue valid");
    assert!(
        queued.agent_id.starts_with("agent_term_t-managed_"),
        "{queued:?}"
    );
    assert!(
        queued.session_id.starts_with("session_term_t-managed_"),
        "{queued:?}"
    );
    assert_eq!(queued.managed_session_id.as_deref(), Some("session_w11"));

    let forged_addr = TerminalAddress::parse("t-forged").expect("addr");
    let forged_origin = TerminalOrigin::SpawnManaged {
        owner_session: "session_nonexistent".to_string(),
        terminal_name: "forged".to_string(),
        workspace: None,
    };
    let forged_id = resolve_terminal_ledger_identity(&forged_addr, &forged_origin);
    let (forged, _) = human
        .agent_queue_enqueue(&enqueue_params(
            &forged_addr,
            &forged_id,
            "meta-forged",
            AgentQueueMode::Queue,
            "hello forged",
            false,
        ))
        .expect("enqueue forged");
    assert!(
        forged.session_id.starts_with("session_term_t-forged_"),
        "{forged:?}"
    );
    assert_eq!(forged.managed_session_id, None);
    let worker_events = owner
        .read_global(spawn_core::event::GlobalPosition::default(), 50)
        .expect("read global")
        .into_iter()
        .filter(|e| e.event.session_id.as_str() == "session_w11")
        .count();
    assert_eq!(worker_events, 1);
}

#[test]
fn stale_delivering_lease_expires_and_allows_auto_and_requeue() {
    let (owner, schema) = store("ar4c_lease_expiry");
    let human = login_store(&schema, "spawn_human");
    let reader = login_store(&schema, "spawn_reader");
    let addr = TerminalAddress::parse("t-lease").expect("addr");
    let identity = resolve_terminal_ledger_identity(&addr, &TerminalOrigin::External {});

    let mut p1 = enqueue_params(
        &addr,
        &identity,
        "lease-1",
        AgentQueueMode::Auto,
        "first slow message",
        true,
    );
    p1.lease_ms = Some(1_000);
    let (first, _) = human.agent_queue_enqueue(&p1).expect("claim first");
    assert_eq!(first.status, AgentQueueStatus::Delivering);
    assert_eq!(first.lease_ms, 1_000);
    assert!(first.claimed_at_ms.is_some());
    assert_eq!(reader.count_open_agent_queue(&addr).expect("open 1"), 1);

    let mut admin_client = admin(&schema);
    admin_client
        .execute(
            "update spawn_agent_queue set claimed_at_ms = claimed_at_ms - 5000 where id = $1",
            &[&first.id],
        )
        .expect("expire claimed lease");
    assert_eq!(reader.count_open_agent_queue(&addr).expect("open 0"), 0);

    let (second, _) = human
        .agent_queue_enqueue(&enqueue_params(
            &addr,
            &identity,
            "lease-2",
            AgentQueueMode::Auto,
            "second claimed immediately",
            true,
        ))
        .expect("auto after expired lease");
    assert_eq!(second.status, AgentQueueStatus::Delivering);

    let expired = reader
        .get_agent_queue_item(&addr, first.id)
        .expect("get first")
        .expect("exists");
    assert_eq!(expired.status, AgentQueueStatus::Failed);
    assert_eq!(expired.error.as_deref(), Some("delivery_lease_expired"));
    assert_eq!(expired.claimed_at_ms, None);

    let all_events = owner
        .read_global(spawn_core::event::GlobalPosition::default(), 50)
        .expect("read global");
    assert!(all_events.iter().any(|e| matches!(
        &e.event.kind,
        EventKind::AgentQueueUpdated { queue_id, action, .. }
            if *queue_id == first.id && action == "lease_expired"
    )));

    let requeued = human
        .agent_queue_requeue(&addr, first.id)
        .expect("requeue failed item");
    assert_eq!(requeued.status, AgentQueueStatus::Queued);
    assert_eq!(requeued.error, None);
    assert_eq!(requeued.claimed_at_ms, None);
}

#[test]
fn idempotent_replay_checks_immutable_initial_fingerprint() {
    let (_owner, schema) = store("ar4c_replay_immutable");
    let human = login_store(&schema, "spawn_human");
    let addr = TerminalAddress::parse("t-replay").expect("addr");
    let identity = resolve_terminal_ledger_identity(&addr, &TerminalOrigin::External {});

    let (orig, replayed) = human
        .agent_queue_enqueue(&enqueue_params(
            &addr,
            &identity,
            "k-mut",
            AgentQueueMode::Queue,
            "orig",
            false,
        ))
        .expect("enqueue orig");
    assert!(!replayed);

    let edited = human
        .agent_queue_edit(&addr, orig.id, "edited")
        .expect("edit");
    assert_eq!(edited.text, "edited");

    let (r1, replayed1) = human
        .agent_queue_enqueue(&enqueue_params(
            &addr,
            &identity,
            "k-mut",
            AgentQueueMode::Queue,
            "orig",
            false,
        ))
        .expect("replay after edit");
    assert!(replayed1);
    assert_eq!(r1.id, orig.id);
    assert_eq!(r1.text, "edited");

    let promoted = human.agent_queue_promote(&addr, orig.id).expect("promote");
    assert_eq!(promoted.mode, AgentQueueMode::Steer);
    assert_eq!(promoted.status, AgentQueueStatus::Delivering);

    let (r2, replayed2) = human
        .agent_queue_enqueue(&enqueue_params(
            &addr,
            &identity,
            "k-mut",
            AgentQueueMode::Queue,
            "orig",
            false,
        ))
        .expect("replay after promote");
    assert!(replayed2);
    assert_eq!(r2.mode, AgentQueueMode::Steer);
    assert_eq!(r2.status, AgentQueueStatus::Delivering);

    assert!(matches!(
        human.agent_queue_enqueue(&enqueue_params(
            &addr,
            &identity,
            "k-mut",
            AgentQueueMode::Steer,
            "orig",
            false,
        )),
        Err(AgentQueueError::Conflict(_))
    ));
    assert!(matches!(
        human.agent_queue_enqueue(&enqueue_params(
            &addr,
            &identity,
            "k-mut",
            AgentQueueMode::Queue,
            "other",
            false,
        )),
        Err(AgentQueueError::Conflict(_))
    ));
}

#[test]
fn complete_requires_delivering_and_enforces_closed_audit_actions() {
    let (_owner, schema) = store("ar4c_complete_guards");
    let human = login_store(&schema, "spawn_human");
    let mut human_client = as_login(&schema, "spawn_human");
    let addr = TerminalAddress::parse("t-complete").expect("addr");
    let identity = resolve_terminal_ledger_identity(&addr, &TerminalOrigin::External {});

    let (queued, _) = human
        .agent_queue_enqueue(&enqueue_params(
            &addr,
            &identity,
            "c-1",
            AgentQueueMode::Queue,
            "wait",
            false,
        ))
        .expect("enqueue");
    assert!(matches!(
        human.agent_queue_complete(&addr, queued.id, true, Some("delivered"), None),
        Err(AgentQueueError::Conflict(_))
    ));

    let claimed = human
        .agent_queue_claim_head(&addr)
        .expect("claim")
        .expect("head");
    for (delivered, bad_action) in [
        (true, "bogus_sk-ant-secret01"),
        (true, "failed"),
        (false, "steered"),
    ] {
        let rust_err = human
            .agent_queue_complete(&addr, claimed.id, delivered, Some(bad_action), None)
            .expect_err("rust rejects bad audit_action");
        assert!(matches!(rust_err, AgentQueueError::InvalidInput(_)));
        assert!(!format!("{rust_err:?}").contains(bad_action));
        let sql_err = human_client
            .query_one(
                "select spawn_human_agent_queue('complete', 't-complete', $1)",
                &[&json!({"id": claimed.id, "delivered": delivered, "audit_action": bad_action})],
            )
            .expect_err("sql rejects bad audit_action");
        assert_eq!(sql_err.code(), Some(&SqlState::INVALID_PARAMETER_VALUE));
        assert!(!sql_err.to_string().contains(bad_action));
    }

    let done = human
        .agent_queue_complete(&addr, claimed.id, true, Some("steered"), None)
        .expect("complete delivered");
    assert_eq!(done.status, AgentQueueStatus::Delivered);
    assert_eq!(done.claimed_at_ms, None);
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

#[test]
fn a_repeated_queue_key_returns_the_stored_row_without_a_second_write() {
    let (_owner, schema) = store("ar4c_idempotent_revision_contract");
    let human = login_store(&schema, "spawn_human");
    let mut client = admin(&schema);
    let addr = TerminalAddress::parse("t-idem-rev").expect("addr");
    let identity = resolve_terminal_ledger_identity(&addr, &TerminalOrigin::External {});

    let (first, replayed_first) = human
        .agent_queue_enqueue(&enqueue_params(
            &addr,
            &identity,
            "idem-key-1",
            AgentQueueMode::Queue,
            "initial body",
            false,
        ))
        .expect("initial enqueue");
    assert!(!replayed_first);
    assert_eq!(first.revision, 1);

    let (second, replayed_second) = human
        .agent_queue_enqueue(&enqueue_params(
            &addr,
            &identity,
            "idem-key-1",
            AgentQueueMode::Queue,
            "initial body",
            false,
        ))
        .expect("replayed enqueue");
    assert!(replayed_second);
    assert_eq!(second.id, first.id);
    assert_eq!(second.revision, first.revision);

    let row_count: i64 = client
        .query_one(
            "select count(*) from spawn_agent_queue where idempotency_key = 'idem-key-1'",
            &[],
        )
        .expect("count queue rows")
        .get(0);
    assert_eq!(row_count, 1, "replayed key must not insert a second row");

    let edited1 = human
        .agent_queue_edit(&addr, first.id, "edit one")
        .expect("first edit");
    assert_eq!(edited1.revision, first.revision + 1);
    let edited2 = human
        .agent_queue_edit(&addr, first.id, "edit two")
        .expect("second edit");
    assert_eq!(edited2.revision, first.revision + 2);
}

#[test]
fn a_finished_queue_row_never_returns_to_queued() {
    let (_owner, schema) = store("ar4c_terminal_contract");
    let human = login_store(&schema, "spawn_human");
    let addr = TerminalAddress::parse("t-terminal").expect("addr");
    let identity = resolve_terminal_ledger_identity(&addr, &TerminalOrigin::External {});
    let enqueue = |key: &str, text: &str| {
        human
            .agent_queue_enqueue(&enqueue_params(
                &addr,
                &identity,
                key,
                AgentQueueMode::Queue,
                text,
                false,
            ))
            .expect("enqueue")
            .0
    };
    let assert_closed = |id: i64, requeue_blocked: bool| {
        assert!(matches!(
            human.agent_queue_edit(&addr, id, "nope"),
            Err(AgentQueueError::Conflict(_))
        ));
        assert!(matches!(
            human.agent_queue_promote(&addr, id),
            Err(AgentQueueError::Conflict(_))
        ));
        assert!(matches!(
            human.agent_queue_cancel(&addr, id),
            Err(AgentQueueError::Conflict(_))
        ));
        if requeue_blocked {
            assert!(matches!(
                human.agent_queue_requeue(&addr, id),
                Err(AgentQueueError::Conflict(_))
            ));
        }
        assert!(
            human
                .agent_queue_claim_head(&addr)
                .expect("claim")
                .is_none()
        );
    };

    // Delivered and cancelled rows are strictly terminal (requeue also refused).
    let item_deliv = enqueue("term-delivered", "deliver me");
    let claimed = human
        .agent_queue_claim_head(&addr)
        .expect("claim")
        .expect("head");
    assert_eq!(claimed.id, item_deliv.id);
    let delivered = human
        .agent_queue_complete(&addr, claimed.id, true, Some("delivered"), None)
        .expect("complete delivered");
    assert_eq!(delivered.status, AgentQueueStatus::Delivered);
    assert_closed(delivered.id, true);

    let item_cancel = enqueue("term-cancelled", "cancel me");
    let cancelled = human
        .agent_queue_cancel(&addr, item_cancel.id)
        .expect("cancel");
    assert_eq!(cancelled.status, AgentQueueStatus::Cancelled);
    assert_closed(cancelled.id, true);

    // Failed rows are never auto-claimed or edited/promoted/cancelled back to queued.
    let item_fail = enqueue("term-failed", "fail me");
    let claimed_fail = human
        .agent_queue_claim_head(&addr)
        .expect("claim")
        .expect("head");
    assert_eq!(claimed_fail.id, item_fail.id);
    let failed = human
        .agent_queue_complete(&addr, claimed_fail.id, false, Some("failed"), Some("boom"))
        .expect("complete failed");
    assert_eq!(failed.status, AgentQueueStatus::Failed);
    assert_closed(failed.id, false);
}
