//! PostgreSQL integration tests for authorized schedules, event triggers,
//! long-running goals, role boundaries, and zero-ghost-task concurrency
//! invariants (Issue #740).
//!
//! Requires `SPAWN_TEST_DATABASE_URL`.

use std::sync::{Arc, Barrier};

use serde_json::json;
use spawn_core::automation::{
    AutomationState, CronExpr, DEFAULT_ON_TIME_GRACE_MS, DeliveryTarget, LongRunLimits,
    MisfirePolicy, OutboundAuth, OutboundState, PaidUsageAuth, RunStatus, TimeZoneSpec,
    TriggerSpec, evaluate_cron, event_dedup_key, long_run_dedup_key, schedule_dedup_key,
    tz::utc_ms,
};
use spawn_postgres::{
    AdmitRunOutcome, AdmitRunRequest, CompleteRunRequest, ConnectOptions, PostgresStore,
    RunDispatchMode, role_url_with_passfile,
};

mod common;
use common::{admin, schema_url, store};

fn create_mission(store: &PostgresStore, text: &str) -> i64 {
    store
        .mission_add(text, &json!(["/repo/controlled-target"]), "owner")
        .expect("mission_add")
}

fn create_hourly_schedule(
    store: &PostgresStore,
    mission_id: i64,
    name: &str,
    misfire: MisfirePolicy,
    started_at_ms: i64,
) -> i64 {
    store
        .human_automation(
            "create",
            &json!({
                "mission_id": mission_id,
                "name": name,
                "brief": format!("Brief for {name}"),
                "trigger_kind": "schedule",
                "trigger_spec": TriggerSpec::Schedule {
                    cron: "0 * * * *".to_string(),
                    timezone: "UTC".to_string(),
                    misfire,
                },
                "timezone": "UTC",
                "misfire_policy": misfire.as_str(),
                "delivery_target": DeliveryTarget::MissionReport { location: format!("reports/{name}") },
                "paid_auth": PaidUsageAuth::SubscriptionOnly {},
                "outbound_auth": OutboundAuth::DraftOnly {},
                "started_at_ms": started_at_ms,
                "last_slot_ms": started_at_ms,
            }),
        )
        .expect("create schedule")["id"]
        .as_i64()
        .unwrap()
}

fn count_inflight_and_open_tasks(
    adm: &mut postgres::Client,
    auto_id: i64,
    mission_id: i64,
) -> (i64, i64) {
    let inflight: i64 = adm
        .query_one(
            "select count(*) from spawn_automation_runs \
              where automation_id = $1 and status in ('queued', 'running')",
            &[&auto_id],
        )
        .unwrap()
        .get(0);
    let open_tasks: i64 = adm
        .query_one(
            "select count(*) from mission_tasks \
              where mission_id = $1 and state in ('assigned', 'delivered', 'reported', 'revise')",
            &[&mission_id],
        )
        .unwrap()
        .get(0);
    (inflight, open_tasks)
}

fn slot_admit_request(
    automation_id: i64,
    dedup_key: String,
    slot_key: String,
    watermark: Option<i64>,
    next_due: Option<i64>,
    now_ms: i64,
) -> AdmitRunRequest {
    AdmitRunRequest {
        automation_id,
        expected_generation: 1,
        expected_auth_epoch: 1,
        dedup_key,
        slot_label: Some(slot_key),
        event_source: None,
        event_id: None,
        new_last_slot_ms: watermark,
        new_next_due_ms: next_due,
        now_ms,
        mode: RunDispatchMode::DispatchTask {
            worker_label: format!("auto-{automation_id}"),
            task_brief: "catch up once".to_string(),
            billing: "subscription".to_string(),
        },
    }
}

#[test]
fn schedule_misfire_dedup_dst_and_restart_idempotency() {
    let (store, schema) = store("auto_misfire_dst");
    let mission_id = create_mission(&store, "Overnight schedule mission");
    let t0 = utc_ms(2026, 5, 10, 0, 0);
    let skip_id = create_hourly_schedule(
        &store,
        mission_id,
        "hourly-skip",
        MisfirePolicy::Skip {},
        t0,
    );
    let catch_id = create_hourly_schedule(
        &store,
        mission_id,
        "hourly-catch-up",
        MisfirePolicy::CatchUpOnce {},
        t0,
    );

    let expr = CronExpr::parse("0 * * * *").unwrap();
    let tz = TimeZoneSpec::resolve("UTC", None).unwrap();
    let back_at = utc_ms(2026, 5, 10, 3, 15);

    let skip_eval = evaluate_cron(
        &expr,
        &tz,
        t0,
        back_at,
        MisfirePolicy::Skip {},
        DEFAULT_ON_TIME_GRACE_MS,
    );
    assert!(skip_eval.to_fire.is_empty());
    assert_eq!(skip_eval.skipped_slots.len(), 3);
    assert!(
        store
            .advance_automation_watermark(
                skip_id,
                1,
                skip_eval.new_watermark_ms,
                skip_eval.next_due_ms,
                back_at,
            )
            .unwrap()
    );
    assert!(
        store
            .list_automation_runs(Some(skip_id), None, 20)
            .unwrap()
            .is_empty()
    );

    let catch_eval = evaluate_cron(
        &expr,
        &tz,
        t0,
        back_at,
        MisfirePolicy::CatchUpOnce {},
        DEFAULT_ON_TIME_GRACE_MS,
    );
    assert_eq!(catch_eval.to_fire.len(), 1);
    let slot = &catch_eval.to_fire[0];
    let dedup = schedule_dedup_key(catch_id, &slot.slot_key);
    let first_req = slot_admit_request(
        catch_id,
        dedup.clone(),
        slot.slot_key.clone(),
        Some(catch_eval.new_watermark_ms),
        catch_eval.next_due_ms,
        back_at,
    );
    let AdmitRunOutcome::Admitted {
        run_id: first_run_id,
        task_id: Some(_),
    } = store.admit_automation_run(&first_req).unwrap()
    else {
        panic!("expected Admitted with task_id");
    };

    let restarted =
        PostgresStore::connect_with_options(&schema_url(&schema), &ConnectOptions::default())
            .expect("reconnect after restart");
    let dup_req = slot_admit_request(
        catch_id,
        dedup,
        slot.slot_key.clone(),
        None,
        None,
        back_at + 5_000,
    );
    assert_eq!(
        restarted.admit_automation_run(&dup_req).unwrap(),
        AdmitRunOutcome::Duplicate {
            existing_run_id: first_run_id
        }
    );
    assert_eq!(
        restarted
            .list_automation_runs(Some(catch_id), None, 20)
            .unwrap()
            .len(),
        1
    );

    drop(restarted);
    drop(store);
    drop(schema);
}

#[test]
fn event_dedup_by_source_and_event_id_enforced_by_postgres() {
    let (store, schema) = store("auto_event_dedup");
    let mission_id = create_mission(&store, "Event mission");
    let created = store
        .human_automation(
            "create",
            &json!({
                "mission_id": mission_id,
                "name": "gh-event",
                "brief": "Handle incoming issue",
                "trigger_kind": "event",
                "trigger_spec": TriggerSpec::Event {
                    source: "github".to_string(),
                    event_type: "issue.opened".to_string(),
                },
                "delivery_target": DeliveryTarget::MissionReport { location: "events".to_string() },
                "paid_auth": PaidUsageAuth::SubscriptionOnly {},
                "outbound_auth": OutboundAuth::DraftOnly {},
            }),
        )
        .unwrap();
    let auto_id = created["id"].as_i64().unwrap();
    let req = AdmitRunRequest {
        automation_id: auto_id,
        expected_generation: 1,
        expected_auth_epoch: 1,
        dedup_key: event_dedup_key("github", "evt-9001"),
        slot_label: Some("github:evt-9001".to_string()),
        event_source: Some("github".to_string()),
        event_id: Some("evt-9001".to_string()),
        new_last_slot_ms: None,
        new_next_due_ms: None,
        now_ms: 1_770_000_000_000,
        mode: RunDispatchMode::DispatchTask {
            worker_label: "auto-ev".to_string(),
            task_brief: "Process evt-9001".to_string(),
            billing: "subscription".to_string(),
        },
    };
    let AdmitRunOutcome::Admitted { run_id, .. } = store.admit_automation_run(&req).unwrap() else {
        panic!("expected Admitted");
    };
    assert_eq!(
        store.admit_automation_run(&req).unwrap(),
        AdmitRunOutcome::Duplicate {
            existing_run_id: run_id
        }
    );

    drop(store);
    drop(schema);
}

fn race_triggers_against_pause(conn_url: &str, auto_id: i64) {
    let barrier = Arc::new(Barrier::new(5));
    std::thread::scope(|scope| {
        for idx in 1..=4_u32 {
            let b = Arc::clone(&barrier);
            let u = conn_url.to_string();
            scope.spawn(move || {
                let s =
                    PostgresStore::connect_with_options(&u, &ConnectOptions::default()).unwrap();
                b.wait();
                let _ = s.admit_automation_run(&AdmitRunRequest {
                    automation_id: auto_id,
                    expected_generation: 1,
                    expected_auth_epoch: 1,
                    dedup_key: long_run_dedup_key(auto_id, idx),
                    slot_label: Some(format!("round:{idx}")),
                    event_source: None,
                    event_id: None,
                    new_last_slot_ms: None,
                    new_next_due_ms: None,
                    now_ms: 1_770_000_000_000 + i64::from(idx),
                    mode: RunDispatchMode::DispatchTask {
                        worker_label: format!("auto-{auto_id}-r{idx}"),
                        task_brief: format!("Round {idx}"),
                        billing: "paid".to_string(),
                    },
                });
            });
        }
        let b = Arc::clone(&barrier);
        let u = conn_url.to_string();
        scope.spawn(move || {
            let s = PostgresStore::connect_with_options(&u, &ConnectOptions::default()).unwrap();
            b.wait();
            let _ = s.human_automation(
                "pause",
                &json!({ "id": auto_id, "reason": "operator pause" }),
            );
        });
    });
}

#[test]
fn concurrent_triggers_pause_cancel_and_auth_revocation_leave_zero_ghost_tasks() {
    let (store, schema) = store("auto_zero_ghost");
    let mission_id = create_mission(&store, "Long-run concurrency mission");
    let limits = LongRunLimits {
        max_rounds: 5,
        max_spend_usd_micros: 1_000_000,
        max_wall_clock_ms: 3_600_000,
        progress_check_every_ms: 60_000,
    };
    let auto_id = store
        .human_automation(
            "create",
            &json!({
                "mission_id": mission_id,
                "name": "long-goal",
                "brief": "Iterate safely",
                "trigger_kind": "long_running",
                "trigger_spec": TriggerSpec::LongRunning { limits: limits.clone() },
                "delivery_target": DeliveryTarget::MissionReport { location: "longrun".to_string() },
                "paid_auth": PaidUsageAuth::Authorized {
                    max_usd_micros: 1_000_000,
                    grant_id: "paid-grant-1".to_string(),
                    expires_at_ms: None,
                },
                "outbound_auth": OutboundAuth::DraftOnly {},
                "long_run_limits": limits,
            }),
        )
        .unwrap()["id"]
        .as_i64()
        .unwrap();

    race_triggers_against_pause(&schema_url(&schema), auto_id);

    let mut adm = admin(&schema);
    assert_eq!(
        count_inflight_and_open_tasks(&mut adm, auto_id, mission_id),
        (0, 0),
        "pause must leave zero in-flight runs and zero ghost tasks"
    );

    let resumed = store
        .human_automation("resume", &json!({ "id": auto_id }))
        .unwrap();
    let gen_after_resume = resumed["generation"].as_i64().unwrap();
    let admitted = store
        .admit_automation_run(&AdmitRunRequest {
            automation_id: auto_id,
            expected_generation: gen_after_resume,
            expected_auth_epoch: 1,
            dedup_key: long_run_dedup_key(auto_id, 99),
            slot_label: Some("round:99".to_string()),
            event_source: None,
            event_id: None,
            new_last_slot_ms: None,
            new_next_due_ms: None,
            now_ms: 1_770_000_010_000,
            mode: RunDispatchMode::DispatchTask {
                worker_label: "auto-rev".to_string(),
                task_brief: "Active before revoke".to_string(),
                billing: "paid".to_string(),
            },
        })
        .unwrap();
    assert!(matches!(
        admitted,
        AdmitRunOutcome::Admitted {
            task_id: Some(_),
            ..
        }
    ));

    let revoked = store
        .human_automation(
            "revoke_auth",
            &json!({ "id": auto_id, "reason": "compromised key" }),
        )
        .unwrap();
    assert_eq!(revoked["state"], "auth_revoked");
    assert_eq!(revoked["cancelled_runs"], 1);
    assert_eq!(revoked["cancelled_tasks"], 1);
    assert_eq!(
        count_inflight_and_open_tasks(&mut adm, auto_id, mission_id),
        (0, 0),
        "auth revocation must leave zero ghost tasks"
    );

    let autos = store.list_automations(Some(mission_id)).unwrap();
    assert!(matches!(
        autos[0].state,
        AutomationState::AuthRevoked { .. }
    ));
    assert_eq!(autos[0].paid_auth, PaidUsageAuth::SubscriptionOnly {});
    assert_eq!(autos[0].outbound_auth, OutboundAuth::DraftOnly {});

    drop(adm);
    drop(store);
    drop(schema);
}

#[test]
fn role_isolation_and_draft_publish_gate_in_postgres() {
    let (store, schema) = store("auto_roles");
    let mission_id = create_mission(&store, "Role check mission");

    let reader_url = role_url_with_passfile(&schema_url(&schema), "spawn_reader", None)
        .expect("reader role url");
    let human_url =
        role_url_with_passfile(&schema_url(&schema), "spawn_human", None).expect("human role url");
    let reader_store = PostgresStore::connect_with_options(&reader_url, &ConnectOptions::default())
        .expect("reader store");
    let human_store = PostgresStore::connect_with_options(&human_url, &ConnectOptions::default())
        .expect("human store");

    let reader_err = reader_store
        .human_automation("pause", &json!({ "id": 1 }))
        .expect_err("spawn_reader must be refused");
    assert!(
        reader_err.to_string().contains("42501") || reader_err.to_string().contains("permission")
    );

    let auto_id = human_store
        .human_automation(
            "create",
            &json!({
                "mission_id": mission_id,
                "name": "draft-only-pub",
                "brief": "Prepare external update draft",
                "trigger_kind": "event",
                "trigger_spec": TriggerSpec::Event {
                    source: "ci".to_string(),
                    event_type: "release.ready".to_string(),
                },
                "delivery_target": DeliveryTarget::OutboundChannel {
                    channel: "sandbox_sink".to_string(),
                    recipient: "qa@example.invalid".to_string(),
                },
                "paid_auth": PaidUsageAuth::Authorized {
                    max_usd_micros: 500_000,
                    grant_id: "paid-only-grant".to_string(),
                    expires_at_ms: None,
                },
                "outbound_auth": OutboundAuth::DraftOnly {},
            }),
        )
        .expect("human creates automation")["id"]
        .as_i64()
        .unwrap();
    assert_eq!(
        reader_store
            .list_automations(Some(mission_id))
            .unwrap()
            .len(),
        1
    );

    let AdmitRunOutcome::Admitted { run_id, .. } = store
        .admit_automation_run(&AdmitRunRequest {
            automation_id: auto_id,
            expected_generation: 1,
            expected_auth_epoch: 1,
            dedup_key: event_dedup_key("ci", "rel-1"),
            slot_label: Some("ci:rel-1".to_string()),
            event_source: Some("ci".to_string()),
            event_id: Some("rel-1".to_string()),
            new_last_slot_ms: None,
            new_next_due_ms: None,
            now_ms: 1_770_000_000_000,
            mode: RunDispatchMode::DispatchTask {
                worker_label: "auto-draft".to_string(),
                task_brief: "Write draft".to_string(),
                billing: "paid".to_string(),
            },
        })
        .unwrap()
    else {
        panic!("expected Admitted");
    };
    store
        .complete_automation_run(&CompleteRunRequest {
            run_id,
            status: RunStatus::Completed,
            cost_usd_micros: 50_000,
            deliverable_ref: Some("artifact://rel-1/draft.md".to_string()),
            outbound_state: OutboundState::DraftReady {
                draft_ref: "artifact://rel-1/draft.md".to_string(),
                created_at_ms: 1_770_000_001_000,
            },
            decision_needed: Some(
                "draft ready; outbound publish requires separate auth".to_string(),
            ),
            finished_at_ms: 1_770_000_001_000,
        })
        .unwrap();

    let pub_err = human_store
        .human_automation("approve_publish", &json!({ "run_id": run_id }))
        .expect_err("paid_auth alone must never authorize outbound publish");
    assert!(pub_err.to_string().contains("draft_only") || pub_err.to_string().contains("42501"));

    drop(human_store);
    drop(reader_store);
    drop(store);
    drop(schema);
}
