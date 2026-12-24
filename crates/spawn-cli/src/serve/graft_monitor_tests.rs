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

#[test]
fn graft_monitor_desired_alerts_and_staged_fields() {
    let dir = std::env::temp_dir().join(format!(
        "spawn-gm-alerts-{}-{}",
        std::process::id(),
        now_ms()
    ));
    let _ = fs::create_dir_all(&dir);
    let now = 1_798_100_000_000_i64;

    // 1. Fresh healthy host with >24 extra fields (obs_checked, pr_verify_ok, dp_repos_mib) survives ingest.
    let mut s_ok = sample("n252", now - 60_000, 32.0);
    s_ok.extra.insert("obs_checked".into(), json!(9));
    s_ok.extra.insert("obs_drift_count".into(), json!(0));
    s_ok.extra.insert("pr_verify_ok".into(), json!(true));
    s_ok.extra.insert("dp_repos_mib".into(), json!(412.5));
    ingest_sample_into(&dir, s_ok, now).unwrap();

    // 2. Stale host + host with active watchdog alerts (`graft_obs_drift`, `graft_pr_verify_unhealthy`).
    let mut s_bad = sample("desktop", now - 1_200_000, 48.0);
    s_bad.alerts = vec!["graft_obs_drift".into(), "graft_pr_verify_unhealthy".into()];
    ingest_sample_into(&dir, s_bad, now).unwrap();

    let expected = vec![
        "n252".to_string(),
        "desktop".to_string(),
        "mac24".to_string(),
    ];
    let desired = crate::alerts::desired_graft_monitor_alerts(&dir, now, &expected);
    let keys: Vec<&str> = desired.iter().map(|(k, _, _, _)| k.as_str()).collect();
    assert!(keys.contains(&"graft_watchdog_stale:desktop"), "{keys:?}");
    assert!(keys.contains(&"graft_host_alert:desktop"), "{keys:?}");
    assert!(keys.contains(&"graft_watchdog_stale:mac24"), "{keys:?}");
    assert!(!keys.iter().any(|k| k.ends_with(":n252")), "{keys:?}");

    // 3. map_live_repo surfaces staged_oid and staged_at alongside last_synced_oid.
    let mapped = map_live_repo(&json!({
        "repo": "thinkseek/spawn", "mode": "primary", "open_changes": 1,
        "peer": {
            "state": {"kind": "pending_push"}, "relation": {"kind": "local_ahead"},
            "consecutive_failures": 0, "last_synced_oid": "aaaa1111",
            "staged_oid": "bbbb2222", "staged_at": "2026-12-24T01:00:00Z", "last_error": "",
        }
    }));
    assert_eq!(mapped["staged_oid"], "bbbb2222");
    assert_eq!(mapped["staged_at"], "2026-12-24T01:00:00Z");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sync_graft_monitor_alerts_clears_legacy_and_refires_in_pg() {
    if crate::config::env_value("SPAWN_TEST_DATABASE_URL").is_none() {
        return;
    }
    let schema = spawn_postgres::testing::TestSchema::new("graft_mon_alert_clear");
    let store = schema.store();
    let dir = std::env::temp_dir().join(format!("spawn-gm-pg-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::create_dir_all(&dir);
    let expected = vec!["desktop".to_string()];
    let t0 = 1_798_200_000_000_i64;

    // Seed a legacy non-timestamped open alert (the exact shape stuck in prod before this fix).
    store
        .alert_record(&json!({
            "type": "alert.fired", "key": "graft_host_alert:desktop",
            "kind": "graft_host_alert", "subject": "desktop",
            "evidence": {"source": "graft_monitor"}, "text": "legacy stuck", "notice": false,
        }))
        .unwrap();

    // 1. Clean sample clears the legacy alert (alert.cleared carries `subject`).
    ingest_sample_into(&dir, sample("desktop", t0, 42.0), t0).unwrap();
    crate::alerts::sync_graft_monitor_alerts_in(&store, &dir, t0, &expected);
    let open = store
        .open_alert_rows_of(&["graft_host_alert", "graft_watchdog_stale"])
        .unwrap();
    assert!(open.is_empty(), "legacy alert should clear: {open:?}");

    // 2. Subsequent unhealthy sample fires a fresh episode without colliding with the legacy key.
    let t1 = t0 + 60_000;
    let mut bad = sample("desktop", t1, 45.0);
    bad.alerts = vec!["graft_unhealthy_peers".into()];
    ingest_sample_into(&dir, bad, t1).unwrap();
    crate::alerts::sync_graft_monitor_alerts_in(&store, &dir, t1, &expected);
    let open = store.open_alert_rows_of(&["graft_host_alert"]).unwrap();
    assert_eq!(open.len(), 1, "{open:?}");
    let first_key = open[0]["key"].as_str().unwrap().to_string();
    assert_eq!(first_key, format!("graft_host_alert:desktop:{t1}"));

    // 3. Recovery clears episode 1, and a second outage refires episode 2 with a distinct key.
    let t2 = t1 + 60_000;
    ingest_sample_into(&dir, sample("desktop", t2, 41.0), t2).unwrap();
    crate::alerts::sync_graft_monitor_alerts_in(&store, &dir, t2, &expected);
    assert!(
        store
            .open_alert_rows_of(&["graft_host_alert"])
            .unwrap()
            .is_empty()
    );

    let t3 = t2 + 60_000;
    let mut bad2 = sample("desktop", t3, 46.0);
    bad2.alerts = vec!["graft_obs_drift".into()];
    ingest_sample_into(&dir, bad2, t3).unwrap();
    crate::alerts::sync_graft_monitor_alerts_in(&store, &dir, t3, &expected);
    let open = store.open_alert_rows_of(&["graft_host_alert"]).unwrap();
    assert_eq!(open.len(), 1, "{open:?}");
    assert_ne!(open[0]["key"].as_str().unwrap(), first_key);
    assert_eq!(open[0]["key"], format!("graft_host_alert:desktop:{t3}"));

    let _ = fs::remove_dir_all(&dir);
}
