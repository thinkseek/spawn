#[test]
fn listener_retry_drain_backoff_and_static_asset_cache() {
    let mut served = Vec::new();
    let mut listens = 0;
    let err = keep_listening(
        1u32,
        "127.0.0.1:9",
        |l: &u32| {
            served.push(*l);
            super::Stopped::Failed(std::io::Error::other("accept failed"))
        },
        |_addr: &str| {
            listens += 1;
            if listens == 1 { Ok(Some(2u32)) } else { Err("in use".into()) }
        },
        |_stops| false,
    )
    .unwrap_err();
    assert_eq!(served, vec![1, 2]);
    assert_eq!(listens, 6);
    assert!(err.contains("(5 tries)"));

    let drain = Arc::new(super::drain::Drain::new());
    drain.begin(None);
    let ok = keep_listening(
        1u32,
        "127.0.0.1:9",
        |_| super::Stopped::Failed(std::io::Error::other("accept failed")),
        |_| Ok(Some(2u32)),
        |s| drain.wait_asked(listen_again_pause(s.max(6))),
    );
    assert_eq!(ok, Ok(0));
    assert_eq!(
        [1, 2, 3, 5, 6, 40].map(|s| listen_again_pause(s).as_millis()),
        [200, 400, 800, 3200, 5000, 5000]
    );

    assert_eq!(content_type("app.js"), "text/javascript; charset=utf-8");
    assert_eq!(content_type("a.css"), "text/css; charset=utf-8");
    assert_eq!(super::pwa::ASSETS.len(), 3);
    assert!(super::pwa::asset("/manifest.webmanifest").is_some());
    assert!(super::auth_token::constant_time_eq(b"abc", b"abc"));
    assert!(!super::auth_token::constant_time_eq(b"abc", b"abd"));
    assert_eq!(log_window("after=10&limit=99999").unwrap(), (LogStart::After(10), MAX_LIMIT));
    assert_eq!(log_window("").unwrap(), (LogStart::After(0), DEFAULT_LIMIT));

    let dir = std::env::temp_dir().join(format!("spawn-static-cache-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("index.html");
    std::fs::write(&file, "<h1>v1</h1>").unwrap();
    let cache = std::sync::Mutex::new(super::StaticAssetCache::new(
        16,
        super::STATIC_CACHE_MAX_ENTRY_BYTES,
        super::STATIC_CACHE_MAX_TOTAL_BYTES,
    ));
    let a1 = super::load_static_asset(file.clone(), true, &cache).unwrap();
    let a2 = super::load_static_asset(file.clone(), true, &cache).unwrap();
    assert_eq!(a1.etag, a2.etag);
    std::fs::write(&file, "<h1>v2-updated</h1>").unwrap();
    let a3 = super::load_static_asset(file.clone(), true, &cache).unwrap();
    assert_ne!(a1.etag, a3.etag);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn slots_stream_limits_mission_paths_nodes_and_serve_loop() {
    let slots = Slots::new(2);
    assert_eq!(slots.limits(), (2, None));
    let s1 = Slots::take(&slots).unwrap();
    let s2 = Slots::take(&slots).unwrap();
    assert!(Slots::take(&slots).is_none());
    drop((s1, s2));

    let per_peer = Slots::counting_loopback(4, 1);
    let ip: std::net::IpAddr = "127.0.0.1".parse().unwrap();
    let g1 = Slots::take_from(&per_peer, Some(ip)).unwrap();
    assert_eq!(Slots::take_from(&per_peer, Some(ip)).err(), Some(super::Busy::Peer));
    drop(g1);

    let web = std::env::temp_dir().join(format!("spawn-serve-loop-{}", std::process::id()));
    std::fs::create_dir_all(&web).unwrap();
    std::fs::write(web.join("index.html"), "<!doctype html><title>ok</title>").unwrap();
    let server = Arc::new(BoundServer::bind("127.0.0.1:0").unwrap());
    let port = server.address().port();
    let mut shared = test_shared(&server);
    shared.web = web.clone();
    let shared = Arc::new(shared);
    let (req_slots, sse_slots) = (Slots::new(4), Slots::new(stream::SSE_SLOTS));
    let srv_t = Arc::clone(&server);
    let handle_t = std::thread::spawn(move || {
        serve_requests(&srv_t, &shared, &req_slots, &sse_slots);
    });
    let resp = send_raw_http_text(
        port,
        "GET / HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nConnection: close\r\n\r\n",
        Some(Duration::from_secs(3)),
    );
    server.unblock();
    handle_t.join().unwrap();
    assert!(resp.starts_with("HTTP/1.1 200") && resp.contains("Referrer-Policy: no-referrer"), "{resp}");
    let _ = std::fs::remove_dir_all(&web);

    let raw_nodes = json!([{
        "name": "n1", "ssh": "ssh://secret", "endpoint": "https://secret",
        "note": "private", "pubkey": "pk"
    }]);
    let pub_nodes = public_nodes(raw_nodes);
    let obj = pub_nodes[0].as_object().unwrap();
    for secret in ["ssh", "endpoint", "note", "pubkey"] {
        assert!(!obj.contains_key(secret), "leaked {secret}");
    }

    assert_eq!(mission_query("mission=7"), Some("7"));
    assert_eq!(mission_query(""), None);
    let empty_missions = json!([]);
    assert!(mission_feature_paths(&empty_missions, 7).is_err());
    assert!(feature_paths("mission=999999").is_err());
    assert!(coverage_projects(&empty_missions)["projects"].as_array().unwrap().is_empty());

    let dir = std::env::temp_dir().join(format!("spawn-ro-reg-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/a.rs"), "").unwrap();
    let reg = dir.join("missing.json");
    assert!(coverage_registry_checked(&reg, 1).is_err());
    let ro = feature_associate_at(&dir, &reg, br#"{"path":"src/a.rs","features":["f1"]}"#);
    assert!(matches!(ro, Err(FeatureAssociateRefusal::Plain(_) | FeatureAssociateRefusal::Structured(_))));
    let _ = std::fs::remove_dir_all(&dir);
}
