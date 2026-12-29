//! Reproducible simulated overnight run & outbound verification tests (Issue #740).

use std::collections::BTreeMap;

use serde_json::json;
use spawn_core::automation::{
    AutomationState, DeliveryTarget, LongRunLimits, MisfirePolicy, OUTBOUND_SEND_LEASE_MS,
    OutboundAuth, OutboundState, OutboundVerifyOutcome, PaidUsageAuth, RunStatus, TriggerSpec,
    tz::{MS_PER_SEC, utc_ms},
};
use spawn_postgres::testing::TestSchema;
use spawn_postgres::{CompleteRunRequest, PostgresStore};

use super::{
    EventIngestRequest, OutboundChannelAdapter, OutboundSendAttempt, ingest_event,
    step_outbound_delivery, tick, timeline_json,
};

struct ControlledSandboxSink {
    send_attempts: usize,
    verify_calls: usize,
    sandbox_receipts: BTreeMap<String, String>,
}

impl OutboundChannelAdapter for ControlledSandboxSink {
    fn send(
        &mut self,
        channel: &str,
        recipient: &str,
        idempotency_key: &str,
        draft_ref: &str,
    ) -> OutboundSendAttempt {
        assert_eq!(channel, "sandbox_sink");
        assert!(recipient.ends_with(".invalid"));
        self.send_attempts += 1;
        self.sandbox_receipts.insert(
            idempotency_key.into(),
            format!("sandbox-rcpt:{idempotency_key}:{draft_ref}"),
        );
        OutboundSendAttempt::UnknownOutcome {
            detail: "simulated response timeout after remote accept".into(),
        }
    }
    fn verify(&mut self, _: &str, _: &str, idempotency_key: &str) -> OutboundVerifyOutcome {
        self.verify_calls += 1;
        match self.sandbox_receipts.get(idempotency_key) {
            Some(r) => OutboundVerifyOutcome::ConfirmedDelivered {
                receipt_id: r.clone(),
            },
            None => OutboundVerifyOutcome::ConfirmedNotDelivered {},
        }
    }
}

fn open_test_store(prefix: &str) -> Option<(PostgresStore, TestSchema)> {
    crate::env_value("SPAWN_TEST_DATABASE_URL")?;
    let schema = TestSchema::new(prefix);
    let store = schema.store();
    Some((store, schema))
}

fn create_auto(store: &PostgresStore, body: &serde_json::Value) -> i64 {
    store.human_automation("create", body).unwrap()["id"]
        .as_i64()
        .unwrap()
}

fn complete_run(
    store: &PostgresStore,
    run_id: i64,
    cost: i64,
    deliv: &str,
    outbound: OutboundState,
    decision: Option<&str>,
    finished: i64,
) {
    store
        .complete_automation_run(&CompleteRunRequest {
            run_id,
            status: RunStatus::Completed,
            cost_usd_micros: cost,
            deliverable_ref: Some(deliv.into()),
            outbound_state: outbound,
            decision_needed: decision.map(str::to_string),
            finished_at_ms: finished,
        })
        .unwrap();
}

fn seed_overnight_automations(
    store: &PostgresStore,
    mission_id: i64,
    night_start: i64,
) -> (i64, i64, i64, i64) {
    let sched = |name: &str, misfire: MisfirePolicy, target: DeliveryTarget| {
        create_auto(
            store,
            &json!({
                "mission_id": mission_id, "name": name, "brief": format!("Overnight schedule {name}"),
                "trigger_kind": "schedule",
                "trigger_spec": TriggerSpec::Schedule { cron: "0 * * * *".into(), timezone: "UTC".into(), misfire },
                "timezone": "UTC", "misfire_policy": misfire.as_str(), "delivery_target": target,
                "paid_auth": PaidUsageAuth::SubscriptionOnly {}, "outbound_auth": OutboundAuth::DraftOnly {},
                "started_at_ms": night_start, "last_slot_ms": night_start, "next_due_ms": utc_ms(2026, 5, 10, 1, 0),
            }),
        )
    };
    let skip = sched(
        "overnight-health-skip",
        MisfirePolicy::Skip {},
        DeliveryTarget::MissionReport {
            location: "overnight/health".into(),
        },
    );
    let catchup = sched(
        "overnight-digest-catchup",
        MisfirePolicy::CatchUpOnce {},
        DeliveryTarget::OutboundChannel {
            channel: "sandbox_sink".into(),
            recipient: "overnight-review@example.invalid".into(),
        },
    );
    let event = create_auto(
        store,
        &json!({
            "mission_id": mission_id, "name": "overnight-alert-event", "brief": "Triage incoming alert",
            "trigger_kind": "event",
            "trigger_spec": TriggerSpec::Event { source: "monitor".into(), event_type: "latency.spike".into() },
            "delivery_target": DeliveryTarget::OutboundChannel { channel: "sandbox_sink".into(), recipient: "oncall-sandbox@example.invalid".into() },
            "paid_auth": PaidUsageAuth::Authorized { max_usd_micros: 300_000, grant_id: "paid-overnight-1".into(), expires_at_ms: None },
            "outbound_auth": OutboundAuth::PublishAuthorized { channel: "sandbox_sink".into(), allowed_recipients: vec!["oncall-sandbox@example.invalid".into()], grant_id: "out-sandbox-1".into(), expires_at_ms: None },
            "started_at_ms": night_start,
        }),
    );
    let lr = LongRunLimits {
        max_rounds: 2,
        max_spend_usd_micros: 250_000,
        max_wall_clock_ms: 6 * 3_600 * MS_PER_SEC,
        progress_check_every_ms: 30 * 60 * MS_PER_SEC,
    };
    let longrun = create_auto(
        store,
        &json!({
            "mission_id": mission_id, "name": "overnight-refactor-goal", "brief": "Incremental benchmark sweep",
            "trigger_kind": "long_running",
            "trigger_spec": TriggerSpec::LongRunning { limits: lr.clone() },
            "delivery_target": DeliveryTarget::MissionReport { location: "overnight/refactor".into() },
            "paid_auth": PaidUsageAuth::SubscriptionOnly {}, "outbound_auth": OutboundAuth::DraftOnly {},
            "long_run_limits": lr, "started_at_ms": night_start, "next_due_ms": utc_ms(2026, 5, 10, 3, 15),
        }),
    );
    (skip, catchup, event, longrun)
}

fn verify_event_unknown_outcome_never_double_sends(
    store: &PostgresStore,
    mission_id: i64,
    event_id: i64,
) {
    let ev_req = EventIngestRequest {
        source: "monitor".into(),
        event_id: "spike-77".into(),
        event_type: "latency.spike".into(),
        summary: "p99 > 400ms".into(),
        estimated_paid_usd_micros: Some(120_000),
        now_ms: utc_ms(2026, 5, 10, 5, 0),
    };
    let ev1 = ingest_event(store, &ev_req).unwrap();
    assert_eq!(ev1[0].outcome, "admitted");
    let ev_run_id = ev1[0].run_id.unwrap();
    assert_eq!(
        ingest_event(store, &ev_req).unwrap()[0].outcome,
        "duplicate"
    );

    let t_done = utc_ms(2026, 5, 10, 5, 2);
    complete_run(
        store,
        ev_run_id,
        120_000,
        "overnight/triage/spike-77.md",
        OutboundState::DraftReady {
            draft_ref: "overnight/triage/spike-77.md".into(),
            created_at_ms: t_done,
        },
        None,
        t_done,
    );
    store
        .human_automation("approve_publish", &json!({ "run_id": ev_run_id }))
        .unwrap();

    let mut sink = ControlledSandboxSink {
        send_attempts: 0,
        verify_calls: 0,
        sandbox_receipts: BTreeMap::new(),
    };
    let ev_auto = store
        .list_automations(Some(mission_id))
        .unwrap()
        .into_iter()
        .find(|a| a.id == event_id)
        .unwrap();
    let pending = store
        .list_automation_runs(Some(event_id), None, 20)
        .unwrap()
        .pop()
        .unwrap();
    assert!(matches!(
        step_outbound_delivery(
            store,
            &ev_auto,
            &pending,
            &mut sink,
            utc_ms(2026, 5, 10, 5, 3)
        )
        .unwrap(),
        OutboundState::OutcomeUnknown { .. }
    ));
    assert_eq!((sink.send_attempts, sink.verify_calls), (1, 0));

    let unknown = store
        .list_automation_runs(Some(event_id), None, 20)
        .unwrap()
        .pop()
        .unwrap();
    assert!(matches!(
        step_outbound_delivery(
            store,
            &ev_auto,
            &unknown,
            &mut sink,
            utc_ms(2026, 5, 10, 5, 4)
        )
        .unwrap(),
        OutboundState::VerifiedPublished { .. }
    ));
    assert_eq!(
        (
            sink.send_attempts,
            sink.verify_calls,
            sink.sandbox_receipts.len()
        ),
        (1, 1, 1)
    );
}

#[test]
fn simulated_overnight_run_verifies_timeline_cost_deliverables_decisions_and_zero_real_delivery() {
    let Some((store, _schema)) = open_test_store("overnight_740") else {
        return;
    };
    let mission_id = store
        .mission_add(
            "Controlled overnight verification mission",
            &json!(["/repo/controlled-target"]),
            "owner",
        )
        .unwrap();
    let (skip, catchup, event, longrun) =
        seed_overnight_automations(&store, mission_id, utc_ms(2026, 5, 10, 0, 0));

    let wake_t = utc_ms(2026, 5, 10, 3, 15);
    assert!(tick(&store, wake_t).unwrap().1.is_some());
    assert!(
        store
            .list_automation_runs(Some(skip), None, 20)
            .unwrap()
            .is_empty()
    );

    let cu = store.list_automation_runs(Some(catchup), None, 20).unwrap();
    assert_eq!(
        (cu.len(), cu[0].slot_label.as_deref()),
        (1, Some("2026-05-10T03:00@UTC"))
    );
    let lr1 = store.list_automation_runs(Some(longrun), None, 20).unwrap();
    assert_eq!(lr1.len(), 1);

    let draft_ref = format!("mission:{mission_id}/task:{}", cu[0].task_id.unwrap());
    complete_run(
        &store,
        cu[0].id,
        0,
        &draft_ref,
        OutboundState::DraftReady {
            draft_ref: draft_ref.clone(),
            created_at_ms: wake_t + 60_000,
        },
        Some("draft deliverable ready; approve outbound publish separately"),
        wake_t + 60_000,
    );
    complete_run(
        &store,
        lr1[0].id,
        100_000,
        "overnight/refactor/round-1.md",
        OutboundState::NotRequired {},
        None,
        wake_t + 120_000,
    );

    let t4 = utc_ms(2026, 5, 10, 4, 0);
    let _ = tick(&store, t4).unwrap();
    let lr2 = store.list_automation_runs(Some(longrun), None, 20).unwrap();
    assert_eq!(lr2.len(), 2);
    complete_run(
        &store,
        lr2[1].id,
        150_000,
        "overnight/refactor/round-2.md",
        OutboundState::NotRequired {},
        None,
        t4 + 60_000,
    );
    let _ = tick(&store, utc_ms(2026, 5, 10, 4, 45)).unwrap();
    let lr_auto = store
        .list_automations(Some(mission_id))
        .unwrap()
        .into_iter()
        .find(|a| a.id == longrun)
        .unwrap();
    assert!(matches!(lr_auto.state, AutomationState::Stopped { .. }));

    verify_event_unknown_outcome_never_double_sends(&store, mission_id, event);

    let summary = &timeline_json(&store, None, Some(mission_id), 200).unwrap()["summary"];
    assert!(summary["total_runs"].as_u64().unwrap() >= 4);
    assert_eq!(
        (
            summary["total_cost_usd_micros"].as_i64(),
            summary["paid_cost_usd_micros"].as_i64()
        ),
        (Some(370_000), Some(120_000))
    );
    assert!(
        summary["deliverables"].as_array().unwrap().len() >= 4
            && !summary["decisions_needed"].as_array().unwrap().is_empty()
    );
}

struct CountingUnknownAdapter {
    sends: usize,
    verify: OutboundVerifyOutcome,
}

impl OutboundChannelAdapter for CountingUnknownAdapter {
    fn send(
        &mut self,
        _channel: &str,
        _recipient: &str,
        _idempotency_key: &str,
        _draft_ref: &str,
    ) -> OutboundSendAttempt {
        self.sends += 1;
        OutboundSendAttempt::UnknownOutcome {
            detail: "simulated timeout".into(),
        }
    }
    fn verify(&mut self, _: &str, _: &str, _: &str) -> OutboundVerifyOutcome {
        self.verify.clone()
    }
}

fn pending_outbound_run(
    store: &PostgresStore,
    mission_id: i64,
    name: &str,
    event_id: &str,
    now_ms: i64,
) -> (i64, i64) {
    let auto_id = create_auto(
        store,
        &json!({
            "mission_id": mission_id, "name": name, "brief": "Publish report",
            "trigger_kind": "event",
            "trigger_spec": TriggerSpec::Event { source: "monitor".into(), event_type: "report.ready".into() },
            "delivery_target": DeliveryTarget::OutboundChannel { channel: "sandbox_sink".into(), recipient: "ops@example.invalid".into() },
            "paid_auth": PaidUsageAuth::SubscriptionOnly {},
            "outbound_auth": OutboundAuth::PublishAuthorized {
                channel: "sandbox_sink".into(),
                allowed_recipients: vec!["ops@example.invalid".into()],
                grant_id: "out-1".into(),
                expires_at_ms: None,
            },
            "started_at_ms": now_ms,
        }),
    );
    let ingested = ingest_event(
        store,
        &EventIngestRequest {
            source: "monitor".into(),
            event_id: event_id.into(),
            event_type: "report.ready".into(),
            summary: "ready".into(),
            estimated_paid_usd_micros: None,
            now_ms,
        },
    )
    .unwrap();
    let run_id = ingested
        .iter()
        .find(|result| result.automation_id == auto_id)
        .and_then(|result| result.run_id)
        .expect("run admitted");
    let draft = "draft/out.md";
    complete_run(
        store,
        run_id,
        0,
        draft,
        OutboundState::DraftReady {
            draft_ref: draft.into(),
            created_at_ms: now_ms + 1,
        },
        None,
        now_ms + 1,
    );
    store
        .human_automation("approve_publish", &json!({ "run_id": run_id }))
        .unwrap();
    (auto_id, run_id)
}

#[test]
fn outbound_delivery_claim_prevents_duplicate_send_and_pause_race() {
    let Some((store, _schema)) = open_test_store("outbound_cas_fence") else {
        return;
    };
    let mission_id = store
        .mission_add(
            "Outbound CAS fence",
            &json!(["/repo/outbound-fence"]),
            "owner",
        )
        .unwrap();
    let t0 = utc_ms(2026, 5, 10, 0, 0);
    let (auto_id, run_id) =
        pending_outbound_run(&store, mission_id, "publish-race", "evt-race", t0);
    let auto = store
        .list_automations(Some(mission_id))
        .unwrap()
        .into_iter()
        .find(|auto| auto.id == auto_id)
        .unwrap();
    let run = store
        .list_automation_runs(Some(auto_id), None, 20)
        .unwrap()
        .into_iter()
        .find(|run| run.id == run_id)
        .unwrap();
    let mut first = CountingUnknownAdapter {
        sends: 0,
        verify: OutboundVerifyOutcome::ConfirmedNotDelivered {},
    };
    let unknown = step_outbound_delivery(&store, &auto, &run, &mut first, t0 + 2).unwrap();
    assert_eq!(first.sends, 1);
    let OutboundState::OutcomeUnknown {
        verify_attempts: 1, ..
    } = unknown
    else {
        panic!("expected OutcomeUnknown, got {unknown:?}");
    };
    // A second caller still holding the PendingPublish snapshot cannot re-send.
    let mut duplicate = CountingUnknownAdapter {
        sends: 0,
        verify: OutboundVerifyOutcome::ConfirmedNotDelivered {},
    };
    assert!(step_outbound_delivery(&store, &auto, &run, &mut duplicate, t0 + 3).is_err());
    assert_eq!(duplicate.sends, 0);
    // Retrying after confirmation preserves the attempt count.
    let fresh = store
        .list_automation_runs(Some(auto_id), None, 20)
        .unwrap()
        .into_iter()
        .find(|run| run.id == run_id)
        .unwrap();
    let mut retry = CountingUnknownAdapter {
        sends: 0,
        verify: OutboundVerifyOutcome::ConfirmedNotDelivered {},
    };
    let second = step_outbound_delivery(&store, &auto, &fresh, &mut retry, t0 + 4).unwrap();
    assert_eq!(retry.sends, 1);
    assert!(matches!(
        second,
        OutboundState::OutcomeUnknown {
            verify_attempts: 2,
            ..
        }
    ));

    let (pause_auto, pause_run) =
        pending_outbound_run(&store, mission_id, "pause-before-send", "evt-pause", t0);
    let stale_auto = store
        .list_automations(Some(mission_id))
        .unwrap()
        .into_iter()
        .find(|auto| auto.id == pause_auto)
        .unwrap();
    let stale_run = store
        .list_automation_runs(Some(pause_auto), None, 20)
        .unwrap()
        .into_iter()
        .find(|run| run.id == pause_run)
        .unwrap();
    let paused = store
        .human_automation("pause", &json!({ "id": pause_auto, "reason": "hold" }))
        .unwrap();
    assert_eq!(paused["auth_epoch"].as_i64(), Some(2));
    let mut paused_adapter = CountingUnknownAdapter {
        sends: 0,
        verify: OutboundVerifyOutcome::ConfirmedNotDelivered {},
    };
    assert!(
        step_outbound_delivery(&store, &stale_auto, &stale_run, &mut paused_adapter, t0 + 5)
            .is_err()
    );
    assert_eq!(paused_adapter.sends, 0);
    let unchanged = store
        .list_automation_runs(Some(pause_auto), None, 20)
        .unwrap()
        .into_iter()
        .find(|run| run.id == pause_run)
        .unwrap();
    assert!(matches!(
        unchanged.outbound_state,
        OutboundState::PendingPublish { .. }
    ));
}

fn claim_sending_run(
    store: &PostgresStore,
    mission_id: i64,
    name: &str,
    event_id: &str,
    t0: i64,
) -> (
    spawn_postgres::AutomationRecord,
    spawn_postgres::AutomationRunRecord,
    i64,
    OutboundState,
) {
    let (auto_id, run_id) = pending_outbound_run(store, mission_id, name, event_id, t0);
    let auto = store
        .list_automations(Some(mission_id))
        .unwrap()
        .into_iter()
        .find(|auto| auto.id == auto_id)
        .unwrap();
    let pending_run = store
        .list_automation_runs(Some(auto_id), None, 20)
        .unwrap()
        .into_iter()
        .find(|run| run.id == run_id)
        .unwrap();
    let OutboundState::PendingPublish {
        idempotency_key,
        channel,
        recipient,
        draft_ref,
    } = pending_run.outbound_state.clone()
    else {
        panic!("expected PendingPublish");
    };
    let claimed_at = t0 + 10;
    let sending = OutboundState::Sending {
        idempotency_key,
        channel,
        recipient,
        draft_ref,
        attempted_at_ms: claimed_at,
        verify_attempts: 0,
    };
    assert!(
        store
            .update_run_outbound_state(
                run_id,
                auto.auth_epoch,
                auto.generation,
                &pending_run.outbound_state,
                &sending,
                None,
            )
            .unwrap()
    );
    let claimed_run = store
        .list_automation_runs(Some(auto_id), None, 20)
        .unwrap()
        .into_iter()
        .find(|run| run.id == run_id)
        .unwrap();
    assert_eq!(claimed_run.outbound_state, sending);
    (auto, claimed_run, claimed_at, sending)
}

#[test]
fn outbound_fresh_sending_claim_rejects_concurrent_reclaim() {
    let Some((store, _schema)) = open_test_store("outbound_sending_fresh") else {
        return;
    };
    let mission_id = store
        .mission_add(
            "Outbound fresh lease",
            &json!(["/repo/outbound-fresh"]),
            "owner",
        )
        .unwrap();
    let t0 = utc_ms(2026, 5, 10, 0, 0);
    let (auto, claimed_run, claimed_at, sending) =
        claim_sending_run(&store, mission_id, "publish-fresh", "evt-fresh", t0);
    let mut concurrent = CountingUnknownAdapter {
        sends: 0,
        verify: OutboundVerifyOutcome::ConfirmedNotDelivered {},
    };
    let waited = step_outbound_delivery(
        &store,
        &auto,
        &claimed_run,
        &mut concurrent,
        claimed_at + OUTBOUND_SEND_LEASE_MS - 1,
    )
    .unwrap();
    assert_eq!(waited, sending);
    assert_eq!(concurrent.sends, 0);
    let unchanged = store
        .list_automation_runs(Some(auto.id), None, 20)
        .unwrap()
        .into_iter()
        .find(|run| run.id == claimed_run.id)
        .unwrap();
    assert_eq!(unchanged.outbound_state, sending);
    assert!(
        unchanged.decision_needed.is_none(),
        "in-flight Sending lease must not pollute decision_needed: {:?}",
        unchanged.decision_needed
    );
    store
        .human_automation("pause", &json!({ "id": auto.id, "reason": "hold" }))
        .unwrap();
    assert!(
        step_outbound_delivery(&store, &auto, &claimed_run, &mut concurrent, claimed_at + 1,)
            .is_err()
    );
    assert_eq!(concurrent.sends, 0);
}

#[test]
fn outbound_expired_sending_lease_recovers_with_incremented_attempt() {
    let Some((store, _schema)) = open_test_store("outbound_sending_expired") else {
        return;
    };
    let mission_id = store
        .mission_add(
            "Outbound expired lease",
            &json!(["/repo/outbound-expired"]),
            "owner",
        )
        .unwrap();
    let t0 = utc_ms(2026, 5, 10, 0, 0);
    let (auto, claimed_run, claimed_at, _) =
        claim_sending_run(&store, mission_id, "publish-expired", "evt-expired", t0);
    let mut recover = CountingUnknownAdapter {
        sends: 0,
        verify: OutboundVerifyOutcome::ConfirmedNotDelivered {},
    };
    let recovered = step_outbound_delivery(
        &store,
        &auto,
        &claimed_run,
        &mut recover,
        claimed_at + OUTBOUND_SEND_LEASE_MS,
    )
    .unwrap();
    assert!(matches!(
        recovered,
        OutboundState::OutcomeUnknown {
            verify_attempts: 1,
            ..
        }
    ));
    assert_eq!(recover.sends, 0);
    let unknown_run = store
        .list_automation_runs(Some(auto.id), None, 20)
        .unwrap()
        .into_iter()
        .find(|run| run.id == claimed_run.id)
        .unwrap();
    assert!(matches!(
        unknown_run.outbound_state,
        OutboundState::OutcomeUnknown {
            verify_attempts: 1,
            ..
        }
    ));
    let mut retry = CountingUnknownAdapter {
        sends: 0,
        verify: OutboundVerifyOutcome::ConfirmedNotDelivered {},
    };
    let after_retry = step_outbound_delivery(
        &store,
        &auto,
        &unknown_run,
        &mut retry,
        claimed_at + OUTBOUND_SEND_LEASE_MS + 1,
    )
    .unwrap();
    assert_eq!(retry.sends, 1);
    assert!(matches!(
        after_retry,
        OutboundState::OutcomeUnknown {
            verify_attempts: 2,
            ..
        }
    ));
}

#[test]
fn keep_residents_records_errors_and_continues_with_remaining_residents() {
    let schema = spawn_postgres::testing::TestSchema::new("supervise_keep_partial");
    let store = schema.store();
    let mut admin = postgres::Client::connect(schema.url(), postgres::NoTls).expect("admin");
    admin
        .batch_execute(&format!("set search_path to {}", schema.name()))
        .expect("search path");
    for (name, agent, session, seq) in [
        ("a_bad", "agent_resident_a_bad", "not-a-session", 1_i64),
        (
            "good",
            "agent_resident_good",
            "session_resident_good",
            2_i64,
        ),
    ] {
        admin
            .execute(
                "insert into mission_residents \
                    (name, agent_id, session_id, charter, state, proposed_by, created_at_ms, updated_at_ms) \
                 values ($1, $2, $3, 'charter', 'approved', 'owner', spawn_now_ms(), spawn_now_ms())",
                &[&name, &agent, &session],
            )
            .expect("resident");
        admin
            .execute(
                "insert into spawn_events \
                    (agent_id, session_id, execution_id, source, source_event_id, kind, session_seq, recorded_at_ms) \
                 values ($1, $2, $3, 'bridge', $4, '{\"name\":\"execution.started\"}', $5, spawn_now_ms())",
                &[
                    &agent,
                    &session,
                    &format!("exec_{name}"),
                    &format!("evt_{name}"),
                    &seq,
                ],
            )
            .expect("event");
    }
    admin
        .execute(
            "insert into spawn_events \
                (agent_id, session_id, execution_id, source, source_event_id, kind, session_seq, recorded_at_ms) \
             values ('agent_resident_good', 'session_resident_good', 'exec_good', 'bridge', 'evt_good_end', \
                '{\"name\":\"execution.ended\"}', 3, spawn_now_ms())",
            &[],
        )
        .expect("ended event");
    let error = crate::supervise::keep_residents(&store).expect_err("bad resident is recorded");
    assert!(error.contains("not-a-session"), "{error}");
    let submitted: i64 = admin
        .query_one(
            "select count(*) from spawn_commands \
              where session_id = 'session_resident_good' and principal = 'spawn-liveness'",
            &[],
        )
        .expect("count")
        .get(0);
    assert!(
        submitted >= 1,
        "remaining resident must still be revived after an earlier resident error: {error}"
    );
}
