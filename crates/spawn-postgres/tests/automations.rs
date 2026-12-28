//! PostgreSQL contract matrix for authorized schedules, event triggers,
//! long-running goals, role boundaries, and zero-ghost-task concurrency (#740).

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

fn connect(url: &str) -> PostgresStore {
    PostgresStore::connect_with_options(url, &ConnectOptions::default()).unwrap()
}

fn role_store(url: &str, role: &str) -> PostgresStore {
    connect(&role_url_with_passfile(url, role, None).unwrap())
}

fn create_auto(store: &PostgresStore, spec: &serde_json::Value) -> i64 {
    store.human_automation("create", spec).unwrap()["id"]
        .as_i64()
        .unwrap()
}

fn admit_req(
    automation_id: i64,
    generation: i64,
    dedup_key: String,
    slot_label: &str,
    event: Option<(&str, &str)>,
    wm: (Option<i64>, Option<i64>),
    now_and_billing: (i64, &str),
) -> AdmitRunRequest {
    AdmitRunRequest {
        automation_id,
        expected_generation: generation,
        expected_auth_epoch: 1,
        dedup_key,
        slot_label: Some(slot_label.into()),
        event_source: event.map(|(s, _)| s.into()),
        event_id: event.map(|(_, id)| id.into()),
        new_last_slot_ms: wm.0,
        new_next_due_ms: wm.1,
        now_ms: now_and_billing.0,
        mode: RunDispatchMode::DispatchTask {
            worker_label: format!("auto-{automation_id}"),
            task_brief: format!("run {slot_label}"),
            billing: now_and_billing.1.into(),
            estimated_cost_usd_micros: 0,
        },
    }
}

fn inflight_and_open(adm: &mut postgres::Client, auto_id: i64, mission_id: i64) -> (i64, i64) {
    let inflight: i64 = adm
        .query_one("select count(*) from spawn_automation_runs where automation_id = $1 and status in ('queued', 'running')", &[&auto_id])
        .unwrap()
        .get(0);
    let open_tasks: i64 = adm
        .query_one("select count(*) from mission_tasks where mission_id = $1 and state in ('assigned', 'delivered', 'reported', 'revise')", &[&mission_id])
        .unwrap()
        .get(0);
    (inflight, open_tasks)
}

#[test]
fn automation_schedule_event_dedup_and_restart_contract() {
    let (store, schema) = store("auto_sched_event");
    let mission_id = store
        .mission_add("Automation schedule & event", &json!(["/repo/t"]), "owner")
        .unwrap();
    let t0 = utc_ms(2026, 5, 10, 0, 0);
    let make_sched = |name: &str, misfire: MisfirePolicy| -> i64 {
        create_auto(
            &store,
            &json!({
                "mission_id": mission_id, "name": name, "brief": format!("Brief {name}"),
                "trigger_kind": "schedule", "trigger_spec": TriggerSpec::Schedule { cron: "0 * * * *".into(), timezone: "UTC".into(), misfire },
                "timezone": "UTC", "misfire_policy": misfire.as_str(),
                "delivery_target": DeliveryTarget::MissionReport { location: format!("reports/{name}") },
                "paid_auth": PaidUsageAuth::SubscriptionOnly {}, "outbound_auth": OutboundAuth::DraftOnly {},
                "started_at_ms": t0, "last_slot_ms": t0,
            }),
        )
    };

    let (skip_id, catch_id) = (
        make_sched("hourly-skip", MisfirePolicy::Skip {}),
        make_sched("hourly-catch-up", MisfirePolicy::CatchUpOnce {}),
    );
    let (expr, tz, back_at) = (
        CronExpr::parse("0 * * * *").unwrap(),
        TimeZoneSpec::resolve("UTC", None).unwrap(),
        utc_ms(2026, 5, 10, 3, 15),
    );

    let skip_eval = evaluate_cron(
        &expr,
        &tz,
        t0,
        back_at,
        MisfirePolicy::Skip {},
        DEFAULT_ON_TIME_GRACE_MS,
    );
    assert!(skip_eval.to_fire.is_empty() && skip_eval.skipped_slots.len() == 3);
    let (wm, due) = (skip_eval.new_watermark_ms, skip_eval.next_due_ms);
    assert!(
        store
            .advance_automation_watermark(skip_id, 1, wm, due, back_at)
            .unwrap()
    );
    assert!(
        store
            .list_automation_runs(Some(skip_id), None, 20)
            .unwrap()
            .is_empty()
    );

    let ce = evaluate_cron(
        &expr,
        &tz,
        t0,
        back_at,
        MisfirePolicy::CatchUpOnce {},
        DEFAULT_ON_TIME_GRACE_MS,
    );
    assert_eq!(ce.to_fire.len(), 1);
    let sk = &ce.to_fire[0].slot_key;
    let dedup = schedule_dedup_key(catch_id, sk);
    let req = admit_req(
        catch_id,
        1,
        dedup.clone(),
        sk,
        None,
        (Some(ce.new_watermark_ms), ce.next_due_ms),
        (back_at, "subscription"),
    );
    let AdmitRunOutcome::Admitted {
        run_id: first_run_id,
        task_id: Some(_),
    } = store.admit_automation_run(&req).unwrap()
    else {
        panic!("expected Admitted with task_id");
    };

    let restarted = connect(&schema_url(&schema));
    let dup_req = admit_req(
        catch_id,
        1,
        dedup,
        sk,
        None,
        (None, None),
        (back_at + 5_000, "subscription"),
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

    assert_event_dedup(&store, mission_id);
}

fn assert_event_dedup(store: &PostgresStore, mission_id: i64) {
    let ev_id = create_auto(
        store,
        &json!({
            "mission_id": mission_id, "name": "gh-event", "brief": "Handle issue", "trigger_kind": "event",
            "trigger_spec": TriggerSpec::Event { source: "github".into(), event_type: "issue.opened".into() },
            "delivery_target": DeliveryTarget::MissionReport { location: "events".into() },
            "paid_auth": PaidUsageAuth::SubscriptionOnly {}, "outbound_auth": OutboundAuth::DraftOnly {},
        }),
    );
    let ev_req = admit_req(
        ev_id,
        1,
        event_dedup_key("github", "evt-9001"),
        "github:evt-9001",
        Some(("github", "evt-9001")),
        (None, None),
        (1_770_000_000_000, "subscription"),
    );
    let AdmitRunOutcome::Admitted { run_id: ev_run, .. } =
        store.admit_automation_run(&ev_req).unwrap()
    else {
        panic!("expected Admitted");
    };
    assert_eq!(
        store.admit_automation_run(&ev_req).unwrap(),
        AdmitRunOutcome::Duplicate {
            existing_run_id: ev_run
        }
    );
}

#[test]
fn automation_concurrency_revocation_and_role_isolation_contract() {
    let (store, schema) = store("auto_conc_roles");
    let mission_id = store
        .mission_add("Concurrency & roles", &json!(["/repo/t"]), "owner")
        .unwrap();
    let limits = LongRunLimits {
        max_rounds: 5,
        max_spend_usd_micros: 1_000_000,
        max_wall_clock_ms: 3_600_000,
        progress_check_every_ms: 60_000,
    };
    let auto_id = create_auto(
        &store,
        &json!({
            "mission_id": mission_id, "name": "long-goal", "brief": "Iterate safely", "trigger_kind": "long_running",
            "trigger_spec": TriggerSpec::LongRunning { limits: limits.clone() },
            "delivery_target": DeliveryTarget::MissionReport { location: "longrun".into() },
            "paid_auth": PaidUsageAuth::Authorized { max_usd_micros: 1_000_000, grant_id: "paid-1".into(), expires_at_ms: None },
            "outbound_auth": OutboundAuth::DraftOnly {}, "long_run_limits": limits,
        }),
    );

    let url = schema_url(&schema);
    let barrier = Arc::new(Barrier::new(5));
    std::thread::scope(|s| {
        for idx in 1..=4_u32 {
            let (b, u) = (Arc::clone(&barrier), url.clone());
            s.spawn(move || {
                let st = connect(&u);
                b.wait();
                let req = admit_req(
                    auto_id,
                    1,
                    long_run_dedup_key(auto_id, idx),
                    &format!("round:{idx}"),
                    None,
                    (None, None),
                    (1_770_000_000_000 + i64::from(idx), "paid"),
                );
                let _ = st.admit_automation_run(&req);
            });
        }
        let (b, u) = (Arc::clone(&barrier), url.clone());
        s.spawn(move || {
            let st = connect(&u);
            b.wait();
            let _ = st.human_automation("pause", &json!({ "id": auto_id, "reason": "pause" }));
        });
    });

    let mut adm = admin(&schema);
    assert_eq!(inflight_and_open(&mut adm, auto_id, mission_id), (0, 0));

    let resumed = store
        .human_automation("resume", &json!({ "id": auto_id }))
        .unwrap();
    let generation = resumed["generation"].as_i64().unwrap();
    let mut req99 = admit_req(
        auto_id,
        generation,
        long_run_dedup_key(auto_id, 99),
        "round:99",
        None,
        (None, None),
        (1_770_000_010_000, "paid"),
    );
    req99.expected_auth_epoch = resumed["auth_epoch"].as_i64().unwrap();
    assert!(matches!(
        store.admit_automation_run(&req99).unwrap(),
        AdmitRunOutcome::Admitted {
            task_id: Some(_),
            ..
        }
    ));

    let revoked = store
        .human_automation(
            "revoke_auth",
            &json!({ "id": auto_id, "reason": "compromised" }),
        )
        .unwrap();
    assert_eq!(
        (
            revoked["state"].as_str(),
            revoked["cancelled_runs"].as_i64(),
            revoked["cancelled_tasks"].as_i64()
        ),
        (Some("auth_revoked"), Some(1), Some(1))
    );
    assert_eq!(inflight_and_open(&mut adm, auto_id, mission_id), (0, 0));
    let autos = store.list_automations(Some(mission_id)).unwrap();
    assert!(matches!(
        autos[0].state,
        AutomationState::AuthRevoked { .. }
    ));
    assert_eq!(
        (&autos[0].paid_auth, &autos[0].outbound_auth),
        (
            &PaidUsageAuth::SubscriptionOnly {},
            &OutboundAuth::DraftOnly {}
        )
    );

    assert_role_isolation_and_draft_gate(&store, &url, mission_id, auto_id);
}

fn assert_role_isolation_and_draft_gate(
    store: &PostgresStore,
    url: &str,
    mission_id: i64,
    auto_id: i64,
) {
    let (reader, human) = (
        role_store(url, "spawn_reader"),
        role_store(url, "spawn_human"),
    );
    let r_err = reader
        .human_automation("pause", &json!({ "id": auto_id }))
        .unwrap_err()
        .to_string();
    assert!(r_err.contains("42501") || r_err.contains("permission"));

    let draft_id = create_auto(
        &human,
        &json!({
            "mission_id": mission_id, "name": "draft-pub", "brief": "Draft update", "trigger_kind": "event",
            "trigger_spec": TriggerSpec::Event { source: "ci".into(), event_type: "release.ready".into() },
            "delivery_target": DeliveryTarget::OutboundChannel { channel: "sandbox_sink".into(), recipient: "qa@example.invalid".into() },
            "paid_auth": PaidUsageAuth::Authorized { max_usd_micros: 500_000, grant_id: "paid-only".into(), expires_at_ms: None },
            "outbound_auth": OutboundAuth::DraftOnly {},
        }),
    );
    assert_eq!(reader.list_automations(Some(mission_id)).unwrap().len(), 2);

    let dreq = admit_req(
        draft_id,
        1,
        event_dedup_key("ci", "rel-1"),
        "ci:rel-1",
        Some(("ci", "rel-1")),
        (None, None),
        (1_770_000_000_000, "paid"),
    );
    let AdmitRunOutcome::Admitted { run_id, .. } = store.admit_automation_run(&dreq).unwrap()
    else {
        panic!("expected Admitted");
    };
    let done = CompleteRunRequest {
        run_id,
        status: RunStatus::Completed,
        cost_usd_micros: 50_000,
        deliverable_ref: Some("artifact://rel-1/draft.md".into()),
        outbound_state: OutboundState::DraftReady {
            draft_ref: "artifact://rel-1/draft.md".into(),
            created_at_ms: 1_770_000_001_000,
        },
        decision_needed: Some("draft ready".into()),
        finished_at_ms: 1_770_000_001_000,
    };
    store.complete_automation_run(&done).unwrap();
    let pub_err = human
        .human_automation("approve_publish", &json!({ "run_id": run_id }))
        .unwrap_err()
        .to_string();
    assert!(pub_err.contains("draft_only") || pub_err.contains("42501"));
}
