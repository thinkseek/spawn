//! Unit tests for `spawn ops maintenance|patrol|credential-health|relay`.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

use crate::test_scratch::TestScratch;

use super::credential_health::{
    DEFAULT_MANIFEST, parse_manifest, parse_upstream_probes, sha256_file_hex, sha256_prefix16,
    unit_has_legacy_env_file,
};
use super::maintenance::{
    chmod_u_rwx_no_symlinks, dir_in_use_in_proc, prune_dumps, safe_remove_workspace_dir,
};
use super::patrol::{
    GraftAlertAction, GraftHealth, PendingWakeOutcome, ResidentState, WakeDecision,
    classify_gate_degradation, decide_wake, evaluate_graft_alert_transition,
    evaluate_graft_responses, evaluate_pending_wake, format_friction_rsi_wake,
    is_patrol_wake_alert, read_host_load, sync_graft_alerts,
};
use super::relay::RelayKind;

#[test]
fn maintenance_safe_delete_containment_and_dump_retention() {
    let sc = TestScratch::new("ops", "maint");
    let root = sc.0.join("ws");
    fs::create_dir_all(&root).unwrap();

    // Protected residents & non-allowlisted names must be refused.
    for protected in ["agent_supervisor", "agent_resident_ops", "custom_dir"] {
        let p = root.join(protected);
        fs::create_dir_all(&p).unwrap();
        assert!(
            safe_remove_workspace_dir(&root, &p, false).is_err(),
            "{protected}"
        );
        assert!(p.exists(), "{protected} must survive");
    }

    // Symlink target must be refused and its target untouched.
    let outside = sc.0.join("outside");
    fs::create_dir_all(&outside).unwrap();
    let link = root.join("agent_worker_symlink");
    symlink(&outside, &link).unwrap();
    assert!(safe_remove_workspace_dir(&root, &link, false).is_err());
    assert!(outside.exists());

    // Allowed stale worker & archive dirs are deleted, even with read-only nested files.
    let worker = root.join("agent_worker_old");
    fs::create_dir_all(&worker).unwrap();
    let ro = worker.join("ro.txt");
    fs::write(&ro, "x").unwrap();
    fs::set_permissions(&ro, fs::Permissions::from_mode(0o444)).unwrap();
    let inner_link = worker.join("sym");
    symlink(&outside, &inner_link).unwrap();
    chmod_u_rwx_no_symlinks(&worker);
    assert!(safe_remove_workspace_dir(&root, &worker, false).unwrap());
    assert!(!worker.exists());
    assert!(outside.exists());

    let archive = root.join("ws-archive-2026");
    fs::create_dir_all(&archive).unwrap();
    assert!(!safe_remove_workspace_dir(&root, &archive, true).unwrap());
    assert!(archive.exists());
    assert!(safe_remove_workspace_dir(&root, &archive, false).unwrap());
    assert!(!archive.exists());

    // Synthetic /proc in-use detection.
    let busy_dir = root.join("agent_worker_busy");
    fs::create_dir_all(&busy_dir).unwrap();
    let fake_proc = sc.0.join("proc");
    let me = std::process::id();
    fs::create_dir_all(fake_proc.join(format!("{me}"))).unwrap();
    symlink(&sc.0, fake_proc.join(format!("{me}/cwd"))).unwrap();
    fs::create_dir_all(fake_proc.join("99999/fd")).unwrap();
    symlink(
        fs::canonicalize(&busy_dir).unwrap(),
        fake_proc.join("99999/cwd"),
    )
    .unwrap();
    assert!(dir_in_use_in_proc(&busy_dir, &fake_proc));
    let idle_dir = root.join("agent_worker_idle");
    fs::create_dir_all(&idle_dir).unwrap();
    assert!(!dir_in_use_in_proc(&idle_dir, &fake_proc));

    // Dump retention keeps newest 2 and ignores non-dump files.
    let dumps = sc.0.join("backups");
    fs::create_dir_all(&dumps).unwrap();
    for name in [
        "spawn-20260101-000001.dump",
        "spawn-20260102-000001.dump",
        "spawn-20260103-000001.dump",
        "spawn-20260104-000001.dump",
        "notes.txt",
    ] {
        fs::write(dumps.join(name), "d").unwrap();
    }
    assert_eq!(prune_dumps(&dumps, 2, false).unwrap(), 2);
    assert!(!dumps.join("spawn-20260101-000001.dump").exists());
    assert!(!dumps.join("spawn-20260102-000001.dump").exists());
    assert!(dumps.join("spawn-20260103-000001.dump").exists());
    assert!(dumps.join("spawn-20260104-000001.dump").exists());
    assert!(dumps.join("notes.txt").exists());
}

#[test]
fn patrol_proc_parser_and_debounce_logic() {
    let sc = TestScratch::new("ops", "patrol");
    let proc_dir = sc.0.join("proc");
    fs::create_dir_all(proc_dir.join("4242")).unwrap();
    fs::create_dir_all(proc_dir.join("4243")).unwrap();
    fs::write(proc_dir.join("loadavg"), "1.50 1.25 1.00 2/100 4243\n").unwrap();
    fs::write(proc_dir.join("uptime"), "10000.00 5000.00\n").unwrap();
    fs::write(
        proc_dir.join("meminfo"),
        "MemAvailable:    2097152 kB\nSwapTotal:       1048576 kB\nSwapFree:         524288 kB\n",
    )
    .unwrap();
    let tck = rustix::param::clock_ticks_per_second().max(1);
    // PID 4242: started at 1000s (alive=9000s), cpu=8550s (95%), ppid=1 (orphan).
    let start_4242 = 1000 * tck;
    let utime_4242 = 8550 * tck;
    fs::write(
        proc_dir.join("4242/stat"),
        format!(
            "4242 (runaway) R 1 1 1 0 -1 0 0 0 0 0 {utime_4242} 0 0 0 20 0 1 0 {start_4242} 0 0\n"
        ),
    )
    .unwrap();
    fs::write(proc_dir.join("4242/comm"), "runaway\n").unwrap();
    // PID 4243: alive=100s (too short), ignored.
    let start_4243 = 9900 * tck;
    fs::write(
        proc_dir.join("4243/stat"),
        format!(
            "4243 (brief) R 10 1 1 0 -1 0 0 0 0 0 {} 0 0 0 20 0 1 0 {start_4243} 0 0\n",
            99 * tck
        ),
    )
    .unwrap();
    fs::write(proc_dir.join("4243/comm"), "brief\n").unwrap();

    let load = read_host_load(&proc_dir).expect("parsed /proc");
    assert!((load.load[0] - 1.5).abs() < 0.01);
    assert!((load.mem_avail_gib - 2.0).abs() < 0.01);
    assert_eq!(load.suspects.len(), 1);
    assert_eq!(load.suspects[0].pid, 4242);
    assert_eq!(load.suspects[0].comm, "runaway");
    assert_eq!(load.suspects[0].flags, "orphan");
}

#[test]
fn patrol_debounce_logic() {
    let t = (1200, 1800, 0);
    let a = ("[\"a\"]", "[\"a\"]");
    assert_eq!(
        decide_wake(2000, 1500, a, true, t, ResidentState::Idle, false),
        WakeDecision::Skip("debounced")
    );
    assert_eq!(
        decide_wake(
            2000,
            1500,
            ("[\"a\"]", "[\"b\"]"),
            true,
            t,
            ResidentState::Idle,
            false
        ),
        WakeDecision::Wake("anomaly")
    );
    assert_eq!(
        decide_wake(3000, 1500, a, true, t, ResidentState::Idle, false),
        WakeDecision::Wake("anomaly")
    );
    assert_eq!(
        decide_wake(3000, 1500, a, true, t, ResidentState::Idle, true),
        WakeDecision::Skip("debounced")
    );
    assert_eq!(
        decide_wake(3500, 1500, a, false, t, ResidentState::Idle, false),
        WakeDecision::Wake("periodic")
    );
    assert_eq!(
        decide_wake(2000, 1500, a, true, t, ResidentState::Working, false),
        WakeDecision::Skip("working")
    );
    assert_eq!(
        decide_wake(2000, 1500, a, true, t, ResidentState::Offline, false),
        WakeDecision::Skip("offline")
    );
    assert_eq!(
        decide_wake(
            2000,
            1500,
            ("[\"a\"]", "[\"b\"]"),
            true,
            (1200, 1800, 2500),
            ResidentState::Idle,
            false
        ),
        WakeDecision::Skip("retry_after")
    );
}

#[test]
fn patrol_pending_wake_expires_instead_of_deadlocking_forever() {
    // Confirmed message.taken always resolves to Confirmed regardless of age.
    assert_eq!(
        evaluate_pending_wake(10_000, 1_000, Some(1_020), 900),
        PendingWakeOutcome::Confirmed { at: 1_020 }
    );
    // Fresh unconfirmed wake inside TTL stays pending.
    assert_eq!(
        evaluate_pending_wake(1_899, 1_000, None, 900),
        PendingWakeOutcome::StillPending {}
    );
    // Unconfirmed wake at/past TTL expires so ops-patrol self-heals instead of wedging for days.
    assert_eq!(
        evaluate_pending_wake(1_900, 1_000, None, 900),
        PendingWakeOutcome::Expired { age_secs: 900 }
    );
    // Missing/zero submitted_at with positive TTL expires immediately rather than blocking forever.
    assert_eq!(
        evaluate_pending_wake(1_900, 0, None, 900),
        PendingWakeOutcome::Expired { age_secs: 1_900 }
    );
    // Non-positive TTL explicitly disables expiry.
    assert_eq!(
        evaluate_pending_wake(100_000, 1_000, None, 0),
        PendingWakeOutcome::StillPending {}
    );
}

#[test]
fn patrol_friction_rsi_wake_formats_missions_tasks_and_redacts_samples() {
    use spawn_core::grading::{
        FrictionBucket, FrictionBucketTotal, FrictionIncident, FrictionSummary,
    };
    use spawn_postgres::TaskFriction;

    let hf = FrictionBucket::ControllerHostFault {};
    let total = FrictionBucketTotal {
        bucket: hf,
        incidents: 6,
        affected_tasks: 2,
        wasted_secs: 720,
    };
    let summary = FrictionSummary {
        incidents: 6,
        affected_tasks: 2,
        judged_affected_tasks: 2,
        wasted_secs: 720,
        judged_tasks: 4,
        top: vec![total],
    };
    let rows = vec![
        TaskFriction {
            task_id: 201,
            mission_id: Some(2),
            incident: FrictionIncident {
                bucket: hf,
                wasted_secs: 360,
            },
            sample: Some("gate failed with token sk-ant-secret1234567890abcdef\nretry".into()),
            judged: true,
        },
        TaskFriction {
            task_id: 202,
            mission_id: Some(7),
            incident: FrictionIncident {
                bucket: hf,
                wasted_secs: 360,
            },
            sample: Some("no node verdict".into()),
            judged: true,
        },
    ];
    let text = format_friction_rsi_wake(&[total], &rows, &summary, 24);
    assert!(text.starts_with("[friction-rsi] 1 recurring system friction bucket(s)"));
    assert!(text.contains("tax=50.0%"));
    assert!(text.contains("missions=[2,7]"));
    assert!(text.contains("tasks=[#201,#202]"));
    assert!(text.contains("--difficulty l2"));
    assert!(text.contains("no node verdict"));
    assert!(!text.contains("sk-ant-secret1234567890abcdef"), "{text}");
}

#[test]
fn credential_health_manifest_legacy_env_and_sha256_prefix() {
    let rows = parse_manifest(DEFAULT_MANIFEST).expect("embedded DEFAULT_MANIFEST must be valid");
    assert!(rows.len() >= 2);
    assert_eq!(rows[0].id, "typesafe.api-key");
    assert_eq!(rows[1].id, "deepseek.api-key");

    let uds = "k.one | spawn-node-out.service | unix://%t/spawn/out.sock|/out/v1/health | out | ~/.config/spawn/k.env | K_KEY | -";
    let uds_rows = parse_manifest(uds).expect("unix:// socket|path row");
    assert_eq!(
        uds_rows[0].health_url,
        "unix://%t/spawn/out.sock|/out/v1/health"
    );

    for bad in [
        "",
        "bad row | only two",
        "a | u | http://127.0.0.1/h | t | f | k | - # inline comment",
        "spawn-units | u | - | - | - | - | -",
        "dup | - | - | - | - | - | -\ndup | - | - | - | - | - | -",
    ] {
        assert!(parse_manifest(bad).is_err(), "expected error for {bad:?}");
    }

    let leg_path = std::path::Path::new("/home/u/.config/spawn/typesafe.env");
    assert!(unit_has_legacy_env_file(
        "[Service]\nEnvironmentFile=-%h/.config/spawn/typesafe.env\n",
        leg_path,
        "~/.config/spawn/typesafe.env"
    ));
    assert!(!unit_has_legacy_env_file(
        "# EnvironmentFile=typesafe.env\nLoadCredential=typesafe.api-key:/run/keep/typesafe.api-key\n",
        leg_path,
        "~/.config/spawn/typesafe.env"
    ));

    let sc = TestScratch::new("ops", "cred");
    let f1 = sc.0.join("delivered");
    let f2 = sc.0.join("loaded");
    fs::write(&f1, "super-secret-value-a").unwrap();
    fs::write(&f2, "super-secret-value-b").unwrap();
    let h1 = sha256_file_hex(&f1).unwrap();
    let h2 = sha256_file_hex(&f2).unwrap();
    assert_ne!(h1, h2);
    assert_eq!(sha256_prefix16(&h1).len(), 16);
    assert!(!h1.contains("super-secret"));

    let probes = parse_upstream_probes(
        "astergate=http://127.0.0.1:8080/v1/models|desktop.astergate.vultr.key, bad space=http://x, badcred=http://127.0.0.1/x|../etc/passwd, relay=http://127.0.0.1:8791/healthz, astergate=http://dup",
    );
    assert_eq!(
        probes,
        vec![
            (
                "astergate".into(),
                "http://127.0.0.1:8080/v1/models".into(),
                Some("desktop.astergate.vultr.key".into()),
            ),
            ("relay".into(), "http://127.0.0.1:8791/healthz".into(), None),
        ]
    );
}

#[test]
fn relay_arg_parsing_and_embedded_sources() {
    assert_eq!(RelayKind::parse(&["jev".into()]).unwrap(), RelayKind::Jev);
    assert_eq!(
        RelayKind::parse(&["model".into()]).unwrap(),
        RelayKind::Model
    );
    assert!(RelayKind::Jev.script().contains("JEV_RELAY_ADDRESS"));
    assert!(RelayKind::Model.script().contains("MODEL_RELAY_ADDRESS"));
    assert!(RelayKind::parse(&[]).is_err());
    assert!(RelayKind::parse(&["other".into()]).is_err());
    assert!(RelayKind::parse(&["jev".into(), "extra".into()]).is_err());
    assert_eq!(
        super::command(&["relay".into(), "invalid".into()]).unwrap(),
        2
    );
}

#[test]
fn patrol_graft_responses_cover_healthy_peers_health_and_404_branches() {
    use serde_json::json;

    let health_ok = json!({"ok": true, "commit": "abc1234"});
    let metrics_ok = json!({
        "repos": [{"repo": "thinkseek/spawn"}],
        "totals": {"git_fetches": 12, "git_pushes": 3, "lands_ok": 5,
                   "lands_failed": 1, "quarantine_rejected": 2, "peer_reconcile_ok": 9,
                   "peer_pushes": 4, "peer_diverged": 2},
        "staged_peers": [{"repo": "thinkseek/spawn"}],
        "unhealthy_peers": [],
    });
    assert_eq!(
        evaluate_graft_responses(Ok(&health_ok), Ok(&metrics_ok)),
        GraftHealth::Healthy {
            summary: "ok commit=abc1234 repos=1 fetches=12 pushes=3 lands=5/1 \
                      quarantine_rej=2 peer_pushes=4 staged=1 diverged=2 unhealthy=0"
                .into(),
        }
    );

    let peers_bad = json!({
        "repos": [],
        "totals": {"git_fetches": 0, "git_pushes": 0, "lands_ok": 0,
                   "lands_failed": 0, "peer_pushes": 0, "peer_diverged": 0},
        "unhealthy_peers": ["thinkseek/graft", "thinkseek/pa"],
    });
    let GraftHealth::Unhealthy { reason, summary } =
        evaluate_graft_responses(Ok(&health_ok), Ok(&peers_bad))
    else {
        panic!("unhealthy peers must degrade");
    };
    assert!(reason.contains("thinkseek/graft") && reason.contains("thinkseek/pa"));
    assert!(
        summary.starts_with("degraded ") && summary.contains("[thinkseek/graft, thinkseek/pa]")
    );

    let health_false = json!({"ok": false, "commit": "deadbeef"});
    let GraftHealth::Unhealthy { reason, summary } =
        evaluate_graft_responses(Ok(&health_false), Ok(&metrics_ok))
    else {
        panic!("ok=false must be unhealthy");
    };
    assert!(reason.contains("ok=false"));
    assert!(summary.contains("commit=deadbeef"));

    let GraftHealth::Unhealthy { reason, .. } =
        evaluate_graft_responses(Err("HTTP 503: down"), Ok(&metrics_ok))
    else {
        panic!("health error must be unhealthy");
    };
    assert!(reason.contains("graft health check failed"));

    let GraftHealth::Healthy { summary } =
        evaluate_graft_responses(Ok(&health_ok), Err("HTTP 404: not found"))
    else {
        panic!("a 404 metrics endpoint on an older graftd is a healthy fallback");
    };
    assert_eq!(summary, "ok commit=abc1234 metrics=unsupported");

    let GraftHealth::Unhealthy { reason, summary } =
        evaluate_graft_responses(Ok(&health_ok), Err("HTTP 500: boom"))
    else {
        panic!("a non-404 metrics error must be unhealthy");
    };
    assert!(reason.contains("graft metrics failed"));
    assert!(summary.contains("metrics_err"));
}

#[test]
fn patrol_gate_degradation_classifies_repeated_spills_and_fallbacks() {
    use spawn_postgres::GateDegradationRow;

    let rows = vec![
        GateDegradationRow {
            repo: "clean".into(),
            spilled: 1,
            fallback_local: 2,
        },
        GateDegradationRow {
            repo: "oge".into(),
            spilled: 2,
            fallback_local: 0,
        },
        GateDegradationRow {
            repo: "spawn".into(),
            spilled: 0,
            fallback_local: 3,
        },
    ];
    let deg = classify_gate_degradation(&rows);
    assert_eq!(deg.len(), 2);
    assert_eq!(deg[0].0, "oge");
    assert!(deg[0].1.contains("l0_to_l1_spills=2"));
    assert_eq!(deg[1].0, "spawn");
    assert!(deg[1].1.contains("fallback_local=3"));
}

#[test]
fn patrol_filters_non_ops_alerts_and_debounces_single_probe_graft_flap() {
    for quiet_kind in [
        "unverified_landings",
        "mission_idle",
        "admission_wait",
        "guardrail_out_of_range",
        "source_away",
    ] {
        assert!(
            !is_patrol_wake_alert(quiet_kind, "any", "session_resident_ops"),
            "{quiet_kind} must not trigger ops anomaly wake"
        );
    }
    assert!(!is_patrol_wake_alert(
        "message_not_taken",
        "session_resident_ops",
        "session_resident_ops"
    ));
    assert!(is_patrol_wake_alert(
        "message_not_taken",
        "session_other",
        "session_resident_ops"
    ));
    for actionable in [
        "server_error",
        "graft_unhealthy",
        "gate_degradation",
        "host_pressure",
        "source_main_red",
    ] {
        assert!(
            is_patrol_wake_alert(actionable, "subj", "session_resident_ops"),
            "{actionable} must wake ops"
        );
    }

    let bad = GraftHealth::Unhealthy {
        reason: "graft peer sync unhealthy: [thinkseek/spawn]".into(),
        summary: "degraded".into(),
    };
    let ok = GraftHealth::Healthy {
        summary: "ok".into(),
    };
    assert_eq!(
        evaluate_graft_alert_transition(&bad, 0, 2),
        (
            1,
            GraftAlertAction::Defer {
                streak: 1,
                required: 2
            }
        )
    );
    assert_eq!(
        evaluate_graft_alert_transition(&bad, 1, 2),
        (
            2,
            GraftAlertAction::Fire {
                reason: "graft peer sync unhealthy: [thinkseek/spawn]".into()
            }
        )
    );
    assert_eq!(
        evaluate_graft_alert_transition(&ok, 2, 2),
        (0, GraftAlertAction::Clear {})
    );
    assert_eq!(
        evaluate_graft_alert_transition(&GraftHealth::Unconfigured {}, 2, 2),
        (0, GraftAlertAction::Noop {})
    );
}

#[test]
fn graft_peers_correlation_predicates_match_only_the_peers_condition() {
    use crate::alerts::{
        graft_host_row_reports_unhealthy_peers, graft_patrol_row_reports_unhealthy_peers,
        graft_reason_reports_unhealthy_peers,
    };
    use serde_json::json;

    assert!(graft_reason_reports_unhealthy_peers(
        "unhealthy graft peers: thinkseek/spawn"
    ));
    assert!(graft_reason_reports_unhealthy_peers(
        "graft peer sync unhealthy: [thinkseek/spawn]"
    ));
    assert!(!graft_reason_reports_unhealthy_peers(
        "graft health check failed: connection refused"
    ));
    assert!(!graft_reason_reports_unhealthy_peers(
        "graft metrics failed: HTTP 500"
    ));

    let host_peers = json!({
        "kind": "graft_host_alert",
        "text": "graft host alert: graft_unhealthy_peers",
        "evidence": {"source": "graft_monitor"},
    });
    assert!(graft_host_row_reports_unhealthy_peers(&host_peers));
    let host_mixed = json!({
        "kind": "graft_host_alert",
        "text": "graft host alert: graft_rss_warn,graft_unhealthy_peers",
        "evidence": {"source": "graft_monitor"},
    });
    assert!(graft_host_row_reports_unhealthy_peers(&host_mixed));
    let host_rss = json!({
        "kind": "graft_host_alert",
        "text": "graft host alert: graft_rss_warn",
        "evidence": {"source": "graft_monitor"},
    });
    assert!(!graft_host_row_reports_unhealthy_peers(&host_rss));
    let watchdog = json!({
        "kind": "graft_watchdog_stale",
        "text": "graft watchdog on desktop stale for 20m",
        "evidence": {"source": "graft_monitor"},
    });
    assert!(!graft_host_row_reports_unhealthy_peers(&watchdog));

    let patrol_peers = json!({
        "kind": "graft_unhealthy",
        "text": "unhealthy graft peers: thinkseek/spawn",
        "evidence": {"source": "ops_patrol"},
    });
    assert!(graft_patrol_row_reports_unhealthy_peers(&patrol_peers));
    let patrol_health = json!({
        "kind": "graft_unhealthy",
        "text": "graft health check failed: HTTP 503",
        "evidence": {"source": "ops_patrol"},
    });
    assert!(!graft_patrol_row_reports_unhealthy_peers(&patrol_health));
}

#[test]
fn patrol_graft_alert_dedupes_against_open_monitor_peers_alert_and_clears() {
    use serde_json::json;
    use spawn_postgres::testing::TestSchema;

    let schema = TestSchema::new("patrol_graft_dedup");
    let store = schema.store();
    let peers_reason = "unhealthy graft peers: thinkseek/spawn";

    let patrol_keys = || {
        store
            .open_alert_rows_of(&["graft_unhealthy"])
            .unwrap()
            .iter()
            .filter_map(|row| row["key"].as_str().map(str::to_string))
            .collect::<Vec<_>>()
    };
    let fire_patrol = |reason: &str, at: i64| {
        sync_graft_alerts(
            &store,
            &GraftAlertAction::Fire {
                reason: reason.to_string(),
            },
            at,
        );
    };
    let clear_patrol = || {
        sync_graft_alerts(&store, &GraftAlertAction::Clear {}, 0);
    };
    let fire_host = |key: &str, text: &str| {
        store
            .alert_record(&json!({
                "type": "alert.fired", "key": key, "kind": "graft_host_alert",
                "subject": "desktop", "evidence": {"source": "graft_monitor"},
                "text": text, "notice": false,
            }))
            .unwrap();
    };
    let clear_host = |key: &str| {
        store
            .alert_record(&json!({
                "type": "alert.cleared", "key": key, "kind": "graft_host_alert",
                "subject": "desktop", "evidence": {"source": "graft_monitor"},
            }))
            .unwrap();
    };

    // Only the patrol source reports the peers condition: it fires and clears
    // on recovery (the monitor producer is absent).
    fire_patrol(peers_reason, 1_798_162_112_000);
    assert_eq!(
        patrol_keys(),
        vec!["graft_unhealthy:graftd:1798162112000".to_string()]
    );
    clear_patrol();
    assert!(
        patrol_keys().is_empty(),
        "healthy probe must clear the patrol alert"
    );

    // An open monitor host alert already reporting peers suppresses the
    // duplicate patrol fire; the host row remains owned by the monitor.
    fire_host(
        "graft_host_alert:desktop:1798161838779",
        "graft host alert: graft_unhealthy_peers",
    );
    fire_patrol(peers_reason, 1_798_162_112_000);
    assert!(
        patrol_keys().is_empty(),
        "patrol peers alert must be suppressed while the monitor alert is open"
    );

    // Once the monitor row clears, the patrol source can own a new episode.
    clear_host("graft_host_alert:desktop:1798161838779");
    fire_patrol(peers_reason, 1_798_162_142_000);
    assert_eq!(
        patrol_keys(),
        vec!["graft_unhealthy:graftd:1798162142000".to_string()]
    );
    clear_patrol();

    // A different host problem (rss) must not suppress the patrol peers alert.
    fire_host(
        "graft_host_alert:desktop:rss",
        "graft host alert: graft_rss_warn",
    );
    fire_patrol(peers_reason, 1_798_162_172_000);
    assert_eq!(
        patrol_keys(),
        vec!["graft_unhealthy:graftd:1798162172000".to_string()],
        "rss host alert is a different condition and must not correlate"
    );
    clear_patrol();
    clear_host("graft_host_alert:desktop:rss");

    // A patrol health-check failure is likewise a distinct condition even when
    // a monitor peers alert is open.
    fire_host(
        "graft_host_alert:desktop:peers2",
        "graft host alert: graft_unhealthy_peers",
    );
    fire_patrol(
        "graft health check failed: connection refused",
        1_798_162_202_000,
    );
    assert_eq!(
        patrol_keys(),
        vec!["graft_unhealthy:graftd:1798162202000".to_string()],
        "health-check failures are not the peers condition"
    );
    clear_patrol();
    assert!(patrol_keys().is_empty());
}
