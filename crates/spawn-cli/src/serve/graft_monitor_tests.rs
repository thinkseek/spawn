use super::*;

fn sample(host: &str, at_ms: i64, rss_mib: f64) -> WatchdogSample {
    let mut extra = Map::new();
    extra.insert("nrestarts".into(), json!(0));
    extra.insert("rss_anon_mib".into(), json!(rss_mib - 5.0));
    extra.insert("cpu_s".into(), json!(4.5));
    extra.insert("cp_state_mib".into(), json!(3.1));
    extra.insert("health_ms".into(), json!(1.5));
    extra.insert("repos".into(), json!(9));
    extra.insert("public_ok".into(), json!(true));
    extra.insert("public_304".into(), json!(true));
    extra.insert("guardian_live".into(), json!(true));
    WatchdogSample {
        host: host.into(),
        ts: "2026-12-22T15:30:00Z".into(),
        at_ms,
        commit: "0efd521623c0".into(),
        active: true,
        health_ok: true,
        rss_mib,
        metrics_ms: 0.8,
        unhealthy_peers: Vec::new(),
        l1_actions: Vec::new(),
        alerts: Vec::new(),
        extra,
    }
}

#[test]
fn graft_monitor_ingest_and_payload_assembly() {
    let dir =
        std::env::temp_dir().join(format!("spawn-gm-test-{}-{}", std::process::id(), now_ms()));
    let _ = fs::create_dir_all(&dir);
    assert!(ingest_sample_into(&dir, sample("../evil", 1_000, 30.0), 1_000).is_err());
    assert!(ingest_sample_into(&dir, sample("", 1_000, 30.0), 1_000).is_err());

    let parsed: WatchdogSample = serde_json::from_value(json!({
        "host": "n252", "ts": "2026-12-22T15:35:00Z", "at_ms": 1_798_000_000_000_i64,
        "commit": "0efd521623c0", "active": true, "health_ok": true, "rss_mib": 27.5,
        "public_ok": true, "public_304": true, "guardian_live": true, "guardian_cwd_deleted": false
    }))
    .unwrap();
    assert_eq!(parsed.extra.get("public_ok"), Some(&json!(true)));
    assert_eq!(parsed.extra.get("guardian_live"), Some(&json!(true)));

    let now = 1_798_000_000_000;
    assert_eq!(
        ingest_sample_into(&dir, sample("n252", now - 300_000, 25.0), now).unwrap(),
        1
    );
    assert_eq!(
        ingest_sample_into(&dir, sample("n252", now - 60_000, 30.4), now).unwrap(),
        2
    );
    assert_eq!(
        ingest_sample_into(&dir, sample("desktop", now - 30_000, 29.8), now).unwrap(),
        1
    );

    let payload = build_monitor_payload(&dir, "window=24h", now, None, false).unwrap();
    assert_eq!(payload["summary"]["status"], "healthy");
    assert_eq!(payload["summary"]["hosts_total"], 2);
    assert_eq!(payload["summary"]["hosts_healthy"], 2);
    assert_eq!(payload["hosts"][0]["latest"]["public_ok"], true);
    assert!(parse_window("window=bogus").is_err());
    assert_eq!(parse_window("").unwrap().0, "24h");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn graft_monitor_redaction_byte_cap_and_token_file() {
    let dir =
        std::env::temp_dir().join(format!("spawn-gm-sec-{}-{}", std::process::id(), now_ms()));
    let _ = fs::create_dir_all(&dir);
    let repo = map_live_repo(&json!({
        "repo": "thinkseek/spawn", "mode": "primary", "open_changes": 0,
        "peer": {
            "state": {"kind": "errored"}, "relation": {"kind": "diverged"}, "consecutive_failures": 2,
            "last_synced_oid": "abc123",
            "last_error": "push failed: https://x-access-token:ghp_secretValue123456@github.com/thinkseek/spawn.git",
        }
    }));
    assert!(
        !repo["last_error"]
            .as_str()
            .unwrap()
            .contains("ghp_secretValue123456")
    );

    let g = map_guardian_entry(
        "desktop",
        "active",
        Some(1_798_000_000_000),
        true,
        Some(&json!({
            "state": "degraded", "engine": "codex", "model": "gpt-6.3", "terminal_local": "t9", "restarts": 1,
            "activity": "Authorization: Bearer super_secret_token_999",
            "error": "https://user:pass12345@example.com/hook failed",
        })),
    );
    assert!(
        !g["activity"]
            .as_str()
            .unwrap()
            .contains("super_secret_token_999")
    );
    assert!(!g["error"].as_str().unwrap().contains("pass12345"));

    let mut lines = vec!["a".repeat(50), "b".repeat(50), "c".repeat(50)];
    trim_history_lines(&mut lines, 10, 110);
    assert_eq!(lines, vec!["b".repeat(50), "c".repeat(50)]);

    let tok_path = dir.join("ingest.token");
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tok_path)
        .unwrap();
    writeln!(f, "0123456789abcdef0123456789abcdef").unwrap();
    drop(f);
    assert_eq!(
        read_token_file(INGEST_TOKEN_FILE_ENV, &tok_path)
            .unwrap()
            .as_str(),
        "0123456789abcdef0123456789abcdef"
    );
    let _ = fs::remove_dir_all(&dir);
}
