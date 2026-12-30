use super::*;
use std::os::unix::fs::PermissionsExt as _;

fn private_dir(dir: &Path) {
    let _ = fs::create_dir_all(dir);
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
}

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
        repo: None,
        peer: None,
        local_oid: None,
        peer_oid: None,
        reason: None,
        extra,
    }
}

#[test]
fn graft_monitor_ingest_and_payload_assembly() {
    let dir =
        std::env::temp_dir().join(format!("spawn-gm-test-{}-{}", std::process::id(), now_ms()));
    private_dir(&dir);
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
fn load_host_samples_rejects_symlinked_jsonl() {
    let dir = std::env::temp_dir().join(format!(
        "spawn-gm-symlink-read-{}-{}",
        std::process::id(),
        now_ms()
    ));
    let _ = fs::remove_dir_all(&dir);
    private_dir(&dir);
    let now = 1_798_200_000_000_i64;
    let real = dir.join("real.jsonl");
    let body = serde_json::to_string(&sample("n252", now, 30.0)).unwrap();
    fs::write(&real, format!("{body}\n")).unwrap();
    assert!(load_host_samples(&real).is_some());
    let symlink_path = dir.join("linked.jsonl");
    std::os::unix::fs::symlink(&real, &symlink_path).unwrap();
    assert!(
        load_host_samples(&symlink_path).is_none(),
        "symlinked jsonl must be refused"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn graft_monitor_redaction_byte_cap_and_token_file() {
    let dir =
        std::env::temp_dir().join(format!("spawn-gm-sec-{}-{}", std::process::id(), now_ms()));
    private_dir(&dir);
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
            "fallback": true, "fallback_reason": "rate_limited",
            "activity": "Authorization: Bearer super_secret_token_999",
            "last_error": "https://user:pass12345@example.com/hook failed",
        })),
    );
    assert!(
        !g["activity"]
            .as_str()
            .unwrap()
            .contains("super_secret_token_999")
    );
    assert!(!g["error"].as_str().unwrap().contains("pass12345"));
    assert_eq!(g["fallback"], true);
    assert_eq!(g["fallback_reason"], "rate_limited");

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
    private_dir(&dir);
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
fn graft_monitor_host_cache_and_answer_invalidation() {
    let dir = std::env::temp_dir().join(format!(
        "spawn-gm-cache-{}-{}",
        std::process::id(),
        now_ms()
    ));
    private_dir(&dir);
    let now = 1_798_200_000_000_i64;
    let e0 = ingest_epoch_for(&dir);

    ingest_sample_into(&dir, sample("n252", now - 60_000, 30.0), now).unwrap();
    let e1 = ingest_epoch_for(&dir);
    assert!(e1 > e0, "per-dir ingest epoch must increment on ingest");

    // Repeated load_host_samples hits HOST_FILE_CACHE (same Arc allocation).
    let path = dir.join("n252.jsonl");
    let s1 = load_host_samples(&path).unwrap();
    let s2 = load_host_samples(&path).unwrap();
    assert!(Arc::ptr_eq(&s1, &s2), "unchanged file must hit Arc cache");
    assert_eq!(s1.len(), 1);

    // Appending via ingest_sample_into reloads immediately with fresh Arc.
    ingest_sample_into(&dir, sample("n252", now - 10_000, 31.5), now).unwrap();
    let e2 = ingest_epoch_for(&dir);
    assert!(
        e2 > e1,
        "per-dir ingest epoch must advance on second ingest"
    );
    let s3 = load_host_samples(&path).unwrap();
    assert!(!Arc::ptr_eq(&s1, &s3), "updated file must reload Arc");
    assert_eq!(s3.len(), 2);

    // cached_monitor_answer_at reuses Arc<Answer> within TTL when stamp matches.
    let cache_age = monitor_cache_age(None);
    let a1 = cached_monitor_answer_at(&dir, "window=24h", cache_age, None, false, 100);
    let a2 = cached_monitor_answer_at(&dir, "window=24h", cache_age, None, false, 100);
    assert!(
        Arc::ptr_eq(&a1, &a2),
        "repeat call within TTL must reuse Answer"
    );

    // Explicit Duration::ZERO bypasses cache.
    let a3 = cached_monitor_answer_at(&dir, "window=24h", Duration::ZERO, None, false, 100);
    assert!(
        !Arc::ptr_eq(&a1, &a3),
        "Duration::ZERO must recompute Answer"
    );

    // Ingest bumps per-dir epoch and invalidates cached Answer immediately even within TTL.
    ingest_sample_into(&dir, sample("n252", now, 32.0), now).unwrap();
    let a4 = cached_monitor_answer_at(&dir, "window=24h", cache_age, None, false, 100);
    assert!(
        !Arc::ptr_eq(&a3, &a4),
        "ingest must invalidate cached Answer"
    );

    // 5xx responses expire immediately so ANSWERS never sticky-caches them.
    let err_key = format!("/api/graft/monitor/err-test-{}", dir.display());
    let err_stamp = || Some(answers::AnswerStamp::from_raw([1, 1, 100, 0, 0]));
    let e_first =
        answers::ANSWERS.get_validated(&err_key, cache_age, MONITOR_CACHE_TTL, err_stamp, || {
            expire_on_server_error(answers::Answer::new(
                503,
                r#"{"error":"busy"}"#.into(),
                None,
            ))
        });
    assert_eq!(e_first.status, 503);
    let e_second =
        answers::ANSWERS.get_validated(&err_key, cache_age, MONITOR_CACHE_TTL, err_stamp, || {
            expire_on_server_error(answers::Answer::new(200, "{}".into(), None))
        });
    assert_eq!(
        e_second.status, 200,
        "503 response must never be sticky-cached"
    );

    // Absent Cache-Control validates against stamp; explicit no-cache forces bypass.
    assert_eq!(monitor_cache_age(None), Duration::from_nanos(1));
    assert_eq!(monitor_cache_age(Some("no-cache")), Duration::ZERO);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn graft_monitor_parse_and_ingest_preserves_structured_evidence() {
    let dir = std::env::temp_dir().join(format!(
        "spawn-gm-evidence-{}-{}",
        std::process::id(),
        now_ms()
    ));
    private_dir(&dir);
    let now = 1_798_300_000_000_i64;
    let body = serde_json::to_vec(&json!({
        "host": "desktop",
        "ts": "2026-12-30T17:00:00Z",
        "at_ms": now,
        "active": true,
        "health_ok": false,
        "alerts": ["graft_unhealthy_peers"],
        "unhealthy_peers": ["thinkseek/spawn"],
        "repos": [{
            "repo": "thinkseek/spawn",
            "peer": {
                "name": "origin",
                "state": {"kind": "errored"},
                "relation": {"kind": "diverged"},
                "staged_oid": "1111111111111111111111111111111111111111",
                "last_synced_oid": "2222222222222222222222222222222222222222",
                "last_error": "push rejected https://x-access-token:ghp_secretToken987654@github.com/thinkseek/spawn.git"
            }
        }]
    }))
    .unwrap();

    let parsed = parse_watchdog_sample(&body).unwrap();
    assert_eq!(parsed.repo.as_deref(), Some("thinkseek/spawn"));
    assert_eq!(parsed.peer.as_deref(), Some("origin"));
    assert_eq!(
        parsed.local_oid.as_deref(),
        Some("1111111111111111111111111111111111111111")
    );
    assert_eq!(
        parsed.peer_oid.as_deref(),
        Some("2222222222222222222222222222222222222222")
    );
    let reason = parsed.reason.as_deref().unwrap();
    assert!(reason.contains("push rejected"), "{reason}");
    assert!(!reason.contains("ghp_secretToken987654"), "{reason}");

    assert_eq!(ingest_sample_into(&dir, parsed, now).unwrap(), 1);
    let entries = crate::alerts::desired_graft_monitor_alert_entries(&dir, now, &[]);
    assert_eq!(entries.len(), 1);
    let ev = &entries[0].evidence;
    assert_eq!(ev["repo"], "thinkseek/spawn");
    assert_eq!(ev["peer"], "origin");
    assert_eq!(ev["local_oid"], "1111111111111111111111111111111111111111");
    assert_eq!(ev["peer_oid"], "2222222222222222222222222222222222222222");
    assert!(
        ev["reason"]
            .as_str()
            .is_some_and(|r| r.contains("push rejected") && !r.contains("ghp_secretToken987654"))
    );
    let _ = fs::remove_dir_all(&dir);
}
