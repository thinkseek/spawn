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
    DispatchFenceClaimRequest, GrantIssueParams, OutboundMarkOutcome, PostgresStore,
    role_url_with_passfile,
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
    assert_eq!(
        store.work_bundle().unwrap()["pauses"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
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
    assert!(store.work_bundle().unwrap()["cancelled"].is_array());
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

#[derive(Default)]
struct FenceMeta {
    account: Option<&'static str>,
    mission: Option<i64>,
    task: Option<i64>,
    grant: Option<&'static str>,
}

fn fence_claim(db: &mut Client, key: &str, token: &str, kind: &str, meta: &FenceMeta) -> Value {
    db.query_one(
        "select spawn_dispatch_fence_claim($1, $2, $3, $4, $5, $6, $7)",
        &[
            &key,
            &token,
            &kind,
            &meta.account,
            &meta.mission,
            &meta.task,
            &meta.grant,
        ],
    )
    .unwrap()
    .get(0)
}

fn fence_mark(db: &mut Client, key: &str, token: &str) -> Value {
    db.query_one(
        "select spawn_dispatch_fence_mark_outbound($1, $2)",
        &[&key, &token],
    )
    .unwrap()
    .get(0)
}

fn fence_cancel(db: &mut Client, key: &str, token: &str) -> Value {
    db.query_one(
        "select spawn_dispatch_fence_cancel($1, $2)",
        &[&key, &token],
    )
    .unwrap()
    .get(0)
}

#[test]
fn fence_claim_ownership_and_only_owner_can_cancel() {
    let (_store, schema) = store("fence_owner");
    let mut db = admin(&schema);

    let fresh = fence_claim(
        &mut db,
        "fence-life-1",
        "owner-a",
        "subscription",
        &FenceMeta::default(),
    );
    assert_eq!(fresh["admitted"], json!(true));
    assert_eq!(fresh["idempotent"], json!(false));
    assert_eq!(fresh["state"], json!("admitted"));
    assert_eq!(fresh["claim_token"], json!("owner-a"));

    // A concurrent attempt reuses the row without learning the owner's token;
    // its own token never overwrites the row.
    let replay = fence_claim(
        &mut db,
        "fence-life-1",
        "dry-run-b",
        "subscription",
        &FenceMeta::default(),
    );
    assert_eq!(replay["idempotent"], json!(true));
    assert_eq!(replay["state"], json!("admitted"));
    assert!(
        replay["claim_token"].is_null(),
        "replay must not receive owner token: {replay}"
    );
    assert_eq!(
        fence_mark(&mut db, "fence-life-1", "dry-run-b")["code"],
        json!("fence_claim_mismatch")
    );

    // Only the owning attempt can release the fence; a same-key dry-run
    // attempt presenting its own token must not cancel A's admission.
    assert_eq!(
        fence_cancel(&mut db, "fence-life-1", "dry-run-b")["cancelled"],
        json!(false)
    );
    let state: String = db
        .query_one(
            "select state from spawn_dispatch_idempotency where idempotency_key = 'fence-life-1'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(state, "admitted");
    assert_eq!(
        fence_cancel(&mut db, "fence-life-1", "owner-a")["cancelled"],
        json!(true)
    );
    assert_eq!(
        fence_cancel(&mut db, "fence-life-1", "owner-a")["cancelled"],
        json!(false),
        "second cancel is a no-op once released"
    );
}

#[test]
fn fence_rearm_binds_new_owner_and_outbound_is_permanent() {
    let (_store, schema) = store("fence_outbound");
    let mut db = admin(&schema);

    let first = fence_claim(
        &mut db,
        "fence-life-1",
        "owner-a",
        "subscription",
        &FenceMeta::default(),
    );
    assert_eq!(first["claim_token"], json!("owner-a"));
    assert_eq!(
        fence_cancel(&mut db, "fence-life-1", "owner-a")["cancelled"],
        json!(true)
    );

    // A new attempt C re-arms and owns the row under a fresh token.
    let rearmed = fence_claim(
        &mut db,
        "fence-life-1",
        "owner-c",
        "subscription",
        &FenceMeta {
            account: Some("acct-sub"),
            mission: Some(7),
            task: Some(8),
            grant: None,
        },
    );
    assert_eq!(rearmed["idempotent"], json!(false));
    assert_eq!(rearmed["state"], json!("admitted"));
    assert_eq!(rearmed["claim_token"], json!("owner-c"));

    // Stale owner A cannot advance C's re-armed fence.
    let stale_mark = fence_mark(&mut db, "fence-life-1", "owner-a");
    assert_eq!(stale_mark["ok"], json!(false));
    assert_eq!(stale_mark["code"], json!("fence_claim_mismatch"));
    assert!(
        stale_mark["reason"]
            .as_str()
            .unwrap_or("")
            .contains("another admitted attempt"),
        "reason should name ownership: {stale_mark}"
    );
    let marked = fence_mark(&mut db, "fence-life-1", "owner-c");
    assert_eq!(marked["ok"], json!(true));
    let blocked = fence_mark(&mut db, "fence-life-1", "owner-c");
    assert_eq!(blocked["code"], json!("outbound_already_dispatched"));

    // Cancel after outbound never downgrades the fail-closed row, even by owner.
    assert_eq!(
        fence_cancel(&mut db, "fence-life-1", "owner-c")["cancelled"],
        json!(false)
    );
    let after_cancel = fence_claim(
        &mut db,
        "fence-life-1",
        "later-d",
        "subscription",
        &FenceMeta::default(),
    );
    assert_eq!(after_cancel["idempotent"], json!(true));
    assert_eq!(after_cancel["state"], json!("outbound"));
    assert!(
        after_cancel["claim_token"].is_null(),
        "post-outbound replay must not receive owner token: {after_cancel}"
    );
    let blocked_again = fence_mark(&mut db, "fence-life-1", "later-d");
    assert_eq!(blocked_again["code"], json!("outbound_already_dispatched"));

    // Unknown key: mark is a stable not-found refusal, claim can create it.
    let missing = fence_mark(&mut db, "fence-absent", "any-token");
    assert_eq!(missing["ok"], json!(false));
    assert_eq!(missing["code"], json!("fence_not_found"));

    // Metadata persisted (including nullable account_id).
    let row: Value = db
        .query_one(
            "select jsonb_build_object('account_id', account_id, 'mission_id', mission_id,              'task_id', task_id, 'billing_kind', billing_kind, 'state', state,              'claim_token', claim_token)                from spawn_dispatch_idempotency where idempotency_key = 'fence-life-1'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(row["account_id"], json!("acct-sub"));
    assert_eq!(row["mission_id"], json!(7));
    assert_eq!(row["task_id"], json!(8));
    assert_eq!(row["billing_kind"], json!("subscription"));
    assert_eq!(row["state"], json!("outbound"));
    assert_eq!(row["claim_token"], json!("owner-c"));
}

#[test]
fn fence_validation_rejects_bad_tokens_keys_and_free_lifecycle() {
    let (_store, schema) = store("fence_validation");
    let mut db = admin(&schema);

    // Empty/whitespace claim tokens are rejected before any write.
    let bad_token = db
        .query_one(
            "select spawn_dispatch_fence_claim('fence-bad-token', '   ', 'free', null, null, null, null)",
            &[],
        )
        .unwrap_err();
    assert_eq!(
        bad_token.code(),
        Some(&postgres::error::SqlState::INVALID_PARAMETER_VALUE)
    );

    // Whitespace in the idempotency key is rejected in claim, mark and cancel.
    for fn_name in [
        "spawn_dispatch_fence_claim",
        "spawn_dispatch_fence_mark_outbound",
        "spawn_dispatch_fence_cancel",
    ] {
        let sql = if fn_name == "spawn_dispatch_fence_claim" {
            format!("select {fn_name}('has space', 'tok', 'free', null, null, null, null)")
        } else {
            format!("select {fn_name}('has space', 'tok')")
        };
        let err = db.query_one(&sql, &[]).unwrap_err();
        assert_eq!(
            err.code(),
            Some(&postgres::error::SqlState::INVALID_PARAMETER_VALUE),
            "{fn_name} should reject whitespace key"
        );
    }

    // Free billing uses the same fence; cancel -> mark inactive -> re-arm.
    let free = fence_claim(
        &mut db,
        "fence-free-1",
        "free-owner",
        "free",
        &FenceMeta::default(),
    );
    assert_eq!(free["state"], json!("admitted"));
    assert_eq!(
        fence_cancel(&mut db, "fence-free-1", "free-owner")["cancelled"],
        json!(true)
    );
    let inactive = fence_mark(&mut db, "fence-free-1", "free-owner");
    assert_eq!(inactive["code"], json!("fence_not_active"));
    let free_rearm = fence_claim(
        &mut db,
        "fence-free-1",
        "free-owner-2",
        "free",
        &FenceMeta::default(),
    );
    assert_eq!(free_rearm["idempotent"], json!(false));
    assert_eq!(
        fence_mark(&mut db, "fence-free-1", "free-owner-2")["ok"],
        json!(true)
    );

    // Billing kind constrained.
    let bad = db
        .query_one(
            "select spawn_dispatch_fence_claim('bad-kind', 'tok', 'paid', null, null, null, null)",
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
        .map(|i| {
            let s = schema.store();
            let b = bar.clone();
            let submitted = format!("token-{i}");
            thread::spawn(move || {
                b.wait();
                let row = s
                    .dispatch_fence_claim(&DispatchFenceClaimRequest {
                        idempotency_key: "fence-race".into(),
                        claim_token: submitted.clone(),
                        billing_kind: "free".into(),
                        account_id: None,
                        mission_id: None,
                        task_id: None,
                        grant_id: None,
                    })
                    .unwrap();
                (
                    submitted,
                    row["idempotent"].as_bool().unwrap(),
                    row["claim_token"].clone(),
                )
            })
        })
        .collect();
    let outcomes: Vec<(String, bool, Value)> =
        handles.into_iter().map(|h| h.join().unwrap()).collect();
    let (winner_token, _, winner_returned) = outcomes
        .iter()
        .find(|(_, idem, _)| !idem)
        .cloned()
        .expect("one winner");
    let (loser_token, _, loser_returned) = outcomes
        .iter()
        .find(|(_, idem, _)| *idem)
        .cloned()
        .expect("one loser");
    assert_eq!(winner_returned, json!(winner_token));
    assert!(
        loser_returned.is_null(),
        "loser must receive JSON null claim_token: {loser_returned}"
    );

    let loser_store = schema.store();
    assert_eq!(
        loser_store
            .dispatch_fence_cancel("fence-race", &loser_token)
            .unwrap()["cancelled"],
        json!(false)
    );
    assert_eq!(
        loser_store
            .dispatch_fence_mark_outbound("fence-race", &loser_token)
            .unwrap()["code"],
        json!("fence_claim_mismatch")
    );
    assert_eq!(
        loser_store.dispatch_fence_cancel("fence-race", "").unwrap()["cancelled"],
        json!(false)
    );
    assert_eq!(
        loser_store
            .dispatch_fence_mark_outbound("fence-race", "")
            .unwrap()["code"],
        json!("fence_claim_mismatch")
    );
    let winner_store = schema.store();
    let marked = winner_store
        .dispatch_fence_mark_outbound("fence-race", &winner_token)
        .unwrap();
    assert_eq!(marked["ok"], json!(true));
    assert_eq!(marked["state"], json!("outbound"));

    let mut db = admin(&schema);
    let count: i64 = db
        .query_one(
            "select count(*) from spawn_dispatch_idempotency where idempotency_key = 'fence-race'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(count, 1);
    let stored_token: String = db
        .query_one(
            "select claim_token from spawn_dispatch_idempotency where idempotency_key = 'fence-race'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(stored_token, winner_token);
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
fn budget_reserve_same_account_same_key_concurrent_first_inserts_converge() {
    let (store, schema) = store("same_acct_race");
    upsert_paid_account(&store, "acct-race-a");
    let bar = Arc::new(Barrier::new(2));
    let handles: Vec<_> = (0..2)
        .map(|i| {
            let s = schema.store();
            let b = bar.clone();
            thread::spawn(move || {
                b.wait();
                s.budget_reserve(&reserve_request(
                    "same-key-race",
                    "acct-race-a",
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
            BudgetReserveOutcome::Denied { .. } => panic!("same-account same-key reserve denied"),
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
fn budget_reserve_cross_account_same_key_serial_conflicts_and_never_returns_winner_id() {
    let (store, schema) = store("x_acct_serial");
    upsert_paid_account(&store, "acct-winner");
    upsert_paid_account(&store, "acct-loser");

    let winner = store
        .budget_reserve(&reserve_request(
            "cross-acct-key",
            "acct-winner",
            "res-winner",
            None,
        ))
        .unwrap();
    let winner_id = match winner {
        BudgetReserveOutcome::Admitted { reservation_id, .. } => reservation_id,
        BudgetReserveOutcome::Denied { code, .. } => panic!("winner should admit: {code}"),
    };

    let loser = store
        .budget_reserve(&reserve_request(
            "cross-acct-key",
            "acct-loser",
            "res-loser",
            None,
        ))
        .unwrap();
    match loser {
        BudgetReserveOutcome::Denied {
            code,
            reason,
            accounting,
        } => {
            assert_eq!(code, "idempotency_key_conflict");
            assert!(
                reason.contains("another account or grant"),
                "unexpected reason: {reason}"
            );
            // The loser gets its OWN accounting snapshot, never the winner's.
            let acct = accounting.expect("accounting snapshot");
            assert_eq!(acct.account_id, "acct-loser");
        }
        BudgetReserveOutcome::Admitted { .. } => {
            panic!("cross-account replay must be denied")
        }
    }

    let mut db = admin(&schema);
    let row = db
        .query_one(
            "select count(*), max(account_id), max(reservation_id) \
               from spawn_budget_reservations where idempotency_key = 'cross-acct-key'",
            &[],
        )
        .unwrap();
    let rows: i64 = row.get(0);
    let bound_acct: String = row.get(1);
    let bound_res: String = row.get(2);
    assert_eq!(rows, 1);
    assert_eq!(bound_acct, "acct-winner");
    assert_eq!(bound_res, winner_id);
}

#[test]
fn budget_reserve_cross_account_same_key_concurrent_conflicts_without_23505() {
    let (store, schema) = store("x_acct_race");
    upsert_paid_account(&store, "acct-race-w");
    upsert_paid_account(&store, "acct-race-l");
    let bar = Arc::new(Barrier::new(2));
    let handles: Vec<_> = (0..2)
        .map(|i| {
            let s = schema.store();
            let b = bar.clone();
            thread::spawn(move || {
                b.wait();
                s.budget_reserve(&reserve_request(
                    "cross-acct-race",
                    if i == 0 { "acct-race-w" } else { "acct-race-l" },
                    &format!("res-cross-{i}"),
                    None,
                ))
                .unwrap()
            })
        })
        .collect();
    let outcomes: Vec<BudgetReserveOutcome> =
        handles.into_iter().map(|h| h.join().unwrap()).collect();

    let admitted = outcomes
        .iter()
        .filter(|o| matches!(o, BudgetReserveOutcome::Admitted { .. }))
        .count();
    let denied = outcomes
        .iter()
        .filter(|o| matches!(o, BudgetReserveOutcome::Denied { code, .. } if code == "idempotency_key_conflict"))
        .count();
    assert_eq!(admitted, 1, "exactly one cross-account caller wins");
    assert_eq!(
        denied, 1,
        "the other caller receives idempotency_key_conflict"
    );

    // The Denied outcome structurally carries no reservation_id, so the loser
    // can never learn or execute against the winner's reservation.
    let winner_id = outcomes
        .iter()
        .find_map(|o| match o {
            BudgetReserveOutcome::Admitted { reservation_id, .. } => Some(reservation_id.clone()),
            BudgetReserveOutcome::Denied { .. } => None,
        })
        .expect("one admitted winner");

    let mut db = admin(&schema);
    let row = db
        .query_one(
            "select count(*), max(reservation_id), max(account_id) \
               from spawn_budget_reservations where idempotency_key = 'cross-acct-race'",
            &[],
        )
        .unwrap();
    let rows: i64 = row.get(0);
    let bound_res: String = row.get(1);
    let bound_acct: String = row.get(2);
    assert_eq!(rows, 1, "no second row and no unique-violation leak");
    assert_eq!(bound_res, winner_id);
    assert!(
        bound_acct == "acct-race-w" || bound_acct == "acct-race-l",
        "bound account must be one of the two callers: {bound_acct}"
    );
}

#[test]
fn budget_reserve_cross_grant_same_key_serial_conflicts() {
    let (store, schema) = store("x_grant_serial");
    upsert_paid_account(&store, "acct-grant-bound");
    let now = store.db_now_ms().unwrap();
    for grant in ["grant-bound-a", "grant-bound-b"] {
        store
            .dispatch_grant_issue(&GrantIssueParams {
                grant_id: grant,
                issued_by: "owner",
                reason: "cross-grant binding test",
                scope: &GrantScope::default(),
                relaxation: &GrantRelaxation {
                    billing: Some(BillingPermission::PaidAllowed {}),
                    ..GrantRelaxation::default()
                },
                max_uses: 5,
                expires_at_ms: now + 3_600_000,
            })
            .unwrap();
    }

    let winner = store
        .budget_reserve(&reserve_request(
            "cross-grant-key",
            "acct-grant-bound",
            "res-grant-w",
            Some("grant-bound-a"),
        ))
        .unwrap();
    assert!(matches!(winner, BudgetReserveOutcome::Admitted { .. }));

    let loser = store
        .budget_reserve(&reserve_request(
            "cross-grant-key",
            "acct-grant-bound",
            "res-grant-l",
            Some("grant-bound-b"),
        ))
        .unwrap();
    match loser {
        BudgetReserveOutcome::Denied { code, reason, .. } => {
            assert_eq!(code, "idempotency_key_conflict");
            assert!(reason.contains("another account or grant"));
        }
        BudgetReserveOutcome::Admitted { .. } => {
            panic!("cross-grant replay must be denied")
        }
    }

    let mut db = admin(&schema);
    let used: i32 = db
        .query_one(
            "select uses_consumed from spawn_dispatch_grants where grant_id = 'grant-bound-b'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(used, 0, "conflicting grant must not consume a use");
    let winner_used: i32 = db
        .query_one(
            "select uses_consumed from spawn_dispatch_grants where grant_id = 'grant-bound-a'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(winner_used, 1);
}

#[test]
fn budget_reserve_cross_grant_same_key_concurrent_conflicts() {
    let (store, schema) = store("x_grant_race");
    upsert_paid_account(&store, "acct-grant-race-bound");
    let now = store.db_now_ms().unwrap();
    for grant in ["grant-race-a", "grant-race-b"] {
        store
            .dispatch_grant_issue(&GrantIssueParams {
                grant_id: grant,
                issued_by: "owner",
                reason: "cross-grant race",
                scope: &GrantScope::default(),
                relaxation: &GrantRelaxation {
                    billing: Some(BillingPermission::PaidAllowed {}),
                    ..GrantRelaxation::default()
                },
                max_uses: 5,
                expires_at_ms: now + 3_600_000,
            })
            .unwrap();
    }

    let bar = Arc::new(Barrier::new(2));
    let handles: Vec<_> = (0..2)
        .map(|i| {
            let s = schema.store();
            let b = bar.clone();
            thread::spawn(move || {
                b.wait();
                s.budget_reserve(&reserve_request(
                    "cross-grant-race-key",
                    "acct-grant-race-bound",
                    &format!("res-cg-{i}"),
                    Some(if i == 0 {
                        "grant-race-a"
                    } else {
                        "grant-race-b"
                    }),
                ))
                .unwrap()
            })
        })
        .collect();
    let outcomes: Vec<BudgetReserveOutcome> =
        handles.into_iter().map(|h| h.join().unwrap()).collect();

    assert_eq!(
        outcomes
            .iter()
            .filter(|o| matches!(o, BudgetReserveOutcome::Admitted { .. }))
            .count(),
        1
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|o| matches!(
                o,
                BudgetReserveOutcome::Denied { code, .. }
                    if code == "idempotency_key_conflict"
            ))
            .count(),
        1
    );

    let mut db = admin(&schema);
    let rows: Vec<(i64, Option<String>)> = db
        .query(
            "select 1::bigint, grant_id from spawn_budget_reservations where idempotency_key = 'cross-grant-race-key'",
            &[],
        )
        .unwrap()
        .into_iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
    assert_eq!(rows.len(), 1);
    let winner_grant = rows[0]
        .1
        .clone()
        .expect("winner reservation records grant_id");
    let loser_grant = if winner_grant == "grant-race-a" {
        "grant-race-b"
    } else {
        "grant-race-a"
    };
    let winner_used: i32 = db
        .query_one(
            "select uses_consumed from spawn_dispatch_grants where grant_id = $1",
            &[&winner_grant],
        )
        .unwrap()
        .get(0);
    let loser_used: i32 = db
        .query_one(
            "select uses_consumed from spawn_dispatch_grants where grant_id = $1",
            &[&loser_grant],
        )
        .unwrap()
        .get(0);
    assert_eq!(winner_used, 1, "winning grant {winner_grant} consumed once");
    assert_eq!(loser_used, 0, "losing grant {loser_grant} untouched");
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

#[test]
fn budget_reserve_rejects_whitespace_and_blank_idempotency_keys() {
    let (store, schema) = store("x_ws_key");
    upsert_paid_account(&store, "acct-ws");

    for bad_key in [
        "has space",
        " leading",
        "trailing ",
        "tab\there",
        "\nnewline",
    ] {
        let err = store
            .budget_reserve(&reserve_request(bad_key, "acct-ws", "res-ws", None))
            .unwrap_err();
        assert!(
            err.to_string().contains("whitespace") || err.to_string().contains("idempotency"),
            "expected validation error for {bad_key:?}, got {err}"
        );
    }

    // The schema itself is still usable after the rejected calls.
    let admitted = store
        .budget_reserve(&reserve_request("clean-key", "acct-ws", "res-clean", None))
        .unwrap();
    assert!(matches!(admitted, BudgetReserveOutcome::Admitted { .. }));
    drop(schema);
}

#[test]
fn migration_drops_legacy_dispatch_fence_overloads() {
    let (store, schema) = store("admission_drop_legacy_fence");
    let mut db = admin(&schema);
    db.batch_execute(
        "create or replace function spawn_dispatch_fence_claim(text, text, text, bigint, bigint, text)
         returns jsonb language sql as $$ select '{}'::jsonb $$;
         create or replace function spawn_dispatch_fence_mark_outbound(text)
         returns jsonb language sql as $$ select '{}'::jsonb $$;
         create or replace function spawn_dispatch_fence_cancel(text)
         returns jsonb language sql as $$ select '{}'::jsonb $$;",
    )
    .unwrap();

    store.migrate().unwrap();

    for (name, expected_args) in [
        ("spawn_dispatch_fence_claim", 7_i16),
        ("spawn_dispatch_fence_mark_outbound", 2_i16),
        ("spawn_dispatch_fence_cancel", 2_i16),
    ] {
        let nargs: Vec<i16> = db
            .query(
                "select p.pronargs
                   from pg_proc p
                   join pg_namespace n on n.oid = p.pronamespace
                  where n.nspname = current_schema()
                    and p.proname = $1",
                &[&name],
            )
            .unwrap()
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(
            nargs,
            vec![expected_args],
            "expected only {expected_args}-arg overload for {name}, got {nargs:?}"
        );
    }
}

#[test]
fn legacy_empty_claim_token_row_rejects_blank_and_arbitrary_tokens() {
    let (store, schema) = store("legacy_empty_claim_token");
    let mut db = admin(&schema);
    db.batch_execute(
        "alter table spawn_dispatch_idempotency drop column claim_token;
         insert into spawn_dispatch_idempotency
             (idempotency_key, billing_kind, state, created_at_ms, updated_at_ms)
         values ('legacy-admitted-key', 'subscription', 'admitted', 1, 1);",
    )
    .unwrap();

    store.migrate().unwrap();

    let stored_token: String = db
        .query_one(
            "select claim_token from spawn_dispatch_idempotency \
              where idempotency_key = 'legacy-admitted-key'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(stored_token, "");

    for candidate in [Some(""), Some("   "), None, Some("any-token")] {
        let marked: Value = db
            .query_one(
                "select spawn_dispatch_fence_mark_outbound('legacy-admitted-key', $1)",
                &[&candidate],
            )
            .unwrap()
            .get(0);
        assert_eq!(marked["ok"], json!(false), "candidate={candidate:?}");
        assert_eq!(
            marked["code"],
            json!("fence_claim_mismatch"),
            "candidate={candidate:?}"
        );

        let cancelled: Value = db
            .query_one(
                "select spawn_dispatch_fence_cancel('legacy-admitted-key', $1)",
                &[&candidate],
            )
            .unwrap()
            .get(0);
        assert_eq!(
            cancelled["cancelled"],
            json!(false),
            "candidate={candidate:?}"
        );

        let state: String = db
            .query_one(
                "select state from spawn_dispatch_idempotency \
                  where idempotency_key = 'legacy-admitted-key'",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(state, "admitted", "candidate={candidate:?}");
    }

    let replay = fence_claim(
        &mut db,
        "legacy-admitted-key",
        "new-tok",
        "subscription",
        &FenceMeta::default(),
    );
    assert_eq!(replay["idempotent"], json!(true));
    assert_eq!(replay["state"], json!("admitted"));
    assert!(replay["claim_token"].is_null(), "replay={replay}");
}

#[test]
fn mission_pause_resumed_requires_succeeded_and_fleet_retains_retry_keys() {
    let (store, schema) = store("pause_retry_retention");
    let mut db = admin(&schema);
    let m: i64 = db
        .query_one(
            "insert into mission_missions (text, origin, state, objectives, pause_event, pause_at_ms, \
                    pause_reason, unpause_event, unpause_at_ms, created_at_ms, updated_at_ms) \
             values ('Paused', 'human', 'open', $1, 10, 1000, 'wait', 20, 2000, 1000, 2000) returning id",
            &[&json!({"resident": "res1"})],
        )
        .unwrap()
        .get(0);
    db.batch_execute(
        "insert into mission_residents (name, agent_id, session_id, charter, state, proposed_by, \
                 approved_by, created_at_ms, updated_at_ms) \
         values ('res1', 'agent_resident_r1', 'session_resident_r1', 'c', 'approved', 'human', \
                 'human', 1000, 1000);
         insert into spawn_session_state (session_id, agent_id, last_session_seq, last_event_id, \
                 last_event_at_ms, event_count) \
         values ('session_resident_r1', 'agent_resident_r1', 1, 1, 1000, 1), \
                ('session_supervisor', 'agent_supervisor', 1, 1, 1000, 1);",
    )
    .unwrap();
    let base_key = format!("unpause-{m}-20-session_resident_r1");
    db.execute(
        "insert into spawn_commands (principal, idempotency_key, agent_id, session_id, action, \
             state, succeeded, created_at_ms, finished_at_ms) \
         values ('spawn-dispatch', $1, 'agent_resident_r1', 'session_resident_r1', \
                 '{\"type\":\"resume\"}'::jsonb, 'failed', false, 3000, 3500)",
        &[&base_key],
    )
    .unwrap();
    let resumed = |store: &PostgresStore| -> bool {
        store.work_bundle().unwrap()["pauses"][0]["sessions"][0]["resumed"]
            .as_bool()
            .unwrap()
    };
    assert!(!resumed(&store), "failed unpause must not mark resumed");
    db.execute(
        "update spawn_commands set succeeded = null where idempotency_key = $1",
        &[&base_key],
    )
    .unwrap();
    assert!(!resumed(&store), "pending unpause must not mark resumed");
    db.execute(
        "update spawn_commands set succeeded = true where idempotency_key = $1",
        &[&base_key],
    )
    .unwrap();
    assert!(resumed(&store), "succeeded unpause marks resumed");

    let now: i64 = db.query_one("select spawn_now_ms()", &[]).unwrap().get(0);
    let old = now - 2 * 86_400_000;
    let retry_key = format!("{base_key}-retry-1");
    let reminder_key = "dispatch-idle-reminder-77-6-7";
    db.execute(
        "insert into spawn_commands (principal, idempotency_key, agent_id, session_id, action, \
             state, succeeded, created_at_ms, finished_at_ms) values \
         ('spawn-dispatch', $1, 'agent_resident_r1', 'session_resident_r1', \
          '{\"type\":\"resume\"}'::jsonb, 'failed', false, $2, $2), \
         ('spawn-dispatch', $3, 'agent_supervisor', 'session_supervisor', \
          '{\"type\":\"input\",\"text\":\"nudge\"}'::jsonb, 'failed', false, $2, $2)",
        &[&retry_key, &old, &reminder_key],
    )
    .unwrap();
    let facts = store.dispatch_facts().unwrap();
    let dispatched = |session: &str| -> Vec<String> {
        facts
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["session_id"] == session)
            .unwrap()["dispatched"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["key"].as_str().unwrap().to_string())
            .collect()
    };
    let resident = dispatched("session_resident_r1");
    assert!(resident.contains(&base_key), "{resident:?}");
    assert!(resident.contains(&retry_key), "{resident:?}");
    assert!(dispatched("session_supervisor").contains(&reminder_key.to_string()));
}
