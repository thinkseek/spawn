//! End-to-end tests from relaxation grant issuance to actual outbound HTTP
//! execution across concurrent requests, unauthorized paid calls, locked
//! model/account waiting, mid-flight revocation, project policy change, and
//! service restart (#734).

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use serde_json::json;
use spawn_core::admission::{
    AdmissionReasonCode, BillingKind, BillingPermission, CandidateAvailability, DispatchEntry,
    ExternalRelayPolicy, GrantRelaxation, GrantScope, MICRO_USD_PER_USD, PolicyLayer,
};
use spawn_postgres::testing::TestSchema;
use spawn_postgres::{
    BudgetAccountUpsert, ConnectOptions, GrantIssueParams, ModelPrice, PostgresStore,
};

use super::{
    AdmissionGateOutcome, DEFAULT_RESERVATION_TTL_MS, DispatchRequest, OutboundOutcome,
    RemoteDispatchContext, admit_automation_assignment, admit_dispatch, admit_remote_dispatch,
    execute_outbound_guarded,
};

fn test_db_url() -> String {
    crate::config::env_value("SPAWN_TEST_DATABASE_URL")
        .expect("SPAWN_TEST_DATABASE_URL must be set for admission e2e tests")
}

fn schema_url(schema: &TestSchema) -> String {
    let base = test_db_url();
    let sep = if base.contains('?') { '&' } else { '?' };
    format!("{base}{sep}options=-csearch_path%3D{schema}")
}

/// Minimal real HTTP outbound provider stub running on `127.0.0.1:0`.
struct MockOutboundProvider {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    authorized_calls: Arc<AtomicUsize>,
    unauthorized_calls: Arc<AtomicUsize>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockOutboundProvider {
    fn start(valid_grant_id: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock provider");
        listener
            .set_nonblocking(true)
            .expect("set_nonblocking listener");
        let addr = listener.local_addr().expect("local_addr");
        let stop = Arc::new(AtomicBool::new(false));
        let authorized_calls = Arc::new(AtomicUsize::new(0));
        let unauthorized_calls = Arc::new(AtomicUsize::new(0));
        let stop_bg = Arc::clone(&stop);
        let auth_bg = Arc::clone(&authorized_calls);
        let unauth_bg = Arc::clone(&unauthorized_calls);
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                        let mut line = String::new();
                        let mut grant_header = String::new();
                        let mut mode_header = String::new();
                        loop {
                            line.clear();
                            if reader.read_line(&mut line).unwrap_or(0) == 0
                                || line == "\r\n"
                                || line == "\n"
                            {
                                break;
                            }
                            if let Some(v) = line.strip_prefix("X-Spawn-Grant:") {
                                grant_header = v.trim().to_string();
                            }
                            if let Some(v) = line.strip_prefix("X-Mock-Mode:") {
                                mode_header = v.trim().to_string();
                            }
                        }
                        if grant_header == valid_grant_id {
                            let n = auth_bg.fetch_add(1, Ordering::SeqCst) + 1;
                            let body = if mode_header == "timeout" {
                                r#"{"status":"timeout"}"#.to_string()
                            } else {
                                format!(
                                    r#"{{"status":"ok","receipt_id":"rcpt-{n}","actual_micro_usd":220000}}"#
                                )
                            };
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = stream.write_all(resp.as_bytes());
                        } else {
                            unauth_bg.fetch_add(1, Ordering::SeqCst);
                            let body = r#"{"status":"unauthorized"}"#;
                            let resp = format!(
                                "HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = stream.write_all(resp.as_bytes());
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            stop,
            authorized_calls,
            unauthorized_calls,
            handle: Some(handle),
        }
    }

    fn call(&self, grant_id: Option<&str>, mode: &str) -> Result<serde_json::Value, String> {
        let mut stream =
            TcpStream::connect(self.addr).map_err(|err| format!("connect mock provider: {err}"))?;
        let req = format!(
            "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Spawn-Grant: {}\r\nX-Mock-Mode: {mode}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            grant_id.unwrap_or("")
        );
        stream
            .write_all(req.as_bytes())
            .map_err(|err| format!("write request: {err}"))?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader
                .read_line(&mut line)
                .map_err(|err| format!("read header: {err}"))?;
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
        }
        let mut body = String::new();
        std::io::Read::read_to_string(&mut reader, &mut body)
            .map_err(|err| format!("read body: {err}"))?;
        serde_json::from_str(&body).map_err(|err| format!("parse mock json {body:?}: {err}"))
    }
}

impl Drop for MockOutboundProvider {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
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
        principal: "owner".to_string(),
        engine: "claude".to_string(),
        model: Some(model.to_string()),
        account_id: Some(account_id.to_string()),
        source: Some("/tmp/repo-demo".to_string()),
        data_zone: Some("cn-internal".to_string()),
        required_permissions: BTreeSet::from(["paid_api".to_string()]),
        external_relay_used: ExternalRelayPolicy::Forbidden {},
        billing_kind_override: Some(BillingKind::Paid {}),
        candidate_availability: CandidateAvailability::Available {},
        requested_max_spend_micro_usd: Some(300_000), // $0.30
        run_preference: PolicyLayer::default(),
        grant_id: grant_id.map(str::to_string),
        idempotency_key: key.to_string(),
        reservation_ttl_ms: DEFAULT_RESERVATION_TTL_MS,
    }
}

fn setup_paid_e2e_env(store: &PostgresStore, acct_id: &str, grant_id: &str) -> i64 {
    let mission = store
        .mission_add("e2e paid admission", &json!(["/tmp/repo-demo"]), "human")
        .expect("mission_add");
    let prices = crate::cost::Prices::built_in();
    store
        .cost_price(
            prices.as_value(),
            "claude-sonnet-4-6",
            &ModelPrice::Rates([3.0, 15.0, 3.75, 0.3]),
            None,
        )
        .expect("register price");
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
        .expect("upsert account");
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
        .expect("global policy");
    store
        .dispatch_policy_set(
            "project",
            &mission.to_string(),
            &PolicyLayer {
                allowed_data_zones: Some(BTreeSet::from(["cn-internal".to_string()])),
                ..PolicyLayer::default()
            },
            "owner",
        )
        .expect("project policy");
    let now_ms = store.db_now_ms().expect("now");
    store
        .dispatch_grant_issue(&GrantIssueParams {
            grant_id,
            issued_by: "owner",
            reason: "explicit paid batch approval (secret Bearer sk-ant-api03-leakcheck999)",
            scope: &GrantScope {
                mission_id: Some(mission),
                account_id: Some(acct_id.to_string()),
                model: Some("claude-sonnet-4-6".to_string()),
                entry_points: Some(BTreeSet::from(["initial".to_string()])),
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
    mission
}

fn assert_unauthorized_paid_paths_blocked(
    store: &PostgresStore,
    mission: i64,
    acct_id: &str,
    grant_id: &str,
) {
    let mut missing_grant = paid_request(
        mission,
        101,
        acct_id,
        "claude-sonnet-4-6",
        None,
        DispatchEntry::Fallback {},
        "unauth_fallback",
    );
    missing_grant.grant_id = Some("nonexistent_grant".to_string());
    assert!(matches!(
        admit_dispatch(store, &missing_grant).expect("admit"),
        AdmissionGateOutcome::Deny { .. }
    ));

    let unknown_price = paid_request(
        mission,
        102,
        acct_id,
        "totally-unpriced-model-xyz",
        Some(grant_id),
        DispatchEntry::Initial {},
        "unauth_unpriced",
    );
    assert!(matches!(
        admit_dispatch(store, &unknown_price).expect("admit"),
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
        .expect("unverified acct");
    let now_ms = store.db_now_ms().expect("now");
    store
        .dispatch_grant_issue(&GrantIssueParams {
            grant_id: "grant_unverified_acct",
            issued_by: "owner",
            reason: "test unverified budget refusal",
            scope: &GrantScope {
                mission_id: Some(mission),
                account_id: Some("acct_unverified".to_string()),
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
        .expect("issue unverified grant");
    let unverified_req = paid_request(
        mission,
        103,
        "acct_unverified",
        "claude-sonnet-4-6",
        Some("grant_unverified_acct"),
        DispatchEntry::Initial {},
        "unauth_unverified_budget",
    );
    assert!(matches!(
        admit_dispatch(store, &unverified_req).expect("admit"),
        AdmissionGateOutcome::Deny {
            code: AdmissionReasonCode::UnverifiableBudget {},
            ..
        }
    ));

    let fallback_req = paid_request(
        mission,
        104,
        acct_id,
        "claude-sonnet-4-6",
        Some(grant_id),
        DispatchEntry::Fallback {},
        "unauth_auto_fallback",
    );
    assert!(matches!(
        admit_dispatch(store, &fallback_req).expect("admit"),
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
    let mut handles = Vec::new();
    for idx in 0..10_usize {
        let db_url = db_url.to_string();
        let barrier = Arc::clone(&barrier);
        let provider = Arc::clone(provider);
        let timeout_taken = Arc::clone(&timeout_taken);
        handles.push(thread::spawn(move || {
            let worker_store =
                PostgresStore::connect_with_options(&db_url, &ConnectOptions::default())
                    .expect("worker connect");
            let req = paid_request(
                mission,
                200 + i64::try_from(idx).unwrap_or(0),
                acct_id,
                "claude-sonnet-4-6",
                Some(grant_id),
                DispatchEntry::Initial {},
                &format!("concurrent_paid_{idx}"),
            );
            barrier.wait();
            match admit_dispatch(&worker_store, &req).expect("admit_dispatch") {
                AdmissionGateOutcome::Admitted(admitted) => {
                    let is_timeout = !timeout_taken.swap(true, Ordering::SeqCst);
                    let res_id = admitted.reservation_id.clone();
                    let exec_res = execute_outbound_guarded(&worker_store, &admitted, |adm| {
                        let mode = if is_timeout { "timeout" } else { "ok" };
                        let resp = provider.call(adm.grant_id.as_deref(), mode)?;
                        if resp["status"] == "timeout" {
                            Ok(OutboundOutcome::TimedOut {
                                reason: "provider timed out after request".into(),
                            })
                        } else {
                            Ok(OutboundOutcome::Completed {
                                output: resp["receipt_id"].as_str().unwrap_or_default().to_string(),
                                receipt_id: resp["receipt_id"].as_str().map(str::to_string),
                                actual_micro_usd: resp["actual_micro_usd"].as_i64(),
                            })
                        }
                    });
                    (true, is_timeout, res_id, exec_res)
                }
                AdmissionGateOutcome::Deny { .. } | AdmissionGateOutcome::Wait { .. } => {
                    (false, false, None, Err("denied".into()))
                }
            }
        }));
    }
    let mut admitted_count = 0_usize;
    let mut settled = None;
    let mut timed_out = None;
    for handle in handles {
        let (was_admitted, was_timeout, res_id, exec_res) = handle.join().expect("join");
        if was_admitted {
            admitted_count += 1;
            if was_timeout {
                assert!(exec_res.is_err());
                timed_out = res_id;
            } else {
                let rcpt = exec_res.expect("completed outbound call");
                if settled.is_none() {
                    settled = Some((res_id.expect("res_id"), rcpt));
                }
            }
        }
    }
    (admitted_count, settled, timed_out)
}

#[test]
fn e2e_grant_to_outbound_http_1_dollar_10_concurrent_max_3_zero_unauthorized() {
    let schema = TestSchema::new("admission_e2e_outbound");
    let store = schema.store();
    let acct_id = "acct_paid_1usd";
    let grant_id = "grant_e2e_paid_1";
    let mission = setup_paid_e2e_env(&store, acct_id, grant_id);
    let provider = Arc::new(MockOutboundProvider::start(grant_id));

    assert_unauthorized_paid_paths_blocked(&store, mission, acct_id, grant_id);

    let (admitted_count, settled, timed_out) = run_10_concurrent_paid_requests(
        &schema_url(&schema),
        mission,
        acct_id,
        grant_id,
        &provider,
    );
    assert_eq!(admitted_count, 3, "at most 3 of 10 $0.30 requests admitted");
    assert_eq!(provider.authorized_calls.load(Ordering::SeqCst), 3);
    assert_eq!(provider.unauthorized_calls.load(Ordering::SeqCst), 0);

    let summary = store.budget_account_summary(acct_id).unwrap().unwrap();
    assert_eq!(summary.spent_micro_usd, 440_000);
    assert_eq!(summary.committed_micro_usd, 300_000);
    assert_eq!(summary.in_flight_reserved_micro_usd, 0);
    assert_eq!(summary.available_micro_usd, Some(260_000));

    let (settled_res, settled_rcpt) = settled.expect("settled reservation");
    let dup = store
        .budget_settle(&settled_res, &settled_rcpt, 220_000)
        .expect("dup settle");
    assert_eq!(dup["duplicate"], json!(true));

    store
        .budget_late_debit(
            &timed_out.expect("timed out res"),
            "late-rcpt-timeout",
            100_000,
        )
        .expect("late debit");
    let after_late = store.budget_account_summary(acct_id).unwrap().unwrap();
    assert_eq!(after_late.spent_micro_usd, 540_000);
    assert_eq!(after_late.committed_micro_usd, 200_000);
    assert_eq!(after_late.in_flight_reserved_micro_usd, 0);
    assert_eq!(after_late.available_micro_usd, Some(260_000));
    assert_eq!(
        after_late.spent_micro_usd
            + after_late.committed_micro_usd
            + after_late.in_flight_reserved_micro_usd
            + after_late.available_micro_usd.unwrap(),
        MICRO_USD_PER_USD
    );

    let audits = store
        .dispatch_audit_list(Some(mission), None, 100)
        .expect("audit list");
    assert!(audits.len() >= 14);
    assert!(
        !serde_json::to_string(&audits)
            .unwrap()
            .contains("sk-ant-api03-leakcheck999")
    );

    drop(provider);
    drop(store);
    drop(schema);
}

fn setup_midflight_env(store: &PostgresStore, acct_id: &str, grant_id: &str) -> i64 {
    let mission = store
        .mission_add(
            "midflight & lock test",
            &json!(["/tmp/repo-locked"]),
            "human",
        )
        .expect("mission_add");
    let prices = crate::cost::Prices::built_in();
    store
        .cost_price(
            prices.as_value(),
            "claude-sonnet-4-6",
            &ModelPrice::Rates([3.0, 15.0, 3.75, 0.3]),
            None,
        )
        .expect("price");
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
        .expect("acct");
    let now_ms = store.db_now_ms().expect("now");
    store
        .dispatch_grant_issue(&GrantIssueParams {
            grant_id,
            issued_by: "owner",
            reason: "pre-revocation grant",
            scope: &GrantScope {
                mission_id: Some(mission),
                account_id: Some(acct_id.to_string()),
                model: Some("claude-sonnet-4-6".to_string()),
                ..GrantScope::default()
            },
            relaxation: &GrantRelaxation {
                billing: Some(BillingPermission::PaidAllowed {}),
                max_run_micro_usd: Some(300_000),
                ..GrantRelaxation::default()
            },
            max_uses: 2,
            expires_at_ms: now_ms + 3_600_000,
        })
        .expect("issue");
    mission
}

#[test]
fn e2e_mid_flight_revocation_policy_change_model_lock_and_service_restart() {
    let schema = TestSchema::new("admission_e2e_midflight");
    let store = schema.store();
    let acct_id = "acct_mid_e2e";
    let grant_id = "grant_mid_e2e";
    let mission = setup_midflight_env(&store, acct_id, grant_id);

    let req = paid_request(
        mission,
        301,
        acct_id,
        "claude-sonnet-4-6",
        Some(grant_id),
        DispatchEntry::Initial {},
        "midflight_revoke_1",
    );
    let admitted = match admit_dispatch(&store, &req).expect("admit") {
        AdmissionGateOutcome::Admitted(a) => a,
        other => panic!("expected admitted, got {other:?}"),
    };
    store
        .dispatch_grant_revoke(grant_id, "owner", "revoked mid-flight")
        .expect("revoke");

    drop(store);
    let restarted =
        PostgresStore::connect_with_options(&schema_url(&schema), &ConnectOptions::default())
            .expect("restart reconnect");
    let outbound_invoked = AtomicUsize::new(0);
    let err = execute_outbound_guarded(&restarted, &admitted, |_| {
        outbound_invoked.fetch_add(1, Ordering::SeqCst);
        Ok(OutboundOutcome::Completed {
            output: (),
            receipt_id: Some("should-never-run".into()),
            actual_micro_usd: Some(100_000),
        })
    })
    .expect_err("mid-flight revocation must block outbound execution");
    assert!(err.contains("grant_revoked"), "{err}");
    assert_eq!(outbound_invoked.load(Ordering::SeqCst), 0);

    restarted
        .dispatch_policy_set(
            "project",
            &mission.to_string(),
            &PolicyLayer {
                locked_model: Some("claude-sonnet-4-6".to_string()),
                allowed_data_zones: Some(BTreeSet::from(["local".to_string()])),
                ..PolicyLayer::default()
            },
            "owner",
        )
        .expect("update project policy");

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
    locked_wait.data_zone = Some("local".to_string());
    locked_wait.candidate_availability = CandidateAvailability::Unavailable {
        reason: "Keep lease unavailable for locked model".to_string(),
    };
    match admit_dispatch(&restarted, &locked_wait).expect("admit wait") {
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
    .expect_err("remote dispatch must be blocked by local-only data zone");
    assert!(remote_err.contains("data_zone_denied"), "{remote_err}");

    let auto_err = admit_automation_assignment(
        &restarted,
        mission,
        Some("/tmp/repo-locked"),
        "claude",
        Some("gpt-5.4"),
    )
    .expect_err("automation with non-locked model must be blocked");
    assert!(auto_err.contains("model_locked"), "{auto_err}");

    drop(restarted);
    drop(schema);
}

#[test]
fn revival_enforces_project_policy_and_pre_outbound_checks_cumulative_daily_cap() {
    let schema = TestSchema::new("admission_f3_f5");
    let store = schema.store();
    let mission = setup_midflight_env(&store, "acct_f3_f5", "grant_f3_f5");
    let task = store
        .task_assign(mission, "ephemeral", "revive_w", "brief", "default")
        .expect("task_assign");
    let worker_session = format!("session_worker_revive_w_{task}");

    // F3: project locks model to `claude-sonnet-4-6`; revival with another model must fail.
    store
        .dispatch_policy_set(
            "project",
            &mission.to_string(),
            &PolicyLayer {
                locked_model: Some("claude-sonnet-4-6".to_string()),
                ..PolicyLayer::default()
            },
            "owner",
        )
        .expect("set project lock");
    let bad_start = spawn_core::command::CommandAction::Start {
        engine: "claude".to_string(),
        prompt: "resume".to_string(),
        parent_session_id: None,
        from: None,
        model: None,
        charter: None,
        model_label: Some("gpt-5.4".to_string()),
    };
    let revive_err = super::admit_revival(&store, &worker_session, &bad_start)
        .expect_err("revival must enforce project model lock");
    assert!(revive_err.contains("model_locked"), "{revive_err}");

    // F5: admit two $0.30 holds under $1.00 daily cap, then tighten project daily cap to $0.50
    // before the second hold fires outbound -> pre-outbound revalidation catches cumulative $0.60 > $0.50!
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
    let adm2 = match admit_dispatch(&store, &r2).unwrap() {
        AdmissionGateOutcome::Admitted(a) => a,
        other => panic!("expected admitted r2, got {other:?}"),
    };
    store
        .dispatch_policy_set(
            "project",
            &mission.to_string(),
            &PolicyLayer {
                locked_model: Some("claude-sonnet-4-6".to_string()),
                max_project_daily_micro_usd: Some(500_000), // tightened to $0.50!
                ..PolicyLayer::default()
            },
            "owner",
        )
        .expect("tighten project daily cap");

    let called = AtomicUsize::new(0);
    let err = execute_outbound_guarded(&store, &adm2, |_| {
        called.fetch_add(1, Ordering::SeqCst);
        Ok(OutboundOutcome::Completed {
            output: (),
            receipt_id: None,
            actual_micro_usd: None,
        })
    })
    .expect_err("cumulative daily cap tightening must block pre-outbound");
    assert!(err.contains("exceeds_project_daily_cap"), "{err}");
    assert_eq!(called.load(Ordering::SeqCst), 0);

    drop(store);
    drop(schema);
}
