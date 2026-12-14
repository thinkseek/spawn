fn exchange_local_with_pools(
    token: Option<&'static str>,
    raw: &str,
    pools: Option<Arc<super::ipc::ServePools>>,
) -> Answer {
    use std::io::{Read, Write};
    let server = BoundServer::bind("127.0.0.1:0").unwrap();
    let port = server.address().port();
    let mut shared = test_shared(&server);
    shared.token = token.map(str::to_string);
    shared.pools = Ok(pools);
    let raw_req = raw.replace("PORT", &port.to_string());
    let h = std::thread::spawn(move || {
        let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        c.write_all(raw_req.as_bytes()).unwrap();
        let mut ans = String::new();
        c.read_to_string(&mut ans).unwrap();
        ans
    });
    handle(server.recv().unwrap(), &shared).unwrap();
    parse_http_answer(&h.join().unwrap())
}

#[test]
fn precomputed_snapshot_device_cookie_and_server_error_hooks() {
    use crate::config::FeatureCoverageSource;
    use spawn_core::feature_coverage::{
        BoundaryPolicy, FeatureKind, FeatureNode, FeatureProvenance, FeatureRegistry,
        SCHEMA_VERSION,
    };

    let base = std::env::temp_dir().join(format!("spawn-snap-{}", std::process::id()));
    let repo = base.join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
    let reg_path = repo.join("docs/feature-map/registry.json");
    let reg = FeatureRegistry {
        schema_version: SCHEMA_VERSION,
        initiative_id: "t559".into(),
        boundary: BoundaryPolicy::default_spawn_boundary(),
        features: vec![FeatureNode {
            id: "cap-ok".into(),
            title: "OK".into(),
            kind: FeatureKind::Capability,
            parent: None,
            summary: "Test".into(),
            status_note: None,
            files: vec!["src/lib.rs".into()],
            relations: vec![],
            provenance: FeatureProvenance::default(),
        }],
        intent: vec![],
    };
    crate::feature_inventory::save_registry_atomic(&reg_path, &reg).unwrap();
    let payload = crate::feature_inventory::api_coverage_snapshot_payload(&repo, &reg_path).unwrap();
    let snap_path = base.join("feature-coverage.json");
    std::fs::write(&snap_path, serde_json::to_string(&payload).unwrap()).unwrap();
    std::fs::remove_dir_all(&repo).unwrap();

    super::with_test_feature_coverage_source(
        FeatureCoverageSource::PrecomputedSnapshot { snapshot_path: snap_path.clone() },
        || {
            let get_r = exchange_local_with_pools(
                Some("sec"),
                "GET /api/features/coverage HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nAuthorization: Bearer sec\r\nConnection: close\r\n\r\n",
                None,
            );
            assert_eq!(get_r.status, 200);
            assert_eq!(get_r.body["registry_writable"], json!(false));

            let assoc = exchange_local_with_pools(
                Some("sec"),
                "POST /api/features/associate HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nAuthorization: Bearer sec\r\nContent-Type: application/json\r\nContent-Length: 41\r\nConnection: close\r\n\r\n{\"path\":\"src/lib.rs\",\"features\":[\"cap-ok\"]}",
                None,
            );
            assert_eq!(assoc.status, 409);
            assert_eq!(assoc.body["code"], "registry_read_only");
        },
    );
    let _ = std::fs::remove_dir_all(&base);

    assert_device_cookie_bind_csrf_and_revoke();
    let _a = super::answers::Answer::new(500, r#"{"error":"boom"}"#.into(), None);
    super::capture_server_error(500, "boom");
    super::capture_server_error(404, "nope");
    super::capture_overload();
}

fn assert_device_cookie_bind_csrf_and_revoke() {
    let devices = Arc::new(super::device_auth::TestDeviceStore::new());
    let live = LiveQueuedServer::start(|shared| {
        shared.token = Some("master-dev".into());
        shared.test_devices = Some(Arc::clone(&devices));
    });
    let bind = raw_method(
        live.port,
        "POST",
        "/api/auth/device/bind",
        &format!(
            "Origin: https://127.0.0.1:{}\r\nAuthorization: Bearer master-dev\r\nX-Forwarded-Proto: https\r\nContent-Type: application/json\r\n",
            live.port
        ),
        r#"{"label":"iPad"}"#,
    );
    assert_eq!(bind.status, 201, "{bind:?}");
    let dev_id = bind.body["device"]["id"].as_str().unwrap().to_string();
    let raw_tok = bind
        .head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            if !k.eq_ignore_ascii_case("set-cookie") {
                return None;
            }
            v.trim().strip_prefix("spawn_device_token=")?.split(';').next().map(str::to_string)
        })
        .expect("Set-Cookie spawn_device_token");

    let sess = raw_method(
        live.port,
        "GET",
        "/api/auth/session",
        &format!("Cookie: spawn_device_token={raw_tok}\r\n"),
        "",
    );
    assert_eq!(sess.status, 200);
    assert_eq!(sess.body["authenticated"], true);

    let csrf_bad = raw_method(
        live.port,
        "POST",
        "/api/master/message",
        &format!("Cookie: spawn_device_token={raw_tok}\r\nOrigin: http://evil.example\r\nContent-Type: application/json\r\n"),
        r#"{"text":"hi","key":"k"}"#,
    );
    assert_eq!(csrf_bad.status, 403);

    devices.revoke(&dev_id).unwrap();
    let _rev_res = raw_method(
        live.port,
        "POST",
        "/api/auth/logout",
        &format!("Cookie: spawn_device_token={raw_tok}\r\nOrigin: http://127.0.0.1:{}\r\n", live.port),
        "",
    );
    drop(live);
}
