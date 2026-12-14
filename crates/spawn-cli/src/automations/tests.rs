//! Reproducible simulated overnight run & outbound verification tests (Issue #740).

use std::collections::BTreeMap;

use serde_json::json;
use spawn_core::automation::{
    AutomationState, DeliveryTarget, LongRunLimits, MisfirePolicy, OutboundAuth, OutboundState,
    OutboundVerifyOutcome, PaidUsageAuth, RunStatus, TriggerSpec,
    tz::{MS_PER_SEC, utc_ms},
};
use spawn_postgres::testing::TestSchema;
use spawn_postgres::{CompleteRunRequest, ConnectOptions, PostgresStore};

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
    let url = crate::env_value("SPAWN_TEST_DATABASE_URL")?;
    let schema = TestSchema::new(prefix);
    let store = PostgresStore::connect_in_schema_with_options(
        &url,
        schema.name(),
        &ConnectOptions::default(),
    )
    .unwrap();
    store.migrate().unwrap();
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
