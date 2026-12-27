//! Consolidated dispatch admission, source holds, pause/resume, task lifecycle (cancelled,
//! duplicate brief, reissue, restart, steal, stalls, activity, merges, judgings, review_state),
//! and objective verification contract matrix (#734, objectives 012/019/034/042/099/133/211/212/239).

use std::sync::{Arc, Barrier};
use std::thread;

use postgres::Client;
use serde_json::{Value, json};
use spawn_core::admission::{
    BillingPermission, ExternalRelayPolicy, GrantRelaxation, GrantScope, MICRO_USD_PER_USD,
    PolicyLayer,
};
use spawn_core::event::{ArtifactRef, CheckpointReason, EventKind, NewEvent, Source};
use spawn_core::id::{AgentId, BranchName, CommitId, SessionId};
use spawn_core::port::EventLog;
use spawn_postgres::{
    BudgetAccountUpsert, BudgetReserveOutcome, BudgetReserveRequest, ConnectOptions,
    GrantIssueParams, OutboundMarkOutcome, PostgresStore, role_url_with_passfile,
};

mod common;
use common::{admin, as_login, schema_url, store};

const BRIEF_133: &str = include_str!("verification-133-brief.txt");

fn ctrl(db: &mut Client, rec: &Value) -> i64 {
    db.query_one("select spawn_control_record($1)", &[rec])
        .unwrap()
        .get(0)
}

#[test]
fn admission_policy_precedence_concurrent_budget_reservations_and_settlement() {
    let (store, schema) = store("admission_budget_matrix");
    let m = store.mission_add("Adm", &json!([]), "human").unwrap();
    store
        .mission_reconfigure(m, &json!({"budget": {"daily_usd": 0.50}}))
        .unwrap();

    store
        .dispatch_policy_set(
            "global",
            "default",
            &PolicyLayer {
                preferred_model: Some("m-glob".into()),
                billing: Some(BillingPermission::PaidAllowed {}),
                max_run_micro_usd: Some(2_000_000),
                max_project_daily_micro_usd: Some(3_000_000),
                ..PolicyLayer::default()
            },
            "owner",
        )
        .unwrap();
    store
        .dispatch_policy_set(
            "project",
            &m.to_string(),
            &PolicyLayer {
                billing: Some(BillingPermission::SubscriptionOnly {}),
                external_relay: Some(ExternalRelayPolicy::Forbidden {}),
                max_run_micro_usd: Some(800_000),
                ..PolicyLayer::default()
            },
            "owner",
        )
        .unwrap();
    assert!(
        store
            .dispatch_policy_set("global", "default", &PolicyLayer::default(), "supervisor")
            .is_err()
    );
    assert_eq!(
        store.dispatch_policies_for_mission(Some(m)).unwrap().2,
        Some(500_000)
    );

    // Concurrent atomic budget reservations never oversubscribe $1.00 (4 x $0.40 -> exactly 2 win).
    store
        .budget_account_upsert(&BudgetAccountUpsert {
            account_id: "acct-1",
            provider: "anthropic",
            billing_kind: "paid",
            status: "active",
            status_reason: None,
            budget_micro_usd: Some(MICRO_USD_PER_USD),
            budget_verified: true,
            pool_id: None,
        })
        .unwrap();
    let bar = Arc::new(Barrier::new(4));
    let wins: usize = (0..4)
        .map(|i| {
            let s = schema.store();
            let b = bar.clone();
            thread::spawn(move || {
                b.wait();
                let res = s
                    .budget_reserve(&BudgetReserveRequest {
                        reservation_id: format!("res-{i}"),
                        idempotency_key: format!("idem-{i}"),
                        account_id: "acct-1".into(),
                        mission_id: Some(m),
                        task_id: None,
                        execution_id: None,
                        grant_id: None,
                        reserved_micro_usd: 400_000,
                        effective_account_cap_micro_usd: None,
                        project_daily_cap_micro_usd: None,
                        day_start_ms: 0,
                        ttl_ms: 600_000,
                    })
                    .unwrap();
                matches!(res, BudgetReserveOutcome::Admitted { .. })
            })
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|h| h.join().unwrap())
        .filter(|&ok| ok)
        .count();
    assert_eq!(wins, 2);

    let sum = store.budget_account_summary("acct-1").unwrap().unwrap();
    assert_eq!(
        (sum.in_flight_reserved_micro_usd, sum.available_micro_usd),
        (800_000, Some(200_000))
    );
    assert!(
        as_login(&schema, "spawn_reader")
            .execute("delete from spawn_budget_accounts", &[])
            .is_err()
    );
}

#[test]
fn holds_pause_duplicates_cancelled_reissue_restart_steal_and_stalls() {
    let (store, schema) = store("lifecycle_matrix");
    let src = "/tmp/life.git";
    store
        .resident_propose_in("r1", "c1", Some("pool_a"))
        .unwrap();
    store.resident_approve("r1").unwrap();
    store
        .resident_propose_in("r2", "c2", Some("pool_a"))
        .unwrap();
    store.resident_approve("r2").unwrap();

    let m = store.mission_add("Life", &json!([src]), "human").unwrap();
    store
        .mission_configure(
            m,
            Some("/s"),
            "gate",
            None,
            Some(&json!({"backlog": "/b", "resident": "r1"})),
            &[],
        )
        .unwrap();

    let lock = store.source_hold_lock(src).unwrap();
    store
        .source_hold(src, &"a".repeat(40), 600, Some("maint"))
        .unwrap();
    drop(lock);
    assert!(store.active_hold(src).unwrap().is_some());
    store.source_release(src).unwrap();
    assert!(store.active_hold(src).unwrap().is_none());

    store.mission_pause(m, Some("wait")).unwrap();
    assert!(!store.mission_board(50).unwrap()["missions"][0]["paused"].is_null());
    assert_eq!(store.mission_pauses().unwrap().as_array().unwrap().len(), 1);
    store.mission_resume(m).unwrap();
    assert!(store.mission_board(50).unwrap()["missions"][0]["paused"].is_null());

    // Duplicate brief in flight refused for supervisor; an `again` assignment allows explicit duplicate; work stealing moves t2.
    let surl = role_url_with_passfile(&schema_url(&schema), "spawn_supervisor", None).unwrap();
    let sup = PostgresStore::connect_with_options(&surl, &ConnectOptions::default()).unwrap();
    let t1 = sup
        .task_assign(m, "resident", "r1", "same brief", "default")
        .unwrap();
    assert!(
        sup.task_assign(m, "resident", "r1", "same brief", "default")
            .is_err()
    );
    let t2 = sup
        .task_assign_as(&spawn_postgres::Assignment {
            again: true,
            ..spawn_postgres::Assignment::new(m, "resident", "r1", "same brief", "default")
        })
        .unwrap();
    store.task_delivered(t1, 1).unwrap();
    let stolen = store
        .task_steal(t2, "r2", "dispatcher", Some("r1 busy"))
        .unwrap();
    assert_eq!(stolen["agent_id"], "agent_resident_r2");

    // Reissue refuses already-delivered t1, cancels waiting t2 and queues successor; review_state names task state.
    assert!(store.task_reissue(t1, &json!(["empty turn"])).is_err());
    let reissued = store.task_reissue(t2, &json!(["empty turn"])).unwrap();
    assert!(reissued > t2);
    assert!(
        store
            .task_review(reissued, true, "", None)
            .unwrap_err()
            .to_string()
            .contains("assigned")
    );
    store.task_delivered(reissued, 2).unwrap();
    store.task_restart(reissued, Some("stuck")).unwrap();
    assert!(!store.stall_facts().unwrap().is_null());
    assert!(store.task_activity().unwrap().is_object());
    assert!(store.cancelled_deliveries().unwrap().is_array());
}

#[test]
fn judgings_merges_and_objective_verification_with_brief_133() {
    let (store, schema) = store("judging_verify_matrix");
    let mut db = admin(&schema);
    let src = "/tmp/jv.git";

    let m = store.mission_add("JV", &json!([src]), "human").unwrap();
    store
        .mission_configure(m, Some("/s"), "gate", None, None, &[])
        .unwrap();
    let t = store
        .task_assign(m, "ephemeral", "w1", "work", "default")
        .unwrap();
    store.task_delivered(t, 1).unwrap();
    assert!(store.task_reported(t, "done").unwrap());
    let jid = "0123456789abcdef0123456789abcdef";
    let j1 = store.integrator_record(&json!({"type": "task.gated", "id": t, "revision": 0, "verdict": "accepted", "base": "a".repeat(40), "candidate": "b".repeat(40), "judging": jid})).unwrap();
    let j2 = store.integrator_record(&json!({"type": "task.gated", "id": t, "revision": 0, "verdict": "accepted", "base": "a".repeat(40), "candidate": "b".repeat(40), "judging": jid})).unwrap();
    assert_eq!(j1, j2, "judging outcome recorded once");

    let ag = format!("agent_worker_w1_{t}");
    let ss = format!("session_worker_w1_{t}");
    store
        .append(NewEvent {
            agent_id: AgentId::new(&ag).unwrap(),
            session_id: SessionId::new(&ss).unwrap(),
            execution_id: None,
            source: Source::Bridge,
            source_event_id: Some("bm-1".into()),
            kind: EventKind::ArtifactCommitted {
                reason: CheckpointReason::BaseMerged,
                artifact: ArtifactRef {
                    project: "missions".into(),
                    branch: BranchName::new(&ag).unwrap(),
                    commit: CommitId::new("c".repeat(40)).unwrap(),
                },
                files: vec!["src/a.rs".into()],
            },
        })
        .unwrap();
    assert!(!store.untold_merges(&ss).unwrap().is_empty());

    // Verification records (objective 133): requires landed objective, validates fields, owner-only, parses BRIEF_133.
    ctrl(
        &mut db,
        &json!({"type": "mission.added", "id": 10, "text": "M10", "origin": "human", "sources": []}),
    );
    ctrl(
        &mut db,
        &json!({"type": "task.assigned", "id": 101, "mission_id": 10, "kind": "ephemeral", "created_by": "resident", "agent_id": "agent_w_101", "session_id": "session_w_101", "objective": 133, "brief": BRIEF_133}),
    );
    assert!(store.verification_record(&json!({"type": "objective.verified", "mission": 10, "objective": 133, "by": "lead", "how": "live", "result": "pass"})).is_err());
    ctrl(
        &mut db,
        &json!({"type": "task.landed", "id": 101, "from": "a".repeat(40), "to": "b".repeat(40)}),
    );
    store.verification_record(&json!({"type": "objective.verified", "mission": 10, "objective": 133, "by": "lead", "how": "live", "result": "pass"})).unwrap();
    let facts = store.verification_facts().unwrap();
    assert!(
        facts["landings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["objective"] == 133 && l["verified_by"].as_str().is_some())
    );
    assert!(
        facts["verifications"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["objective"] == 133 && v["result"] == "pass")
    );
    assert_eq!(
        store.unverified_landings(0, i64::MAX).unwrap()["unverified"],
        json!(0)
    );

    let surl = role_url_with_passfile(&schema_url(&schema), "spawn_supervisor", None).unwrap();
    let sup = PostgresStore::connect_with_options(&surl, &ConnectOptions::default()).unwrap();
    assert!(sup.verification_record(&json!({"type": "objective.verified", "mission": 10, "objective": 133, "by": "sup", "how": "x", "result": "pass"})).is_err());
}

fn fence_claim(
    db: &mut Client,
    key: &str,
    kind: &str,
    account: Option<&str>,
    mission: Option<i64>,
    task: Option<i64>,
    grant: Option<&str>,
) -> Value {
    db.query_one(
        "select spawn_dispatch_fence_claim($1, $2, $3, $4, $5, $6)",
        &[&key, &kind, &account, &mission, &task, &grant],
    )
    .unwrap()
    .get(0)
}

fn fence_mark(db: &mut Client, key: &str) -> Value {
    db.query_one("select spawn_dispatch_fence_mark_outbound($1)", &[&key])
        .unwrap()
        .get(0)
}

fn fence_cancel(db: &mut Client, key: &str) -> Value {
    db.query_one("select spawn_dispatch_fence_cancel($1)", &[&key])
        .unwrap()
        .get(0)
}

#[test]
fn dispatch_fence_lifecycle_rearms_only_before_outbound_and_never_downgrades() {
    let (_store, schema) = store("admission_fence_lifecycle");
    let mut db = admin(&schema);

    let fresh = fence_claim(
        &mut db,
        "fence-life-1",
        "subscription",
        None,
        None,
        None,
        None,
    );
    assert_eq!(fresh["admitted"], json!(true));
    assert_eq!(fresh["idempotent"], json!(false));
    assert_eq!(fresh["state"], json!("admitted"));

    let replay = fence_claim(
        &mut db,
        "fence-life-1",
        "subscription",
        None,
        None,
        None,
        None,
    );
    assert_eq!(replay["idempotent"], json!(true));
    assert_eq!(replay["state"], json!("admitted"));

    // Pre-outbound cancellation releases the key for a real execution.
    assert_eq!(
        fence_cancel(&mut db, "fence-life-1")["cancelled"],
        json!(true)
    );
    let rearmed = fence_claim(
        &mut db,
        "fence-life-1",
        "subscription",
        Some("acct-sub"),
        Some(7),
        Some(8),
        None,
    );
    assert_eq!(rearmed["idempotent"], json!(false));
    assert_eq!(rearmed["state"], json!("admitted"));

    let marked = fence_mark(&mut db, "fence-life-1");
    assert_eq!(marked["ok"], json!(true));
    let blocked = fence_mark(&mut db, "fence-life-1");
    assert_eq!(blocked["ok"], json!(false));
    assert_eq!(blocked["code"], json!("outbound_already_dispatched"));

    // Cancel after outbound never downgrades the fail-closed row.
    assert_eq!(
        fence_cancel(&mut db, "fence-life-1")["cancelled"],
        json!(false)
    );
    let after_cancel = fence_claim(
        &mut db,
        "fence-life-1",
        "subscription",
        None,
        None,
        None,
        None,
    );
    assert_eq!(after_cancel["idempotent"], json!(true));
    assert_eq!(after_cancel["state"], json!("outbound"));
    let blocked_again = fence_mark(&mut db, "fence-life-1");
    assert_eq!(blocked_again["code"], json!("outbound_already_dispatched"));

    // Unknown key: mark is a stable not-found refusal, claim can create it.
    let missing = fence_mark(&mut db, "fence-absent");
    assert_eq!(missing["ok"], json!(false));
    assert_eq!(missing["code"], json!("fence_not_found"));

    // Free billing uses the same fence; cancel -> mark inactive -> re-arm.
    let free = fence_claim(&mut db, "fence-free-1", "free", None, None, None, None);
    assert_eq!(free["state"], json!("admitted"));
    assert_eq!(
        fence_cancel(&mut db, "fence-free-1")["cancelled"],
        json!(true)
    );
    let inactive = fence_mark(&mut db, "fence-free-1");
    assert_eq!(inactive["code"], json!("fence_not_active"));
    let free_rearm = fence_claim(&mut db, "fence-free-1", "free", None, None, None, None);
    assert_eq!(free_rearm["idempotent"], json!(false));
    assert_eq!(fence_mark(&mut db, "fence-free-1")["ok"], json!(true));

    // Metadata persisted (including nullable account_id) and billing constrained.
    let row: Value = db
        .query_one(
            "select jsonb_build_object('account_id', account_id, 'mission_id', mission_id, \
             'task_id', task_id, 'billing_kind', billing_kind, 'state', state) \
               from spawn_dispatch_idempotency where idempotency_key = 'fence-life-1'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(row["account_id"], json!("acct-sub"));
    assert_eq!(row["mission_id"], json!(7));
    assert_eq!(row["task_id"], json!(8));
    assert_eq!(row["billing_kind"], json!("subscription"));
    assert_eq!(row["state"], json!("outbound"));

    let bad = db
        .query_one(
            "select spawn_dispatch_fence_claim('bad-kind', 'paid', null, null, null, null)",
            &[],
        )
        .unwrap_err();
    assert_eq!(
        bad.code(),
        Some(&postgres::error::SqlState::INVALID_PARAMETER_VALUE)
    );
}

#[test]
fn dispatch_fence_concurrent_claims_insert_one_row_and_converge() {
    let (_store, schema) = store("admission_fence_race");
    let bar = Arc::new(Barrier::new(2));
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let s = schema.store();
            let b = bar.clone();
            thread::spawn(move || {
                b.wait();
                s.dispatch_fence_claim("fence-race", "free", None, None, None, None)
                    .unwrap()["idempotent"]
                    .as_bool()
                    .unwrap()
            })
        })
        .collect();
    let outcomes: Vec<bool> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(outcomes.iter().filter(|idempotent| **idempotent).count(), 1);

    let mut db = admin(&schema);
    let count: i64 = db
        .query_one(
            "select count(*) from spawn_dispatch_idempotency where idempotency_key = 'fence-race'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(count, 1);
}

fn upsert_paid_account(store: &PostgresStore, account_id: &str) {
    store
        .budget_account_upsert(&BudgetAccountUpsert {
            account_id,
            provider: "anthropic",
            billing_kind: "paid",
            status: "active",
            status_reason: None,
            budget_micro_usd: Some(MICRO_USD_PER_USD),
            budget_verified: true,
            pool_id: None,
        })
        .unwrap();
}

fn reserve_request(
    key: &str,
    account: &str,
    reservation: &str,
    grant: Option<&str>,
) -> BudgetReserveRequest {
    BudgetReserveRequest {
        reservation_id: reservation.into(),
        idempotency_key: key.into(),
        account_id: account.into(),
        mission_id: None,
        task_id: None,
        execution_id: None,
        grant_id: grant.map(str::to_string),
        reserved_micro_usd: 100_000,
        effective_account_cap_micro_usd: None,
        project_daily_cap_micro_usd: None,
        day_start_ms: 0,
        ttl_ms: 600_000,
    }
}

#[test]
fn budget_reserve_same_key_concurrent_first_inserts_converge_without_23505() {
    let (store, schema) = store("admission_reserve_insert_race");
    upsert_paid_account(&store, "acct-race-a");
    upsert_paid_account(&store, "acct-race-b");
    let bar = Arc::new(Barrier::new(2));
    let handles: Vec<_> = (0..2)
        .map(|i| {
            let s = schema.store();
            let b = bar.clone();
            thread::spawn(move || {
                b.wait();
                s.budget_reserve(&reserve_request(
                    "same-key-race",
                    if i == 0 { "acct-race-a" } else { "acct-race-b" },
                    &format!("res-race-{i}"),
                    None,
                ))
                .unwrap()
            })
        })
        .collect();
    let outcomes: Vec<BudgetReserveOutcome> =
        handles.into_iter().map(|h| h.join().unwrap()).collect();

    let ids: Vec<String> = outcomes
        .iter()
        .map(|outcome| match outcome {
            BudgetReserveOutcome::Admitted { reservation_id, .. } => reservation_id.clone(),
            BudgetReserveOutcome::Denied { .. } => panic!("same-key reserve denied"),
        })
        .collect();
    assert_eq!(
        ids[0], ids[1],
        "both threads converge on the winner reservation"
    );

    let mut db = admin(&schema);
    let rows: i64 = db
        .query_one(
            "select count(*) from spawn_budget_reservations where idempotency_key = 'same-key-race'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(rows, 1);
}

#[test]
fn budget_reserve_same_key_concurrent_consumes_grant_exactly_once() {
    let (store, schema) = store("admission_reserve_grant_race");
    upsert_paid_account(&store, "acct-grant-race");
    let now = store.db_now_ms().unwrap();
    store
        .dispatch_grant_issue(&GrantIssueParams {
            grant_id: "grant-race",
            issued_by: "owner",
            reason: "same-key race",
            scope: &GrantScope::default(),
            relaxation: &GrantRelaxation {
                billing: Some(BillingPermission::PaidAllowed {}),
                ..GrantRelaxation::default()
            },
            max_uses: 5,
            expires_at_ms: now + 3_600_000,
        })
        .unwrap();

    let bar = Arc::new(Barrier::new(2));
    let handles: Vec<_> = (0..2)
        .map(|i| {
            let s = schema.store();
            let b = bar.clone();
            thread::spawn(move || {
                b.wait();
                s.budget_reserve(&reserve_request(
                    "grant-key-race",
                    "acct-grant-race",
                    &format!("res-grant-{i}"),
                    Some("grant-race"),
                ))
                .unwrap()
            })
        })
        .collect();
    let outcomes: Vec<BudgetReserveOutcome> =
        handles.into_iter().map(|h| h.join().unwrap()).collect();

    let ids: Vec<String> = outcomes
        .iter()
        .map(|outcome| match outcome {
            BudgetReserveOutcome::Admitted { reservation_id, .. } => reservation_id.clone(),
            BudgetReserveOutcome::Denied { code, .. } => panic!("same-key reserve denied: {code}"),
        })
        .collect();
    assert_eq!(ids[0], ids[1]);

    let mut db = admin(&schema);
    let used: i32 = db
        .query_one(
            "select uses_consumed from spawn_dispatch_grants where grant_id = 'grant-race'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(
        used, 1,
        "the idempotent replay must not consume a second grant use"
    );
}

#[test]
fn budget_mark_outbound_concurrent_replays_blocked_before_settlement() {
    let (store, schema) = store("admission_mark_race");
    upsert_paid_account(&store, "acct-mark-race");
    let admitted = match store
        .budget_reserve(&reserve_request(
            "mark-key-race",
            "acct-mark-race",
            "res-mark-1",
            None,
        ))
        .unwrap()
    {
        BudgetReserveOutcome::Admitted { reservation_id, .. } => reservation_id,
        BudgetReserveOutcome::Denied { code, reason, .. } => {
            panic!("expected admitted, got denied {code}: {reason}")
        }
    };

    let bar = Arc::new(Barrier::new(2));
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let s = schema.store();
            let b = bar.clone();
            let rid = admitted.clone();
            thread::spawn(move || {
                b.wait();
                s.budget_mark_outbound(&rid).unwrap()
            })
        })
        .collect();
    let outcomes: Vec<OutboundMarkOutcome> =
        handles.into_iter().map(|h| h.join().unwrap()).collect();

    let ok_count = outcomes
        .iter()
        .filter(|o| matches!(o, OutboundMarkOutcome::Ready { .. }))
        .count();
    assert_eq!(ok_count, 1, "exactly one in-flight mark wins");
    let loser_code = outcomes
        .iter()
        .find_map(|o| match o {
            OutboundMarkOutcome::Blocked { code, .. } => Some(code.clone()),
            OutboundMarkOutcome::Ready { .. } => None,
        })
        .expect("a concurrent replay is blocked");
    assert_eq!(loser_code, "outbound_already_dispatched");

    // No settlement/receipt side effect was created by the blocked replay.
    let mut db = admin(&schema);
    let receipts: i64 = db
        .query_one(
            "select count(*) from spawn_budget_receipts where reservation_id = $1",
            &[&admitted],
        )
        .unwrap()
        .get(0);
    assert_eq!(receipts, 0);
}
