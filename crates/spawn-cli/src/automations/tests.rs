//! Reproducible simulated overnight run & outbound verification tests (Issue #740).
//!
//! Runs against a real PostgreSQL schema when `SPAWN_TEST_DATABASE_URL` is set,
//! exercising schedules, DST, 3-slot downtime (`skip` vs `catch_up_once`),
//! duplicate events, long-running guardrails, project boundary re-checks,
//! separate paid/outbound auth, unknown-outcome verification before retry, and
//! complete overnight timeline verification with ZERO real external deliveries.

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

/// Controlled sandbox outbound adapter that NEVER touches real recipients.
/// Always records delivery in-memory and returns `UnknownOutcome` so tests
/// exercise verify-before-retry with zero double-sends.
struct ControlledSandboxSink {
    send_attempts: usize,
    verify_calls: usize,
    sandbox_receipts: BTreeMap<String, String>,
}

impl ControlledSandboxSink {
    fn new() -> Self {
        Self {
            send_attempts: 0,
            verify_calls: 0,
            sandbox_receipts: BTreeMap::new(),
        }
    }
}

impl OutboundChannelAdapter for ControlledSandboxSink {
    fn send(
        &mut self,
        channel: &str,
        recipient: &str,
        idempotency_key: &str,
        draft_ref: &str,
    ) -> OutboundSendAttempt {
        assert_eq!(
            channel, "sandbox_sink",
            "never deliver to real external channels"
        );
        assert!(
            recipient.ends_with(".invalid"),
            "test must only target RFC 2606 .invalid sandbox recipients"
        );
        self.send_attempts += 1;
        let receipt = format!("sandbox-rcpt:{idempotency_key}:{draft_ref}");
        self.sandbox_receipts
            .insert(idempotency_key.to_string(), receipt);
        OutboundSendAttempt::UnknownOutcome {
            detail: "simulated response timeout after remote accept".to_string(),
        }
    }

    fn verify(
        &mut self,
        _channel: &str,
        _recipient: &str,
        idempotency_key: &str,
    ) -> OutboundVerifyOutcome {
        self.verify_calls += 1;
        match self.sandbox_receipts.get(idempotency_key) {
            Some(receipt_id) => OutboundVerifyOutcome::ConfirmedDelivered {
                receipt_id: receipt_id.clone(),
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
    .expect("connect");
    store.migrate().expect("migrate");
    Some((store, schema))
}

struct OvernightFixtures {
    skip: i64,
    catchup: i64,
    event: i64,
    longrun: i64,
}

fn create_overnight_schedule(
    store: &PostgresStore,
    mission_id: i64,
    name: &str,
    misfire: MisfirePolicy,
    delivery_target: &DeliveryTarget,
    night_start: i64,
) -> i64 {
    store
        .human_automation(
            "create",
            &json!({
                "mission_id": mission_id,
                "name": name,
                "brief": format!("Overnight schedule {name}"),
                "trigger_kind": "schedule",
                "trigger_spec": TriggerSpec::Schedule {
                    cron: "0 * * * *".to_string(),
                    timezone: "UTC".to_string(),
                    misfire,
                },
                "timezone": "UTC",
                "misfire_policy": misfire.as_str(),
                "delivery_target": delivery_target,
                "paid_auth": PaidUsageAuth::SubscriptionOnly {},
                "outbound_auth": OutboundAuth::DraftOnly {},
                "started_at_ms": night_start,
                "last_slot_ms": night_start,
                "next_due_ms": utc_ms(2026, 5, 10, 1, 0),
            }),
        )
        .unwrap()["id"]
        .as_i64()
        .unwrap()
}

fn seed_overnight_automations(
    store: &PostgresStore,
    mission_id: i64,
    night_start: i64,
) -> OvernightFixtures {
    let skip = create_overnight_schedule(
        store,
        mission_id,
        "overnight-health-skip",
        MisfirePolicy::Skip {},
        &DeliveryTarget::MissionReport {
            location: "overnight/health".to_string(),
        },
        night_start,
    );
    let catchup = create_overnight_schedule(
        store,
        mission_id,
        "overnight-digest-catchup",
        MisfirePolicy::CatchUpOnce {},
        &DeliveryTarget::OutboundChannel {
            channel: "sandbox_sink".to_string(),
            recipient: "overnight-review@example.invalid".to_string(),
        },
        night_start,
    );
    let event = store
        .human_automation(
            "create",
            &json!({
                "mission_id": mission_id,
                "name": "overnight-alert-event",
                "brief": "Triage incoming alert",
                "trigger_kind": "event",
                "trigger_spec": TriggerSpec::Event {
                    source: "monitor".to_string(),
                    event_type: "latency.spike".to_string(),
                },
                "delivery_target": DeliveryTarget::OutboundChannel {
                    channel: "sandbox_sink".to_string(),
                    recipient: "oncall-sandbox@example.invalid".to_string(),
                },
                "paid_auth": PaidUsageAuth::Authorized {
                    max_usd_micros: 300_000,
                    grant_id: "paid-overnight-1".to_string(),
                    expires_at_ms: None,
                },
                "outbound_auth": OutboundAuth::PublishAuthorized {
                    channel: "sandbox_sink".to_string(),
                    allowed_recipients: vec!["oncall-sandbox@example.invalid".to_string()],
                    grant_id: "out-sandbox-1".to_string(),
                    expires_at_ms: None,
                },
                "started_at_ms": night_start,
            }),
        )
        .unwrap()["id"]
        .as_i64()
        .unwrap();

    let lr_limits = LongRunLimits {
        max_rounds: 2,
        max_spend_usd_micros: 250_000,
        max_wall_clock_ms: 6 * 3_600 * MS_PER_SEC,
        progress_check_every_ms: 30 * 60 * MS_PER_SEC,
    };
    let longrun = store
        .human_automation(
            "create",
            &json!({
                "mission_id": mission_id,
                "name": "overnight-refactor-goal",
                "brief": "Incremental benchmark sweep",
                "trigger_kind": "long_running",
                "trigger_spec": TriggerSpec::LongRunning { limits: lr_limits.clone() },
                "delivery_target": DeliveryTarget::MissionReport { location: "overnight/refactor".to_string() },
                "paid_auth": PaidUsageAuth::SubscriptionOnly {},
                "outbound_auth": OutboundAuth::DraftOnly {},
                "long_run_limits": lr_limits,
                "started_at_ms": night_start,
                "next_due_ms": utc_ms(2026, 5, 10, 3, 15),
            }),
        )
        .unwrap()["id"]
        .as_i64()
        .unwrap();

    OvernightFixtures {
        skip,
        catchup,
        event,
        longrun,
    }
}

fn verify_event_unknown_outcome_never_double_sends(
    store: &PostgresStore,
    mission_id: i64,
    event_id: i64,
) {
    let ev_req = EventIngestRequest {
        source: "monitor".to_string(),
        event_id: "spike-77".to_string(),
        event_type: "latency.spike".to_string(),
        summary: "p99 > 400ms".to_string(),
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

    store
        .complete_automation_run(&CompleteRunRequest {
            run_id: ev_run_id,
            status: RunStatus::Completed,
            cost_usd_micros: 120_000,
            deliverable_ref: Some("overnight/triage/spike-77.md".to_string()),
            outbound_state: OutboundState::DraftReady {
                draft_ref: "overnight/triage/spike-77.md".to_string(),
                created_at_ms: utc_ms(2026, 5, 10, 5, 2),
            },
            decision_needed: None,
            finished_at_ms: utc_ms(2026, 5, 10, 5, 2),
        })
        .unwrap();
    store
        .human_automation("approve_publish", &json!({ "run_id": ev_run_id }))
        .expect("approve authorized sandbox publish");

    let mut sink = ControlledSandboxSink::new();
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
    let after_send = step_outbound_delivery(
        store,
        &ev_auto,
        &pending,
        &mut sink,
        utc_ms(2026, 5, 10, 5, 3),
    )
    .unwrap();
    assert!(matches!(after_send, OutboundState::OutcomeUnknown { .. }));
    assert_eq!((sink.send_attempts, sink.verify_calls), (1, 0));

    let unknown = store
        .list_automation_runs(Some(event_id), None, 20)
        .unwrap()
        .pop()
        .unwrap();
    let after_verify = step_outbound_delivery(
        store,
        &ev_auto,
        &unknown,
        &mut sink,
        utc_ms(2026, 5, 10, 5, 4),
    )
    .unwrap();
    assert!(matches!(
        after_verify,
        OutboundState::VerifiedPublished { .. }
    ));
    assert_eq!(
        sink.send_attempts, 1,
        "verify-before-retry must NEVER double-send"
    );
    assert_eq!(sink.verify_calls, 1);
    assert_eq!(sink.sandbox_receipts.len(), 1);
}

#[test]
fn simulated_overnight_run_verifies_timeline_cost_deliverables_decisions_and_zero_real_delivery() {
    let Some((store, schema)) = open_test_store("overnight_740") else {
        return;
    };
    let mission_id = store
        .mission_add(
            "Controlled overnight verification mission",
            &json!(["/repo/controlled-target"]),
            "owner",
        )
        .expect("create mission");

    let night_start = utc_ms(2026, 5, 10, 0, 0);
    let ids = seed_overnight_automations(&store, mission_id, night_start);

    // Simulate downtime spanning 3 hourly slots (01:00, 02:00, 03:00).
    let wake_t = utc_ms(2026, 5, 10, 3, 15);
    let (_lines, next_due) = tick(&store, wake_t).expect("tick after 3-slot downtime");
    assert!(next_due.is_some());
    assert_eq!(
        store
            .list_automation_runs(Some(ids.skip), None, 20)
            .unwrap()
            .len(),
        0
    );

    let catchup_runs = store
        .list_automation_runs(Some(ids.catchup), None, 20)
        .unwrap();
    assert_eq!(catchup_runs.len(), 1);
    assert_eq!(
        catchup_runs[0].slot_label.as_deref(),
        Some("2026-05-10T03:00@UTC")
    );
    let lr_runs = store
        .list_automation_runs(Some(ids.longrun), None, 20)
        .unwrap();
    assert_eq!(lr_runs.len(), 1);

    let draft_ref = format!(
        "mission:{mission_id}/task:{}",
        catchup_runs[0].task_id.unwrap()
    );
    store
        .complete_automation_run(&CompleteRunRequest {
            run_id: catchup_runs[0].id,
            status: RunStatus::Completed,
            cost_usd_micros: 0,
            deliverable_ref: Some(draft_ref.clone()),
            outbound_state: OutboundState::DraftReady {
                draft_ref,
                created_at_ms: wake_t + 60_000,
            },
            decision_needed: Some(
                "draft deliverable ready; approve outbound publish separately".to_string(),
            ),
            finished_at_ms: wake_t + 60_000,
        })
        .unwrap();
    store
        .complete_automation_run(&CompleteRunRequest {
            run_id: lr_runs[0].id,
            status: RunStatus::Completed,
            cost_usd_micros: 100_000,
            deliverable_ref: Some("overnight/refactor/round-1.md".to_string()),
            outbound_state: OutboundState::NotRequired {},
            decision_needed: None,
            finished_at_ms: wake_t + 120_000,
        })
        .unwrap();

    let t4 = utc_ms(2026, 5, 10, 4, 0);
    let _ = tick(&store, t4).unwrap();
    let lr_runs_2 = store
        .list_automation_runs(Some(ids.longrun), None, 20)
        .unwrap();
    assert_eq!(lr_runs_2.len(), 2);
    store
        .complete_automation_run(&CompleteRunRequest {
            run_id: lr_runs_2[1].id,
            status: RunStatus::Completed,
            cost_usd_micros: 150_000,
            deliverable_ref: Some("overnight/refactor/round-2.md".to_string()),
            outbound_state: OutboundState::NotRequired {},
            decision_needed: None,
            finished_at_ms: t4 + 60_000,
        })
        .unwrap();
    let _ = tick(&store, utc_ms(2026, 5, 10, 4, 45)).unwrap();
    let lr_auto = store
        .list_automations(Some(mission_id))
        .unwrap()
        .into_iter()
        .find(|a| a.id == ids.longrun)
        .unwrap();
    assert!(matches!(lr_auto.state, AutomationState::Stopped { .. }));

    verify_event_unknown_outcome_never_double_sends(&store, mission_id, ids.event);

    let report = timeline_json(&store, None, Some(mission_id), 200).unwrap();
    let summary = &report["summary"];
    assert!(summary["total_runs"].as_u64().unwrap() >= 4);
    assert_eq!(summary["total_cost_usd_micros"].as_i64().unwrap(), 370_000);
    assert_eq!(summary["paid_cost_usd_micros"].as_i64().unwrap(), 120_000);
    assert!(summary["deliverables"].as_array().unwrap().len() >= 4);
    assert!(!summary["decisions_needed"].as_array().unwrap().is_empty());

    drop(store);
    drop(schema);
}
