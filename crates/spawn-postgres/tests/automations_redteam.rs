//! Audit 17 regression coverage for automation cost accounting and event fan-out.

use serde_json::json;
use spawn_core::automation::{
    DeliveryTarget, OutboundAuth, OutboundState, PaidUsageAuth, RunStatus, TriggerSpec,
    event_dedup_key,
};
use spawn_postgres::{
    AdmitRunOutcome, AdmitRunRequest, CompleteRunRequest, PostgresStore, RunDispatchMode,
};

mod common;
use common::{admin, store};

fn create_auto(store: &PostgresStore, spec: &serde_json::Value) -> i64 {
    store.human_automation("create", spec).unwrap()["id"]
        .as_i64()
        .unwrap()
}

fn admit_event(
    automation_id: i64,
    dedup_key: String,
    event: (&str, &str),
    now_ms: i64,
    estimated_cost_usd_micros: i64,
) -> AdmitRunRequest {
    AdmitRunRequest {
        automation_id,
        expected_generation: 1,
        expected_auth_epoch: 1,
        dedup_key,
        slot_label: Some(format!("{}:{}", event.0, event.1)),
        event_source: Some(event.0.into()),
        event_id: Some(event.1.into()),
        new_last_slot_ms: None,
        new_next_due_ms: None,
        now_ms,
        mode: RunDispatchMode::DispatchTask {
            worker_label: format!("auto-{automation_id}"),
            task_brief: format!("handle {}:{}", event.0, event.1),
            billing: if estimated_cost_usd_micros > 0 {
                "paid"
            } else {
                "subscription"
            }
            .into(),
            estimated_cost_usd_micros,
        },
    }
}

fn make_event_auto(store: &PostgresStore, mission_id: i64, name: &str, paid_cap: i64) -> i64 {
    create_auto(
        store,
        &json!({
            "mission_id": mission_id, "name": name, "brief": format!("Brief {name}"),
            "trigger_kind": "event",
            "trigger_spec": TriggerSpec::Event {
                source: "github".into(), event_type: "issue.opened".into(),
            },
            "delivery_target": DeliveryTarget::MissionReport { location: format!("events/{name}") },
            "paid_auth": PaidUsageAuth::Authorized {
                max_usd_micros: paid_cap, grant_id: format!("grant-{name}"), expires_at_ms: None,
            },
            "outbound_auth": OutboundAuth::DraftOnly {},
            "started_at_ms": 1_770_000_000_000_i64,
        }),
    )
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

fn spent_usd(store: &PostgresStore, mission_id: i64) -> i64 {
    store
        .list_automations(Some(mission_id))
        .unwrap()
        .pop()
        .unwrap()
        .spent_usd_micros
}

fn runs(store: &PostgresStore, auto_id: i64) -> Vec<spawn_postgres::AutomationRunRecord> {
    store.list_automation_runs(Some(auto_id), None, 50).unwrap()
}

fn admit_automation_task(
    store: &PostgresStore,
    mission_id: i64,
    name: &str,
    seq: i64,
) -> (i64, i64) {
    let auto_id = make_event_auto(store, mission_id, name, 500_000);
    let req = admit_event(
        auto_id,
        event_dedup_key("github", &format!("gate-{name}")),
        ("github", &format!("gate-{name}")),
        10_000 + seq,
        0,
    );
    let AdmitRunOutcome::Admitted {
        task_id: Some(task_id),
        ..
    } = store.admit_automation_run(&req).unwrap()
    else {
        panic!("run {name}");
    };
    (auto_id, task_id)
}

fn lock_remote_return(db: &mut postgres::Client, task: i64) {
    db.execute(
        "insert into spawn_remote_return_locks (task_id, job_id, lease_epoch, head, reserved_at_ms, writer_id, fence_token, deadline_ms) values ($1, 'job-locked', 1, 'head', spawn_now_ms(), 'writer', 'fence', spawn_now_ms() + 60000)",
        &[&task],
    ).unwrap();
}

fn task_state(db: &mut postgres::Client, task: i64) -> String {
    db.query_one("select state from mission_tasks where id = $1", &[&task])
        .unwrap()
        .get(0)
}

#[test]
fn automation_event_dedup_fans_out_to_every_matching_automation() {
    let (store, _schema) = store("auto_event_fanout");
    let mission_id = store
        .mission_add("Event fanout", &json!(["/repo/fanout"]), "owner")
        .unwrap();
    let auto_a = make_event_auto(&store, mission_id, "fanout-a", 500_000);
    let auto_b = make_event_auto(&store, mission_id, "fanout-b", 500_000);
    let dedup = event_dedup_key("github", "evt-1");
    let req_a = admit_event(
        auto_a,
        dedup.clone(),
        ("github", "evt-1"),
        1_770_000_000_000,
        0,
    );
    let req_b = admit_event(auto_b, dedup, ("github", "evt-1"), 1_770_000_000_000, 0);

    let AdmitRunOutcome::Admitted {
        run_id: run_a,
        task_id: Some(_),
    } = store.admit_automation_run(&req_a).unwrap()
    else {
        panic!("automation A must admit the shared event");
    };
    let AdmitRunOutcome::Admitted {
        run_id: run_b,
        task_id: Some(_),
    } = store.admit_automation_run(&req_b).unwrap()
    else {
        panic!("automation B must also admit the shared event");
    };
    assert_ne!(run_a, run_b);
    assert_eq!(
        store.admit_automation_run(&req_a).unwrap(),
        AdmitRunOutcome::Duplicate {
            existing_run_id: run_a
        }
    );
    assert_eq!(
        store
            .list_automation_runs(Some(auto_a), None, 20)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        store
            .list_automation_runs(Some(auto_b), None, 20)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(store.automation_run_count(auto_a).unwrap(), 1);
    assert_eq!(store.automation_run_count(auto_b).unwrap(), 1);
}

#[test]
fn automation_legacy_global_event_index_is_replaced_by_per_automation_index() {
    let (store, schema) = store("auto_event_index_upgrade");
    let mut db = admin(&schema);
    db.batch_execute(
        "drop index spawn_automation_runs_event_dedup; \
         create unique index spawn_automation_runs_event_dedup \
             on spawn_automation_runs (event_source, event_id) \
             where event_source is not null and event_id is not null",
    )
    .unwrap();
    let legacy: String = db
        .query_one(
            "select indexdef from pg_indexes where schemaname = current_schema() \
             and indexname = 'spawn_automation_runs_event_dedup'",
            &[],
        )
        .unwrap()
        .get(0);
    assert!(!legacy.contains("automation_id"), "{legacy}");

    store.migrate().unwrap();
    store.migrate().unwrap();
    let upgraded: String = db
        .query_one(
            "select indexdef from pg_indexes where schemaname = current_schema() \
             and indexname = 'spawn_automation_runs_event_dedup'",
            &[],
        )
        .unwrap()
        .get(0);
    assert!(
        upgraded.contains("(automation_id, event_source, event_id)"),
        "{upgraded}"
    );
}

#[test]
fn automation_complete_run_uses_task_cost_ledger_and_keeps_fallbacks() {
    let (store, schema) = store("auto_cost_ledger");
    let mut db = admin(&schema);
    let mission_id = store
        .mission_add("Cost ledger", &json!(["/repo/cost"]), "owner")
        .unwrap();
    let auto_id = make_event_auto(&store, mission_id, "cost-a", 500_000);
    let finish = |run_id: i64, cost: i64, status: RunStatus, at_ms: i64| CompleteRunRequest {
        run_id,
        status,
        cost_usd_micros: cost,
        deliverable_ref: Some("mission:cost".into()),
        outbound_state: OutboundState::NotRequired {},
        decision_needed: None,
        finished_at_ms: at_ms,
    };

    // Authoritative ledger cost replaces the admission estimate.
    let req1 = admit_event(
        auto_id,
        event_dedup_key("github", "evt-1"),
        ("github", "evt-1"),
        1_000,
        40_000,
    );
    let AdmitRunOutcome::Admitted {
        run_id: run1,
        task_id: Some(task1),
    } = store.admit_automation_run(&req1).unwrap()
    else {
        panic!("expected admitted run");
    };
    let admitted = store.list_automation_runs(Some(auto_id), None, 20).unwrap();
    assert_eq!(admitted[0].cost_usd_micros, 40_000);
    insert_cost(&mut db, "msg-1", task1, mission_id, "0.08");
    insert_cost(&mut db, "msg-2", task1, mission_id, "0.02");
    store
        .complete_automation_run(&finish(run1, 0, RunStatus::Completed, 2_000))
        .unwrap();
    let auto = store
        .list_automations(Some(mission_id))
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!((auto.spent_usd_micros, auto.rounds_completed), (100_000, 1));
    let run1 = store.list_automation_runs(Some(auto_id), None, 20).unwrap();
    assert_eq!(
        (run1[0].status, run1[0].cost_usd_micros),
        (RunStatus::Completed, 100_000)
    );

    // A negative ledger sum saturates to zero; an explicit completion cost still counts.
    let req2 = admit_event(
        auto_id,
        event_dedup_key("github", "evt-2"),
        ("github", "evt-2"),
        3_000,
        30_000,
    );
    let AdmitRunOutcome::Admitted {
        run_id: run2,
        task_id: Some(task2),
    } = store.admit_automation_run(&req2).unwrap()
    else {
        panic!("expected second admitted run");
    };
    insert_cost(&mut db, "msg-3", task2, mission_id, "-0.5");
    store
        .complete_automation_run(&finish(run2, 25_000, RunStatus::Completed, 4_000))
        .unwrap();
    let auto = store
        .list_automations(Some(mission_id))
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(auto.spent_usd_micros, 125_000);

    // With no ledger row, the stored paid estimate is the fallback for a zero explicit cost.
    let req3 = admit_event(
        auto_id,
        event_dedup_key("github", "evt-3"),
        ("github", "evt-3"),
        5_000,
        10_000,
    );
    let AdmitRunOutcome::Admitted { run_id: run3, .. } = store.admit_automation_run(&req3).unwrap()
    else {
        panic!("expected third admitted run");
    };
    store
        .complete_automation_run(&finish(run3, 0, RunStatus::Completed, 6_000))
        .unwrap();
    let auto = store
        .list_automations(Some(mission_id))
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!((auto.spent_usd_micros, auto.rounds_completed), (135_000, 3));
    let final_run = store
        .list_automation_runs(Some(auto_id), None, 20)
        .unwrap()
        .into_iter()
        .find(|run| run.id == run3)
        .unwrap();
    assert_eq!(final_run.cost_usd_micros, 10_000);
}

#[test]
fn automation_live_paid_auth_enforces_expiry_and_cap_on_subscription_triggers() {
    let (store, schema) = store("auto_live_paid_auth");
    let mut db = admin(&schema);
    let mission_id = store
        .mission_add("Live paid auth", &json!(["/repo/paid-live"]), "owner")
        .unwrap();
    let auto_id = create_auto(
        &store,
        &json!({
            "mission_id": mission_id, "name": "sched-expired", "brief": "Schedule",
            "trigger_kind": "schedule",
            "trigger_spec": TriggerSpec::Schedule {
                cron: "0 * * * *".into(), timezone: "UTC".into(),
                misfire: spawn_core::automation::MisfirePolicy::Skip {},
            },
            "timezone": "UTC", "misfire_policy": "skip",
            "delivery_target": DeliveryTarget::MissionReport { location: "reports".into() },
            "paid_auth": PaidUsageAuth::Authorized {
                max_usd_micros: 100_000, grant_id: "g".into(), expires_at_ms: Some(1_000),
            },
            "outbound_auth": OutboundAuth::DraftOnly {},
            "started_at_ms": 0,
        }),
    );
    let req = AdmitRunRequest {
        automation_id: auto_id,
        expected_generation: 1,
        expected_auth_epoch: 1,
        dedup_key: "schedule:test:1".into(),
        slot_label: Some("slot".into()),
        event_source: None,
        event_id: None,
        new_last_slot_ms: None,
        new_next_due_ms: None,
        now_ms: 2_000,
        mode: RunDispatchMode::DispatchTask {
            worker_label: format!("auto-{auto_id}"),
            task_brief: "run".into(),
            billing: "subscription".into(),
            estimated_cost_usd_micros: 0,
        },
    };
    let AdmitRunOutcome::Blocked {
        run_id,
        block_reason,
    } = store.admit_automation_run(&req).unwrap()
    else {
        panic!("expired paid_auth must block a subscription trigger");
    };
    assert!(block_reason.contains("paid_auth_expired"), "{block_reason}");
    let run = store
        .list_automation_runs(Some(auto_id), None, 20)
        .unwrap()
        .into_iter()
        .find(|run| run.id == run_id)
        .unwrap();
    assert_eq!(run.status, RunStatus::Blocked);

    let event_auto = make_event_auto(&store, mission_id, "cap-live", 100_000);
    db.execute(
        "update spawn_automations set spent_usd_micros = 100000 where id = $1",
        &[&event_auto],
    )
    .unwrap();
    let req = admit_event(
        event_auto,
        event_dedup_key("github", "evt-cap-live"),
        ("github", "evt-cap-live"),
        2_000,
        0,
    );
    let AdmitRunOutcome::Blocked { block_reason, .. } = store.admit_automation_run(&req).unwrap()
    else {
        panic!("cap reached must block an unestimated subscription event");
    };
    assert!(block_reason.contains("paid_cap_exceeded"), "{block_reason}");
}

#[test]
fn automation_refreshes_late_cost_rows_at_admission_and_completion() {
    let (store, schema) = store("auto_late_cost_refresh");
    let mut db = admin(&schema);
    let mission_id = store
        .mission_add("Late cost", &json!(["/repo/late-cost"]), "owner")
        .unwrap();
    let auto_id = make_event_auto(&store, mission_id, "late-cost", 500_000);
    let finish = |run_id: i64, cost: i64, at: i64| CompleteRunRequest {
        run_id,
        status: RunStatus::Completed,
        cost_usd_micros: cost,
        deliverable_ref: Some("m".into()),
        outbound_state: OutboundState::NotRequired {},
        decision_needed: None,
        finished_at_ms: at,
    };
    let req1 = admit_event(
        auto_id,
        event_dedup_key("github", "late-1"),
        ("github", "late-1"),
        1_000,
        10_000,
    );
    let AdmitRunOutcome::Admitted {
        run_id: run1,
        task_id: Some(task1),
    } = store.admit_automation_run(&req1).unwrap()
    else {
        panic!("run1");
    };
    store
        .complete_automation_run(&finish(run1, 10_000, 2_000))
        .unwrap();
    insert_cost(&mut db, "late-cost-1", task1, mission_id, "0.08");
    let req2 = admit_event(
        auto_id,
        event_dedup_key("github", "late-2"),
        ("github", "late-2"),
        3_000,
        10_000,
    );
    let AdmitRunOutcome::Admitted {
        run_id: run2,
        task_id: Some(task2),
    } = store.admit_automation_run(&req2).unwrap()
    else {
        panic!("run2");
    };
    assert_eq!(spent_usd(&store, mission_id), 80_000);
    assert_eq!(
        store
            .list_automation_runs(Some(auto_id), None, 20)
            .unwrap()
            .into_iter()
            .find(|run| run.id == run1)
            .unwrap()
            .cost_usd_micros,
        80_000
    );
    store
        .complete_automation_run(&finish(run2, 20_000, 4_000))
        .unwrap();
    assert_eq!(spent_usd(&store, mission_id), 100_000);
    insert_cost(&mut db, "late-cost-2", task2, mission_id, "0.05");
    let req3 = admit_event(
        auto_id,
        event_dedup_key("github", "late-3"),
        ("github", "late-3"),
        5_000,
        10_000,
    );
    let AdmitRunOutcome::Admitted {
        run_id: run3,
        task_id: Some(_),
    } = store.admit_automation_run(&req3).unwrap()
    else {
        panic!("run3");
    };
    assert_eq!(spent_usd(&store, mission_id), 130_000);
    insert_cost(&mut db, "late-cost-3", task1, mission_id, "0.10");
    store
        .complete_automation_run(&finish(run3, 1_000, 6_000))
        .unwrap();
    assert_eq!(spent_usd(&store, mission_id), 231_000);
    assert_eq!(
        store
            .list_automation_runs(Some(auto_id), None, 20)
            .unwrap()
            .into_iter()
            .find(|run| run.id == run1)
            .unwrap()
            .cost_usd_micros,
        180_000
    );
}

#[test]
fn automation_cancelled_run_does_not_subtract_uncounted_estimate_from_spent() {
    let (store, schema) = store("auto_cancel_spend_estimate");
    let mut db = admin(&schema);
    let mission_id = store
        .mission_add("Cancel spend", &json!(["/repo/cancel-spend"]), "owner")
        .unwrap();
    let auto_id = make_event_auto(&store, mission_id, "cancel-spend", 100_000);
    let finish = |run_id: i64, at: i64| CompleteRunRequest {
        run_id,
        status: RunStatus::Completed,
        cost_usd_micros: 0,
        deliverable_ref: Some("mission:cancel-spend".into()),
        outbound_state: OutboundState::NotRequired {},
        decision_needed: None,
        finished_at_ms: at,
    };
    let req1 = admit_event(
        auto_id,
        event_dedup_key("github", "cancel-spend-1"),
        ("github", "cancel-spend-1"),
        1_000,
        50_000,
    );
    let AdmitRunOutcome::Admitted {
        run_id: run1,
        task_id: Some(task1),
    } = store.admit_automation_run(&req1).unwrap()
    else {
        panic!("run1 admitted");
    };
    insert_cost(&mut db, "cancel-spend-cost-1", task1, mission_id, "0.05");
    store.complete_automation_run(&finish(run1, 2_000)).unwrap();
    assert_eq!(spent_usd(&store, mission_id), 50_000);

    let req2 = admit_event(
        auto_id,
        event_dedup_key("github", "cancel-spend-2"),
        ("github", "cancel-spend-2"),
        3_000,
        40_000,
    );
    let AdmitRunOutcome::Admitted {
        run_id: run2,
        task_id: Some(task2),
    } = store.admit_automation_run(&req2).unwrap()
    else {
        panic!("run2 admitted");
    };
    insert_cost(
        &mut db,
        "cancel-spend-cost-2",
        task2,
        mission_id,
        "0.000001",
    );
    let paused = store
        .human_automation(
            "pause",
            &json!({ "id": auto_id, "reason": "cancel in flight" }),
        )
        .unwrap();
    assert_eq!(paused["cancelled_runs"].as_i64(), Some(1));
    let cancelled = runs(&store, auto_id)
        .into_iter()
        .find(|run| run.id == run2)
        .unwrap();
    assert_eq!(
        (cancelled.status, cancelled.cost_usd_micros),
        (RunStatus::Cancelled, 1)
    );
    assert_eq!(spent_usd(&store, mission_id), 50_001);

    let resumed = store
        .human_automation("resume", &json!({ "id": auto_id }))
        .unwrap();
    let mut req3 = admit_event(
        auto_id,
        event_dedup_key("github", "cancel-spend-3"),
        ("github", "cancel-spend-3"),
        5_000,
        40_000,
    );
    req3.expected_generation = resumed["generation"].as_i64().unwrap();
    req3.expected_auth_epoch = resumed["auth_epoch"].as_i64().unwrap();
    let outcome = store.admit_automation_run(&req3).unwrap();
    assert!(
        matches!(outcome, AdmitRunOutcome::Admitted { .. }),
        "{outcome:?}"
    );
    assert_eq!(spent_usd(&store, mission_id), 50_001);
    let settled = runs(&store, auto_id)
        .into_iter()
        .find(|run| run.id == run2)
        .unwrap();
    assert_eq!(
        (settled.status, settled.cost_usd_micros),
        (RunStatus::Cancelled, 1)
    );
}

#[test]
fn automation_guardrail_cancel_resets_uncounted_estimate() {
    let (store, schema) = store("auto_guardrail_cancel_estimate");
    let mut db = admin(&schema);
    let mission_id = store
        .mission_add(
            "Guardrail cancel",
            &json!(["/repo/guardrail-cancel"]),
            "owner",
        )
        .unwrap();
    let auto_id = make_event_auto(&store, mission_id, "guardrail-cancel", 500_000);
    let req = admit_event(
        auto_id,
        event_dedup_key("github", "gc-1"),
        ("github", "gc-1"),
        1_000,
        30_000,
    );
    let AdmitRunOutcome::Admitted {
        run_id,
        task_id: Some(task),
    } = store.admit_automation_run(&req).unwrap()
    else {
        panic!("run admitted");
    };
    insert_cost(&mut db, "gc-cost", task, mission_id, "0.000001");
    assert!(
        store
            .stop_automation_guardrail(auto_id, 1, "spend_cap_reached", 2_000)
            .unwrap()
    );
    let run = runs(&store, auto_id)
        .into_iter()
        .find(|run| run.id == run_id)
        .unwrap();
    assert_eq!((run.status, run.cost_usd_micros), (RunStatus::Cancelled, 1));
    assert_eq!(spent_usd(&store, mission_id), 1);
}

#[test]
fn automation_guardrail_stop_folds_partial_ledger_cost_into_spent() {
    let (store, schema) = store("auto_guardrail_partial_ledger");
    let mut db = admin(&schema);
    let mission_id = store
        .mission_add(
            "Guardrail partial ledger",
            &json!(["/repo/guardrail-partial"]),
            "owner",
        )
        .unwrap();
    let auto_id = make_event_auto(&store, mission_id, "guardrail-partial", 500_000);
    let req = admit_event(
        auto_id,
        event_dedup_key("github", "gcp-1"),
        ("github", "gcp-1"),
        1_000,
        30_000,
    );
    let AdmitRunOutcome::Admitted {
        run_id,
        task_id: Some(task),
    } = store.admit_automation_run(&req).unwrap()
    else {
        panic!("run admitted");
    };
    insert_cost(&mut db, "gcp-cost", task, mission_id, "0.000256");
    assert!(
        store
            .stop_automation_guardrail(auto_id, 1, "spend_cap_reached", 2_000)
            .unwrap()
    );
    let run = runs(&store, auto_id)
        .into_iter()
        .find(|run| run.id == run_id)
        .unwrap();
    assert_eq!(
        (run.status, run.cost_usd_micros),
        (RunStatus::Cancelled, 256)
    );
    assert_eq!(spent_usd(&store, mission_id), 256);
}

#[test]
fn automation_cancel_ops_clear_gated_accepted_and_landing_tasks() {
    // Dedicated database so database-scoped L1 (1399957337) never contends with sibling shards.
    let test_db = spawn_postgres::testing::TestDatabase::new("auto_cancel_l1");
    let store = test_db.store();
    let mut db = postgres::Client::connect(test_db.url(), postgres::NoTls).unwrap();
    let mission_id = store
        .mission_add("Cancel gated", &json!(["/repo/cancel-gated"]), "owner")
        .unwrap();
    db.execute(
        "update mission_missions set gate = '/gate', accept = 'gate' where id = $1",
        &[&mission_id],
    )
    .unwrap();
    let (pause_auto, pause_task) = admit_automation_task(&store, mission_id, "gated-accepted", 1);
    db.execute(
        "update mission_tasks set state = 'accepted' where id = $1",
        &[&pause_task],
    )
    .unwrap();
    let paused = store
        .human_automation("pause", &json!({ "id": pause_auto, "reason": "halt" }))
        .unwrap();
    assert_eq!(
        (
            paused["auth_epoch"].as_i64(),
            paused["cancelled_tasks"].as_i64()
        ),
        (Some(2), Some(1))
    );
    assert_eq!(task_state(&mut db, pause_task), "cancelled");

    let (cancel_auto, landing_task) = admit_automation_task(&store, mission_id, "landing-task", 2);
    db.execute(
        "update mission_tasks set state = 'landing' where id = $1",
        &[&landing_task],
    )
    .unwrap();
    let cancelled = store
        .human_automation("cancel", &json!({ "id": cancel_auto, "reason": "stop" }))
        .unwrap();
    assert_eq!(
        (
            cancelled["auth_epoch"].as_i64(),
            cancelled["cancelled_tasks"].as_i64()
        ),
        (Some(2), Some(1))
    );
    assert_eq!(task_state(&mut db, landing_task), "cancelled");
    let from_landing: bool = db
        .query_one(
            "select exists(select 1 from spawn_events e where e.session_id = 'session_control' \
               and e.event_name = 'control.recorded' and e.kind #>> '{detail,record,type}' = 'task.cancelled' \
               and e.kind #>> '{detail,record,id}' = $1 and (e.kind #>> '{detail,record,from_landing}')::boolean)",
            &[&landing_task.to_string()],
        )
        .unwrap()
        .get(0);
    assert!(from_landing);

    let (revoke_auto, locked_task) = admit_automation_task(&store, mission_id, "remote-locked", 3);
    db.execute(
        "update mission_tasks set state = 'accepted' where id = $1",
        &[&locked_task],
    )
    .unwrap();
    lock_remote_return(&mut db, locked_task);
    let revoked = store
        .human_automation(
            "revoke_auth",
            &json!({ "id": revoke_auto, "reason": "revoke" }),
        )
        .unwrap();
    assert_eq!(
        (
            revoked["auth_epoch"].as_i64(),
            revoked["cancelled_tasks"].as_i64()
        ),
        (Some(2), Some(0))
    );
    assert_eq!(task_state(&mut db, locked_task), "accepted");

    let (stop_auto, stop_task) = admit_automation_task(&store, mission_id, "guardrail-landing", 4);
    db.execute(
        "update mission_tasks set state = 'landing' where id = $1",
        &[&stop_task],
    )
    .unwrap();
    assert!(
        store
            .stop_automation_guardrail(stop_auto, 1, "spend_cap_reached", 20_000)
            .unwrap()
    );
    assert_eq!(task_state(&mut db, stop_task), "cancelled");
    let stop_epoch: i64 = db
        .query_one(
            "select auth_epoch from spawn_automations where id = $1",
            &[&stop_auto],
        )
        .unwrap()
        .get(0);
    assert_eq!(stop_epoch, 2);
}

#[test]
fn complete_cancelled_run_charges_only_ledger_cost_not_estimate() {
    let (store, schema) = store("auto_complete_cancel_cost");
    let mut db = admin(&schema);
    let mission_id = store
        .mission_add(
            "External cancel cost",
            &json!(["/repo/ext-cancel"]),
            "owner",
        )
        .unwrap();
    let auto_id = make_event_auto(&store, mission_id, "ext-cancel", 500_000);

    // Case 1: zero ledger rows -> estimate (40_000) must NOT be charged on Cancelled.
    let req1 = admit_event(
        auto_id,
        event_dedup_key("github", "ec-1"),
        ("github", "ec-1"),
        1_000,
        40_000,
    );
    let AdmitRunOutcome::Admitted { run_id: run1, .. } = store.admit_automation_run(&req1).unwrap()
    else {
        panic!("run1 admitted");
    };
    store
        .complete_automation_run(&CompleteRunRequest {
            run_id: run1,
            status: RunStatus::Cancelled,
            cost_usd_micros: 40_000,
            deliverable_ref: None,
            outbound_state: OutboundState::NotRequired {},
            decision_needed: None,
            finished_at_ms: 2_000,
        })
        .unwrap();
    let r1 = runs(&store, auto_id)
        .into_iter()
        .find(|r| r.id == run1)
        .unwrap();
    assert_eq!((r1.status, r1.cost_usd_micros), (RunStatus::Cancelled, 0));
    assert_eq!(spent_usd(&store, mission_id), 0);

    // Case 2: partial ledger row -> charges strictly ledger_cost (256), not estimate (40_000).
    let req2 = admit_event(
        auto_id,
        event_dedup_key("github", "ec-2"),
        ("github", "ec-2"),
        3_000,
        40_000,
    );
    let AdmitRunOutcome::Admitted {
        run_id: run2,
        task_id: Some(task2),
    } = store.admit_automation_run(&req2).unwrap()
    else {
        panic!("run2 admitted");
    };
    insert_cost(&mut db, "ec-cost-2", task2, mission_id, "0.000256");
    store
        .complete_automation_run(&CompleteRunRequest {
            run_id: run2,
            status: RunStatus::Cancelled,
            cost_usd_micros: 40_000,
            deliverable_ref: None,
            outbound_state: OutboundState::NotRequired {},
            decision_needed: None,
            finished_at_ms: 4_000,
        })
        .unwrap();
    let r2 = runs(&store, auto_id)
        .into_iter()
        .find(|r| r.id == run2)
        .unwrap();
    assert_eq!((r2.status, r2.cost_usd_micros), (RunStatus::Cancelled, 256));
    assert_eq!(spent_usd(&store, mission_id), 256);
}
