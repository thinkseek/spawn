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
