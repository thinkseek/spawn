//! E2E admission tests: relaxation grants -> outbound HTTP, unauthorized paid blocks,
//! concurrency cap, mid-flight revocation, model lock, service restart, revival & daily cap (#734).

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::json;
use spawn_core::admission::{
    AdmissionReasonCode, BillingKind, BillingPermission, CandidateAvailability, DispatchEntry,
    ExternalRelayPolicy, GrantRelaxation, GrantScope, MICRO_USD_PER_USD, PolicyLayer,
};
use spawn_core::command::CommandAction;
use spawn_postgres::testing::TestSchema;
use spawn_postgres::{
    BudgetAccountUpsert, ConnectOptions, GrantIssueParams, ModelPrice, PostgresStore,
};

use super::{
    AdmissionGateOutcome, DEFAULT_RESERVATION_TTL_MS, DispatchRequest, OutboundOutcome,
    RemoteDispatchContext, admit_automation_assignment, admit_dispatch, admit_local_order,
    admit_remote_dispatch, cancel_before_outbound, execute_outbound_guarded,
};

fn schema_url(schema: &TestSchema) -> String {
    let base =
        crate::config::env_value("SPAWN_TEST_DATABASE_URL").expect("SPAWN_TEST_DATABASE_URL");
    format!(
        "{base}{}options=-csearch_path%3D{schema}",
        if base.contains('?') { '&' } else { '?' }
    )
}

struct MockOutboundProvider {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    authorized_calls: Arc<AtomicUsize>,
    unauthorized_calls: Arc<AtomicUsize>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockOutboundProvider {
    fn start(valid_grant_id: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, auth, unauth) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        );
        let (stop_bg, auth_bg, unauth_bg) =
            (Arc::clone(&stop), Arc::clone(&auth), Arc::clone(&unauth));
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let (mut line, mut grant, mut mode) =
                            (String::new(), String::new(), String::new());
                        loop {
                            line.clear();
                            if reader.read_line(&mut line).unwrap_or(0) == 0
                                || line == "\r\n"
                                || line == "\n"
                            {
                                break;
                            }
                            if let Some(v) = line.strip_prefix("X-Spawn-Grant:") {
                                grant = v.trim().into();
                            } else if let Some(v) = line.strip_prefix("X-Mock-Mode:") {
                                mode = v.trim().into();
                            }
                        }
                        let (status, body) = if grant == valid_grant_id {
                            let n = auth_bg.fetch_add(1, Ordering::SeqCst) + 1;
                            let b = if mode == "timeout" {
                                r#"{"status":"timeout"}"#.into()
                            } else {
                                format!(
                                    r#"{{"status":"ok","receipt_id":"rcpt-{n}","actual_micro_usd":220000}}"#
                                )
                            };
                            ("200 OK", b)
                        } else {
                            unauth_bg.fetch_add(1, Ordering::SeqCst);
                            ("403 Forbidden", r#"{"status":"unauthorized"}"#.into())
                        };
                        let resp = format!(
                            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            stop,
            authorized_calls: auth,
            unauthorized_calls: unauth,
            handle: Some(handle),
        }
    }

    fn call(&self, grant_id: Option<&str>, mode: &str) -> Result<serde_json::Value, String> {
        let mut stream = TcpStream::connect(self.addr).map_err(|e| format!("connect: {e}"))?;
        let req = format!(
            "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Spawn-Grant: {}\r\nX-Mock-Mode: {mode}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            grant_id.unwrap_or("")
        );
        stream
            .write_all(req.as_bytes())
            .map_err(|e| format!("write: {e}"))?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        while reader
            .read_line(&mut line)
            .map_err(|e| format!("header: {e}"))?
            > 0
            && line != "\r\n"
            && line != "\n"
        {
            line.clear();
        }
        let mut body = String::new();
        std::io::Read::read_to_string(&mut reader, &mut body).map_err(|e| format!("body: {e}"))?;
        serde_json::from_str(&body).map_err(|e| format!("json {body:?}: {e}"))
    }
}

impl Drop for MockOutboundProvider {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn paid_request(
    mission_id: i64,
    task_id: i64,
    account_id: &str,
    model: &str,
    grant_id: Option<&str>,
    entry: DispatchEntry,
    key: &str,
) -> DispatchRequest {
    DispatchRequest {
        entry,
        mission_id: Some(mission_id),
        task_id: Some(task_id),
        session_id: Some(format!("session_worker_{task_id}")),
        execution_id: Some(format!("exec_{key}")),
        principal: "owner".into(),
        engine: "claude".into(),
        model: Some(model.into()),
        account_id: Some(account_id.into()),
        source: Some("/tmp/repo-demo".into()),
        data_zone: Some("cn-internal".into()),
        required_permissions: BTreeSet::from(["paid_api".into()]),
        external_relay_used: ExternalRelayPolicy::Forbidden {},
        billing_kind_override: Some(BillingKind::Paid {}),
        candidate_availability: CandidateAvailability::Available {},
        requested_max_spend_micro_usd: Some(300_000),
        run_preference: PolicyLayer::default(),
        grant_id: grant_id.map(str::to_string),
        idempotency_key: key.into(),
        reservation_ttl_ms: DEFAULT_RESERVATION_TTL_MS,
    }
}

fn setup_env(
    store: &PostgresStore,
    source: &str,
    acct_id: &str,
    grant_id: &str,
    max_uses: i32,
    with_policies: bool,
) -> i64 {
    let mission = store
        .mission_add("admission e2e", &json!([source]), "human")
        .unwrap();
    let prices = crate::cost::Prices::built_in();
    store
        .cost_price(
            prices.as_value(),
            "claude-sonnet-4-6",
            &ModelPrice::Rates([3.0, 15.0, 3.75, 0.3]),
            None,
        )
        .unwrap();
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
        .unwrap();
    if with_policies {
        store
            .dispatch_policy_set(
                "global",
                "default",
                &PolicyLayer {
                    billing: Some(BillingPermission::SubscriptionOnly {}),
                    ..PolicyLayer::default()
                },
                "owner",
            )
            .unwrap();
        store
            .dispatch_policy_set(
                "project",
                &mission.to_string(),
                &PolicyLayer {
                    allowed_data_zones: Some(BTreeSet::from(["cn-internal".into()])),
                    ..PolicyLayer::default()
                },
                "owner",
            )
            .unwrap();
    }
    let now_ms = store.db_now_ms().unwrap();
    store
        .dispatch_grant_issue(&GrantIssueParams {
            grant_id,
            issued_by: "owner",
            reason: if with_policies {
                "explicit paid batch approval (secret Bearer sk-ant-api03-leakcheck999)"
            } else {
                "pre-revocation grant"
            },
            scope: &GrantScope {
                mission_id: Some(mission),
                account_id: Some(acct_id.into()),
                model: Some("claude-sonnet-4-6".into()),
                entry_points: with_policies.then(|| BTreeSet::from(["initial".into()])),
                ..GrantScope::default()
            },
            relaxation: &GrantRelaxation {
                billing: Some(BillingPermission::PaidAllowed {}),
                max_run_micro_usd: Some(300_000),
                ..GrantRelaxation::default()
            },
            max_uses,
            expires_at_ms: now_ms + 3_600_000,
        })
        .unwrap();
    mission
}

fn assert_unauthorized_paid_paths_blocked(
    store: &PostgresStore,
    mission: i64,
    acct_id: &str,
    grant_id: &str,
) {
    let mut missing = paid_request(
        mission,
        101,
        acct_id,
        "claude-sonnet-4-6",
        None,
        DispatchEntry::Fallback {},
        "unauth_fallback",
    );
    missing.grant_id = Some("nonexistent_grant".into());
    assert!(matches!(
        admit_dispatch(store, &missing).unwrap(),
        AdmissionGateOutcome::Deny { .. }
    ));

    let unpriced = paid_request(
        mission,
        102,
        acct_id,
        "totally-unpriced-model-xyz",
        Some(grant_id),
        DispatchEntry::Initial {},
        "unauth_unpriced",
    );
    assert!(matches!(
        admit_dispatch(store, &unpriced).unwrap(),
        AdmissionGateOutcome::Deny {
            code: AdmissionReasonCode::GrantScopeMismatch {}
                | AdmissionReasonCode::UnknownPricing {},
            ..
        }
    ));

    store
        .budget_account_upsert(&BudgetAccountUpsert {
            account_id: "acct_unverified",
            provider: "anthropic",
            billing_kind: "paid",
            status: "active",
            status_reason: None,
            budget_micro_usd: Some(MICRO_USD_PER_USD),
            budget_verified: false,
            pool_id: None,
        })
        .unwrap();
    let now_ms = store.db_now_ms().unwrap();
    store
        .dispatch_grant_issue(&GrantIssueParams {
            grant_id: "grant_unverified_acct",
            issued_by: "owner",
            reason: "test unverified budget refusal",
            scope: &GrantScope {
                mission_id: Some(mission),
                account_id: Some("acct_unverified".into()),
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
        .unwrap();
    let unver = paid_request(
        mission,
        103,
        "acct_unverified",
        "claude-sonnet-4-6",
        Some("grant_unverified_acct"),
        DispatchEntry::Initial {},
        "unauth_unverified_budget",
    );
    assert!(matches!(
        admit_dispatch(store, &unver).unwrap(),
        AdmissionGateOutcome::Deny {
            code: AdmissionReasonCode::UnverifiableBudget {},
            ..
        }
    ));

    let fb = paid_request(
        mission,
        104,
        acct_id,
        "claude-sonnet-4-6",
        Some(grant_id),
        DispatchEntry::Fallback {},
        "unauth_auto_fallback",
    );
    assert!(matches!(
        admit_dispatch(store, &fb).unwrap(),
        AdmissionGateOutcome::Deny { .. }
    ));
}

fn run_10_concurrent_paid_requests(
    db_url: &str,
    mission: i64,
    acct_id: &'static str,
    grant_id: &'static str,
    provider: &Arc<MockOutboundProvider>,
) -> (usize, Option<(String, String)>, Option<String>) {
    let barrier = Arc::new(Barrier::new(10));
    let timeout_taken = Arc::new(AtomicBool::new(false));
    let handles: Vec<_> = (0..10_usize)
        .map(|idx| {
            let (url, b, p, tt) = (
                db_url.to_string(),
                Arc::clone(&barrier),
                Arc::clone(provider),
                Arc::clone(&timeout_taken),
            );
            thread::spawn(move || {
                let ws =
                    PostgresStore::connect_with_options(&url, &ConnectOptions::default()).unwrap();
                let req = paid_request(
                    mission,
                    200 + i64::try_from(idx).unwrap_or(0),
                    acct_id,
                    "claude-sonnet-4-6",
                    Some(grant_id),
                    DispatchEntry::Initial {},
                    &format!("concurrent_paid_{idx}"),
                );
                b.wait();
                match admit_dispatch(&ws, &req).unwrap() {
                    AdmissionGateOutcome::Admitted(admitted) => {
                        let is_to = !tt.swap(true, Ordering::SeqCst);
                        let res_id = admitted.reservation_id.clone();
                        let exec_res = execute_outbound_guarded(&ws, &admitted, |adm| {
                            let resp = p.call(
                                adm.grant_id.as_deref(),
                                if is_to { "timeout" } else { "ok" },
                            )?;
                            Ok(if resp["status"] == "timeout" {
                                OutboundOutcome::TimedOut {
                                    reason: "provider timed out after request".into(),
                                }
                            } else {
                                OutboundOutcome::Completed {
                                    output: resp["receipt_id"].as_str().unwrap_or_default().into(),
                                    receipt_id: resp["receipt_id"].as_str().map(str::to_string),
                                    actual_micro_usd: resp["actual_micro_usd"].as_i64(),
                                }
                            })
                        });
                        (true, is_to, res_id, exec_res)
                    }
                    AdmissionGateOutcome::Deny { .. } | AdmissionGateOutcome::Wait { .. } => {
                        (false, false, None, Err("denied".into()))
                    }
                }
            })
        })
        .collect();
    let (mut admitted_count, mut settled, mut timed_out) = (0_usize, None, None);
    for h in handles {
        let (ok, is_to, res_id, res) = h.join().unwrap();
        if ok {
            admitted_count += 1;
            if is_to {
                assert!(res.is_err());
                timed_out = res_id;
            } else if settled.is_none() {
                settled = Some((res_id.unwrap(), res.unwrap()));
            }
        }
    }
    (admitted_count, settled, timed_out)
}

#[test]
fn e2e_grant_to_outbound_http_1_dollar_10_concurrent_max_3_zero_unauthorized() {
    let schema = TestSchema::new("admission_e2e_outbound");
    let store = schema.store();
    let (acct_id, grant_id) = ("acct_paid_1usd", "grant_e2e_paid_1");
    let mission = setup_env(&store, "/tmp/repo-demo", acct_id, grant_id, 10, true);
    let provider = Arc::new(MockOutboundProvider::start(grant_id));
    assert_unauthorized_paid_paths_blocked(&store, mission, acct_id, grant_id);

    let (admitted, settled, timed_out) = run_10_concurrent_paid_requests(
        &schema_url(&schema),
        mission,
        acct_id,
        grant_id,
        &provider,
    );
    assert_eq!(
        (
            admitted,
            provider.authorized_calls.load(Ordering::SeqCst),
            provider.unauthorized_calls.load(Ordering::SeqCst)
        ),
        (3, 3, 0)
    );

    let s = store.budget_account_summary(acct_id).unwrap().unwrap();
    assert_eq!(
        (
            s.spent_micro_usd,
            s.committed_micro_usd,
            s.in_flight_reserved_micro_usd,
            s.available_micro_usd
        ),
        (440_000, 300_000, 0, Some(260_000))
    );
    let (res, rcpt) = settled.unwrap();
    assert_eq!(
        store.budget_settle(&res, &rcpt, 220_000).unwrap()["duplicate"],
        json!(true)
    );
    store
        .budget_late_debit(&timed_out.unwrap(), "late-rcpt-timeout", 100_000)
        .unwrap();

    let s = store.budget_account_summary(acct_id).unwrap().unwrap();
    assert_eq!(
        (
            s.spent_micro_usd,
            s.committed_micro_usd,
            s.in_flight_reserved_micro_usd,
            s.available_micro_usd
        ),
        (540_000, 200_000, 0, Some(260_000))
    );
    assert_eq!(
        s.spent_micro_usd
            + s.committed_micro_usd
            + s.in_flight_reserved_micro_usd
            + s.available_micro_usd.unwrap(),
        MICRO_USD_PER_USD
    );
    let audits = store.dispatch_audit_list(Some(mission), None, 100).unwrap();
    assert!(
        audits.len() >= 14
            && !serde_json::to_string(&audits)
                .unwrap()
                .contains("sk-ant-api03-leakcheck999")
    );
}

#[test]
fn e2e_mid_flight_revocation_policy_change_model_lock_and_service_restart() {
    let schema = TestSchema::new("admission_e2e_midflight");
    let store = schema.store();
    let (acct_id, grant_id) = ("acct_mid_e2e", "grant_mid_e2e");
    let mission = setup_env(&store, "/tmp/repo-locked", acct_id, grant_id, 2, false);
    let req = paid_request(
        mission,
        301,
        acct_id,
        "claude-sonnet-4-6",
        Some(grant_id),
        DispatchEntry::Initial {},
        "midflight_revoke_1",
    );
    let AdmissionGateOutcome::Admitted(admitted) = admit_dispatch(&store, &req).unwrap() else {
        panic!("expected admitted");
    };
    store
        .dispatch_grant_revoke(grant_id, "owner", "revoked mid-flight")
        .unwrap();
    drop(store);

    let restarted =
        PostgresStore::connect_with_options(&schema_url(&schema), &ConnectOptions::default())
            .unwrap();
    let invoked = AtomicUsize::new(0);
    let err = execute_outbound_guarded(&restarted, &admitted, |_| {
        invoked.fetch_add(1, Ordering::SeqCst);
        Ok(OutboundOutcome::Completed {
            output: (),
            receipt_id: Some("should-never-run".into()),
            actual_micro_usd: Some(100_000),
        })
    })
    .unwrap_err();
    assert!(
        err.contains("grant_revoked") && invoked.load(Ordering::SeqCst) == 0,
        "{err}"
    );

    restarted
        .dispatch_policy_set(
            "project",
            &mission.to_string(),
            &PolicyLayer {
                locked_model: Some("claude-sonnet-4-6".into()),
                allowed_data_zones: Some(BTreeSet::from(["local".into()])),
                ..PolicyLayer::default()
            },
            "owner",
        )
        .unwrap();
    let mut locked_wait = paid_request(
        mission,
        302,
        acct_id,
        "claude-sonnet-4-6",
        None,
        DispatchEntry::Initial {},
        "locked_wait_1",
    );
    locked_wait.billing_kind_override = Some(BillingKind::Subscription { pool_id: None });
    locked_wait.data_zone = Some("local".into());
    locked_wait.candidate_availability = CandidateAvailability::Unavailable {
        reason: "Keep lease unavailable for locked model".into(),
    };
    match admit_dispatch(&restarted, &locked_wait).unwrap() {
        AdmissionGateOutcome::Wait { code, reason, .. } => {
            assert_eq!(code, AdmissionReasonCode::LockedCandidateUnavailable {});
            assert!(reason.contains("Keep lease unavailable"));
        }
        other => panic!("expected Wait, got {other:?}"),
    }
    let remote_err = admit_remote_dispatch(
        &restarted,
        &RemoteDispatchContext {
            mission_id: mission,
            task_id: 303,
            session_id: "session_worker_303",
            source: "/tmp/repo-locked",
            engine: "claude",
            model: Some("claude-sonnet-4-6"),
            entry: DispatchEntry::Redispatch {},
            job_id: "job_303",
        },
    )
    .unwrap_err();
    assert!(remote_err.contains("data_zone_denied"), "{remote_err}");
    let auto_err = admit_automation_assignment(
        &restarted,
        mission,
        Some("/tmp/repo-locked"),
        "claude",
        Some("gpt-5.4"),
    )
    .unwrap_err();
    assert!(auto_err.contains("model_locked"), "{auto_err}");
}

#[test]
fn revival_enforces_project_policy_and_pre_outbound_checks_cumulative_daily_cap() {
    let schema = TestSchema::new("admission_f3_f5");
    let store = schema.store();
    let mission = setup_env(
        &store,
        "/tmp/repo-locked",
        "acct_f3_f5",
        "grant_f3_f5",
        2,
        false,
    );
    let task = store
        .task_assign(mission, "ephemeral", "revive_w", "brief", "default")
        .unwrap();
    store
        .dispatch_policy_set(
            "project",
            &mission.to_string(),
            &PolicyLayer {
                locked_model: Some("claude-sonnet-4-6".into()),
                ..PolicyLayer::default()
            },
            "owner",
        )
        .unwrap();
    let bad_start = spawn_core::command::CommandAction::Start {
        engine: "claude".into(),
        prompt: "resume".into(),
        parent_session_id: None,
        from: None,
        model: None,
        charter: None,
        model_label: Some("gpt-5.4".into()),
    };
    let revive_err = super::admit_revival(
        &store,
        &format!("session_worker_revive_w_{task}"),
        &bad_start,
    )
    .unwrap_err();
    assert!(revive_err.contains("model_locked"), "{revive_err}");

    let r1 = paid_request(
        mission,
        401,
        "acct_f3_f5",
        "claude-sonnet-4-6",
        Some("grant_f3_f5"),
        DispatchEntry::Initial {},
        "f5_first",
    );
    let r2 = paid_request(
        mission,
        402,
        "acct_f3_f5",
        "claude-sonnet-4-6",
        Some("grant_f3_f5"),
        DispatchEntry::Initial {},
        "f5_second",
    );
    assert!(matches!(
        admit_dispatch(&store, &r1).unwrap(),
        AdmissionGateOutcome::Admitted(_)
    ));
    let AdmissionGateOutcome::Admitted(adm2) = admit_dispatch(&store, &r2).unwrap() else {
        panic!("expected admitted r2");
    };
    store
        .dispatch_policy_set(
            "project",
            &mission.to_string(),
            &PolicyLayer {
                locked_model: Some("claude-sonnet-4-6".into()),
                max_project_daily_micro_usd: Some(500_000),
                ..PolicyLayer::default()
            },
            "owner",
        )
        .unwrap();
    let called = AtomicUsize::new(0);
    let err = execute_outbound_guarded(&store, &adm2, |_| {
        called.fetch_add(1, Ordering::SeqCst);
        Ok(OutboundOutcome::Completed {
            output: (),
            receipt_id: None,
            actual_micro_usd: None,
        })
    })
    .unwrap_err();
    assert!(
        err.contains("exceeds_project_daily_cap") && called.load(Ordering::SeqCst) == 0,
        "{err}"
    );
}

fn subscription_request(
    mission_id: i64,
    task_id: i64,
    account_id: &str,
    key: &str,
) -> DispatchRequest {
    let mut req = paid_request(
        mission_id,
        task_id,
        account_id,
        "claude-sonnet-4-6",
        None,
        DispatchEntry::Initial {},
        key,
    );
    req.billing_kind_override = Some(BillingKind::Subscription { pool_id: None });
    req.required_permissions = BTreeSet::new();
    req.requested_max_spend_micro_usd = None;
    req
}

fn free_request(mission_id: i64, task_id: i64, key: &str) -> DispatchRequest {
    let mut req = subscription_request(mission_id, task_id, "", key);
    req.account_id = None;
    req.billing_kind_override = Some(BillingKind::Free {});
    req
}

fn upsert_subscription_account(store: &PostgresStore, account_id: &str, pool: &str) {
    store
        .budget_account_upsert(&BudgetAccountUpsert {
            account_id,
            provider: "anthropic",
            billing_kind: "subscription",
            status: "active",
            status_reason: None,
            budget_micro_usd: None,
            budget_verified: false,
            pool_id: Some(pool),
        })
        .unwrap();
}

fn upsert_paid_cli_account(store: &PostgresStore, account_id: &str) {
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

fn fence_state(schema: &TestSchema, key: &str) -> String {
    let mut client =
        postgres::Client::connect(&schema_url(schema), postgres::NoTls).expect("admin connect");
    client
        .query_one(
            "select state from spawn_dispatch_idempotency where idempotency_key = $1",
            &[&key],
        )
        .expect("fence row")
        .get(0)
}

fn fence_state_for_mission(schema: &TestSchema, mission_id: i64) -> String {
    let mut client =
        postgres::Client::connect(&schema_url(schema), postgres::NoTls).expect("admin connect");
    client
        .query_one(
            "select state from spawn_dispatch_idempotency \
              where mission_id = $1 order by created_at_ms desc, idempotency_key desc limit 1",
            &[&mission_id],
        )
        .expect("fence row for mission")
        .get(0)
}

fn outbound_completed() -> OutboundOutcome<()> {
    OutboundOutcome::Completed {
        output: (),
        receipt_id: Some("rcpt-fence".into()),
        actual_micro_usd: None,
    }
}

#[test]
fn subscription_fence_serial_replay_blocks_second_vendor_call() {
    let schema = TestSchema::new("admission_fence_sub_serial");
    let store = schema.store();
    let acct = "acct_sub_serial";
    let mission = setup_env(&store, "/tmp/repo-fence", acct, "grant_sub_unused", 1, true);
    upsert_subscription_account(&store, "acct_sub_serial", "anthropic:keep:sim-sub");
    let key = "sub-once-serial";
    let req = subscription_request(mission, 501, acct, key);

    let AdmissionGateOutcome::Admitted(admitted) = admit_dispatch(&store, &req).unwrap() else {
        panic!("subscription dispatch admitted");
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let first_calls = Arc::clone(&calls);
    execute_outbound_guarded(&store, &admitted, move |_| {
        first_calls.fetch_add(1, Ordering::SeqCst);
        Ok(outbound_completed())
    })
    .expect("first outbound succeeds");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(fence_state(&schema, key), "outbound");

    // Replay the same key after a completed outbound: blocked before the call.
    let AdmissionGateOutcome::Admitted(replay) = admit_dispatch(&store, &req).unwrap() else {
        panic!("replay still admits at the policy layer; the fence blocks outbound");
    };
    let replay_calls = Arc::clone(&calls);
    let err = execute_outbound_guarded(&store, &replay, move |_| {
        replay_calls.fetch_add(1, Ordering::SeqCst);
        Ok(outbound_completed())
    })
    .unwrap_err();
    assert!(
        err.contains("outbound_already_dispatched"),
        "replay not fenced: {err}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "second vendor call executed"
    );
}

/// Run two threads through admission + guarded outbound for the same key.
/// The winning outbound callback blocks until the loser has completed its
/// mark attempt, so the race is exercised while the first call is in flight.
/// Returns the number of outbound callback invocations and each outcome.
fn run_same_key_race(
    schema: &TestSchema,
    requests: [DispatchRequest; 2],
    success: &OutboundOutcome<()>,
) -> (usize, Vec<String>) {
    let start = Arc::new(Barrier::new(2));
    let entered = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(AtomicBool::new(false));
    let results: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let handles: Vec<_> = requests
        .into_iter()
        .map(|req| {
            let ws = PostgresStore::connect_with_options(
                &schema_url(schema),
                &ConnectOptions::default(),
            )
            .unwrap();
            let start = Arc::clone(&start);
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            let results = Arc::clone(&results);
            let success = success.clone();
            thread::spawn(move || {
                start.wait();
                let admitted = match admit_dispatch(&ws, &req).unwrap() {
                    AdmissionGateOutcome::Admitted(a) => *a,
                    other => {
                        results
                            .lock()
                            .unwrap()
                            .push(format!("denied-at-admission:{other:?}"));
                        return;
                    }
                };
                let outcome = execute_outbound_guarded(&ws, &admitted, move |_| {
                    entered.fetch_add(1, Ordering::SeqCst);
                    let deadline = std::time::Instant::now() + Duration::from_secs(5);
                    while !release.load(Ordering::SeqCst) {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "winner callback was not released"
                        );
                        thread::sleep(Duration::from_millis(10));
                    }
                    Ok(success)
                });
                match outcome {
                    Ok(()) => results.lock().unwrap().push("ok".into()),
                    Err(err) => results.lock().unwrap().push(err),
                }
            })
        })
        .collect();

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while entered.load(Ordering::SeqCst) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "winner never entered call"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let done_deadline = std::time::Instant::now() + Duration::from_secs(5);
    while results.lock().unwrap().is_empty() {
        assert!(
            std::time::Instant::now() < done_deadline,
            "loser never returned"
        );
        thread::sleep(Duration::from_millis(5));
    }
    release.store(true, Ordering::SeqCst);
    for handle in handles {
        handle.join().unwrap();
    }
    let calls = entered.load(Ordering::SeqCst);
    let outcomes = results.lock().unwrap().clone();
    (calls, outcomes)
}

#[test]
fn subscription_fence_concurrent_same_key_allows_exactly_one_call() {
    let schema = TestSchema::new("admission_fence_sub_concurrent");
    let store = schema.store();
    let acct = "acct_sub_conc";
    let mission = setup_env(&store, "/tmp/repo-fence", acct, "grant_sub_conc", 1, true);
    upsert_subscription_account(&store, acct, "anthropic:keep:sim-sub-conc");
    let key = "sub-once-concurrent";
    let requests = [
        subscription_request(mission, 502, acct, key),
        subscription_request(mission, 503, acct, key),
    ];

    let (calls, results) = run_same_key_race(&schema, requests, &outbound_completed());

    assert_eq!(calls, 1, "exactly one outbound call");
    assert_eq!(results.len(), 2);
    assert_eq!(results.iter().filter(|r| r.as_str() == "ok").count(), 1);
    assert!(
        results.iter().any(
            |r| r.contains("outbound_already_dispatched") || r.contains("fence_claim_mismatch")
        ),
        "concurrent replay blocked by state or ownership: {results:?}"
    );
}

#[test]
fn free_billing_fence_replay_is_blocked() {
    let schema = TestSchema::new("admission_fence_free");
    let store = schema.store();
    let mission = store
        .mission_add("free fence", &json!(["/tmp/repo-free"]), "human")
        .unwrap();
    let key = "free-once";
    let req = free_request(mission, 503, key);

    let AdmissionGateOutcome::Admitted(admitted) = admit_dispatch(&store, &req).unwrap() else {
        panic!("free dispatch admitted");
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&calls);
    execute_outbound_guarded(&store, &admitted, move |_| {
        c.fetch_add(1, Ordering::SeqCst);
        Ok(outbound_completed())
    })
    .unwrap();

    let AdmissionGateOutcome::Admitted(replay) = admit_dispatch(&store, &req).unwrap() else {
        panic!("free replay admitted");
    };
    let c2 = Arc::clone(&calls);
    let err = execute_outbound_guarded(&store, &replay, move |_| {
        c2.fetch_add(1, Ordering::SeqCst);
        Ok(outbound_completed())
    })
    .unwrap_err();
    assert!(err.contains("outbound_already_dispatched"), "{err}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn dry_run_cancel_rearms_fence_but_cancel_after_outbound_never_unlocks() {
    let schema = TestSchema::new("admission_fence_dryrun");
    let store = schema.store();
    let acct = "acct_dry";
    let mission = setup_env(&store, "/tmp/repo-fence", acct, "grant_dry_unused", 1, true);
    upsert_subscription_account(&store, acct, "anthropic:keep:sim-dry");
    let key = "dry-run-key";
    let req = subscription_request(mission, 504, acct, key);

    // Dry-run: admission claims, then the CLI cancels before any outbound.
    let AdmissionGateOutcome::Admitted(dry) = admit_dispatch(&store, &req).unwrap() else {
        panic!("dry run admitted");
    };
    cancel_before_outbound(&store, &dry);
    assert_eq!(fence_state(&schema, key), "cancelled_before_outbound");

    // A real dispatch with the same key re-arms and executes once.
    let AdmissionGateOutcome::Admitted(real) = admit_dispatch(&store, &req).unwrap() else {
        panic!("re-arm admitted");
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&calls);
    execute_outbound_guarded(&store, &real, move |_| {
        c.fetch_add(1, Ordering::SeqCst);
        Ok(outbound_completed())
    })
    .unwrap();
    assert_eq!(fence_state(&schema, key), "outbound");

    // A later dry-run-style cancel must not downgrade the outbound fence.
    cancel_before_outbound(&store, &real);
    assert_eq!(fence_state(&schema, key), "outbound");

    let AdmissionGateOutcome::Admitted(replay) = admit_dispatch(&store, &req).unwrap() else {
        panic!("replay admitted at policy layer");
    };
    let c2 = Arc::clone(&calls);
    let err = execute_outbound_guarded(&store, &replay, move |_| {
        c2.fetch_add(1, Ordering::SeqCst);
        Ok(outbound_completed())
    })
    .unwrap_err();
    assert!(err.contains("outbound_already_dispatched"), "{err}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn automation_assignment_cancels_and_releases_its_fence() {
    let schema = TestSchema::new("admission_fence_automation");
    let store = schema.store();
    let mission = store
        .mission_add("auto fence", &json!(["/tmp/repo-auto"]), "human")
        .unwrap();
    admit_automation_assignment(
        &store,
        mission,
        Some("/tmp/repo-auto"),
        "claude",
        Some("sim-model"),
    )
    .expect("automation assignment admitted and released");
    assert_eq!(
        fence_state_for_mission(&schema, mission),
        "cancelled_before_outbound"
    );
}

#[test]
fn pre_outbound_revalidation_failure_cancels_fence_and_key_rearms() {
    let schema = TestSchema::new("admission_fence_revalidate");
    let store = schema.store();
    let acct = "acct_reval";
    let mission = setup_env(
        &store,
        "/tmp/repo-fence",
        acct,
        "grant_reval_unused",
        1,
        true,
    );
    upsert_subscription_account(&store, acct, "anthropic:keep:sim-reval");
    let key = "revalidate-key";
    let req = subscription_request(mission, 505, acct, key);

    let AdmissionGateOutcome::Admitted(admitted) = admit_dispatch(&store, &req).unwrap() else {
        panic!("admitted before revalidation tightening");
    };

    // Tighten the project data-zone boundary after admission: revalidation denies.
    store
        .dispatch_policy_set(
            "project",
            &mission.to_string(),
            &PolicyLayer {
                allowed_data_zones: Some(BTreeSet::from(["local".into()])),
                ..PolicyLayer::default()
            },
            "owner",
        )
        .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&calls);
    let err = execute_outbound_guarded(&store, &admitted, move |_| {
        c.fetch_add(1, Ordering::SeqCst);
        Ok(outbound_completed())
    })
    .unwrap_err();
    assert!(err.contains("data_zone_denied"), "{err}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(fence_state(&schema, key), "cancelled_before_outbound");

    // Restore the boundary: the same key is reusable for a real dispatch.
    store
        .dispatch_policy_set(
            "project",
            &mission.to_string(),
            &PolicyLayer {
                allowed_data_zones: Some(BTreeSet::from(["cn-internal".into()])),
                ..PolicyLayer::default()
            },
            "owner",
        )
        .unwrap();
    let AdmissionGateOutcome::Admitted(rearmed) = admit_dispatch(&store, &req).unwrap() else {
        panic!("key re-armed after cancelled revalidation");
    };
    let c2 = Arc::clone(&calls);
    execute_outbound_guarded(&store, &rearmed, move |_| {
        c2.fetch_add(1, Ordering::SeqCst);
        Ok(outbound_completed())
    })
    .expect("re-armed dispatch executes");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn paid_in_flight_concurrent_replay_blocked_before_settlement() {
    let schema = TestSchema::new("admission_paid_inflight_race");
    let store = schema.store();
    let acct_id = "acct_paid_inflight";
    let grant_id = "grant_paid_inflight";
    let mission = setup_env(&store, "/tmp/repo-paid-race", acct_id, grant_id, 5, true);
    let key = "paid-inflight-same-key";
    let requests = [
        paid_request(
            mission,
            600,
            acct_id,
            "claude-sonnet-4-6",
            Some(grant_id),
            DispatchEntry::Initial {},
            key,
        ),
        paid_request(
            mission,
            601,
            acct_id,
            "claude-sonnet-4-6",
            Some(grant_id),
            DispatchEntry::Initial {},
            key,
        ),
    ];
    let success = OutboundOutcome::Completed {
        output: (),
        receipt_id: Some("rcpt-inflight".into()),
        actual_micro_usd: Some(220_000),
    };

    let (calls, results) = run_same_key_race(&schema, requests, &success);

    assert_eq!(calls, 1, "exactly one paid outbound call");
    assert_eq!(results.len(), 2);
    assert_eq!(results.iter().filter(|r| r.as_str() == "ok").count(), 1);
    assert!(
        results
            .iter()
            .any(|r| r.contains("outbound_already_dispatched")),
        "concurrent paid replay was not fenced before settlement: {results:?}"
    );

    let mut db = postgres::Client::connect(&schema_url(&schema), postgres::NoTls).unwrap();
    let used: i32 = db
        .query_one(
            "select uses_consumed from spawn_dispatch_grants where grant_id = $1",
            &[&grant_id],
        )
        .unwrap()
        .get(0);
    assert_eq!(used, 1, "one grant use for the shared idempotency key");
    let receipts: i64 = db
        .query_one(
            "select count(*) from spawn_budget_receipts r \
              join spawn_budget_reservations b on b.reservation_id = r.reservation_id \
              where b.idempotency_key = $1",
            &[&key],
        )
        .unwrap()
        .get(0);
    assert_eq!(receipts, 1, "only the winning dispatch settles");
}

// --- P1 #1: per-attempt local order fence keys ---------------------------

fn local_order(key: &str, task_id: i64) -> crate::dispatch::Order {
    crate::dispatch::Order {
        agent_id: "agent_worker_local_1".into(),
        session_id: "session_worker_local_1".into(),
        key: key.into(),
        action: CommandAction::Start {
            engine: "claude".into(),
            prompt: "start".into(),
            parent_session_id: None,
            from: None,
            model: None,
            charter: None,
            model_label: None,
        },
        task: Some(task_id),
    }
}

#[test]
fn local_order_not_queued_can_retry_same_order_key_without_fence_deadlock() {
    let schema = TestSchema::new("local_retry");
    let store = schema.store();
    let work = crate::deliver::Work::default();
    let order = local_order("deliver-700-1", 700);
    let calls = Arc::new(AtomicUsize::new(0));

    let first = admit_local_order(&store, &work, &order)
        .unwrap()
        .expect("local order admitted");
    let c = Arc::clone(&calls);
    let sent_first = execute_outbound_guarded(&store, &first, |_| {
        c.fetch_add(1, Ordering::SeqCst);
        // Mirrors dispatch::run_orders when submit() returns Ok(false): the
        // remote session lock was held / generation drifted and no
        // agent_commands row was written.
        Ok(OutboundOutcome::fence_completed(false, false, &order.key))
    })
    .expect("first attempt finishes cleanly when submit returns false");
    assert!(!sent_first);

    // The next dispatch tick re-emits the SAME order.key; the per-attempt
    // fence key must not deadlock it. Durable exact-once dedup remains on
    // agent_commands.idempotency_key = order.key inside submit().
    let second = admit_local_order(&store, &work, &order)
        .unwrap()
        .expect("same order.key retried after not queued");
    let c2 = Arc::clone(&calls);
    let sent_second = execute_outbound_guarded(&store, &second, |_| {
        c2.fetch_add(1, Ordering::SeqCst);
        Ok(OutboundOutcome::fence_completed(false, false, &order.key))
    })
    .expect("retry must not fail with outbound_already_dispatched");
    assert!(!sent_second);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

// --- P1 #2: per-attempt fence claim ownership ------------------------------

#[test]
fn same_key_dry_run_cannot_cancel_owners_admission_and_owner_executes() {
    let schema = TestSchema::new("owner_cancel");
    let store = schema.store();
    let acct = "acct_owner_cancel";
    let mission = setup_env(
        &store,
        "/tmp/repo-owner",
        acct,
        "grant_owner_unused",
        1,
        true,
    );
    upsert_subscription_account(&store, acct, "anthropic:keep:sim-owner");
    let key = "owner-cancel-key";
    let req = subscription_request(mission, 508, acct, key);

    let AdmissionGateOutcome::Admitted(owner) = admit_dispatch(&store, &req).unwrap() else {
        panic!("owner A admitted");
    };
    let AdmissionGateOutcome::Admitted(dry_run) = admit_dispatch(&store, &req).unwrap() else {
        panic!("dry-run B admitted at policy layer");
    };

    // B reuses the row but presents its own token; it must not cancel A.
    cancel_before_outbound(&store, &dry_run);
    assert_eq!(fence_state(&schema, key), "admitted");

    let calls = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&calls);
    execute_outbound_guarded(&store, &owner, move |_| {
        c.fetch_add(1, Ordering::SeqCst);
        Ok(outbound_completed())
    })
    .expect("owner A outbound succeeds");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(fence_state(&schema, key), "outbound");

    // B's own attempt is blocked (state outbound or ownership mismatch).
    let b_calls = Arc::clone(&calls);
    let err = execute_outbound_guarded(&store, &dry_run, move |_| {
        b_calls.fetch_add(1, Ordering::SeqCst);
        Ok(outbound_completed())
    })
    .unwrap_err();
    assert!(
        err.contains("outbound_already_dispatched") || err.contains("fence_claim_mismatch"),
        "dry-run B should be blocked, got: {err}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1, "no second vendor call");
}

#[test]
fn stale_owner_mark_rejected_after_cancel_and_rearm_by_new_attempt() {
    let schema = TestSchema::new("rearm_owner");
    let store = schema.store();
    let acct = "acct_rearm_owner";
    let mission = setup_env(
        &store,
        "/tmp/repo-rearm",
        acct,
        "grant_rearm_unused",
        1,
        true,
    );
    upsert_subscription_account(&store, acct, "anthropic:keep:sim-rearm");
    let key = "rearm-owner-key";
    let req = subscription_request(mission, 509, acct, key);

    let AdmissionGateOutcome::Admitted(a) = admit_dispatch(&store, &req).unwrap() else {
        panic!("A admitted");
    };
    cancel_before_outbound(&store, &a);
    assert_eq!(fence_state(&schema, key), "cancelled_before_outbound");

    // C re-arms the same key with a fresh claim token.
    let AdmissionGateOutcome::Admitted(c) = admit_dispatch(&store, &req).unwrap() else {
        panic!("C re-armed");
    };

    let calls = Arc::new(AtomicUsize::new(0));
    let a_calls = Arc::clone(&calls);
    let err = execute_outbound_guarded(&store, &a, move |_| {
        a_calls.fetch_add(1, Ordering::SeqCst);
        Ok(outbound_completed())
    })
    .unwrap_err();
    assert!(err.contains("fence_claim_mismatch"), "stale A: {err}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let c_calls = Arc::clone(&calls);
    execute_outbound_guarded(&store, &c, move |_| {
        c_calls.fetch_add(1, Ordering::SeqCst);
        Ok(outbound_completed())
    })
    .expect("new owner C executes");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(fence_state(&schema, key), "outbound");
}

#[test]
fn free_billing_concurrent_same_key_barrier_allows_exactly_one_call() {
    let schema = TestSchema::new("free_concurrent");
    let store = schema.store();
    let mission = store
        .mission_add(
            "free concurrent fence",
            &json!(["/tmp/repo-free-c"]),
            "human",
        )
        .unwrap();
    let key = "free-once-concurrent";
    let requests = [
        free_request(mission, 510, key),
        free_request(mission, 511, key),
    ];

    let (calls, results) = run_same_key_race(&schema, requests, &outbound_completed());

    assert_eq!(calls, 1, "exactly one free-path outbound call");
    assert_eq!(results.len(), 2);
    assert_eq!(results.iter().filter(|r| r.as_str() == "ok").count(), 1);
    assert!(
        results.iter().any(
            |r| r.contains("outbound_already_dispatched") || r.contains("fence_claim_mismatch")
        ),
        "free-path loser must be blocked by state or ownership: {results:?}"
    );
}

// --- P1 #3: cross-account same-key conflict maps cleanly ------------------

#[test]
fn cross_account_same_key_admission_denied_with_idempotency_conflict() {
    let schema = TestSchema::new("x_acct_conflict");
    let store = schema.store();
    let acct_a = "acct_cli_a";
    let acct_b = "acct_cli_b";
    let mission = setup_env(&store, "/tmp/repo-conflict", acct_a, "grant_cli_a", 5, true);
    upsert_paid_cli_account(&store, acct_b);
    let now = store.db_now_ms().unwrap();
    store
        .dispatch_grant_issue(&GrantIssueParams {
            grant_id: "grant_cli_b",
            issued_by: "owner",
            reason: "second account grant for idempotency conflict test",
            scope: &GrantScope {
                mission_id: Some(mission),
                account_id: Some(acct_b.into()),
                model: Some("claude-sonnet-4-6".into()),
                entry_points: Some(BTreeSet::from(["initial".into()])),
                ..GrantScope::default()
            },
            relaxation: &GrantRelaxation {
                billing: Some(BillingPermission::PaidAllowed {}),
                max_run_micro_usd: Some(300_000),
                ..GrantRelaxation::default()
            },
            max_uses: 5,
            expires_at_ms: now + 3_600_000,
        })
        .unwrap();

    let key = "cli-cross-acct-key";
    let req_a = paid_request(
        mission,
        701,
        acct_a,
        "claude-sonnet-4-6",
        Some("grant_cli_a"),
        DispatchEntry::Initial {},
        key,
    );
    let req_b = paid_request(
        mission,
        702,
        acct_b,
        "claude-sonnet-4-6",
        Some("grant_cli_b"),
        DispatchEntry::Initial {},
        key,
    );

    let AdmissionGateOutcome::Admitted(winner) = admit_dispatch(&store, &req_a).unwrap() else {
        panic!("account A admitted");
    };
    assert!(winner.reservation_id.is_some());

    // B is denied at admission and never reaches execute_outbound_guarded, so
    // it cannot run outbound against acct_b. The Deny outcome carries no
    // reservation_id field, structurally withholding A's reservation.
    match admit_dispatch(&store, &req_b).unwrap() {
        AdmissionGateOutcome::Deny {
            code: AdmissionReasonCode::IdempotencyKeyConflict {},
            reason,
            ..
        } => assert!(reason.contains("another account or grant"), "{reason}"),
        other => panic!("cross-account caller must be denied idempotency_key_conflict: {other:?}"),
    }

    // A's reservation remains bound to acct_a and usable only by A.
    let mut db = postgres::Client::connect(&schema_url(&schema), postgres::NoTls).unwrap();
    let row = db
        .query_one(
            "select account_id, reservation_id from spawn_budget_reservations \
              where idempotency_key = $1",
            &[&key],
        )
        .unwrap();
    let account: String = row.get(0);
    let reservation: String = row.get(1);
    assert_eq!(account, acct_a);
    assert_eq!(reservation, winner.reservation_id.clone().unwrap());
}

#[test]
fn cmd_dispatch_validates_timeout_before_claiming_fence() {
    let schema = TestSchema::new("bad_timeout_fence");
    let store = schema.store();
    let acct = "acct_bad_timeout";
    let mission = setup_env(
        &store,
        "/tmp/repo-timeout",
        acct,
        "grant_timeout_unused",
        1,
        true,
    );
    upsert_subscription_account(&store, acct, "anthropic:keep:sim-timeout");
    let key = "bad-timeout-key";

    let err = super::cmd_dispatch(&[
        "--billing".into(),
        "subscription".into(),
        "--idempotency-key".into(),
        key.into(),
        "--timeout-ms".into(),
        "bad".into(),
        "--outbound-url".into(),
        "http://127.0.0.1:9/unused".into(),
    ])
    .unwrap_err();
    assert!(err.contains("--timeout-ms must be an integer"), "{err}");

    let mut db = postgres::Client::connect(&schema_url(&schema), postgres::NoTls).unwrap();
    let count: i64 = db
        .query_one(
            "select count(*) from spawn_dispatch_idempotency where idempotency_key = $1",
            &[&key],
        )
        .unwrap()
        .get(0);
    assert_eq!(count, 0, "invalid timeout must not claim a fence row");

    let req = subscription_request(mission, 703, acct, key);
    let AdmissionGateOutcome::Admitted(adm) = admit_dispatch(&store, &req).unwrap() else {
        panic!("valid dispatch admitted after rejected timeout");
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&calls);
    execute_outbound_guarded(&store, &adm, move |_| {
        c.fetch_add(1, Ordering::SeqCst);
        Ok(outbound_completed())
    })
    .expect("subsequent valid dispatch succeeds");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn record_audit_failure_releases_claimed_fence_for_retry() {
    let schema = TestSchema::new("audit_fail_release");
    let store = schema.store();
    let acct = "acct_audit_fail";
    let mission = setup_env(
        &store,
        "/tmp/repo-audit-fail",
        acct,
        "grant_audit_fail_unused",
        1,
        true,
    );
    upsert_subscription_account(&store, acct, "anthropic:keep:sim-audit-fail");
    let key = "audit-fail-key";
    let req = subscription_request(mission, 704, acct, key);

    let mut db = postgres::Client::connect(&schema_url(&schema), postgres::NoTls).unwrap();
    db.batch_execute(
        "create or replace function test_fail_audit_insert() returns trigger language plpgsql as $$
         begin
             raise exception 'injected audit failure';
         end $$;
         create trigger trg_test_fail_audit before insert on spawn_dispatch_audit
             for each row execute function test_fail_audit_insert();",
    )
    .unwrap();

    let err = admit_dispatch(&store, &req).unwrap_err();
    assert!(err.contains("injected audit failure"), "{err}");
    assert_eq!(fence_state(&schema, key), "cancelled_before_outbound");

    db.batch_execute(
        "drop trigger trg_test_fail_audit on spawn_dispatch_audit;
         drop function test_fail_audit_insert();",
    )
    .unwrap();

    let AdmissionGateOutcome::Admitted(adm) = admit_dispatch(&store, &req).unwrap() else {
        panic!("retry admitted after audit failure released fence");
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&calls);
    execute_outbound_guarded(&store, &adm, move |_| {
        c.fetch_add(1, Ordering::SeqCst);
        Ok(outbound_completed())
    })
    .expect("retry outbound succeeds without fence_claim_mismatch");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn paid_concurrent_replay_audit_failure_and_dry_run_do_not_cancel_owners_reservation() {
    let schema = TestSchema::new("paid_replay_audit_dryrun");
    let store = schema.store();
    let acct = "acct_paid_replay_own";
    let grant = "grant_paid_replay_own";
    let mission = setup_env(&store, "/tmp/repo-paid-replay-audit", acct, grant, 5, true);
    let key = "paid-replay-audit-key";
    let req = paid_request(
        mission,
        705,
        acct,
        "claude-sonnet-4-6",
        Some(grant),
        DispatchEntry::Initial {},
        key,
    );

    let AdmissionGateOutcome::Admitted(owner) = admit_dispatch(&store, &req).unwrap() else {
        panic!("owner admitted");
    };
    let res_id = owner.reservation_id.clone().expect("owner has reservation");
    assert!(owner.owns_reservation);

    let mut db = postgres::Client::connect(&schema_url(&schema), postgres::NoTls).unwrap();
    let query_state = |db: &mut postgres::Client| -> (String, i32) {
        let state: String = db
            .query_one(
                "select state from spawn_budget_reservations where reservation_id = $1",
                &[&res_id],
            )
            .unwrap()
            .get(0);
        let uses: i32 = db
            .query_one(
                "select uses_consumed from spawn_dispatch_grants where grant_id = $1",
                &[&grant],
            )
            .unwrap()
            .get(0);
        (state, uses)
    };

    // Sub-case 1: concurrent paid dry-run replay must not cancel owner's reservation.
    let AdmissionGateOutcome::Admitted(replay_dry) = admit_dispatch(&store, &req).unwrap() else {
        panic!("concurrent paid dry-run admitted");
    };
    assert_eq!(replay_dry.reservation_id.as_deref(), Some(res_id.as_str()));
    assert!(!replay_dry.owns_reservation);
    cancel_before_outbound(&store, &replay_dry);
    assert_eq!(query_state(&mut db), ("reserved".into(), 1));

    // Sub-case 2: concurrent paid replay audit failure must not cancel owner's reservation.
    db.batch_execute(
        "create or replace function test_fail_paid_replay_audit() returns trigger language plpgsql as $$
         begin
             raise exception 'injected paid replay audit failure';
         end $$;
         create trigger trg_test_fail_paid_replay_audit before insert on spawn_dispatch_audit
             for each row execute function test_fail_paid_replay_audit();",
    )
    .unwrap();

    let err = admit_dispatch(&store, &req).unwrap_err();
    assert!(err.contains("injected paid replay audit failure"), "{err}");

    db.batch_execute(
        "drop trigger trg_test_fail_paid_replay_audit on spawn_dispatch_audit;
         drop function test_fail_paid_replay_audit();",
    )
    .unwrap();
    assert_eq!(query_state(&mut db), ("reserved".into(), 1));

    let calls = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&calls);
    execute_outbound_guarded(&store, &owner, move |_| {
        c.fetch_add(1, Ordering::SeqCst);
        Ok(OutboundOutcome::Completed {
            output: (),
            receipt_id: Some("rcpt-paid-owner".into()),
            actual_micro_usd: Some(220_000),
        })
    })
    .expect("owner outbound succeeds and settles");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(query_state(&mut db), ("settled".into(), 1));
}

#[test]
fn paid_owner_audit_failure_cancels_its_own_reservation() {
    let schema = TestSchema::new("paid_owner_audit_fail");
    let store = schema.store();
    let acct = "acct_paid_owner_fail";
    let grant = "grant_paid_owner_fail";
    let mission = setup_env(&store, "/tmp/repo-paid-owner-fail", acct, grant, 5, true);
    let key = "paid-owner-audit-fail";
    let req = paid_request(
        mission,
        706,
        acct,
        "claude-sonnet-4-6",
        Some(grant),
        DispatchEntry::Initial {},
        key,
    );

    let mut db = postgres::Client::connect(&schema_url(&schema), postgres::NoTls).unwrap();
    db.batch_execute(
        "create or replace function test_fail_paid_owner_audit() returns trigger language plpgsql as $$
         begin
             raise exception 'injected paid owner audit failure';
         end $$;
         create trigger trg_test_fail_paid_owner_audit before insert on spawn_dispatch_audit
             for each row execute function test_fail_paid_owner_audit();",
    )
    .unwrap();

    let err = admit_dispatch(&store, &req).unwrap_err();
    assert!(err.contains("injected paid owner audit failure"), "{err}");

    db.batch_execute(
        "drop trigger trg_test_fail_paid_owner_audit on spawn_dispatch_audit;
         drop function test_fail_paid_owner_audit();",
    )
    .unwrap();

    let state: String = db
        .query_one(
            "select state from spawn_budget_reservations where idempotency_key = $1",
            &[&key],
        )
        .unwrap()
        .get(0);
    let uses: i32 = db
        .query_one(
            "select uses_consumed from spawn_dispatch_grants where grant_id = $1",
            &[&grant],
        )
        .unwrap()
        .get(0);
    assert_eq!(state, "cancelled_before_outbound");
    assert_eq!(uses, 0);
}

fn assert_paused_revalidation_err(
    db: &mut postgres::Client,
    store: &PostgresStore,
    admitted: &super::AdmittedDispatch,
) {
    db.batch_execute(
        "alter table spawn_dispatch_policies rename to spawn_dispatch_policies_paused;",
    )
    .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let err = execute_outbound_guarded(store, admitted, move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
        Ok(outbound_completed())
    })
    .unwrap_err();
    db.batch_execute(
        "alter table spawn_dispatch_policies_paused rename to spawn_dispatch_policies;",
    )
    .unwrap();
    assert!(err.contains("read dispatch policies"), "{err}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn revalidation_read_error_releases_owners_fence_and_preserves_concurrent_owners() {
    let schema = TestSchema::new("reval_read_err_cleanup");
    let store = schema.store();
    let (acct, grant, sub_acct) = (
        "acct_reval_read_err",
        "grant_reval_read_err",
        "acct_reval_sub_err",
    );
    let mission = setup_env(&store, "/tmp/repo-reval-read-err", acct, grant, 5, true);
    upsert_subscription_account(&store, sub_acct, "anthropic:keep:sim-reval-err");
    let mut db = postgres::Client::connect(&schema_url(&schema), postgres::NoTls).unwrap();

    // 1. Owner subscription revalidation read error releases its own fence for retry.
    let key_owner = "reval-err-owner-sub";
    let req_owner = subscription_request(mission, 707, sub_acct, key_owner);
    let AdmissionGateOutcome::Admitted(sub_owner) = admit_dispatch(&store, &req_owner).unwrap()
    else {
        panic!("sub owner admitted");
    };
    assert_paused_revalidation_err(&mut db, &store, &sub_owner);
    assert_eq!(fence_state(&schema, key_owner), "cancelled_before_outbound");
    let AdmissionGateOutcome::Admitted(sub_retry) = admit_dispatch(&store, &req_owner).unwrap()
    else {
        panic!("sub retry admitted");
    };
    execute_outbound_guarded(&store, &sub_retry, |_| Ok(outbound_completed()))
        .expect("retry after revalidation read error succeeds without fence_claim_mismatch");
    assert_eq!(fence_state(&schema, key_owner), "outbound");

    // 2. Concurrent non-owner subscription replay read error preserves owner's fence.
    let key_sub_replay = "reval-err-replay-sub";
    let req_sub_replay = subscription_request(mission, 708, sub_acct, key_sub_replay);
    let AdmissionGateOutcome::Admitted(first_sub) =
        admit_dispatch(&store, &req_sub_replay).unwrap()
    else {
        panic!("first sub owner admitted");
    };
    let AdmissionGateOutcome::Admitted(second_sub) =
        admit_dispatch(&store, &req_sub_replay).unwrap()
    else {
        panic!("second sub replay admitted");
    };
    assert_paused_revalidation_err(&mut db, &store, &second_sub);
    assert_eq!(fence_state(&schema, key_sub_replay), "admitted");
    execute_outbound_guarded(&store, &first_sub, |_| Ok(outbound_completed()))
        .expect("first sub owner outbound succeeds");
    assert_eq!(fence_state(&schema, key_sub_replay), "outbound");

    // 3. Concurrent non-owner paid replay read error preserves owner's reservation.
    let req_paid = paid_request(
        mission,
        709,
        acct,
        "claude-sonnet-4-6",
        Some(grant),
        DispatchEntry::Initial {},
        "reval-err-replay-paid",
    );
    let AdmissionGateOutcome::Admitted(paid_owner) = admit_dispatch(&store, &req_paid).unwrap()
    else {
        panic!("paid owner admitted");
    };
    let res_id = paid_owner
        .reservation_id
        .clone()
        .expect("owner reservation");
    assert!(paid_owner.owns_reservation);
    let AdmissionGateOutcome::Admitted(paid_replay) = admit_dispatch(&store, &req_paid).unwrap()
    else {
        panic!("paid replay admitted");
    };
    assert!(!paid_replay.owns_reservation);
    assert_paused_revalidation_err(&mut db, &store, &paid_replay);
    let row = db
        .query_one(
            "select r.state, g.uses_consumed from spawn_budget_reservations r \
             join spawn_dispatch_grants g on g.grant_id = r.grant_id where r.reservation_id = $1",
            &[&res_id],
        )
        .unwrap();
    assert_eq!(
        (row.get::<_, String>(0).as_str(), row.get::<_, i32>(1)),
        ("reserved", 1)
    );
    execute_outbound_guarded(&store, &paid_owner, |_| {
        Ok(OutboundOutcome::Completed {
            output: (),
            receipt_id: Some("rcpt-reval-owner".into()),
            actual_micro_usd: Some(220_000),
        })
    })
    .expect("paid owner succeeds and settles");
    let final_state: String = db
        .query_one(
            "select state from spawn_budget_reservations where reservation_id = $1",
            &[&res_id],
        )
        .unwrap()
        .get(0);
    assert_eq!(final_state, "settled");
}

#[test]
fn fence_claim_tokens_are_128bit_csprng_and_isolated_across_clients() {
    let parse_fence_hex = |tok: &str| -> u128 {
        let hex = tok.strip_prefix("fence_").expect("fence token prefix");
        assert_eq!(hex.len(), 32, "expected 128-bit hex token: {tok}");
        assert!(
            hex.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "expected lowercase hex token: {tok}"
        );
        u128::from_str_radix(hex, 16).unwrap()
    };

    let tokens: Vec<String> = (0..64).map(|_| super::fresh_id("fence").unwrap()).collect();
    let vals: Vec<u128> = tokens.iter().map(|t| parse_fence_hex(t)).collect();
    let unique: BTreeSet<&str> = tokens.iter().map(String::as_str).collect();
    assert_eq!(unique.len(), 64, "all 64 CSPRNG tokens must be distinct");
    assert!(
        vals.windows(2).any(|w| w[0] > w[1]),
        "CSPRNG sequence must not be strictly monotonic"
    );

    let schema = TestSchema::new("fence_csprng_dual_client");
    let client_a = schema.store();
    let client_b =
        PostgresStore::connect_with_options(&schema_url(&schema), &ConnectOptions::default())
            .unwrap();
    let acct = "acct_csprng_clients";
    let mission = setup_env(
        &client_a,
        "/tmp/repo-csprng-clients",
        acct,
        "grant_csprng_unused",
        1,
        true,
    );
    upsert_subscription_account(&client_a, acct, "anthropic:keep:sim-csprng");
    let key = "cross-client-fence-key";
    let req = subscription_request(mission, 710, acct, key);

    let AdmissionGateOutcome::Admitted(owner) = admit_dispatch(&client_a, &req).unwrap() else {
        panic!("client_a admitted as owner");
    };
    let AdmissionGateOutcome::Admitted(replay) = admit_dispatch(&client_b, &req).unwrap() else {
        panic!("client_b admitted as concurrent replay");
    };
    let tok_owner = owner.fence_claim_token.as_deref().unwrap();
    let tok_replay = replay.fence_claim_token.as_deref().unwrap();
    assert_ne!(parse_fence_hex(tok_owner), parse_fence_hex(tok_replay));

    cancel_before_outbound(&client_b, &replay);
    assert_eq!(fence_state(&schema, key), "admitted");
    let err =
        execute_outbound_guarded(&client_b, &replay, |_| Ok(outbound_completed())).unwrap_err();
    assert!(err.contains("fence_claim_mismatch"), "{err}");
    assert_eq!(fence_state(&schema, key), "admitted");

    let sent = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&sent);
    execute_outbound_guarded(&client_a, &owner, move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
        Ok(outbound_completed())
    })
    .expect("owner executes once");
    assert_eq!(sent.load(Ordering::SeqCst), 1);
    assert_eq!(fence_state(&schema, key), "outbound");
}
