//! Audit 17 regression coverage: paid-cap spend accounting, long-run spin/recovery,
//! and scheduled in-flight retry pacing.

use serde_json::json;
use spawn_core::automation::{
    AutomationState, DeliveryTarget, LongRunLimits, MisfirePolicy, OutboundAuth, PaidUsageAuth,
    RunStatus, TriggerSpec,
    tz::{MS_PER_SEC, utc_ms},
};
use spawn_postgres::PostgresStore;
use spawn_postgres::testing::TestSchema;

use super::{EventIngestRequest, ingest_event, tick};

fn create_auto(store: &PostgresStore, body: &serde_json::Value) -> i64 {
    store.human_automation("create", body).unwrap()["id"]
        .as_i64()
        .unwrap()
}

fn automation(
    store: &PostgresStore,
    mission_id: i64,
    auto_id: i64,
) -> spawn_postgres::AutomationRecord {
    store
        .list_automations(Some(mission_id))
        .unwrap()
        .into_iter()
        .find(|auto| auto.id == auto_id)
        .unwrap()
}

fn runs(store: &PostgresStore, auto_id: i64) -> Vec<spawn_postgres::AutomationRunRecord> {
    store.list_automation_runs(Some(auto_id), None, 50).unwrap()
}

fn insert_cost(
    client: &mut postgres::Client,
    message_id: &str,
    task_id: i64,
    mission_id: i64,
    usd: &str,
) {
    client
        .execute(
            "insert into spawn_cost_messages (usage_source, message_id, execution_id, agent_id, \
                session_id, task_id, mission_id, model, at_ms, input_tokens, output_tokens, \
                cache_write_tokens, cache_read_tokens, usd, event_id, event_at_ms, recorded_at_ms) \
             values ('claude', $1, 'exec-audit17', 'agent-audit17', 'session-audit17', $2, $3, \
                'test-model', 0, 1, 1, 0, 0, $4::text::numeric, 1, 0, 0)",
            &[&message_id, &task_id, &mission_id, &usd],
        )
        .unwrap();
}

#[test]
fn automation_paid_cap_trips_after_tick_reconciles_authoritative_task_cost() {
    let schema = TestSchema::new("auto_paid_cap_tick");
    let store = schema.store();
    let mut db = spawn_postgres::testing::common::admin(&schema);
    let mission_id = store
        .mission_add("Paid cap tick", &json!(["/repo/paid-cap"]), "owner")
        .unwrap();
    let t0 = utc_ms(2026, 5, 10, 0, 0);
    let auto_id = create_auto(
        &store,
        &json!({
            "mission_id": mission_id, "name": "paid-event", "brief": "Handle invoice",
            "trigger_kind": "event",
            "trigger_spec": TriggerSpec::Event { source: "billing".into(), event_type: "invoice.paid".into() },
            "delivery_target": DeliveryTarget::MissionReport { location: "billing".into() },
            "paid_auth": PaidUsageAuth::Authorized {
                max_usd_micros: 100_000, grant_id: "paid-audit17".into(), expires_at_ms: None,
            },
            "outbound_auth": OutboundAuth::DraftOnly {},
            "started_at_ms": t0,
        }),
    );

    let first = ingest_event(
        &store,
        &EventIngestRequest {
            source: "billing".into(),
            event_id: "evt-1".into(),
            event_type: "invoice.paid".into(),
            summary: "first".into(),
            estimated_paid_usd_micros: Some(40_000),
            now_ms: t0,
        },
    )
    .unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].outcome, "admitted");
    let run_id = first[0].run_id.unwrap();
    let task_id = first[0].task_id.unwrap();
    insert_cost(&mut db, "audit17-cost-1", task_id, mission_id, "0.08");
    db.execute(
        "update mission_tasks set state = 'reported' where id = $1",
        &[&task_id],
    )
    .unwrap();

    let (lines, _) = tick(&store, t0 + 1_000).unwrap();
    assert!(
        lines
            .iter()
            .any(|line| line.contains("reconciled as completed")),
        "{lines:?}"
    );
    let auto = automation(&store, mission_id, auto_id);
    assert_eq!((auto.spent_usd_micros, auto.rounds_completed), (80_000, 1));
    let done = runs(&store, auto_id)
        .into_iter()
        .find(|run| run.id == run_id)
        .unwrap();
    assert_eq!(
        (done.status, done.cost_usd_micros),
        (RunStatus::Completed, 80_000)
    );

    let second = ingest_event(
        &store,
        &EventIngestRequest {
            source: "billing".into(),
            event_id: "evt-2".into(),
            event_type: "invoice.paid".into(),
            summary: "second".into(),
            estimated_paid_usd_micros: Some(40_000),
            now_ms: t0 + 2_000,
        },
    )
    .unwrap();
    assert_eq!(second[0].outcome, "blocked");
    let blocked = runs(&store, auto_id)
        .into_iter()
        .find(|run| run.id == second[0].run_id.unwrap())
        .unwrap();
    assert_eq!(blocked.status, RunStatus::Blocked);
    assert!(
        blocked
            .block_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("paid_cap_exceeded")),
        "{:?}",
        blocked.block_reason
    );
    assert_eq!(
        automation(&store, mission_id, auto_id).spent_usd_micros,
        80_000
    );
}

fn create_long_run(store: &PostgresStore, mission_id: i64, t0: i64) -> (i64, LongRunLimits) {
    let limits = LongRunLimits {
        max_rounds: 3,
        max_spend_usd_micros: 1_000_000,
        max_wall_clock_ms: 3_600 * MS_PER_SEC,
        progress_check_every_ms: 60 * MS_PER_SEC,
    };
    let auto_id = create_auto(
        store,
        &json!({
            "mission_id": mission_id, "name": "long-goal", "brief": "Incremental rounds",
            "trigger_kind": "long_running",
            "trigger_spec": TriggerSpec::LongRunning { limits: limits.clone() },
            "delivery_target": DeliveryTarget::MissionReport { location: "longrun".into() },
            "paid_auth": PaidUsageAuth::SubscriptionOnly {}, "outbound_auth": OutboundAuth::DraftOnly {},
            "long_run_limits": limits, "started_at_ms": t0, "last_slot_ms": t0, "next_due_ms": t0,
        }),
    );
    (auto_id, limits)
}

#[test]
fn automation_long_running_cancelled_task_advances_attempt_and_next_due() {
    let schema = TestSchema::new("auto_longrun_cancel");
    let store = schema.store();
    let mut db = spawn_postgres::testing::common::admin(&schema);
    let mission_id = store
        .mission_add("Long run cancel", &json!(["/repo/longrun-cancel"]), "owner")
        .unwrap();
    let t0 = utc_ms(2026, 5, 10, 0, 0);
    let (auto_id, limits) = create_long_run(&store, mission_id, t0);

    let _ = tick(&store, t0).unwrap();
    let first = runs(&store, auto_id);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].status, RunStatus::Running);
    let task_id = first[0].task_id.unwrap();
    db.execute(
        "update mission_tasks set state = 'cancelled' where id = $1",
        &[&task_id],
    )
    .unwrap();

    let t1 = t0 + limits.progress_check_every_ms;
    let _ = tick(&store, t1).unwrap();
    let after = runs(&store, auto_id);
    assert_eq!(after.len(), 2);
    assert_eq!(after[0].status, RunStatus::Cancelled);
    assert_eq!(after[1].status, RunStatus::Running);
    assert!(after[1].task_id.is_some());
    assert_ne!(after[0].dedup_key, after[1].dedup_key);
    let auto = automation(&store, mission_id, auto_id);
    assert!(
        auto.next_due_ms.is_some_and(|due| due > t1),
        "{:?}",
        auto.next_due_ms
    );

    // Ticking before the future retry deadline must not spin or admit another run.
    let (lines, _) = tick(&store, t1 + 1).unwrap();
    assert!(lines.is_empty(), "{lines:?}");
    assert_eq!(runs(&store, auto_id).len(), 2);
}

#[test]
fn automation_long_running_paused_mission_blocks_sleeps_then_recovers() {
    let schema = TestSchema::new("auto_longrun_paused");
    let store = schema.store();
    let mission_id = store
        .mission_add("Long run paused", &json!(["/repo/longrun-paused"]), "owner")
        .unwrap();
    let t0 = utc_ms(2026, 5, 10, 0, 0);
    let (auto_id, limits) = create_long_run(&store, mission_id, t0);
    store.mission_pause(mission_id, Some("hold")).unwrap();

    let _ = tick(&store, t0).unwrap();
    let first = runs(&store, auto_id);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].status, RunStatus::Blocked);
    assert!(first[0].task_id.is_none());
    let auto = automation(&store, mission_id, auto_id);
    assert!(matches!(auto.state, AutomationState::Active {}));
    assert!(
        auto.next_due_ms.is_some_and(|due| due > t0),
        "{:?}",
        auto.next_due_ms
    );

    let t1 = t0 + limits.progress_check_every_ms;
    let _ = tick(&store, t1).unwrap();
    let second = runs(&store, auto_id);
    assert_eq!(second.len(), 2);
    assert!(second.iter().all(|run| run.status == RunStatus::Blocked));
    let auto = automation(&store, mission_id, auto_id);
    assert!(
        auto.next_due_ms.is_some_and(|due| due > t1),
        "{:?}",
        auto.next_due_ms
    );

    store.mission_resume(mission_id).unwrap();
    let t2 = t1 + limits.progress_check_every_ms;
    let _ = tick(&store, t2).unwrap();
    let recovered = runs(&store, auto_id);
    assert_eq!(recovered.len(), 3);
    assert_eq!(recovered[2].status, RunStatus::Running);
    assert!(recovered[2].task_id.is_some());
    let auto = automation(&store, mission_id, auto_id);
    assert!(
        auto.next_due_ms.is_some_and(|due| due > t2),
        "{:?}",
        auto.next_due_ms
    );
}

fn create_hourly_schedule(
    store: &PostgresStore,
    mission_id: i64,
    misfire: MisfirePolicy,
    t0: i64,
) -> i64 {
    create_auto(
        store,
        &json!({
            "mission_id": mission_id, "name": format!("hourly-{}", misfire.as_str()),
            "brief": "Hourly sweep", "trigger_kind": "schedule",
            "trigger_spec": TriggerSpec::Schedule {
                cron: "0 * * * *".into(), timezone: "UTC".into(), misfire,
            },
            "timezone": "UTC", "misfire_policy": misfire.as_str(),
            "delivery_target": DeliveryTarget::MissionReport { location: "hourly".into() },
            "paid_auth": PaidUsageAuth::SubscriptionOnly {}, "outbound_auth": OutboundAuth::DraftOnly {},
            "started_at_ms": t0, "last_slot_ms": t0, "next_due_ms": utc_ms(2026, 5, 10, 1, 0),
        }),
    )
}

#[test]
fn automation_scheduled_catch_up_in_flight_defers_due_without_spinning() {
    let schema = TestSchema::new("auto_sched_catchup_inflight");
    let store = schema.store();
    let mission_id = store
        .mission_add(
            "Catch up in flight",
            &json!(["/repo/sched-catchup"]),
            "owner",
        )
        .unwrap();
    let t0 = utc_ms(2026, 5, 10, 0, 0);
    let t1 = utc_ms(2026, 5, 10, 1, 0);
    let t2 = utc_ms(2026, 5, 10, 2, 0);
    let auto_id = create_hourly_schedule(&store, mission_id, MisfirePolicy::CatchUpOnce {}, t0);

    let _ = tick(&store, t1).unwrap();
    let first = runs(&store, auto_id);
    assert_eq!((first.len(), first[0].status), (1, RunStatus::Running));
    assert_eq!(
        automation(&store, mission_id, auto_id).last_slot_ms,
        Some(t1)
    );

    let (_, next_due) = tick(&store, t2).unwrap();
    let auto = automation(&store, mission_id, auto_id);
    assert_eq!(runs(&store, auto_id).len(), 1);
    assert_eq!(auto.last_slot_ms, Some(t1));
    let expected = t2 + 60_000;
    assert_eq!(auto.next_due_ms, Some(expected));
    assert_eq!(next_due, Some(expected));
    assert!(auto.next_due_ms.is_some_and(|due| due > t2));
}

#[test]
fn automation_scheduled_skip_in_flight_advances_watermark_and_due() {
    let schema = TestSchema::new("auto_sched_skip_inflight");
    let store = schema.store();
    let mission_id = store
        .mission_add("Skip in flight", &json!(["/repo/sched-skip"]), "owner")
        .unwrap();
    let t0 = utc_ms(2026, 5, 10, 0, 0);
    let t1 = utc_ms(2026, 5, 10, 1, 0);
    let t2 = utc_ms(2026, 5, 10, 2, 0);
    let t3 = utc_ms(2026, 5, 10, 3, 0);
    let auto_id = create_hourly_schedule(&store, mission_id, MisfirePolicy::Skip {}, t0);

    let _ = tick(&store, t1).unwrap();
    assert_eq!(runs(&store, auto_id).len(), 1);

    let (_, next_due) = tick(&store, t2).unwrap();
    let auto = automation(&store, mission_id, auto_id);
    assert_eq!(runs(&store, auto_id).len(), 1);
    assert_eq!(auto.last_slot_ms, Some(t2));
    assert_eq!(auto.next_due_ms, Some(t3));
    assert_eq!(next_due, Some(t3));
    assert!(auto.next_due_ms.is_some_and(|due| due > t2));
}
