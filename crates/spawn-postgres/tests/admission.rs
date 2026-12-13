//! PostgreSQL integration tests for unified dispatch admission, atomic
//! concurrent budget reservations, settlement/timeout/duplicate-receipt/late-debit
//! accounting invariants, mid-flight revocation, service restart, and role
//! isolation (#734).
//!
//! A real PostgreSQL server is required (`SPAWN_TEST_DATABASE_URL`).

use std::collections::BTreeSet;
use std::sync::{Arc, Barrier};
use std::thread;

use serde_json::json;
use spawn_core::admission::{
    BillingPermission, ExternalRelayPolicy, GrantRelaxation, GrantScope, MICRO_USD_PER_USD,
    PolicyLayer, resolve_base_policy,
};
use spawn_postgres::{
    BudgetAccountSummary, BudgetAccountUpsert, BudgetReserveOutcome, BudgetReserveRequest,
    ConnectOptions, DispatchAuditRecord, GrantIssueParams, OutboundMarkOutcome, PostgresStore,
};

mod common;
use common::{as_login, schema_url, store};

fn assert_accounting_invariants(summary: &BudgetAccountSummary) {
    let budget = summary.budget_micro_usd.expect("verified budget");
    let encumbered = summary.spent_micro_usd
        + summary.committed_micro_usd
        + summary.in_flight_reserved_micro_usd;
    let avail = summary.available_micro_usd.expect("available");
    assert_eq!(
        avail,
        (budget - encumbered).max(0),
        "available must equal max(0, budget - (spent + committed + in_flight)): {summary:?}"
    );
    assert!(summary.spent_micro_usd >= 0);
    assert!(summary.committed_micro_usd >= 0);
    assert!(summary.in_flight_reserved_micro_usd >= 0);
}

#[test]
fn policy_precedence_intersection_and_mission_daily_budget() {
    let (store, schema) = store("admission_policy");
    let mission = store
        .mission_add("dispatch admission mission", &json!([]), "human")
        .expect("mission_add");
    // Existing mission daily budget: $0.50.
    store
        .mission_reconfigure(mission, &json!({ "budget": { "daily_usd": 0.50 } }))
        .expect("mission_reconfigure daily_usd");

    // Global policy: PaidAllowed, $2.00 run cap, $3.00 daily cap, preferred model A.
    store
        .dispatch_policy_set(
            "global",
            "default",
            &PolicyLayer {
                preferred_model: Some("model-global".into()),
                billing: Some(BillingPermission::PaidAllowed {}),
                allowed_permissions: Some(
                    ["read", "write", "network"]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                ),
                allowed_data_zones: Some(
                    ["cn-internal", "us-east"]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                ),
                max_run_micro_usd: Some(2_000_000),
                max_project_daily_micro_usd: Some(3_000_000),
                ..PolicyLayer::default()
            },
            "owner",
        )
        .expect("global policy set");

    // Project policy narrows to SubscriptionOnly, $0.80 run cap, $1.00 daily cap (intersected with mission $0.50!).
    store
        .dispatch_policy_set(
            "project",
            &mission.to_string(),
            &PolicyLayer {
                preferred_model: Some("model-project".into()),
                billing: Some(BillingPermission::SubscriptionOnly {}),
                allowed_permissions: Some(
                    ["read", "write"].into_iter().map(String::from).collect(),
                ),
                allowed_data_zones: Some(["cn-internal"].into_iter().map(String::from).collect()),
                external_relay: Some(ExternalRelayPolicy::Forbidden {}),
                max_run_micro_usd: Some(800_000),
                max_project_daily_micro_usd: Some(1_000_000),
                ..PolicyLayer::default()
            },
            "owner",
        )
        .expect("project policy set");

    // Unauthorized caller cannot modify policy or issue grants.
    let err = store
        .dispatch_policy_set("global", "default", &PolicyLayer::default(), "supervisor")
        .expect_err("supervisor cannot set policy");
    assert!(err.to_string().contains("not authorized"), "{err}");

    let (global, project, mission_daily) = store
        .dispatch_policies_for_mission(Some(mission))
        .expect("read policies");
    assert_eq!(mission_daily, Some(500_000));

    // Per-run preference tries to widen billing, caps, permissions, and data zones.
    let run_pref = PolicyLayer {
        preferred_model: Some("model-run".into()),
        billing: Some(BillingPermission::PaidAllowed {}),
        allowed_permissions: Some(
            ["read", "write", "network"]
                .into_iter()
                .map(String::from)
                .collect(),
        ),
        allowed_data_zones: Some(
            ["cn-internal", "us-east"]
                .into_iter()
                .map(String::from)
                .collect(),
        ),
        external_relay: Some(ExternalRelayPolicy::Allowed {}),
        max_run_micro_usd: Some(5_000_000),
        max_project_daily_micro_usd: Some(9_000_000),
        ..PolicyLayer::default()
    };
    let effective = resolve_base_policy(&global, &project, &run_pref);
    assert_eq!(effective.preferred_model.as_deref(), Some("model-run"));
    assert_eq!(effective.billing, BillingPermission::SubscriptionOnly {});
    assert_eq!(effective.external_relay, ExternalRelayPolicy::Forbidden {});
    assert_eq!(effective.max_run_micro_usd, Some(800_000));
    assert_eq!(effective.max_project_daily_micro_usd, Some(500_000));
    assert_eq!(
        effective.allowed_permissions,
        Some(["read", "write"].into_iter().map(String::from).collect())
    );
    assert_eq!(
        effective.allowed_data_zones,
        Some(["cn-internal"].into_iter().map(String::from).collect())
    );

    drop(store);
    drop(schema);
}

#[test]
fn atomic_concurrent_budget_reservation_10_requests_for_1_dollar_admits_at_most_3() {
    let (store, schema) = store("admission_race");
    let acct_id = "acct_paid_race";
    store
        .budget_account_upsert(&BudgetAccountUpsert {
            account_id: acct_id,
            provider: "anthropic",
            billing_kind: "paid",
            status: "active",
            status_reason: None,
            budget_micro_usd: Some(MICRO_USD_PER_USD), // $1.00
            budget_verified: true,
            pool_id: None,
        })
        .expect("upsert account");

    let now_ms = store.db_now_ms().expect("db_now_ms");
    store
        .dispatch_grant_issue(&GrantIssueParams {
            grant_id: "grant_race_1",
            issued_by: "owner",
            reason: "concurrent budget race test",
            scope: &GrantScope {
                account_id: Some(acct_id.to_string()),
                ..GrantScope::default()
            },
            relaxation: &GrantRelaxation {
                billing: Some(BillingPermission::PaidAllowed {}),
                max_run_micro_usd: Some(300_000),
                ..GrantRelaxation::default()
            },
            max_uses: 10,
            expires_at_ms: now_ms + 3_600_000,
        })
        .expect("issue grant");

    let url = schema_url(&schema);
    let barrier = Arc::new(Barrier::new(10));
    let mut handles = Vec::new();
    for idx in 0..10_usize {
        let url = url.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let worker_store =
                PostgresStore::connect_with_options(&url, &ConnectOptions::default())
                    .expect("worker connect");
            barrier.wait();
            worker_store
                .budget_reserve(&BudgetReserveRequest {
                    reservation_id: format!("res_race_{idx}"),
                    idempotency_key: format!("idem_race_{idx}"),
                    account_id: acct_id.to_string(),
                    mission_id: None,
                    task_id: None,
                    execution_id: Some(format!("exec_{idx}")),
                    grant_id: Some("grant_race_1".to_string()),
                    reserved_micro_usd: 300_000, // $0.30
                    effective_account_cap_micro_usd: None,
                    project_daily_cap_micro_usd: None,
                    day_start_ms: 0,
                    ttl_ms: 600_000,
                })
                .expect("budget_reserve")
        }));
    }

    let mut admitted = 0_usize;
    let mut denied = 0_usize;
    for handle in handles {
        match handle.join().expect("thread join") {
            BudgetReserveOutcome::Admitted { .. } => admitted += 1,
            BudgetReserveOutcome::Denied { code, .. } => {
                assert_eq!(code, "insufficient_budget");
                denied += 1;
            }
        }
    }

    assert_eq!(admitted, 3, "at most 3 of 10 $0.30 requests fit in $1.00");
    assert_eq!(denied, 7);

    let summary = store
        .budget_account_summary(acct_id)
        .expect("summary")
        .expect("account exists");
    assert_eq!(summary.spent_micro_usd, 0);
    assert_eq!(summary.committed_micro_usd, 0);
    assert_eq!(summary.in_flight_reserved_micro_usd, 900_000);
    assert_eq!(summary.available_micro_usd, Some(100_000));
    assert_accounting_invariants(&summary);
    let listed = store.budget_accounts_list().expect("budget_accounts_list");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0], summary);

    // Denied threads did NOT consume grant uses.
    let grant = store
        .dispatch_grant_get("grant_race_1")
        .expect("grant get")
        .expect("grant exists");
    assert_eq!(grant.uses_consumed, 3);

    drop(store);
    drop(schema);
}

fn reserve_one(store: &PostgresStore, acct: &str, id: &str, amount: i64) -> BudgetReserveOutcome {
    store
        .budget_reserve(&BudgetReserveRequest {
            reservation_id: id.to_string(),
            idempotency_key: format!("idem_{id}"),
            account_id: acct.to_string(),
            mission_id: None,
            task_id: None,
            execution_id: None,
            grant_id: None,
            reserved_micro_usd: amount,
            effective_account_cap_micro_usd: None,
            project_daily_cap_micro_usd: None,
            day_start_ms: 0,
            ttl_ms: 600_000,
        })
        .expect("reserve")
}

fn assert_buckets(
    store: &PostgresStore,
    acct: &str,
    spent: i64,
    committed: i64,
    in_flight: i64,
    avail: i64,
) {
    let s = store.budget_account_summary(acct).unwrap().unwrap();
    assert_eq!(s.spent_micro_usd, spent, "spent mismatch: {s:?}");
    assert_eq!(
        s.committed_micro_usd, committed,
        "committed mismatch: {s:?}"
    );
    assert_eq!(
        s.in_flight_reserved_micro_usd, in_flight,
        "in_flight mismatch: {s:?}"
    );
    assert_eq!(s.available_micro_usd, Some(avail), "avail mismatch: {s:?}");
    assert_accounting_invariants(&s);
}

#[test]
fn budget_lifecycle_settle_duplicate_receipt_timeout_late_debit_no_double_spend() {
    let (store, schema) = store("admission_lifecycle");
    let acct_id = "acct_lifecycle";
    store
        .budget_account_upsert(&BudgetAccountUpsert {
            account_id: acct_id,
            provider: "openai",
            billing_kind: "paid",
            status: "active",
            status_reason: None,
            budget_micro_usd: Some(MICRO_USD_PER_USD), // $1.00
            budget_verified: true,
            pool_id: None,
        })
        .expect("upsert");

    for i in 1..=3_i32 {
        assert!(matches!(
            reserve_one(&store, acct_id, &format!("res_{i}"), 300_000),
            BudgetReserveOutcome::Admitted { .. }
        ));
        assert!(matches!(
            store
                .budget_mark_outbound(&format!("res_{i}"))
                .expect("mark"),
            OutboundMarkOutcome::Ready { .. }
        ));
    }

    // 1. Settle res_1 at $0.22 + idempotent duplicate receipt.
    let settled = store
        .budget_settle("res_1", "rcpt-1", 220_000)
        .expect("settle res_1");
    assert_eq!(settled["duplicate"], json!(false));
    assert_buckets(&store, acct_id, 220_000, 0, 600_000, 180_000);
    let dup = store
        .budget_settle("res_1", "rcpt-1", 220_000)
        .expect("dup settle");
    assert_eq!(dup["duplicate"], json!(true));
    assert_buckets(&store, acct_id, 220_000, 0, 600_000, 180_000);

    // 2. Timeout res_2 -> moves to committed, NEVER released early.
    let timed = store.budget_timeout("res_2").expect("timeout res_2");
    assert_eq!(timed["state"], json!("timed_out_unconfirmed"));
    assert_buckets(&store, acct_id, 220_000, 300_000, 300_000, 180_000);
    assert_eq!(
        store
            .budget_cancel_before_outbound("res_2")
            .expect("cancel")["cancelled"],
        json!(false)
    );
    assert!(matches!(
        reserve_one(&store, acct_id, "res_4", 300_000),
        BudgetReserveOutcome::Denied { ref code, .. } if code == "insufficient_budget"
    ));

    // 3. Late debit of $0.05 on settled res_1 + idempotent duplicate.
    assert_eq!(
        store.budget_late_debit("res_1", "late-1", 50_000).unwrap()["duplicate"],
        json!(false)
    );
    assert_eq!(
        store.budget_late_debit("res_1", "late-1", 50_000).unwrap()["duplicate"],
        json!(true)
    );
    assert_buckets(&store, acct_id, 270_000, 300_000, 300_000, 130_000);

    // 4. Late debit of $0.10 on timed-out res_2 shifts committed -> spent with zero overlap.
    assert_eq!(
        store.budget_late_debit("res_2", "late-2", 100_000).unwrap()["duplicate"],
        json!(false)
    );
    assert_buckets(&store, acct_id, 370_000, 200_000, 300_000, 130_000);

    // 5. Settle res_3 at $0.25.
    store
        .budget_settle("res_3", "rcpt-3", 250_000)
        .expect("settle res_3");
    assert_buckets(&store, acct_id, 620_000, 200_000, 0, 180_000);

    drop(store);
    drop(schema);
}

fn assert_restricted_roles_read_only(schema: &common::Schema) {
    let mut reader = as_login(schema, "spawn_reader");
    let count: i64 = reader
        .query_one("select count(*) from spawn_dispatch_audit", &[])
        .expect("reader reads audit")
        .get(0);
    assert_eq!(count, 1);
    for role in ["spawn_reader", "spawn_supervisor"] {
        let mut client = as_login(schema, role);
        for sql in [
            "select spawn_dispatch_policy_set('global', 'default', '{}'::jsonb, 'owner')",
            "select spawn_dispatch_grant_revoke('g_midflight', 'owner', 'x')",
            "select spawn_budget_timeout('res_mid')",
            "delete from spawn_dispatch_audit",
        ] {
            let err = client
                .query(sql, &[])
                .expect_err(&format!("{role} must not execute {sql}"));
            assert_eq!(
                err.code(),
                Some(&postgres::error::SqlState::INSUFFICIENT_PRIVILEGE),
                "{role} on {sql}: {err}"
            );
        }
    }
}

#[test]
fn mid_flight_revocation_restart_persistence_and_role_isolation() {
    let (store, schema) = store("admission_revoke_roles");
    let acct_id = "acct_revoke";
    store
        .budget_account_upsert(&BudgetAccountUpsert {
            account_id: acct_id,
            provider: "anthropic",
            billing_kind: "paid",
            status: "active",
            status_reason: None,
            budget_micro_usd: Some(MICRO_USD_PER_USD),
            budget_verified: true,
            pool_id: None,
        })
        .expect("upsert");
    let now_ms = store.db_now_ms().expect("now");
    store
        .dispatch_grant_issue(&GrantIssueParams {
            grant_id: "g_midflight",
            issued_by: "owner",
            reason: "secret token sk-ant-api03-abcdef1234567890 should be redacted",
            scope: &GrantScope {
                account_id: Some(acct_id.into()),
                entry_points: Some(BTreeSet::from(["initial".to_string()])),
                ..GrantScope::default()
            },
            relaxation: &GrantRelaxation {
                billing: Some(BillingPermission::PaidAllowed {}),
                max_run_micro_usd: Some(300_000),
                ..GrantRelaxation::default()
            },
            max_uses: 1,
            expires_at_ms: now_ms + 3_600_000,
        })
        .expect("issue grant");

    let reserved = store
        .budget_reserve(&BudgetReserveRequest {
            reservation_id: "res_mid".into(),
            idempotency_key: "idem_mid".into(),
            account_id: acct_id.into(),
            mission_id: None,
            task_id: None,
            execution_id: None,
            grant_id: Some("g_midflight".into()),
            reserved_micro_usd: 300_000,
            effective_account_cap_micro_usd: None,
            project_daily_cap_micro_usd: None,
            day_start_ms: 0,
            ttl_ms: 600_000,
        })
        .expect("reserve");
    assert!(matches!(reserved, BudgetReserveOutcome::Admitted { .. }));
    store
        .dispatch_grant_revoke("g_midflight", "owner", "revoked mid-flight")
        .expect("revoke");

    // Simulate service restart: drop store and reconnect fresh.
    drop(store);
    let restarted =
        PostgresStore::connect_with_options(&schema_url(&schema), &ConnectOptions::default())
            .expect("reconnect after restart");
    assert!(matches!(
        restarted.budget_mark_outbound("res_mid").expect("mark outbound"),
        OutboundMarkOutcome::Blocked { ref code, .. } if code == "grant_revoked"
    ));
    assert_buckets(&restarted, acct_id, 0, 0, 0, MICRO_USD_PER_USD);

    let audit_id = restarted
        .dispatch_audit_record(&DispatchAuditRecord {
            entry_point: "initial".into(),
            decision: "deny".into(),
            reason_code: "grant_revoked".into(),
            reason_text: "Bearer super-secret-token-xyz revoked".into(),
            mission_id: None,
            task_id: Some(99),
            session_id: None,
            execution_id: None,
            principal: "owner".into(),
            engine: "claude".into(),
            model: Some("claude-sonnet-4-6".into()),
            account_id: Some(acct_id.into()),
            billing_kind: "paid".into(),
            grant_id: Some("g_midflight".into()),
            reservation_id: Some("res_mid".into()),
            max_spend_micro_usd: Some(300_000),
            effective_policy: json!({}),
            evidence: json!({ "raw": "postgres://admin:topsecret@host:5432/db" }),
        })
        .expect("audit record");
    assert!(audit_id > 0);
    let audits = restarted
        .dispatch_audit_list(None, Some(99), 10)
        .expect("audit list");
    assert_eq!(audits.len(), 1);
    assert!(!audits[0].reason_text.contains("super-secret-token-xyz"));
    assert!(!audits[0].evidence.to_string().contains("topsecret"));
    assert_restricted_roles_read_only(&schema);

    drop(restarted);
    drop(schema);
}

#[test]
fn cross_account_mission_daily_cap_serializes_concurrent_reserves() {
    let (store, schema) = store("admission_cross_acct_cap");
    let mission = store
        .mission_add("cross-account cap mission", &json!([]), "human")
        .expect("mission_add");
    for acct in ["acct_a", "acct_b"] {
        store
            .budget_account_upsert(&BudgetAccountUpsert {
                account_id: acct,
                provider: "anthropic",
                billing_kind: "paid",
                status: "active",
                status_reason: None,
                budget_micro_usd: Some(MICRO_USD_PER_USD),
                budget_verified: true,
                pool_id: None,
            })
            .expect("upsert");
    }
    let url = schema_url(&schema);
    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for (idx, acct) in ["acct_a", "acct_b"].into_iter().enumerate() {
        let url = url.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let worker =
                PostgresStore::connect_with_options(&url, &ConnectOptions::default()).unwrap();
            barrier.wait();
            worker
                .budget_reserve(&BudgetReserveRequest {
                    reservation_id: format!("res_x_{idx}"),
                    idempotency_key: format!("idem_x_{idx}"),
                    account_id: acct.to_string(),
                    mission_id: Some(mission),
                    task_id: None,
                    execution_id: None,
                    grant_id: None,
                    reserved_micro_usd: 600_000, // $0.60 each
                    effective_account_cap_micro_usd: None,
                    project_daily_cap_micro_usd: Some(MICRO_USD_PER_USD), // $1.00 mission cap
                    day_start_ms: 0,
                    ttl_ms: 600_000,
                })
                .expect("reserve")
        }));
    }
    let mut admitted = 0_usize;
    let mut denied = 0_usize;
    for h in handles {
        match h.join().unwrap() {
            BudgetReserveOutcome::Admitted { .. } => admitted += 1,
            BudgetReserveOutcome::Denied { code, .. } => {
                assert_eq!(code, "exceeds_project_daily_cap");
                denied += 1;
            }
        }
    }
    assert_eq!(
        admitted, 1,
        "only one $0.60 reserve fits in $1.00 mission daily cap"
    );
    assert_eq!(denied, 1);

    drop(store);
    drop(schema);
}

#[test]
fn budget_reconcile_settles_completed_cost_and_reaps_expired_reservations() {
    let (store, schema) = store("admission_reconcile_f2");
    let mission = store
        .mission_add("reconcile mission", &json!([]), "human")
        .expect("mission");
    let task = store
        .task_assign(mission, "ephemeral", "w_rec", "brief", "default")
        .expect("task");
    let acct = "acct_reconcile";
    store
        .budget_account_upsert(&BudgetAccountUpsert {
            account_id: acct,
            provider: "anthropic",
            billing_kind: "paid",
            status: "active",
            status_reason: None,
            budget_micro_usd: Some(MICRO_USD_PER_USD),
            budget_verified: true,
            pool_id: None,
        })
        .expect("acct");
    let now_ms = store.db_now_ms().expect("now");
    assert!(matches!(
        store
            .budget_reserve(&BudgetReserveRequest {
                reservation_id: "res_done".into(),
                idempotency_key: "idem_done".into(),
                account_id: acct.into(),
                mission_id: Some(mission),
                task_id: Some(task),
                execution_id: None,
                grant_id: None,
                reserved_micro_usd: 300_000,
                effective_account_cap_micro_usd: None,
                project_daily_cap_micro_usd: None,
                day_start_ms: 0,
                ttl_ms: 600_000,
            })
            .unwrap(),
        BudgetReserveOutcome::Admitted { .. }
    ));
    let mut admin = common::admin(&schema);
    admin
        .batch_execute(&format!(
            "update mission_tasks set state = 'accepted' where id = {task};
             insert into spawn_cost_messages (
                 message_id, execution_id, agent_id, session_id, task_id, mission_id,
                 model, at_ms, input_tokens, output_tokens, cache_write_tokens,
                 cache_read_tokens, usd, rates, event_id, event_at_ms, recorded_at_ms
             ) values (
                 'msg_rec_1', 'exec_rec_1', 'agent_worker_w_rec', 'session_worker_w_rec',
                 {task}, {mission}, 'claude-sonnet-4-6', {}, 1000, 500, 0, 0,
                 0.12, '{{\"input\":3,\"output\":15,\"cache_write\":0,\"cache_read\":0}}'::jsonb,
                 1, {}, {}
             );",
            now_ms + 50,
            now_ms + 50,
            now_ms + 50
        ))
        .expect("seed completed task cost");

    assert!(matches!(
        reserve_one(&store, acct, "res_expired", 200_000),
        BudgetReserveOutcome::Admitted { .. }
    ));
    admin
        .execute(
            "update spawn_budget_reservations set expires_at_ms = created_at_ms - 1 where reservation_id = 'res_expired'",
            &[],
        )
        .expect("expire reservation");

    let rec = store.budget_reconcile().expect("reconcile");
    assert_eq!(rec["settled"], json!(1));
    assert_eq!(rec["timed_out"], json!(1));
    assert_buckets(&store, acct, 120_000, 200_000, 0, 680_000);

    drop(admin);
    drop(store);
    drop(schema);
}

#[test]
fn mark_outbound_transient_account_block_refunds_grant_use() {
    let (store, schema) = store("admission_refund_f4");
    let acct = "acct_refund";
    store
        .budget_account_upsert(&BudgetAccountUpsert {
            account_id: acct,
            provider: "anthropic",
            billing_kind: "paid",
            status: "active",
            status_reason: None,
            budget_micro_usd: Some(MICRO_USD_PER_USD),
            budget_verified: true,
            pool_id: None,
        })
        .expect("acct");
    let now_ms = store.db_now_ms().expect("now");
    store
        .dispatch_grant_issue(&GrantIssueParams {
            grant_id: "g_refund_1",
            issued_by: "owner",
            reason: "one-time refund test",
            scope: &GrantScope {
                account_id: Some(acct.into()),
                ..GrantScope::default()
            },
            relaxation: &GrantRelaxation {
                billing: Some(BillingPermission::PaidAllowed {}),
                max_run_micro_usd: Some(250_000),
                ..GrantRelaxation::default()
            },
            max_uses: 1,
            expires_at_ms: now_ms + 3_600_000,
        })
        .expect("issue");
    assert!(matches!(
        store
            .budget_reserve(&BudgetReserveRequest {
                reservation_id: "res_refund".into(),
                idempotency_key: "idem_refund".into(),
                account_id: acct.into(),
                mission_id: None,
                task_id: None,
                execution_id: None,
                grant_id: Some("g_refund_1".into()),
                reserved_micro_usd: 250_000,
                effective_account_cap_micro_usd: None,
                project_daily_cap_micro_usd: None,
                day_start_ms: 0,
                ttl_ms: 600_000,
            })
            .unwrap(),
        BudgetReserveOutcome::Admitted { .. }
    ));
    assert_eq!(
        store
            .dispatch_grant_get("g_refund_1")
            .unwrap()
            .unwrap()
            .uses_consumed,
        1
    );
    store
        .budget_account_upsert(&BudgetAccountUpsert {
            account_id: acct,
            provider: "anthropic",
            billing_kind: "paid",
            status: "unavailable",
            status_reason: Some("transient 503"),
            budget_micro_usd: Some(MICRO_USD_PER_USD),
            budget_verified: true,
            pool_id: None,
        })
        .expect("mark unavailable");
    assert!(matches!(
        store.budget_mark_outbound("res_refund").unwrap(),
        OutboundMarkOutcome::Blocked { ref code, .. } if code == "account_unavailable"
    ));
    assert_eq!(
        store
            .dispatch_grant_get("g_refund_1")
            .unwrap()
            .unwrap()
            .uses_consumed,
        0,
        "transient block before outbound must refund grant use"
    );

    drop(store);
    drop(schema);
}
