//! Unit tests for `spawn ops maintenance|patrol|credential-health|relay`.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;

use crate::test_scratch::TestScratch;

use super::credential_health::{
    DEFAULT_MANIFEST, parse_manifest, parse_upstream_probes, sha256_file_hex, sha256_prefix16,
    unit_has_legacy_env_file,
};
use super::maintenance::{
    chmod_u_rwx_no_symlinks, dir_in_use_in_proc, prune_dumps, safe_remove_workspace_dir,
};
use super::patrol::{
    COMPRESS_RSI_COOLDOWN_SECS, GRADING_RSI_COOLDOWN_SECS, GRADING_RSI_UNRESOLVED_COOLDOWN_SECS,
    GraftAlertAction, GraftHealth, PendingWakeOutcome, ResidentState, WakeCtx, WakeDecision,
    build_graft_peer_alert, classify_gate_degradation, decide_wake,
    enrich_graft_peer_alert_with_log, evaluate_graft_alert_transition, evaluate_graft_responses,
    evaluate_pending_wake, format_compress_rsi_wake, format_friction_rsi_wake,
    format_grading_rsi_wake, grading_rsi_cooldown_secs, has_open_rsi_repair_task,
    is_patrol_wake_alert, is_rsi_repair_brief, parse_peer_reconcile_errors,
    plan_compress_rsi_wakes, plan_grading_rsi_wakes, read_graft_log_tail, read_host_load,
    resolve_graft_log_path, step_wake_with, sync_graft_alerts, sync_graft_alerts_with_log,
    unhealthy_peer_names,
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
fn patrol_periodic_wake_disabled_when_interval_zero() {
    let a = ("[\"a\"]", "[\"a\"]");
    // per == 0: no periodic wake even after arbitrarily long idle time without alerts.
    assert_eq!(
        decide_wake(
            100_000,
            1_500,
            a,
            false,
            (1200, 0, 0),
            ResidentState::Idle,
            false
        ),
        WakeDecision::Skip("debounced")
    );
    // per == 0: alerts still wake via anomaly path.
    assert_eq!(
        decide_wake(
            2_000,
            1_500,
            ("[\"a\"]", "[\"b\"]"),
            true,
            (1200, 0, 0),
            ResidentState::Idle,
            false
        ),
        WakeDecision::Wake("anomaly")
    );
    // per > 0: explicit periodic heartbeat still works.
    assert_eq!(
        decide_wake(
            3_500,
            1_500,
            a,
            false,
            (1200, 1800, 0),
            ResidentState::Idle,
            false
        ),
        WakeDecision::Wake("periodic")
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
fn ops_patrol_escalates_expired_wake_to_supervisor_once_across_two_ttls() {
    let snap = PathBuf::from("/tmp/ops-health-snapshot.txt");
    let alerts = vec!["disk:full".to_string()];
    let mut state = serde_json::Map::new();
    let mut sent: Vec<(String, String, i64)> = Vec::new();
    let mut next_id = 100u64;

    let wake_ctx = |now| WakeCtx {
        ops: ("agent_resident_ops", "session_resident_ops"),
        sup: ("agent_supervisor", "session_supervisor"),
        timing: (900, 1200, 0),
        snap: &snap,
        now,
    };

    // Resident stays Idle and never emits message.taken across 7 ticks (1000..=2800, ttl=900).
    for now in [1000, 1300, 1600, 1900, 2200, 2500, 2800] {
        let ctx = wake_ctx(now);
        let (msg, failed) = step_wake_with(
            &mut state,
            &alerts,
            ResidentState::Idle,
            &ctx,
            |_| None,
            |(_, sess), key, _| {
                next_id += 1;
                sent.push((sess.to_string(), key.to_string(), now));
                Ok(next_id)
            },
        );
        assert!(!failed, "unexpected failure at t={now}: {msg}");
    }

    assert_eq!(
        sent,
        vec![
            (
                "session_resident_ops".into(),
                "ops-patrol-1000".into(),
                1000
            ),
            (
                "session_supervisor".into(),
                "ops-patrol-escalate-101-1".into(),
                1900
            ),
        ]
    );

    // Clearing alerts resets supervisor escalation so a future incident starts fresh.
    let clear_ctx = wake_ctx(3100);
    let (_, failed) = step_wake_with(
        &mut state,
        &[],
        ResidentState::Idle,
        &clear_ctx,
        |_| None,
        |_, _, _| panic!("no wake expected when alerts are empty"),
    );
    assert!(!failed);
    assert!(!state.contains_key("supervisor_escalation"));

    // Bounded retries: transient supervisor submit failures retry up to 3 attempts total and stop.
    let mut retry_state = serde_json::Map::new();
    retry_state.insert(
        "wake".into(),
        serde_json::json!({"command": 7, "fp": "[\"disk:full\"]", "submitted_at": 1000}),
    );
    let mut attempts = Vec::new();
    let mut failed_ticks = Vec::new();
    for now in [1900, 2200, 2500, 2800] {
        let ctx = wake_ctx(now);
        let (_, failed) = step_wake_with(
            &mut retry_state,
            &alerts,
            ResidentState::Idle,
            &ctx,
            |_| None,
            |(_, sess), key, _| {
                attempts.push((sess.to_string(), key.to_string()));
                Err("transient db error".into())
            },
        );
        failed_ticks.push(failed);
    }
    assert_eq!(failed_ticks, vec![true, true, true, true]);
    assert_eq!(
        attempts,
        vec![
            (
                "session_supervisor".into(),
                "ops-patrol-escalate-7-1".into()
            ),
            (
                "session_supervisor".into(),
                "ops-patrol-escalate-7-2".into()
            ),
            (
                "session_supervisor".into(),
                "ops-patrol-escalate-7-3".into()
            ),
        ]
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
    let fake_token = ["sk", "ant", "secret1234567890abcdef"].join("-");
    let rows = vec![
        TaskFriction {
            task_id: 201,
            mission_id: Some(2),
            recorded_at_ms: 1_000,
            incident: FrictionIncident {
                bucket: hf,
                wasted_secs: 360,
            },
            sample: Some(format!("gate failed with token {fake_token}\nretry")),
            judged: true,
        },
        TaskFriction {
            task_id: 202,
            mission_id: Some(7),
            recorded_at_ms: 2_000,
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
    assert!(!text.contains(&fake_token), "{text}");
}

#[test]
fn patrol_grading_rsi_plans_filters_cools_down_and_formats_boundary() {
    use serde_json::json;

    let eval_healthy = json!({
        "system_score": {"overall_score": 82, "grade": "healthy", "clean_pass_score": 90, "interactive_sla_score": 100, "evidence_coverage_score": 60},
        "loss_attribution": {"primary_bottleneck": "none"},
        "rsi_diagnostics": [
            {"id": "model-health:bad", "severity": "high", "blame_bucket": "model_capability_or_speed", "target": "bad", "finding": "low", "recommended_action": "cool"}
        ]
    });
    let mut woken = BTreeMap::new();
    assert!(plan_grading_rsi_wakes(&eval_healthy, &woken, 10_000, 86_400).is_empty());

    let eval_deg = json!({
        "system_score": {"overall_score": 58, "grade": "degraded", "clean_pass_score": 76, "interactive_sla_score": 33, "evidence_coverage_score": 10},
        "loss_attribution": {"primary_bottleneck": "router_misclassification"},
        "rsi_diagnostics": [
            {"id": "friction:controller_host_fault", "severity": "high", "blame_bucket": "system_friction", "target": "controller_host_fault", "finding": "dup", "recommended_action": "skip"},
            {"id": "sla-breach:l2:interactive", "severity": "high", "blame_bucket": "router_misclassification", "target": "l2/interactive", "finding": "fell back to l3", "recommended_action": "canary"},
            {"id": "cold-start:evidence-coverage", "severity": "medium", "blame_bucket": "router_misclassification", "target": "active_pool", "finding": "10% covered", "recommended_action": "enable reprobe"},
            {"id": "harness-gap:m", "severity": "medium", "blame_bucket": "harness_compat", "target": "m", "finding": "minor gap", "recommended_action": "observe"}
        ]
    });
    let wakes = plan_grading_rsi_wakes(&eval_deg, &woken, 100_000, 86_400);
    let ids: Vec<_> = wakes.iter().filter_map(|w| w["id"].as_str()).collect();
    assert_eq!(
        ids,
        vec!["sla-breach:l2:interactive", "cold-start:evidence-coverage"]
    );
    let msg = format_grading_rsi_wake(&eval_deg, &wakes);
    assert!(msg.starts_with("[grading-rsi] EffectFirstRouter 58/100 (degraded)"));
    assert!(msg.contains("clean_pass=76% sla=33% evidence=10%"));
    assert!(msg.contains("For the owner:"));
    assert!(msg.contains("[high|router_misclassification] sla-breach:l2:interactive"));

    woken.insert("sla-breach:l2:interactive".into(), 50_000);
    woken.insert("cold-start:evidence-coverage".into(), 10_000);
    let cooled = plan_grading_rsi_wakes(&eval_deg, &woken, 100_000, 86_400);
    let cooled_ids: Vec<_> = cooled.iter().filter_map(|w| w["id"].as_str()).collect();
    assert_eq!(cooled_ids, vec!["cold-start:evidence-coverage"]);

    let mut eval_with_pillars = eval_deg;
    eval_with_pillars["pillars"] = json!({
        "rsi_mode": "floor_raising",
        "weakest_pillar": "resource",
        "performance": {"score": 70},
        "stability": {"score": 85},
        "resource": {"score": 50},
    });
    let pmsg = format_grading_rsi_wake(&eval_with_pillars, &wakes);
    assert!(pmsg.contains(
        "pillars: mode=floor_raising weakest=resource perf=70/100 stab=85/100 res=50/100"
    ));
}

#[test]
fn patrol_compress_rsi_plans_cools_down_and_formats_live_schema() {
    use serde_json::json;

    let mut woken = BTreeMap::new();
    let clear = json!({
        "coupling": {
            "analyzed_commits": 80,
            "cross_crate_commits": 12,
            "compress_history_due": false,
            "compress_candidates": [
                {"module": "spawn-cli::serve", "cochange_debt": 90.0}
            ]
        }
    });
    assert!(
        plan_compress_rsi_wakes(&clear, &woken, 100_000, COMPRESS_RSI_COOLDOWN_SECS).is_empty()
    );

    let due = json!({
        "coupling": {
            "analyzed_commits": 100,
            "cross_crate_commits": 24,
            "compress_history_due": true,
            "compress_candidates": [
                {"module": "spawn-cli::serve", "cochange_debt": 95.0, "avg_cochange_radius": 3.52, "fan_in": 14, "fan_out": 68, "min_headroom": 391, "reasons": ["high_cochange_debt", "high_static_coupling"]},
                {"module": "spawn-cli::integrate", "cochange_debt": 35.0, "avg_cochange_radius": 2.33, "fan_in": 11, "fan_out": 44, "min_headroom": 98, "reasons": ["headroom_critical"]},
                {"module": "spawn-postgres::lib", "cochange_debt": 41.0, "avg_cochange_radius": 5.86, "fan_in": 1, "fan_out": 4, "min_headroom": 22, "reasons": ["headroom_critical", "high_blast_radius"]},
                {"module": "spawn-cli::missions", "cochange_debt": 50.0, "avg_cochange_radius": 6.25, "fan_in": 5, "fan_out": 20, "min_headroom": 210, "reasons": ["high_blast_radius"]}
            ]
        }
    });
    let wakes = plan_compress_rsi_wakes(&due, &woken, 1_000_000, COMPRESS_RSI_COOLDOWN_SECS);
    let mods: Vec<_> = wakes.iter().filter_map(|w| w["module"].as_str()).collect();
    assert_eq!(
        mods,
        vec![
            "spawn-cli::serve",
            "spawn-cli::integrate",
            "spawn-postgres::lib"
        ]
    );
    let msg = format_compress_rsi_wake(&due, &wakes);
    assert!(
        msg.starts_with(
            "[compress-rsi] 3 module(s) exceeded coupling/headroom compression triggers"
        )
    );
    assert!(msg.contains("window=100 commits, cross_crate=24"));
    assert!(msg.contains("spawn-cli::integrate: debt=35.0 radius=2.33 fan=11/44 headroom=98 triggers=[headroom_critical]"));
    assert!(msg.contains("RSI compress: <module>"));

    woken.insert("spawn-cli::serve".into(), 900_000);
    woken.insert("spawn-cli::integrate".into(), 100_000);
    let cooled = plan_compress_rsi_wakes(&due, &woken, 1_000_000, COMPRESS_RSI_COOLDOWN_SECS);
    let cooled_mods: Vec<_> = cooled.iter().filter_map(|w| w["module"].as_str()).collect();
    assert_eq!(
        cooled_mods,
        vec![
            "spawn-cli::integrate",
            "spawn-postgres::lib",
            "spawn-cli::missions"
        ]
    );
}

#[test]
fn patrol_compress_rsi_falls_back_to_controller_checkout_with_bare_git_dir() {
    use super::patrol::resolve_compress_health_target;

    let root = std::env::temp_dir().join(format!(
        "spawn-compress-ctrl-{}-{}",
        std::process::id(),
        spawn_core::server_error::now_ms()
    ));
    let bare_repo = root.join("missions/spawn.git");
    let ctrl_script = root.join("controllers/spawn/scripts/check-code-health.py");
    std::fs::create_dir_all(bare_repo.join("objects")).unwrap();
    std::fs::write(bare_repo.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::create_dir_all(ctrl_script.parent().unwrap()).unwrap();
    std::fs::write(&ctrl_script, "# stub\n").unwrap();

    let got = resolve_compress_health_target(&[], Some(&bare_repo), std::slice::from_ref(&root));
    assert_eq!(got, Some((ctrl_script, Some(bare_repo))));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn patrol_grading_rsi_repair_brief_and_open_task_detection() {
    use serde_json::json;
    use spawn_core::control::TaskEpisode;

    let ep = |id: i64, mission_id: i64, state: &str, outcome: &str, brief: &str| -> TaskEpisode {
        serde_json::from_value(json!({
            "task_id": id, "mission_id": mission_id, "kind": "ephemeral", "agent_id": "a1",
            "session_id": format!("s{id}"), "brief": brief, "model": "default",
            "difficulty": "l2", "preset_id": "p1", "first_preset_id": "p1",
            "pinned": false, "state": state, "outcome": outcome,
            "rework": 0, "quality_rejections": 0, "reroutes": 0,
            "restarts": 0, "steals": 0, "deliveries": 0, "reports": 0,
            "review_sync_points": [], "gate_verdicts": [],
            "assigned_seq": id, "assigned_at_ms": 1_000, "updated_at_ms": 2_000, "stages": []
        }))
        .expect("valid episode")
    };

    for ok in [
        "RSI repair: fix gate_wait_p90",
        "# RSI repair: stability floor",
        "\n  rsi repair: lower latency",
    ] {
        assert!(is_rsi_repair_brief(ok), "{ok:?}");
    }
    for bad in [
        "normal task",
        "context line\nRSI repair: buried",
        "RSI repair missing colon",
        "中文修复任务",
    ] {
        assert!(!is_rsi_repair_brief(bad), "{bad:?}");
    }

    assert!(!has_open_rsi_repair_task(
        &[
            ep(1, 1, "landed", "landed", "RSI repair: done"),
            ep(2, 1, "cancelled", "cancelled", "RSI repair: cancelled"),
            ep(3, 1, "accepted", "accepted", "RSI repair: accepted"),
            ep(4, 1, "delivered", "in_flight", "Regular feature task"),
            ep(5, 2, "assigned", "in_flight", "RSI repair: wrong mission"),
        ],
        1
    ));
    assert!(has_open_rsi_repair_task(
        &[ep(6, 1, "assigned", "in_flight", "RSI repair: active")],
        1
    ));
}

#[test]
fn patrol_grading_rsi_includes_floor_breach_and_shortens_cooldown_without_open_repair() {
    use serde_json::json;

    assert_eq!(GRADING_RSI_COOLDOWN_SECS, 24 * 3_600);
    assert_eq!(GRADING_RSI_UNRESOLVED_COOLDOWN_SECS, 4 * 3_600);

    let eval_high_with_breach = json!({
        "system_score": {"overall_score": 85, "grade": "healthy"},
        "rsi_diagnostics": [
            {"id": "model-health:bad", "severity": "high"},
            {"id": "pillar:performance:floor-breach", "severity": "high"},
            {"id": "pillar:stability:floor-breach", "severity": "high"},
            {"id": "pillar:resource:floor-breach", "severity": "high"},
        ]
    });
    let woken = BTreeMap::new();
    let breach_ids: Vec<_> = plan_grading_rsi_wakes(
        &eval_high_with_breach,
        &woken,
        10_000,
        GRADING_RSI_COOLDOWN_SECS,
    )
    .into_iter()
    .filter_map(|w| w["id"].as_str().map(str::to_string))
    .collect();
    assert_eq!(
        breach_ids,
        vec![
            "pillar:performance:floor-breach",
            "pillar:stability:floor-breach",
            "pillar:resource:floor-breach",
        ]
    );
    assert_eq!(
        grading_rsi_cooldown_secs(&eval_high_with_breach, false),
        GRADING_RSI_UNRESOLVED_COOLDOWN_SECS
    );
    assert_eq!(
        grading_rsi_cooldown_secs(&eval_high_with_breach, true),
        GRADING_RSI_COOLDOWN_SECS
    );

    let eval_healthy = json!({
        "system_score": {"overall_score": 85, "grade": "healthy"},
        "rsi_diagnostics": [{"id": "model-health:bad", "severity": "high"}]
    });
    assert_eq!(
        grading_rsi_cooldown_secs(&eval_healthy, false),
        GRADING_RSI_COOLDOWN_SECS
    );

    let eval_deg = json!({
        "system_score": {"overall_score": 60, "grade": "degraded"},
        "rsi_diagnostics": [{"id": "pillar:performance:floor-breach", "severity": "high"}]
    });
    let cd_open = grading_rsi_cooldown_secs(&eval_deg, true);
    let cd_zero = grading_rsi_cooldown_secs(&eval_deg, false);
    assert_eq!((cd_zero, cd_open), (4 * 3_600, 24 * 3_600));

    let t0 = 100_000;
    let last = BTreeMap::from([("pillar:performance:floor-breach".to_string(), t0)]);
    assert!(
        plan_grading_rsi_wakes(&eval_deg, &last, t0 + 4 * 3_600 - 1, cd_zero).is_empty(),
        "still cooling down just before 4h"
    );
    assert_eq!(
        plan_grading_rsi_wakes(&eval_deg, &last, t0 + 4 * 3_600, cd_zero).len(),
        1,
        "re-wakes at 4h with zero open Mission #1 RSI repair tasks"
    );
    assert!(
        plan_grading_rsi_wakes(&eval_deg, &last, t0 + 4 * 3_600, cd_open).is_empty(),
        "stays debounced at 4h when an open Mission #1 RSI repair task exists"
    );
    assert_eq!(
        plan_grading_rsi_wakes(&eval_deg, &last, t0 + 24 * 3_600, cd_open).len(),
        1,
        "re-wakes at 24h even with an open repair task"
    );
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

#[test]
fn patrol_graft_peer_names_parse_current_and_legacy_reason_wording() {
    assert_eq!(
        unhealthy_peer_names("unhealthy graft peers: thinkseek/spawn, thinkseek/pa"),
        vec!["thinkseek/spawn".to_string(), "thinkseek/pa".to_string()]
    );
    assert_eq!(
        unhealthy_peer_names("graft peer sync unhealthy: [thinkseek/spawn]"),
        vec!["thinkseek/spawn".to_string()]
    );
    assert!(unhealthy_peer_names("graft health check failed: HTTP 503").is_empty());
    assert!(unhealthy_peer_names("").is_empty());
}

#[test]
fn patrol_graft_peer_reconcile_log_parses_last_line_and_bounds_reason() {
    let peers = vec!["thinkseek/spawn".to_string()];
    let incident = "2026-12-25T01:29:15Z peer reconcile thinkseek/spawn ok: \
                    state=failed relation=local_ahead local=32959f68baf1 \
                    peer=c937fed887a7 failures=11 \
                    err=staged refs/heads/graft-sync/main required check failed: \
                    n252/verify=failure (FAIL: fmt)\n";
    let errors = parse_peer_reconcile_errors(incident, &peers);
    assert_eq!(
        errors.get("thinkseek/spawn").map(String::as_str),
        Some(
            "failed: staged refs/heads/graft-sync/main required check failed: \
              n252/verify=failure (FAIL: fmt)"
        )
    );

    // Last matching error line wins.
    let last_wins = "ts peer reconcile a/b ok: state=failed err=first failure\n\
                     ts peer reconcile a/b ok: state=failed err=second failure\n";
    let errors = parse_peer_reconcile_errors(last_wins, &["a/b".to_string()]);
    assert_eq!(
        errors.get("a/b").map(String::as_str),
        Some("failed: second failure")
    );

    // Non-requested peers are ignored; a later healthy ok-only line clears.
    let mixed = "ts peer reconcile c/d ok: state=failed err=other peer\n\
                 ts peer reconcile a/b ok: state=ok\n";
    assert!(parse_peer_reconcile_errors(mixed, &["a/b".to_string()]).is_empty());

    // state without err is still summarized.
    let state_only = "ts peer reconcile a/b ok: state=failed relation=diverged\n";
    let errors = parse_peer_reconcile_errors(state_only, &["a/b".to_string()]);
    assert_eq!(errors.get("a/b").map(String::as_str), Some("state=failed"));

    // Empty log text yields no entries.
    assert!(parse_peer_reconcile_errors("", &peers).is_empty());

    // Long messages are bounded and single-line, and credentials are redacted.
    let long_err = "x".repeat(500);
    let long_line = format!("ts peer reconcile a/b ok: state=failed err={long_err}");
    let errors = parse_peer_reconcile_errors(&long_line, &["a/b".to_string()]);
    let bounded = errors.get("a/b").expect("long reason");
    assert!(bounded.chars().count() <= 400);
    assert!(bounded.ends_with('…'));
    assert!(!bounded.contains('\n'));

    let secret_line = "ts peer reconcile a/b ok: state=failed \
                       err=push failed Authorization: Bearer abcdefghijklmnopqrstuvwxyz123456";
    let errors = parse_peer_reconcile_errors(secret_line, &["a/b".to_string()]);
    let redacted = errors.get("a/b").expect("redacted reason");
    assert!(redacted.contains("[redacted]"));
    assert!(!redacted.contains("abcdefghijklmnopqrstuvwxyz"));
}

#[test]
fn patrol_graft_peer_alert_assembly_with_and_without_errors() {
    use serde_json::json;

    let reason = "unhealthy graft peers: thinkseek/spawn, thinkseek/pa";

    // No parsed reasons: exact historical text/evidence shape.
    let empty = BTreeMap::new();
    let (text, evidence) = build_graft_peer_alert(reason, &empty);
    assert_eq!(text, reason);
    assert_eq!(evidence, json!({"source": "ops_patrol"}));

    // One peer: the incident wording from the 2026-12-25 01:28 UTC alert.
    let mut errors = BTreeMap::new();
    errors.insert(
        "thinkseek/spawn".to_string(),
        "failed: staged refs/heads/graft-sync/main required check failed: \
         n252/verify=failure (FAIL: fmt)"
            .to_string(),
    );
    let (text, evidence) =
        build_graft_peer_alert("unhealthy graft peers: thinkseek/spawn", &errors);
    assert_eq!(
        text,
        "unhealthy graft peers: thinkseek/spawn (peer reconcile failed: \
         staged refs/heads/graft-sync/main required check failed: \
         n252/verify=failure (FAIL: fmt))"
    );
    assert_eq!(evidence["source"], "ops_patrol");
    assert_eq!(
        evidence["peer_errors"]["thinkseek/spawn"],
        "failed: staged refs/heads/graft-sync/main required check failed: \
         n252/verify=failure (FAIL: fmt)"
    );

    // Multiple peers follow the reason's metric order; evidence keeps all.
    let mut errors = BTreeMap::new();
    errors.insert("thinkseek/pa".to_string(), "failed: second".to_string());
    errors.insert("thinkseek/spawn".to_string(), "failed: first".to_string());
    let (text, evidence) = build_graft_peer_alert(reason, &errors);
    assert_eq!(
        text,
        "unhealthy graft peers: thinkseek/spawn, thinkseek/pa \
         (peer reconcile errors: thinkseek/spawn: failed: first; \
         thinkseek/pa: failed: second)"
    );
    assert_eq!(evidence["peer_errors"]["thinkseek/spawn"], "failed: first");
    assert_eq!(evidence["peer_errors"]["thinkseek/pa"], "failed: second");

    // The pure log entry point gates on the peers condition and preserves the
    // old shape for health/metrics failures and empty logs.
    let incident = "ts peer reconcile thinkseek/spawn ok: state=failed err=boom\n";
    let (text, evidence) = enrich_graft_peer_alert_with_log(reason, incident);
    assert!(text.contains("peer reconcile failed: boom"));
    assert_eq!(evidence["peer_errors"]["thinkseek/spawn"], "failed: boom");

    let (text, evidence) =
        enrich_graft_peer_alert_with_log("graft health check failed: HTTP 503 down", incident);
    assert_eq!(text, "graft health check failed: HTTP 503 down");
    assert!(evidence.get("peer_errors").is_none());

    let (text, evidence) =
        enrich_graft_peer_alert_with_log("unhealthy graft peers: thinkseek/spawn", "");
    assert_eq!(text, "unhealthy graft peers: thinkseek/spawn");
    assert_eq!(evidence, json!({"source": "ops_patrol"}));
}

#[test]
fn patrol_graft_log_tail_is_bounded_and_tolerates_missing_or_directory_paths() {
    let sc = TestScratch::new("ops", "graftlog");
    let missing = sc.0.join("does-not-exist.log");
    assert_eq!(read_graft_log_tail(&missing), "");

    let small = sc.0.join("small.log");
    fs::write(&small, "first line\nsecond line\n").unwrap();
    assert_eq!(read_graft_log_tail(&small), "first line\nsecond line\n");

    // A huge file: only the last 256 KiB is read and the partial first line
    // after the seek boundary is dropped.
    let huge = sc.0.join("huge.log");
    let giant_line = "A".repeat(300_000);
    let tail_line = "last complete reconcile line\n";
    fs::write(&huge, format!("{giant_line}\n{tail_line}")).unwrap();
    let tail = read_graft_log_tail(&huge);
    assert!(tail.contains("last complete reconcile line"));
    assert!(!tail.contains('A'), "partial giant line must be dropped");
    assert!(tail.chars().count() <= 256 * 1024 + tail_line.len());

    // Reading a directory fails at read time and degrades to empty.
    assert_eq!(read_graft_log_tail(&sc.0), "");
}

#[test]
fn patrol_graft_log_path_resolves_env_override_then_default() {
    assert_eq!(
        resolve_graft_log_path(None, None),
        PathBuf::from("/data/graft/logs/graftd.log")
    );
    assert_eq!(
        resolve_graft_log_path(Some("  /custom/graftd.log  ".to_string()), None),
        PathBuf::from("/custom/graftd.log")
    );
    assert_eq!(
        resolve_graft_log_path(None, Some("/fallback/graftd.log".to_string())),
        PathBuf::from("/fallback/graftd.log")
    );
    assert_eq!(
        resolve_graft_log_path(Some("   ".to_string()), Some(String::new())),
        PathBuf::from("/data/graft/logs/graftd.log")
    );
}

#[test]
fn patrol_graft_peer_alert_persists_reconcile_error_evidence() {
    use serde_json::json;
    use spawn_postgres::testing::TestSchema;

    let schema = TestSchema::new("patrol_graft_peer_evidence");
    let store = schema.store();
    let reason = "unhealthy graft peers: thinkseek/spawn";
    let incident_log = "2026-12-25T01:29:15Z peer reconcile thinkseek/spawn ok: \
                        state=failed relation=local_ahead failures=11 \
                        err=staged refs/heads/graft-sync/main required check failed: \
                        n252/verify=failure (FAIL: fmt)\n";

    let open_peers_alerts = || store.open_alert_rows_of(&["graft_unhealthy"]).unwrap();

    sync_graft_alerts_with_log(
        &store,
        &GraftAlertAction::Fire {
            reason: reason.to_string(),
        },
        1_798_162_112_000,
        incident_log,
    );
    let rows = open_peers_alerts();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row["key"], json!("graft_unhealthy:graftd:1798162112000"));
    assert_eq!(row["kind"], "graft_unhealthy");
    assert_eq!(row["subject"], "graftd");
    assert_eq!(
        row["text"],
        "unhealthy graft peers: thinkseek/spawn (peer reconcile failed: \
         staged refs/heads/graft-sync/main required check failed: \
         n252/verify=failure (FAIL: fmt))"
    );
    assert_eq!(row["evidence"]["source"], "ops_patrol");
    assert_eq!(
        row["evidence"]["peer_errors"]["thinkseek/spawn"],
        "failed: staged refs/heads/graft-sync/main required check failed: \
         n252/verify=failure (FAIL: fmt)"
    );

    // Recovery clears the episode; a later fire without a log line keeps the
    // historical text/evidence shape.
    sync_graft_alerts_with_log(&store, &GraftAlertAction::Clear {}, 0, "");
    assert!(open_peers_alerts().is_empty());
    sync_graft_alerts_with_log(
        &store,
        &GraftAlertAction::Fire {
            reason: reason.to_string(),
        },
        1_798_162_202_000,
        "",
    );
    let rows = open_peers_alerts();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["text"], reason);
    assert_eq!(rows[0]["evidence"], json!({"source": "ops_patrol"}));
}

#[test]
fn patrol_cross_repo_effect_probe_filter_and_registry_loader() {
    use serde_json::json;

    let sc = TestScratch::new("ops", "effprobe");
    let reg_dir = sc.0.join("docs/feature-map");
    fs::create_dir_all(&reg_dir).unwrap();
    fs::write(
        reg_dir.join("registry.json"),
        serde_json::to_string(&json!({
            "schema_version": 1,
            "initiative_id": "test-patrol-probe",
            "boundary": {
                "project_name": "demo",
                "description": "demo",
                "included_categories": ["code"],
                "exclusions": []
            },
            "features": [{
                "id": "cap-probe-demo",
                "title": "Demo",
                "summary": "Demo summary",
                "kind": "capability",
                "files": ["src/main.rs"],
                "effect_probe": { "kind": "http_health", "url": "http://127.0.0.1:8796/health", "expect_status": 200 }
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    let baseline = "a".repeat(40);
    let mission = json!({ "sources": [sc.0.to_str().unwrap()] });
    let reg = super::patrol::load_cross_repo_registry(&mission, &baseline)
        .expect("must load registry from mission source");
    assert_eq!(reg.features.len(), 1);
    assert!(reg.features[0].effect_probe().is_some());
}

#[test]
fn maintenance_psql_command_never_exposes_password_in_args() {
    use super::maintenance::psql_command;

    let cmd = psql_command(
        "postgres://alice:SuperSecretPw@db.internal:6543/spawn_test",
        "select 1",
    )
    .unwrap();
    let args: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let joined = args.join(" ");
    assert!(!joined.contains("SuperSecretPw"), "{joined}");
    assert!(!joined.contains("postgres://"), "{joined}");
    assert!(args.contains(&"-c".to_string()) && args.iter().any(|a| a == "select 1"));
    let envs: BTreeMap<String, String> = cmd
        .get_envs()
        .filter_map(|(k, v)| {
            Some((
                k.to_string_lossy().into_owned(),
                v?.to_string_lossy().into_owned(),
            ))
        })
        .collect();
    assert_eq!(envs.get("PGHOST").map(String::as_str), Some("db.internal"));
    assert_eq!(envs.get("PGPORT").map(String::as_str), Some("6543"));
    assert_eq!(envs.get("PGUSER").map(String::as_str), Some("alice"));
    assert_eq!(
        envs.get("PGPASSWORD").map(String::as_str),
        Some("SuperSecretPw")
    );
    assert_eq!(
        envs.get("PGDATABASE").map(String::as_str),
        Some("spawn_test")
    );

    let cmd = psql_command(
        "postgresql://bob@127.0.0.1:5432/spawn_q?password=p%40ssword",
        "vacuum",
    )
    .unwrap();
    let args: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert!(!args.join(" ").contains("p%40ssword"));
    let envs: BTreeMap<String, String> = cmd
        .get_envs()
        .filter_map(|(k, v)| {
            Some((
                k.to_string_lossy().into_owned(),
                v?.to_string_lossy().into_owned(),
            ))
        })
        .collect();
    assert_eq!(envs.get("PGPASSWORD").map(String::as_str), Some("p@ssword"));
    assert!(psql_command("not-a-url", "select 1").is_err());
}

#[test]
fn systemd_token_file_and_private_tmp_policy() {
    use super::systemd::{parse_token_env_file, read_token_file_checked, valid_serve_token};
    use super::upgrade_state::{PrivateTmp, create_private_file};

    assert!(valid_serve_token("Token_ABC-123"));
    assert!(!valid_serve_token(""));
    assert!(!valid_serve_token("bad\"quote"));
    assert!(!valid_serve_token("line\nbreak"));
    assert!(!valid_serve_token("line\rbreak"));
    assert!(!valid_serve_token(&"x".repeat(4097)));
    assert!(valid_serve_token(&"x".repeat(4096)));
    assert_eq!(
        parse_token_env_file("export SPAWN_SERVE_TOKEN=Tok_ABC123\n"),
        Some("Tok_ABC123".into())
    );
    assert_eq!(
        parse_token_env_file("SPAWN_SERVE_TOKEN=raw-token\nOTHER=1\n"),
        Some("raw-token".into())
    );
    assert_eq!(parse_token_env_file("bad\"token\n"), None);
    assert_eq!(parse_token_env_file("SPAWN_SERVE_TOKEN=bad\"token\n"), None);

    let sc = TestScratch::new("ops", "tokens");
    let file = sc.0.join("spawn.env");
    fs::write(
        &file,
        "SPAWN_DATABASE_URL=postgres://u:p@h/d\nSPAWN_SERVE_TOKEN=Tok_ABC123\n",
    )
    .unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(read_token_file_checked(&file), Some("Tok_ABC123".into()));
    fs::set_permissions(&file, fs::Permissions::from_mode(0o400)).unwrap();
    assert_eq!(read_token_file_checked(&file), Some("Tok_ABC123".into()));
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(read_token_file_checked(&file), None);
    let link = sc.0.join("link.env");
    symlink(&file, &link).unwrap();
    assert_eq!(read_token_file_checked(&link), None);

    let a = PrivateTmp::create("fc").unwrap();
    let b = PrivateTmp::create("tr").unwrap();
    assert_ne!(a.path(), b.path());
    let fm = fs::symlink_metadata(a.path()).unwrap();
    assert!(fm.file_type().is_file() && (fm.permissions().mode() & 0o777) == 0o600);
    let dm = fs::symlink_metadata(a.path().parent().unwrap()).unwrap();
    assert!(dm.file_type().is_dir() && (dm.permissions().mode() & 0o777) == 0o700);
    let path = a.path().to_path_buf();
    let dir = path.parent().unwrap().to_path_buf();
    drop(a);
    assert!(!path.exists() && !dir.exists());

    let target = sc.0.join("target");
    fs::write(&target, "keep").unwrap();
    let link = sc.0.join("planted-link");
    symlink(&target, &link).unwrap();
    assert!(create_private_file(&link).is_err());
    assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
    let fresh = sc.0.join("fresh");
    create_private_file(&fresh).unwrap();
    assert_eq!(
        fs::symlink_metadata(&fresh).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(create_private_file(&fresh).is_err());
    assert!(PrivateTmp::create("../bad").is_err());
}

#[test]
fn credential_health_upstream_key_rejects_insecure_mode_and_symlink() {
    use super::credential_health::check_upstream_probes_with;
    let sc = TestScratch::new("ops", "upstream-cred-mode");
    let good = sc.path().join("good.key");
    fs::write(&good, "tok").unwrap();
    fs::set_permissions(&good, fs::Permissions::from_mode(0o600)).unwrap();
    let loose = sc.path().join("loose.key");
    fs::write(&loose, "tok").unwrap();
    fs::set_permissions(&loose, fs::Permissions::from_mode(0o644)).unwrap();
    let link = sc.path().join("link.key");
    symlink(&good, &link).unwrap();
    let oversized = sc.path().join("big.key");
    fs::write(
        &oversized,
        "x".repeat(crate::config::MAX_CREDENTIAL_BYTES + 1),
    )
    .unwrap();
    fs::set_permissions(&oversized, fs::Permissions::from_mode(0o600)).unwrap();
    let probes = vec![
        (
            "good".to_string(),
            "http://up/good".to_string(),
            Some("good.key".to_string()),
        ),
        (
            "loose".to_string(),
            "http://up/loose".to_string(),
            Some("loose.key".to_string()),
        ),
        (
            "link".to_string(),
            "http://up/link".to_string(),
            Some("link.key".to_string()),
        ),
        (
            "big".to_string(),
            "http://up/big".to_string(),
            Some("big.key".to_string()),
        ),
    ];
    let mut faults = BTreeMap::new();
    let mut seen = Vec::new();
    check_upstream_probes_with(
        &probes,
        sc.path(),
        &mut faults,
        |u, t| {
            seen.push((u.to_string(), t.map(str::to_owned)));
            "200".into()
        },
        |_| {},
    );
    assert_eq!(
        seen,
        vec![("http://up/good".to_string(), Some("tok".to_string()))],
        "only the 0600 regular key is probed"
    );
    assert_eq!(faults.len(), 3, "{faults:?}");
    for name in ["loose", "link", "big"] {
        let expected = format!("cred {name}.key unreadable");
        assert_eq!(
            faults
                .get(&(name.to_string(), "upstream_down".to_string()))
                .map(String::as_str),
            Some(expected.as_str()),
        );
    }
}
