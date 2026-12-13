/// Exchange a single HTTP request through `handle()` on the calling thread so
/// thread-local test overrides remain active without races.
fn exchange_local_with_pools(
    token: Option<&'static str>,
    raw: &str,
    pools: Option<Arc<super::ipc::ServePools>>,
) -> Answer {
    use std::io::{Read, Write};
    let server = BoundServer::bind("127.0.0.1:0").expect("listen");
    let port = server.address().port();
    let mut shared = test_shared(&server);
    shared.token = token.map(str::to_string);
    shared.pools = Ok(pools);
    let raw_req = raw.replace("PORT", &port.to_string());
    let client_handle = std::thread::spawn(move || {
        let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        client.write_all(raw_req.as_bytes()).expect("send");
        let mut answer = String::new();
        client.read_to_string(&mut answer).expect("read");
        answer
    });
    let request = server.recv().expect("request");
    handle(request, &shared).expect("answered");
    parse_http_answer(&client_handle.join().expect("client join"))
}

fn local_bearer_req(
    pools: Option<Arc<super::ipc::ServePools>>,
    method: &str,
    path: &str,
    body: &str,
) -> Answer {
    let ct = if body.is_empty() || body == "{}" {
        ""
    } else {
        "Content-Type: application/json\r\n"
    };
    let cl = if body.is_empty() {
        String::new()
    } else {
        format!("Content-Length: {}\r\n", body.len())
    };
    exchange_local_with_pools(
        Some("secret-token"),
        &format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
             Authorization: Bearer secret-token\r\n{ct}{cl}Connection: close\r\n\r\n{body}"
        ),
        pools,
    )
}

fn unique_temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    std::env::temp_dir().join(format!("spawn-serve-{tag}-{}-{nanos}", std::process::id()))
}

fn write_test_feature_registry_and_snapshot(
    base: &std::path::Path,
    repo_root: &std::path::Path,
    initiative_id: &str,
    summary: &str,
) -> (PathBuf, PathBuf) {
    use spawn_core::feature_coverage::{
        BoundaryPolicy, FeatureKind, FeatureNode, FeatureProvenance, FeatureRegistry,
        SCHEMA_VERSION,
    };
    let reg_path = repo_root.join("docs/feature-map/registry.json");
    let reg = FeatureRegistry {
        schema_version: SCHEMA_VERSION,
        initiative_id: initiative_id.to_string(),
        boundary: BoundaryPolicy::default_spawn_boundary(),
        features: vec![FeatureNode {
            id: "cap-ok".to_string(),
            title: "OK".to_string(),
            kind: FeatureKind::Capability,
            parent: None,
            summary: summary.to_string(),
            status_note: None,
            files: vec!["src/lib.rs".to_string()],
            relations: Vec::new(),
            provenance: FeatureProvenance::default(),
        }],
        intent: Vec::new(),
    };
    crate::feature_inventory::save_registry_atomic(&reg_path, &reg).expect("save registry");
    let snapshot_payload =
        crate::feature_inventory::api_coverage_snapshot_payload(repo_root, &reg_path)
            .expect("snapshot payload");
    let snapshot_path = base.join("feature-coverage.json");
    std::fs::write(
        &snapshot_path,
        serde_json::to_string_pretty(&snapshot_payload).expect("serialize snapshot"),
    )
    .expect("write snapshot");
    (reg_path, snapshot_path)
}

fn write_fixture_snapshot(base: &std::path::Path) -> PathBuf {
    let repo_root = base.join("repo");
    std::fs::create_dir_all(repo_root.join("src")).expect("src");
    std::fs::write(repo_root.join("src/lib.rs"), "pub fn ok() {}\n").expect("lib.rs");
    let (_, snapshot_path) =
        write_test_feature_registry_and_snapshot(base, &repo_root, "t559u", "Test feature");
    // Remove the source tree to prove serve performs zero disk walk.
    std::fs::remove_dir_all(&repo_root).expect("remove source repo");
    snapshot_path
}

#[test]
fn precomputed_snapshot_serves_coverage_and_refuses_associate() {
    use crate::config::FeatureCoverageSource;
    let base = unique_temp_dir("precomputed-snapshot");
    let snapshot_path = write_fixture_snapshot(&base);

    super::with_test_feature_coverage_source(
        FeatureCoverageSource::PrecomputedSnapshot { snapshot_path },
        || {
            let get_res = local_bearer_req(None, "GET", "/api/features/coverage", "");
            assert_eq!(get_res.status, 200, "{get_res:?}");
            assert_eq!(get_res.body["registry_writable"], json!(false));
            assert!(get_res.body["read_only_reason"].as_str().is_some_and(|r| !r.trim().is_empty()));
            assert_eq!(get_res.body["report"]["counts"]["covered"], json!(1));
            assert_eq!(get_res.body["features"].as_array().map(Vec::len), Some(1));

            for (path, body) in [
                ("/api/features/scan", "{}"),
                ("/api/features/associate", r#"{"path":"src/lib.rs","features":["cap-ok"]}"#),
            ] {
                let res = local_bearer_req(None, "POST", path, body);
                assert_eq!(res.status, 409, "{path}: {res:?}");
                assert_eq!(res.body["code"], "registry_read_only");
                assert_eq!(res.body["registry_writable"], json!(false));
                assert!(res.body["read_only_reason"].as_str().is_some_and(|r| !r.trim().is_empty()));
            }
        },
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn precomputed_snapshot_mission_fallback_and_corrupt_snapshot_fail_closed() {
    use crate::config::FeatureCoverageSource;
    let base = unique_temp_dir("precomputed-neg");
    let snapshot_path = write_fixture_snapshot(&base);

    let canonical_repo =
        std::path::Path::new("/home/spawn/.local/share/spawn-rsi/missions/spawn.git");
    let missions = json!([
        {"id": 4, "sources": ["/home/spawn/.local/share/spawn-rsi/missions/spawn.git"],
         "objectives": {"backlog": "/none/backlog", "features": "../docs/feature-map/registry.json"}},
        {"id": 5, "sources": ["https://github.com:443/thinkseek/spawn.git"],
         "objectives": {"backlog": "/none/backlog", "features": "../docs/feature-map/registry.json"}},
        {"id": 8, "sources": ["/worker/owner-fork/missions/spawn.git"],
         "objectives": {"backlog": "/none/fork", "features": "../docs/feature-map/registry.json"}},
        {"id": 9, "sources": ["/m/missions/acme.git"],
         "objectives": {"backlog": "/none/acme", "features": "../docs/feature-map/registry.json"}}
    ]);
    let src = FeatureCoverageSource::PrecomputedSnapshot {
        snapshot_path: snapshot_path.clone(),
    };
    for ok_id in [4, 5] {
        assert!(matches!(
            super::resolve_mission_coverage_source(&missions, ok_id, &src, Some(canonical_repo))
                .expect("canonical resolves"),
            FeatureCoverageSource::PrecomputedSnapshot { .. }
        ));
    }
    for refused_id in [8, 9] {
        let (status, body) =
            super::resolve_mission_coverage_source(&missions, refused_id, &src, Some(canonical_repo))
                .expect_err("non-canonical/external refused");
        assert_eq!(status, 400, "mission {refused_id}: {body}");
        assert_eq!(body["code"], "not_a_coverage_registry");
    }

    std::fs::write(&snapshot_path, "{corrupt json").expect("corrupt snapshot");
    super::with_test_feature_coverage_source(src.clone(), || {
        let err_get = local_bearer_req(None, "GET", "/api/features/coverage", "");
        assert_eq!(err_get.status, 500, "{err_get:?}");
        assert!(err_get.body["error"].is_string());

        let err_scan = local_bearer_req(None, "POST", "/api/features/scan", "{}");
        assert_eq!(err_scan.status, 409, "{err_scan:?}");
        assert_eq!(err_scan.body["code"], "registry_read_only");
    });

    std::fs::remove_file(&snapshot_path).expect("delete snapshot");
    super::with_test_feature_coverage_source(src, || {
        let (status, body) = super::feature_coverage_for_query("");
        assert_eq!(status, 500, "{body:?}");
        assert!(body["error"].is_string());
    });
    let _ = std::fs::remove_dir_all(&base);
}

fn assert_snapshot_refuses_mission_mutations_on_http_and_ipc(
    pools: &Arc<super::ipc::ServePools>,
    assoc_query: &str,
    assoc_body: &str,
    snapshot_path: PathBuf,
    mission_reg: &std::path::Path,
    before_bytes: &[u8],
) {
    use crate::config::FeatureCoverageSource;
    super::with_test_feature_coverage_source(
        FeatureCoverageSource::PrecomputedSnapshot { snapshot_path },
        || {
            let http_cov = local_bearer_req(Some(Arc::clone(pools)), "GET", "/api/features/coverage", "");
            assert_eq!(http_cov.status, 200, "{http_cov:?}");
            assert_eq!(http_cov.body["registry_writable"], json!(false));

            let (ipc_st, ipc_body) = super::ipc::dispatch_ipc_with_pools_for_test(
                Arc::clone(pools), "GET", "/api/features/coverage", "", Vec::new(),
            );
            assert_eq!(ipc_st, 200, "{ipc_body:?}");
            assert_eq!(ipc_body["registry_writable"], json!(false));

            let http_assoc = local_bearer_req(
                Some(Arc::clone(pools)),
                "POST",
                &format!("/api/features/associate?{assoc_query}"),
                assoc_body,
            );
            assert_eq!(http_assoc.status, 409, "{http_assoc:?}");
            assert_eq!(http_assoc.body["code"], "registry_read_only");
            assert_eq!(http_assoc.body["registry_writable"], json!(false));

            let (ipc_st, ipc_body) = super::ipc::dispatch_ipc_with_pools_for_test(
                Arc::clone(pools),
                "POST",
                "/api/features/associate",
                assoc_query,
                assoc_body.as_bytes().to_vec(),
            );
            assert_eq!(ipc_st, 409, "{ipc_body:?}");
            assert_eq!(ipc_body["code"], "registry_read_only");
            assert_eq!(ipc_body["registry_writable"], json!(false));

            for scan_query in ["", assoc_query] {
                let req_path = if scan_query.is_empty() {
                    "/api/features/scan".to_string()
                } else {
                    format!("/api/features/scan?{scan_query}")
                };
                let http_scan = local_bearer_req(Some(Arc::clone(pools)), "POST", &req_path, "{}");
                assert_eq!(http_scan.status, 409, "http scan {scan_query}: {http_scan:?}");
                assert_eq!(http_scan.body["code"], "registry_read_only");

                let (ipc_st, ipc_body) = super::ipc::dispatch_ipc_with_pools_for_test(
                    Arc::clone(pools), "POST", "/api/features/scan", scan_query, Vec::new(),
                );
                assert_eq!(ipc_st, 409, "ipc scan {scan_query}: {ipc_body:?}");
                assert_eq!(ipc_body["code"], "registry_read_only");
            }
            assert_eq!(std::fs::read(mission_reg).expect("read after"), before_bytes);
        },
    );
}

#[test]
fn precomputed_snapshot_refuses_mission_associate_and_scan_on_http_and_ipc() {
    use crate::config::FeatureCoverageSource;
    in_test_schema(|owner, store| {
        let base = unique_temp_dir("mission-ro");
        let mission_root = base.join("mission-repo");
        let backlog_dir = mission_root.join("rsi");
        std::fs::create_dir_all(mission_root.join("src")).expect("src");
        std::fs::create_dir_all(&backlog_dir).expect("backlog");
        std::fs::write(mission_root.join("src/lib.rs"), "pub fn lib() {}\n").expect("lib.rs");
        std::fs::write(mission_root.join("src/wild.rs"), "pub fn wild() {}\n").expect("wild.rs");
        let (mission_reg, snapshot_path) = write_test_feature_registry_and_snapshot(
            &base, &mission_root, "m1", "Writable mission feature",
        );
        let before_bytes = std::fs::read(&mission_reg).expect("read before bytes");

        let mission_id = store
            .mission_add("Mission Writable", &json!([]), "human")
            .expect("mission_add");
        let obj = json!({
            "backlog": backlog_dir.display().to_string(),
            "resident": "rsi",
            "features": mission_reg.display().to_string(),
        });
        store
            .mission_configure(mission_id, Some("/scenarios"), "review", None, Some(&obj), &[])
            .expect("mission_configure");

        let config = super::ipc::PoolConfig {
            reads: 1,
            writes: 1,
            node: 1,
            events: 1,
            wait_timeout: Duration::from_millis(500),
        };
        let pools = super::ipc::ServePools::from_serve_env(Some(owner), None, config)
            .expect("pools")
            .expect("configured");

        let assoc_body = r#"{"path":"src/wild.rs","features":["cap-ok"]}"#;
        let assoc_query = format!("mission={mission_id}");

        assert_snapshot_refuses_mission_mutations_on_http_and_ipc(
            &pools, &assoc_query, assoc_body, snapshot_path, &mission_reg, &before_bytes,
        );
        super::with_test_feature_coverage_source(
            FeatureCoverageSource::LiveRepo {
                root: mission_root,
                registry: mission_reg.clone(),
            },
            || {
                let live_cov = local_bearer_req(
                    Some(Arc::clone(&pools)),
                    "GET",
                    &format!("/api/features/coverage?{assoc_query}"),
                    "",
                );
                assert_eq!(live_cov.status, 200, "{live_cov:?}");
                assert_eq!(live_cov.body["registry_writable"], json!(true));
                let live_assoc = local_bearer_req(
                    Some(Arc::clone(&pools)),
                    "POST",
                    &format!("/api/features/associate?{assoc_query}"),
                    assoc_body,
                );
                assert_eq!(live_assoc.status, 200, "{live_assoc:?}");
                assert_ne!(std::fs::read(&mission_reg).expect("read after live"), before_bytes);
            },
        );
        let _ = std::fs::remove_dir_all(&base);
    });
}

#[test]
fn agent_routes_parse_local_and_federated_addresses_consistently() {
    use super::{AgentQueueItemPostAction, AgentQueueRoute, AgentRoute, parse_agent_route};
    use spawn_core::tui::{MAX_TERMINAL_ADDRESS_BYTES, TerminalAddress};

    let local = TerminalAddress::parse("t7").expect("t7");
    let remote = TerminalAddress::parse("n252/t7").expect("n252/t7");
    for (raw, exp) in [("t7", &local), ("n252%2Ft7", &remote), ("n252/t7", &remote)] {
        let a = exp.clone();
        assert_eq!(parse_agent_route(&format!("/api/agents/{raw}/snapshot")), Some(AgentRoute::Snapshot { address: a.clone() }));
        assert_eq!(parse_agent_route(&format!("/api/agents/{raw}/events")), Some(AgentRoute::Events { address: a.clone() }));
        assert_eq!(parse_agent_route(&format!("/api/agents/{raw}/events/sync")), Some(AgentRoute::EventsSync { address: a.clone() }));
        assert_eq!(parse_agent_route(&format!("/api/agents/{raw}/action")), Some(AgentRoute::Action { address: a.clone() }));
        assert_eq!(parse_agent_route(&format!("/api/agents/{raw}/queue")), Some(AgentRoute::Queue(AgentQueueRoute::Collection { address: a.clone() })));
        assert_eq!(parse_agent_route(&format!("/api/agents/{raw}/queue/drain")), Some(AgentRoute::Queue(AgentQueueRoute::Drain { address: a.clone() })));
        assert_eq!(parse_agent_route(&format!("/api/agents/{raw}/queue/5")), Some(AgentRoute::Queue(AgentQueueRoute::Item { address: a.clone(), id: 5 })));
        assert_eq!(
            parse_agent_route(&format!("/api/agents/{raw}/queue/5/requeue")),
            Some(AgentRoute::Queue(AgentQueueRoute::ItemPost {
                address: a,
                id: 5,
                action: AgentQueueItemPostAction::Requeue,
            }))
        );
    }

    let too_long = "a".repeat(MAX_TERMINAL_ADDRESS_BYTES + 1);
    for bad in ["bad%ZZ", "n252%00t7", "bad%", "a/b/c", "../t1", "n252/..", too_long.as_str()] {
        assert_eq!(parse_agent_route(&format!("/api/agents/{bad}/snapshot")), Some(AgentRoute::InvalidAddress), "snapshot {bad}");
        assert_eq!(parse_agent_route(&format!("/api/agents/{bad}/queue/5/requeue")), Some(AgentRoute::InvalidAddress), "requeue {bad}");
    }
    assert_eq!(parse_agent_route("/api/agents/n252/t7/queue/"), None);
    assert_eq!(parse_agent_route("/api/agents/n252/t7/queue/5/bogus"), None);
}

fn dev_http(port: u16, method: &str, path: &str, headers: &str, body: &str) -> Answer {
    let ct_cl = if body.is_empty() {
        String::new()
    } else {
        format!("Content-Type: application/json\r\nContent-Length: {}\r\n", body.len())
    };
    let raw = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n{headers}{ct_cl}Connection: close\r\n\r\n{body}"
    );
    parse_http_answer(&send_raw_http_text(port, &raw, None))
}

fn extract_set_cookie(head: &str, name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    head.lines().find_map(|line| {
        let (k, v) = line.trim_end_matches('\r').split_once(':')?;
        k.eq_ignore_ascii_case("Set-Cookie")
            .then(|| v.trim_start().strip_prefix(&prefix)?.split(';').next())??
            .to_string()
            .into()
    })
}

fn start_device_auth_server(
    devices: Option<Arc<super::device_auth::TestDeviceStore>>,
) -> LiveQueuedServer {
    LiveQueuedServer::start(|shared| {
        shared.token = Some("master-secret".to_string());
        shared.test_devices = devices;
    })
}

fn bind_operator_device_and_check_cookie(port: u16) -> (String, String) {
    let ans = dev_http(
        port,
        "POST",
        "/api/auth/device/bind",
        "Origin: https://127.0.0.1:PORT\r\nAuthorization: Bearer master-secret\r\nX-Forwarded-Proto: https\r\n",
        r#"{"label":"My iPad"}"#,
    );
    assert_eq!(ans.status, 201, "{}", ans.body);
    assert_eq!(ans.body["device"]["role"], "operator");
    assert_eq!(ans.body["device"]["label"], "My iPad");
    assert_eq!(ans.body["cookie_bound"], true);
    let op_id = ans.body["device"]["id"].as_str().expect("device id").to_string();
    assert!(ans.body.get("token").is_none());
    assert!(!ans.body.to_string().contains("sd1."));
    assert!(ans.head.contains("HttpOnly") && ans.head.contains("Max-Age=315360000") && ans.head.contains("; Secure"));
    let op_tok = extract_set_cookie(&ans.head, "spawn_device_token").expect("device cookie");
    assert!(op_tok.starts_with(&format!("sd1.{op_id}.")), "{op_tok}");

    let sess = dev_http(port, "GET", "/api/auth/session", &format!("Cookie: spawn_device_token={op_tok}\r\n"), "");
    assert_eq!(sess.status, 200, "{}", sess.body);
    assert_eq!(sess.body["authenticated"], true);
    assert_eq!(sess.body["role"], "operator");
    assert_eq!(sess.body["can_mutate"], true);
    assert_eq!(sess.body["cookie_bound"], true);
    assert_eq!(sess.body["principal"], "device_operator");
    assert_eq!(sess.body["device"]["id"], op_id);
    (op_id, op_tok)
}

fn assert_viewer_rbac_and_revoke(port: u16, op_id: &str, op_tok: &str) {
    let cookie_hdr = format!("Cookie: spawn_device_token={op_tok}\r\n");
    let v = dev_http(
        port,
        "POST",
        "/api/auth/device/bind",
        &format!("Origin: http://127.0.0.1:PORT\r\n{cookie_hdr}"),
        r#"{"label":"Guest Wall","role":"viewer","set_cookie":false,"mint_new":true}"#,
    );
    assert_eq!(v.status, 201, "{}", v.body);
    assert_eq!(v.body["cookie_bound"], false);
    assert!(extract_set_cookie(&v.head, "spawn_device_token").is_none());
    let v_tok = v.body["token"].as_str().expect("viewer token").to_string();
    let v_auth = format!("Authorization: Bearer {v_tok}\r\n");

    let vsess = dev_http(port, "GET", "/api/auth/session", &v_auth, "");
    assert_eq!(vsess.status, 200, "{}", vsess.body);
    assert_eq!(vsess.body["role"], "viewer");
    assert_eq!(vsess.body["can_mutate"], false);
    assert_eq!(dev_http(port, "POST", "/api/master/message", &v_auth, r#"{"probe":true}"#).status, 403);

    let rev = dev_http(
        port,
        "POST",
        &format!("/api/auth/devices/{op_id}/revoke"),
        &format!("Origin: http://127.0.0.1:PORT\r\n{cookie_hdr}"),
        "",
    );
    assert_eq!(rev.status, 200, "{}", rev.body);
    assert!(rev.head.contains("Max-Age=0"), "self-revoke clears cookie: {}", rev.head);

    let dead = dev_http(port, "GET", "/api/auth/session", &cookie_hdr, "");
    assert_eq!(dead.status, 401);
    assert!(dead.head.contains("Max-Age=0"), "rejected cookie cleared: {}", dead.head);
    assert_eq!(dev_http(port, "GET", "/api/auth/session", &v_auth, "").status, 200);
}

#[test]
fn persistent_device_cookie_authorizes_master_message_enforces_csrf_and_revokes_cleanly() {
    let serving = start_device_auth_server(Some(Arc::new(super::device_auth::TestDeviceStore::new())));
    let port = serving.port;
    let (op_id, op_tok) = bind_operator_device_and_check_cookie(port);
    let cookie = format!("Cookie: spawn_device_token={op_tok}\r\n");

    let ok = dev_http(port, "POST", "/api/master/message", &format!("Origin: https://127.0.0.1:PORT\r\n{cookie}"), r#"{"probe":true}"#);
    assert!(ok.status != 401 && ok.status != 403, "{ok:?}");
    assert_eq!(
        dev_http(port, "POST", "/api/master/message", &format!("Origin: https://evil.example.com\r\n{cookie}"), r#"{"probe":true}"#).status,
        403
    );

    // S5 HTTPS origin rule + S2 token rebind.
    assert_eq!(
        dev_http(port, "POST", "/api/master/message", &format!("Origin: http://127.0.0.1:PORT\r\nX-Forwarded-Proto: https\r\n{cookie}"), r#"{"probe":true}"#).status,
        403
    );
    let up = dev_http(port, "POST", "/api/master/message", &format!("Origin: https://127.0.0.1:PORT\r\nX-Forwarded-Proto: https\r\n{cookie}"), r#"{"probe":true}"#);
    assert!(up.status != 401 && up.status != 403, "{up:?}");

    let rebound = dev_http(port, "POST", "/api/auth/device/bind", &format!("Authorization: Bearer {op_tok}\r\n"), "");
    assert_eq!(rebound.status, 200, "{}", rebound.body);
    assert_eq!(rebound.body["reused"], true);
    assert_eq!(rebound.body["cookie_bound"], true);
    assert!(rebound.body.get("token").is_none());
    assert_eq!(extract_set_cookie(&rebound.head, "spawn_device_token").as_deref(), Some(op_tok.as_str()));

    assert_viewer_rbac_and_revoke(port, &op_id, &op_tok);

    let lo = dev_http(port, "POST", "/api/auth/logout", "Cookie: spawn_device_token=sd1.stale.bad\r\n", "");
    assert_eq!(lo.status, 200, "{}", lo.body);
    assert_eq!(lo.body["signed_out"], true);
    assert!(lo.head.contains("Max-Age=0"), "{}", lo.head);
}

/// Round 3, over HTTP: forwarded proxy HTTPS markers cannot be hidden by client headers.
#[test]
fn what_a_client_forwards_cannot_hide_the_proxys_https() {
    let serving = start_device_auth_server(Some(Arc::new(super::device_auth::TestDeviceStore::new())));
    let port = serving.port;
    let (_, op_tok) = bind_operator_device_and_check_cookie(port);
    let write_from = |origin: &str, forwarded: &str| -> u16 {
        dev_http(
            port,
            "POST",
            "/api/master/message",
            &format!("Origin: {origin}\r\n{forwarded}Cookie: spawn_device_token={op_tok}\r\n"),
            r#"{"probe":true}"#,
        )
        .status
    };
    let cookies = |forwarded: &str| -> (String, String) {
        let bound = dev_http(port, "POST", "/api/auth/device/bind", &format!("{forwarded}Authorization: Bearer {op_tok}\r\n"), "");
        assert_eq!(bound.status, 200, "{}", bound.head);
        let cleared = dev_http(port, "POST", "/api/auth/logout", forwarded, "");
        assert_eq!(cleared.status, 200, "{}", cleared.head);
        let sc = |head: &str| {
            head.lines()
                .find(|l| l.to_ascii_lowercase().starts_with("set-cookie:"))
                .unwrap_or_else(|| panic!("no Set-Cookie: {head}"))
                .to_string()
        };
        (sc(&bound.head), sc(&cleared.head))
    };
    for forwarded in [
        "Forwarded: for=\"unclosed, proto=https\r\n",
        "Forwarded: for=\"unclosed\r\nForwarded: proto=https\r\n",
        "Forwarded: for=\"dangling\\\r\nForwarded: proto=https\r\n",
        "X-Forwarded-Proto: http, https\r\n",
        "X-Forwarded-Proto: http\r\nX-Forwarded-Proto: https\r\n",
        "X-Forwarded-Proto: http\r\nForwarded: for=1.2.3.4;proto=https\r\n",
        "X-Forwarded-Proto: wss\r\n",
    ] {
        assert_eq!(write_from("http://127.0.0.1:PORT", forwarded), 403, "{forwarded:?}");
        let passed = write_from("https://127.0.0.1:PORT", forwarded);
        assert!(passed != 401 && passed != 403, "{forwarded:?}: {passed}");
        let (bound, cleared) = cookies(forwarded);
        assert!(bound.ends_with("; Secure"), "{forwarded:?}: {bound}");
        assert!(cleared.ends_with("; Secure"), "{forwarded:?}: {cleared}");
    }
    for plain in ["", "X-Forwarded-Proto: http\r\n", "Forwarded: for=1.2.3.4\r\n"] {
        let passed = write_from("http://127.0.0.1:PORT", plain);
        assert!(passed != 401 && passed != 403, "{plain:?}: {passed}");
        let (bound, cleared) = cookies(plain);
        assert!(!bound.contains("Secure"), "{plain:?}: {bound}");
        assert!(!cleared.contains("Secure"), "{plain:?}: {cleared}");
    }
}

/// B3: a stream is admitted on the store's own answer, never the cache.
#[test]
fn a_stream_is_admitted_on_the_stores_answer_not_the_cache() {
    const BAD_CURSOR: &str = "Last-Event-ID: not-a-cursor";
    for by_cookie in [true, false] {
        let devices = Arc::new(super::device_auth::TestDeviceStore::new());
        let serving = start_device_auth_server(Some(Arc::clone(&devices)));
        let port = serving.port;
        let (device_id, token) = bind_operator_device_and_check_cookie(port);
        let cred = if by_cookie {
            format!("Cookie: spawn_device_token={token}\r\n")
        } else {
            format!("Authorization: Bearer {token}\r\n")
        };

        let cached_from = Instant::now();
        assert_eq!(dev_http(port, "GET", "/api/auth/session", &cred, "").status, 200);
        assert_eq!(dev_http(port, "GET", "/api/stream", &format!("{cred}{BAD_CURSOR}\r\n"), "").status, 400);

        devices.revoke(&device_id).expect("revoke in store");
        let from_cache = dev_http(port, "GET", "/api/auth/session", &cred, "").status;
        if cached_from.elapsed() < super::device_auth::VERIFY_CACHE_TTL {
            assert_eq!(from_cache, 200);
        }

        for cursor in [BAD_CURSOR, "Last-Event-ID: 5"] {
            let res = dev_http(port, "GET", "/api/stream", &format!("{cred}{cursor}\r\n"), "");
            assert_eq!(res.status, 401, "{cursor}: {}", res.head);
            assert_eq!(res.head.contains("Max-Age=0"), by_cookie, "{}", res.head);
        }
        assert_eq!(dev_http(port, "GET", "/api/auth/session", &cred, "").status, 401);
    }
}

/// A device cookie the store could not be asked about is refused and kept.
#[test]
fn a_device_cookie_is_kept_when_the_store_gives_no_answer() {
    let serving = start_device_auth_server(None);
    let (_, token, _) = super::auth_token::mint_device_token().expect("a device token");
    for path in ["/api/auth/session", "/api/stream"] {
        let kept = dev_http(serving.port, "GET", path, &format!("Cookie: spawn_device_token={}\r\n", &*token), "");
        assert_eq!(kept.status, 401, "{path}: {}", kept.head);
        assert!(!kept.head.to_ascii_lowercase().contains("set-cookie"), "{path}: {}", kept.head);

        let cleared = dev_http(serving.port, "GET", path, "Cookie: spawn_device_token=sd1.stale.bad\r\n", "");
        assert_eq!(cleared.status, 401, "{path}: {}", cleared.head);
        assert!(cleared.head.contains("Max-Age=0"), "{path}: {}", cleared.head);
    }
}

static PR444_SERVE_SERVER_ERROR_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct Pr444ServeSpool {
    path: PathBuf,
    backup: PathBuf,
    lock: PathBuf,
}

impl Pr444ServeSpool {
    fn new(tag: &str) -> Self {
        let path = unique_temp_dir(&format!("server-error-hook-{tag}")).with_extension("jsonl");
        let backup = PathBuf::from(format!("{}.1", path.display()));
        let lock = PathBuf::from(format!("{}.lock", path.display()));
        Self { path, backup, lock }
    }
    fn path(&self) -> &std::path::Path { &self.path }
}

impl Drop for Pr444ServeSpool {
    fn drop(&mut self) {
        spawn_core::server_error::uninstall();
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(&self.backup);
        let _ = std::fs::remove_file(&self.lock);
    }
}

fn send_board_answer_via_tiny_http(path: &str, answer: super::answers::Answer) -> String {
    use std::io::{Read, Write};
    let server = tiny_http::Server::http("127.0.0.1:0").expect("bind test server");
    let port = server.server_addr().to_ip().expect("ip").port();
    let t = std::thread::spawn(move || {
        let req = server.recv().expect("recv");
        super::answers::respond(req, &answer, None).expect("respond");
    });
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    client
        .write_all(format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").as_bytes())
        .expect("write");
    client.shutdown(std::net::Shutdown::Write).expect("shutdown");
    let mut buf = Vec::new();
    client.read_to_end(&mut buf).expect("read");
    t.join().expect("answer thread");
    String::from_utf8_lossy(&buf).into_owned()
}

/// Issue #444: the serve capture hooks route >=500 JSON responses and >=500
/// board answers through the shared redacted spool, while 4xx records nothing.
#[test]
fn server_error_hooks_record_redacted_records() {
    use spawn_core::server_error::{self, Service, Spool};
    let _lock = PR444_SERVE_SERVER_ERROR_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let tmp = Pr444ServeSpool::new("hook");
    server_error::install(Spool::new(tmp.path().to_path_buf()));
    server_error::install_panic_hook();

    server_error::set_current_route(Some("/__pr444_json__?token=plaintext-query"));
    let _ = super::json_response(
        500,
        &json!({ "error": "database failed: postgres://spawn:hunter2secret@db:5432/spawn" }),
    );
    server_error::set_current_route(Some("/__pr444_400__"));
    let _ = super::json_response(400, &json!({ "error": "bad request" }));
    super::capture_overload();

    let resp = send_board_answer_via_tiny_http(
        "/__pr444_answer__",
        super::answers::Answer::new(
            500,
            json!({ "error": "board read failed for session 123e4567-e89b-12d3-a456-426614174000" }).to_string(),
            None,
        ),
    );
    assert!(resp.starts_with("HTTP/1.1 500"), "{resp:?}");

    server_error::flush_sink();
    let records = server_error::read_records(tmp.path()).expect("spool records readable");
    let json_rec = records.iter().find(|r| r.route == "/__pr444_json__").expect("json record");
    assert_eq!((json_rec.service, json_rec.status, json_rec.fingerprint.len()), (Service::SpawnServe, 500, 16));
    assert!(json_rec.summary.contains("[redacted]") && !json_rec.summary.contains("hunter2secret"));
    assert!(!json_rec.route.contains("token="));

    let ans_rec = records.iter().find(|r| r.route == "/__pr444_answer__").expect("answer record");
    assert_eq!((ans_rec.service, ans_rec.status), (Service::SpawnServe, 500));
    assert!(ans_rec.summary.contains("board read failed"));
    assert_ne!(ans_rec.fingerprint, json_rec.fingerprint);

    let ov_rec = records.iter().find(|r| r.route == "/overload").expect("overload record");
    assert_eq!((ov_rec.service, ov_rec.status, ov_rec.fingerprint.len()), (Service::SpawnServe, 503, 16));
    assert!(ov_rec.summary.contains("admission capacity full"));
    assert!(records.iter().all(|r| r.route != "/__pr444_400__"));
}

#[test]
fn r6_capture_server_error_gate_records_5xx_and_skips_4xx() {
    use spawn_core::server_error::{self, Service, Spool};
    let _lock = PR444_SERVE_SERVER_ERROR_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let tmp = Pr444ServeSpool::new("r6capture");
    server_error::install(Spool::new(tmp.path().to_path_buf()));

    server_error::set_current_route(None);
    super::capture_server_error(503, "r6-capture-503-root-marker");
    server_error::set_current_route(Some("/__r6_capture_500__?token=plaintext-query"));
    super::capture_server_error(500, "r6-capture-500-route-marker");
    server_error::set_current_route(Some("/__r6_capture_400__"));
    super::capture_server_error(400, "r6-capture-400-marker");
    super::capture_server_error(499, "r6-capture-499-marker");

    server_error::flush_sink();
    let records = server_error::read_records(tmp.path()).expect("r6 spool records readable");

    let root = records.iter().find(|r| r.summary.contains("r6-capture-503-root-marker")).expect("503 root");
    assert_eq!((root.service, root.route.as_str(), root.status, root.fingerprint.len()), (Service::SpawnServe, "/", 503, 16));

    let route = records.iter().find(|r| r.route == "/__r6_capture_500__").expect("500 route");
    assert_eq!((route.service, route.status), (Service::SpawnServe, 500));
    assert!(route.summary.contains("r6-capture-500-route-marker") && !route.route.contains("token="));
    assert!(records.iter().all(|r| {
        r.route != "/__r6_capture_400__"
            && !r.summary.contains("r6-capture-400-marker")
            && !r.summary.contains("r6-capture-499-marker")
    }));
}

fn send_mock_bridge_json(s: &mut std::net::TcpStream, status: u16, v: &serde_json::Value) {
    use std::io::Write as _;
    let b = serde_json::to_vec(v).unwrap();
    let resp = format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        b.len()
    );
    s.write_all(resp.as_bytes()).unwrap();
    s.write_all(&b).unwrap();
}

fn handle_mock_serve_bridge_step(idx: usize, head: &str, body: &[u8], sock: &mut std::net::TcpStream) {
    use std::collections::BTreeMap;
    use spawn_core::port::AgentStatus;
    use spawn_core::tui::{TerminalLiveState, TerminalOrigin};
    use spawn_node_proto::terminal_bridge::{
        AdminRpcBody, BridgeRpcCommand, BridgeRpcResult, BridgeScope, NodeTerminalSummary,
        RemoteRawSnapshot,
    };
    let target = head.lines().next().unwrap().split_whitespace().nth(1).unwrap();
    let origin = TerminalOrigin::SpawnManaged {
        owner_session: "supervisor".to_string(),
        terminal_name: "t1".to_string(),
        workspace: None,
    };
    match idx {
        0 => {
            assert_eq!(target, "/internal/v1/terminals?scope=all");
            let labels = BTreeMap::from([
                ("spawn_owner".to_string(), "supervisor".to_string()),
                ("spawn_terminal".to_string(), "t1".to_string()),
            ]);
            let summary = NodeTerminalSummary {
                local: "t1".to_string(), name: Some("t1".to_string()), origin,
                state: TerminalLiveState::Live { pid: Some(99) }, cwd: "/ws".to_string(),
                title: "Supervisor".to_string(), argv: vec!["claude".to_string()], labels,
                cols: 80, rows: 24, agent: Some("claude".to_string()),
                agent_status: AgentStatus::Idle, session: None, telemetry: None, turn: 1, keep: true,
            }
            .to_discovered("orb");
            send_mock_bridge_json(sock, 200, &json!({ "terminals": [summary] }));
        }
        1 => {
            assert_eq!(target, "/internal/v1/terminals/orb/t1/snapshot?scope=all");
            let snap = RemoteRawSnapshot {
                local: "t1".to_string(), origin, state: TerminalLiveState::Live { pid: Some(99) },
                cols: 80, rows: 24, title: Some("Supervisor".to_string()),
                raw_vt: Some("remote ok\x1b[?9001l".to_string()), raw_text: None, how: None,
                complete: true, why: None, osc_status: None, agent: Some("claude".to_string()),
                agent_status: AgentStatus::Idle, turn: 1,
            };
            send_mock_bridge_json(sock, 200, &serde_json::to_value(&snap).unwrap());
        }
        2 => {
            assert_eq!(target, "/internal/v1/terminals/orb/ext1/snapshot?scope=spawn_managed_only");
            send_mock_bridge_json(sock, 403, &json!({ "error": "forbidden: external terminal", "kind": "forbidden_external" }));
        }
        3 => {
            assert_eq!(target, "/internal/v1/terminals/orb/t1/rpc");
            let req: AdminRpcBody = serde_json::from_slice(body).unwrap();
            assert_eq!(req.scope, BridgeScope::All);
            assert!(matches!(req.command, BridgeRpcCommand::Interrupt { .. }));
            send_mock_bridge_json(
                sock,
                200,
                &serde_json::to_value(&BridgeRpcResult::Interrupt {
                    outcome: "stopped".to_string(),
                    key: Some("ctrl+c".to_string()),
                })
                .unwrap(),
            );
        }
        _ => unreachable!(),
    }
}

fn spawn_mock_serve_bridge_admin(listener: std::net::TcpListener) -> std::thread::JoinHandle<()> {
    use std::io::Read as _;
    std::thread::spawn(move || {
        for idx in 0..4 {
            let (mut sock, _) = listener.accept().unwrap();
            let (mut raw, mut tmp) = (Vec::new(), [0u8; 2048]);
            let sep = loop {
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos;
                }
                let n = sock.read(&mut tmp).unwrap();
                assert!(n > 0);
                raw.extend_from_slice(&tmp[..n]);
            };
            let head = std::str::from_utf8(&raw[..sep]).unwrap();
            let cl = head
                .lines()
                .find_map(|l| {
                    l.split_once(':')
                        .filter(|(k, _)| k.eq_ignore_ascii_case("Content-Length"))
                        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            let mut body = raw[sep + 4..].to_vec();
            while body.len() < cl {
                let n = sock.read(&mut tmp).unwrap();
                assert!(n > 0);
                body.extend_from_slice(&tmp[..n]);
            }
            handle_mock_serve_bridge_step(idx, head, &body, &mut sock);
        }
    })
}

#[test]
fn serve_agent_answers_fall_back_to_gateway_bridge_without_local_herdr() {
    use serde_json::Value;
    use spawn_core::tui::TerminalAddress;
    use crate::serve::attach::GatewayBridgeClient;
    use crate::serve::{
        AuthPrincipal, agent_action_checked_bytes_with_bridge, agent_list_answer_with_bridge,
        agent_snapshot_answer_with_bridge,
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let mock = spawn_mock_serve_bridge_admin(listener);

    let bridge = GatewayBridgeClient::from_config(crate::config::GatewayAdminBridgeConfig {
        url: format!("http://{addr}"),
        token: crate::config::SecretString::new("serve-remote-bridge-test-token-0123456"),
    })
    .unwrap();
    let nonexistent = PathBuf::from("/nonexistent-spawn-hc-socket.sock");
    let disc = spawn_host::HerdrDiscoveryEnv::default();

    let listed = agent_list_answer_with_bridge("", &AuthPrincipal::LocalOwner, Some(&nonexistent), &disc, Some(&bridge)).unwrap();
    assert_eq!(listed.status, 200);
    let listed_json: Value = serde_json::from_str(&listed.body).unwrap();
    assert_eq!(listed_json["count"], 1);
    assert_eq!(listed_json["agents"][0]["address"], "orb/t1");

    let addr_t1 = TerminalAddress::parse("orb/t1").unwrap();
    assert_eq!(agent_snapshot_answer_with_bridge(&addr_t1, &AuthPrincipal::LocalOwner, Some(&nonexistent), &disc, Some(&bridge)).unwrap().status, 200);
    let addr_ext = TerminalAddress::parse("orb/ext1").unwrap();
    let denied = agent_snapshot_answer_with_bridge(
        &addr_ext,
        &AuthPrincipal::ReadOnlyViewer { expires_at_ms: i64::MAX },
        Some(&nonexistent),
        &disc,
        Some(&bridge),
    )
    .unwrap_err();
    assert_eq!(denied.0, 403);

    let (act_status, act_body) = agent_action_checked_bytes_with_bridge(
        br#"{"action":"interrupt"}"#, &addr_t1, Some(&nonexistent), &disc, Some(&bridge),
    )
    .unwrap();
    assert_eq!(act_status, 200);
    assert_eq!(act_body["outcome_kind"], "interrupted");
    mock.join().unwrap();
}

fn spawn_drop_on_send_uds(
    sock_path: &std::path::Path,
    stop: Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<()> {
    use std::io::{BufRead as _, Write as _};
    use std::sync::atomic::Ordering;
    let uds = std::os::unix::net::UnixListener::bind(sock_path).unwrap();
    uds.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        let mut sends = 0usize;
        while !stop.load(Ordering::Relaxed) {
            let mut stream = match uds.accept() {
                Ok((s, _)) => s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Err(_) => break,
            };
            let _ = stream.set_nonblocking(false);
            let mut line = String::new();
            if std::io::BufReader::new(&stream).read_line(&mut line).is_err() || line.is_empty() {
                break;
            }
            let req: serde_json::Value = serde_json::from_str(&line).unwrap();
            match req["method"].as_str().unwrap_or_default() {
                "terminal.get" => {
                    let resp = json!({
                        "jsonrpc": "2.0", "id": req["id"],
                        "result": { "address": "orb/t1", "status": { "state": "idle" }, "labels": {}, "turn": 1 }
                    });
                    let _ = stream.write_all(format!("{resp}\n").as_bytes());
                }
                "terminal.send" => {
                    sends += 1;
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                    drop(stream);
                    if sends >= 2 {
                        break;
                    }
                }
                other => panic!("unexpected rpc method: {other}"),
            }
        }
    })
}

fn spawn_counting_bridge(
    listener: std::net::TcpListener,
    hits: Arc<std::sync::atomic::AtomicUsize>,
    stop: Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<()> {
    use std::sync::atomic::Ordering;
    std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((sock, _)) => {
                    hits.fetch_add(1, Ordering::SeqCst);
                    drop(sock);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    })
}

#[test]
fn serve_agent_action_does_not_fall_back_after_local_herdr_write_error() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use spawn_core::tui::{SendPolicy, TerminalAddress, TuiAction};
    use crate::serve::agent_action_checked_bytes_with_bridge;
    use crate::serve::attach::GatewayBridgeClient;

    let base_tmp = if std::env::temp_dir().as_os_str().len() > 64 {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    let dir = base_tmp.join(format!("sndw-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let herdr_dir = dir.join("herdr-core");
    std::fs::create_dir_all(&herdr_dir).unwrap();
    let mock_sock = herdr_dir.join("default.sock");
    let stop_uds = Arc::new(AtomicBool::new(false));
    let uds_thread = spawn_drop_on_send_uds(&mock_sock, Arc::clone(&stop_uds));

    let bridge_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    bridge_listener.set_nonblocking(true).unwrap();
    let bridge_addr = bridge_listener.local_addr().unwrap();
    let bridge_hits = Arc::new(AtomicUsize::new(0));
    let stop_bridge = Arc::new(AtomicBool::new(false));
    let bridge_thread = spawn_counting_bridge(bridge_listener, Arc::clone(&bridge_hits), Arc::clone(&stop_bridge));

    let bridge = GatewayBridgeClient::from_config(crate::config::GatewayAdminBridgeConfig {
        url: format!("http://{bridge_addr}"),
        token: crate::config::SecretString::new("serve-no-double-write-token-012345"),
    })
    .unwrap();
    let raw_action = serde_json::to_vec(&TuiAction::SendText {
        text: "double-check".to_string(),
        policy: SendPolicy::ForceEvenIfBlocked {},
        wait_timeout_ms: None,
    })
    .unwrap();
    let addr = TerminalAddress::parse("orb/t1").unwrap();

    let (st1, _) = agent_action_checked_bytes_with_bridge(
        &raw_action, &addr, Some(&mock_sock), &spawn_host::HerdrDiscoveryEnv::default(), Some(&bridge),
    )
    .unwrap_err();
    assert_eq!(st1, 503);

    let disc_dir = spawn_host::HerdrDiscoveryEnv { hc_socket: None, xdg_runtime_dir: Some(dir.clone()) };
    let (st2, _) = agent_action_checked_bytes_with_bridge(&raw_action, &addr, None, &disc_dir, Some(&bridge)).unwrap_err();
    assert_eq!(st2, 503);
    assert_eq!(bridge_hits.load(Ordering::SeqCst), 0);

    stop_bridge.store(true, Ordering::Relaxed);
    stop_uds.store(true, Ordering::Relaxed);
    bridge_thread.join().unwrap();
    uds_thread.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
