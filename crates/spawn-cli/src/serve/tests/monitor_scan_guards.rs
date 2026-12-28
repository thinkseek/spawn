#[test]
fn graft_monitor_cookie_ingest_requires_mutation_authorization() {
    let devices = Arc::new(super::device_auth::TestDeviceStore::new());
    let live = LiveQueuedServer::start(|shared| {
        shared.token = Some("monitor-master-secret".into());
        shared.test_devices = Some(Arc::clone(&devices));
    });
    let bind = raw_method(
        live.port,
        "POST",
        "/api/auth/device/bind",
        &format!(
            "Origin: https://127.0.0.1:{}\r\nAuthorization: Bearer monitor-master-secret\r\nX-Forwarded-Proto: https\r\nContent-Type: application/json\r\n",
            live.port
        ),
        r#"{"label":"MonitorTest"}"#,
    );
    assert_eq!(bind.status, 201, "{bind:?}");
    let raw_tok = bind
        .head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if !name.eq_ignore_ascii_case("set-cookie") {
                return None;
            }
            value
                .trim()
                .strip_prefix("spawn_device_token=")?
                .split(';')
                .next()
                .map(str::to_string)
        })
        .expect("Set-Cookie spawn_device_token");
    let host = format!("mon-csrf-{}", std::process::id());
    let body = json!({"host": host, "at_ms": 1_798_000_000_000_i64}).to_string();
    let file = crate::alerts::graft_monitor_dir().join(format!("{host}.jsonl"));
    let _ = std::fs::remove_file(&file);

    let cross_origin = raw_method(
        live.port,
        "POST",
        "/api/graft/monitor",
        &format!("Cookie: spawn_device_token={raw_tok}\r\nOrigin: http://evil.example\r\nContent-Type: application/json\r\n"),
        &body,
    );
    assert_eq!(cross_origin.status, 403, "{cross_origin:?}");
    assert!(!file.exists(), "refused ingest must not create a host file");

    let expected_mismatch = raw_method(
        live.port,
        "POST",
        "/api/graft/monitor",
        &format!(
            "Cookie: spawn_device_token={raw_tok}\r\nOrigin: http://127.0.0.1:{}\r\nX-Spawn-Expected-Principal: someone-else\r\nContent-Type: application/json\r\n",
            live.port
        ),
        &body,
    );
    assert_eq!(expected_mismatch.status, 403, "{expected_mismatch:?}");
    assert!(!file.exists(), "refused ingest must not create a host file");
}

#[test]
fn feature_scan_post_uses_full_mutation_authorization() {
    let live = LiveQueuedServer::start(|shared| {
        shared.token = Some("scan-master-secret".into());
    });
    let answer = raw_method(
        live.port,
        "POST",
        "/api/features/scan",
        "Authorization: Bearer scan-master-secret\r\nX-Spawn-Expected-Principal: someone-else\r\n",
        "",
    );
    assert_eq!(answer.status, 403, "{answer:?}");
    assert!(
        answer.body["error"]
            .as_str()
            .is_some_and(|e| e.contains("authorization changed")),
        "{answer:?}"
    );
}
