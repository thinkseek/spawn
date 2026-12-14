#[test]
fn auth_proc_open_networks_and_token_guards_matrix() {
    #[cfg(target_endian = "little")]
    {
        let sockets = proc_sockets(TCP);
        assert_eq!(sockets.len(), 4);
        assert_eq!(sockets[1].uid, 1001);
        let tables = [TCP.to_string(), TCP6.to_string()];
        assert_eq!(peer_uid(address("127.0.0.1:54321"), 8787, &tables), Some(1001));
        assert_eq!(peer_uid(address("[::ffff:127.0.0.1]:54324"), 8787, &tables), Some(1000));
        assert_eq!(peer_uid(address("127.0.0.1:54321"), 9999, &tables), None);
    }

    assert!(open_networks(None).unwrap().is_empty());
    let open = open_networks(Some("192.168.31.0/24, 100.64.0.0/10, fd00::/8, 10.0.0.5")).unwrap();
    assert_eq!(open.len(), 4);
    for bad in ["192.168.31.0/33", "intranet", "0.0.0.0/0", "::/0"] {
        assert!(open_networks(Some(bad)).is_err(), "{bad}");
    }

    let lan_peer = Some(address("192.168.31.50:51234"));
    assert!(open_network_request(lan_peer, Some("192.168.31.112:8787"), None, Some(8787), &open));
    assert!(!open_network_request(
        Some(address("192.168.32.50:51234")),
        Some("192.168.31.112:8787"),
        None,
        Some(8787),
        &open
    ));

    let hosts = server_hosts("127.0.0.1:8787", 8787);
    assert!(is_loopback("127.0.0.1:1234"));
    assert!(!is_loopback("10.0.0.1:1234"));
    assert!(same_origin(Some("127.0.0.1:8787"), Some("http://127.0.0.1:8787")));
    assert!(!same_origin(Some("127.0.0.1:8787"), Some("http://evil.example:8787")));
    assert!(tokenless_request(Some("127.0.0.1:8787"), None, &hosts));
    assert!(!tokenless_request(Some("evil.example:8787"), None, &hosts));
    assert!(access_token("127.0.0.1:8787", None).is_ok());
    assert!(access_token("0.0.0.0:8787", None).is_err());
    assert!(access_token("127.0.0.1:8787", Some("bad\r\ntoken".into())).is_err());
    assert!(!local_exemption(false, Some(address("127.0.0.1:1")), Some(1000), Some(1000)));
    assert!(local_exemption(true, Some(address("127.0.0.1:1")), Some(1000), Some(1000)));
    assert!(!local_exemption(true, Some(address("127.0.0.1:1")), Some(1001), Some(1000)));
    assert!(owner_uid().is_some());

    assert_eq!(super::serve_token_with(None, Some("env-secret".into())).unwrap().as_deref(), Some("env-secret"));
    let ctx = super::MasterContext::Feature { id: "cap-1".into(), title: Some("Cap".into()) };
    assert!(!ctx.prefix().is_empty());
}

#[test]
fn http_write_guards_validation_and_backlog_prompt() {
    let dir = std::env::temp_dir().join(format!("spawn-serve-bl-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let prompt = format!("Make gate fast.\n{}", "Line.\n".repeat(40));
    std::fs::write(
        dir.join("004.json"),
        json!({"id": 4, "title": "Fast", "prompt": prompt}).to_string(),
    )
    .unwrap();
    let missions = json!([{"id": 7, "objectives": {"backlog": dir.to_str()}}]);
    let ans = objective_prompt(&missions, &json!({}), 7, 4).unwrap();
    assert_eq!(ans["prompt"], json!(prompt));
    assert!(objective_prompt(&missions, &json!({}), 7, 5).is_err());
    for bad in ["", "7", "x/4", "7/4/1"] {
        assert!(rsi_objective(bad).unwrap_err().starts_with(BAD_REQUEST));
    }
    let _ = std::fs::remove_dir_all(&dir);

    assert!(is_json(Some("application/json; charset=utf-8")));
    assert!(!is_json(Some("text/plain")));
    assert!(typed_text(Some("hello".into())).is_ok());
    assert!(typed_text(Some("   ".into())).is_err());
    assert!(typed_text(Some("a".repeat(MAX_INPUT_TEXT + 1))).is_err());

    let input_path = "/api/sessions/session_supervisor/input";
    assert_eq!(
        exchange(Some("sec"), "", None, &format!("GET {input_path} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nAuthorization: Bearer sec\r\nConnection: close\r\n\r\n")).status,
        405
    );
    let p = |tok: Option<&'static str>, path: &str, extra: &str, body: &str| {
        post(tok, "", None, path, &format!("Host: 127.0.0.1:PORT\r\n{extra}"), body)
    };
    assert_eq!(p(Some("sec"), input_path, "", r#"{"text":"hi","key":"k1"}"#).status, 401);
    assert_eq!(p(None, input_path, "Origin: http://evil.example\r\n", r#"{"text":"hi","key":"k1"}"#).status, 403);
    assert_eq!(p(Some("sec"), input_path, "Authorization: Bearer sec\r\n", r#"{"text":"hi","key":"k1"}"#).status, 415);
    let j = "Authorization: Bearer sec\r\nContent-Type: application/json\r\n";
    assert_eq!(p(Some("sec"), input_path, j, r#"{"text":"hi","key":"k1","extra":1}"#).status, 400);
    assert_eq!(p(Some("sec"), input_path, j, &"x".repeat(MAX_INPUT_BODY + 1)).status, 413);
    assert_eq!(p(Some("sec"), "/api/sessions/session_supervisor/key", j, r#"{"key":"bad","key_id":"k1"}"#).status, 400);
    assert_eq!(p(Some("sec"), "/api/missions/7/resume", j, r#"{"halt":"x"}"#).status, 400);
    assert_eq!(p(None, "/api/master/message", "Origin: http://evil.example\r\n", r#"{"text":"hi","key":"k1"}"#).status, 403);
}

#[test]
fn human_input_key_and_master_message_reach_test_schema_once() {
    in_test_schema(|owner, store| {
        execution_starts(store);
        let pools = super::ipc::ServePools::from_serve_env(
            Some(owner),
            None,
            super::ipc::PoolConfig::default(),
        )
        .unwrap()
        .unwrap();
        let live = LiveQueuedServer::start(|shared| {
            shared.token = Some("write-secret".into());
            shared.pools = Ok(Some(Arc::clone(&pools)));
        });
        let hdr = "Authorization: Bearer write-secret\r\nContent-Type: application/json\r\n";
        let a1 = raw_method(
            live.port,
            "POST",
            "/api/sessions/session_supervisor/input",
            hdr,
            r#"{"text":"status please","key":"k-in-1"}"#,
        );
        assert_eq!(a1.status, 202, "{a1:?}");
        let a2 = raw_method(
            live.port,
            "POST",
            "/api/sessions/session_supervisor/input",
            hdr,
            r#"{"text":"status please","key":"k-in-1"}"#,
        );
        assert_eq!(a2.status, 202, "{a2:?}");
        assert_eq!(a1.body["command_id"], a2.body["command_id"]);

        let k1 = raw_method(
            live.port,
            "POST",
            "/api/sessions/session_supervisor/key",
            hdr,
            r#"{"name":"1","key":"k-key-1"}"#,
        );
        assert_eq!(k1.status, 202, "{k1:?}");

        let m1 = raw_method(
            live.port,
            "POST",
            "/api/master/message",
            hdr,
            r#"{"text":"check queue","key":"k-m-1"}"#,
        );
        assert_eq!(m1.status, 202, "{m1:?}");
    });
}
