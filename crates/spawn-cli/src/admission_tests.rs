//! E2E admission tests: relaxation grants -> outbound HTTP, unauthorized paid blocks,
//! concurrency cap, mid-flight revocation, model lock, service restart, revival & daily cap (#734).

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
