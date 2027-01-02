#![cfg(test)]
#![allow(clippy::disallowed_methods)]
use super::cli::judge_each;
use super::cli::{line, window_ms};
use super::host::{Crossing, crossing};
use super::server_errors::{episode_key, parse_episode_key};
use super::sources::host_sources;
use super::state::Row;
use super::storage_rules::crash_stamp;
use super::storage_rules::{ratio_of, size_text};
use super::util::scrub_value;
use super::util::{civil, days_from_civil, parse_span};
use super::{Event, Monitor, Settings, TMPFS_MAGIC, fs_type, scrub, time_text};
use serde_json::{Value, json};
use spawn_core::event::{ENGINE, EndCause, EventKind, ModelProfile, NewEvent, SessionSeq, Source};
use spawn_core::id::{AgentId, CommandId, ExecutionId, SessionId, WorkspaceId};
use spawn_core::observation::{Confidence, Observation, SemanticState};
use spawn_core::port::EventLog;
use spawn_core::server_error::{ServerErrorRecord, Service, Spool};
use spawn_postgres::PostgresStore;
use std::path::PathBuf;

fn settings() -> Settings {
    Settings {
        check_ms: 30_000,
        undelivered_ms: 300_000,
        admission_ms: 600_000,
        judge_down_ms: 900_000,
        message_taken_ms: 120_000,
        dump_max_age_ms: 7_200_000,
        bundle_max_age_ms: 93_600_000,
        memory_low_mb: 4096,
        memory_ok_mb: 8192,
        load_high_permille: 900,
        load_ok_permille: 750,
        tmpfs_path: PathBuf::from("/tmp"),
        tmpfs_high_mb: 8000,
        tmpfs_ok_mb: 6000,
        disk_root: None,
        disk_low_gb: 0,
        disk_ok_gb: 45,
        quiet_ms: 900_000,
        integrator_down_ms: 300_000,
        controller_behind_ms: 1_800_000,
        mission_idle_ms: 900_000,
        owner_request_ms: 3_600_000,
        unverified_ms: 86_400_000,
        window_ms: 86_400_000,
        test_log: None,
        live_log: None,
        database_ms: 600_000,
        database_floor_mb: 1024,
        database_ratio: 10,
        test_databases: Vec::new(),
        guardrail_ms: 300_000,
        guardrail_raise_ms: 7_200_000,
        guardrail_clear_ms: 3_600_000,
        server_error_quiet_ms: 1_800_000,
        server_error_log: None,
        host_fault_streak: super::settings::DEFAULT_HOST_FAULT_STREAK,
    }
}

fn monitor() -> Monitor {
    Monitor::with(settings())
}

fn decided(monitor: &Monitor, events: Vec<Event>) -> Vec<Event> {
    events
        .into_iter()
        .filter(|event| match event {
            Event::Fire { .. } => !monitor.known.contains_key(event.key()),
            Event::Clear { key, evidence } => monitor.clears(key, evidence, i64::MAX),
            Event::Update { key, .. } => monitor.is_open(key),
        })
        .collect()
}

fn commit(monitor: &mut Monitor, events: &[Event]) {
    for event in events {
        match event {
            Event::Fire {
                key,
                kind,
                subject,
                evidence,
                ..
            } => {
                monitor.known.insert(
                    key.clone(),
                    Row {
                        kind: (*kind).to_string(),
                        subject: subject.clone(),
                        state: "open".to_string(),
                        evidence: evidence.clone(),
                        fired_event_id: 1,
                        fired_at_ms: 0,
                    },
                );
            }
            Event::Clear { key, .. } => {
                if let Some(row) = monitor.known.get_mut(key) {
                    row.state = "cleared".to_string();
                }
            }
            Event::Update { key, evidence, .. } => {
                if let Some(row) = monitor.known.get_mut(key) {
                    row.evidence = evidence.clone();
                }
            }
        }
    }
}

#[allow(clippy::needless_pass_by_value)]
fn feed(monitor: &mut Monitor, event_id: i64, at_ms: i64, record: Value) -> Vec<Event> {
    let mut out = Vec::new();
    monitor.feed(event_id, at_ms, &record, &mut out);
    out
}

fn fires(events: &[Event]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Fire { key, .. } => Some(key.as_str()),
            Event::Clear { .. } | Event::Update { .. } => None,
        })
        .collect()
}

#[test]
fn alerts_cli_time_scrub_host_and_task_notice_contract() {
    let words = |xs: &[&str]| xs.iter().map(ToString::to_string).collect::<Vec<_>>();
    assert_eq!(
        super::cli::VERDICTS,
        ["right", "false", "stale", "duplicate"]
    );
    for v in super::cli::VERDICTS {
        assert_eq!(
            super::cli::judge_arguments(&words(&["judge", "k1", "k2", v])),
            Ok((words(&["k1", "k2"]), v.to_string()))
        );
    }
    assert!(super::cli::judge_arguments(&words(&["judge", "k1", "nope"])).is_err());

    assert_eq!(parse_span("24h"), Some(86_400_000));
    assert_eq!(window_ms(None), Ok(86_400_000));
    assert_eq!(days_from_civil(1970, 1, 1), 0);
    assert_eq!(civil(0), (1970, 1, 1, 0, 0, 0));
    assert!(!time_text(0).is_empty());
    assert!(
        crash_stamp(
            "2026-01-02 03:04:05.678 UTC [1] LOG:  server process was terminated by signal 9",
            0
        )
        .is_some()
    );
    assert!(!scrub("postgres://u:secretpw@host/db").contains("secretpw"));
    assert_eq!(scrub("\u{00A0}http://x"), "\u{00A0}http://x");
    assert_eq!(scrub("\u{2003}https://u:p@h"), "\u{2003}https://u:***@h");
    assert_eq!(
        scrub("a\u{00A0}http://u:p@h tail"),
        "a\u{00A0}http://u:***@h tail"
    );
    let scrubbed = scrub_value(&json!({"url": "postgres://u:secretpw@host/db"}));
    assert!(!scrubbed["url"].as_str().unwrap().contains("secretpw"));
    assert_eq!(crossing(false, 950, 900, 750, false), Crossing::Fire);
    assert_eq!(crossing(true, 700, 900, 750, false), Crossing::Clear);
    assert_eq!(crossing(true, 800, 900, 750, false), Crossing::Nothing);
    assert!(fs_type(std::path::Path::new("/tmp")).is_ok());
    assert_ne!(TMPFS_MAGIC, 0);
    let _ = line(
        &json!({"key": "k", "kind": "memory_low", "state": "open", "subject": "host", "text": "low", "fired_at_ms": 0}),
    );
    let srcs =
        host_sources(&json!([{"mission": 1, "sources": ["/srv/a.git", "https://ex/a.git"]}]));
    assert_eq!(srcs.len(), 1);

    let mut m = monitor();
    let e1 = feed(
        &mut m,
        10,
        1_000,
        json!({"type": "task.assigned", "id": 5, "mission_id": 1, "agent_id": "a"}),
    );
    let e2 = feed(
        &mut m,
        11,
        2_000,
        json!({"type": "task.delivered", "id": 5}),
    );
    let e3 = feed(
        &mut m,
        12,
        3_000,
        json!({"type": "task.delivered", "id": 5}),
    );
    assert!(fires(&e1).contains(&"task_state:5:10"));
    assert!(fires(&e2).contains(&"task_state:5:11"));
    assert!(fires(&e3).is_empty());
}

#[test]
fn archive_failed_fires_clears_and_recurs_contract() {
    let mut m = monitor();
    let mut run = |rows: serde_json::Value| -> Vec<Event> {
        let mut recorded = Vec::new();
        let mut lines = Vec::new();
        m.archives_read(Ok(rows), &mut lines, |mon, evs, _| {
            let evs = decided(mon, evs);
            commit(mon, &evs);
            recorded.extend(evs);
        });
        assert!(lines.is_empty(), "{lines:?}");
        recorded
    };
    let ev1 = run(
        json!([{"event_id": 1, "name": "archive.failed", "agent_id": "a", "session_id": "s", "at_ms": 1000, "native": "n1", "reason": "disk full"}]),
    );
    assert_eq!(fires(&ev1), ["archive_failed:a:n1:1"]);
    let ev2 = run(
        json!([{"event_id": 2, "name": "archive.resumed", "agent_id": "a", "session_id": "s", "at_ms": 2000, "native": "n1", "reason": null}]),
    );
    assert!(
        ev2.iter()
            .any(|e| matches!(e, Event::Clear { key, .. } if key == "archive_failed:a:n1:1"))
    );
    let ev3 = run(
        json!([{"event_id": 3, "name": "archive.failed", "agent_id": "a", "session_id": "s", "at_ms": 3000, "native": "n1", "reason": "again"}]),
    );
    assert_eq!(fires(&ev3), ["archive_failed:a:n1:3"]);
}

const MB: u64 = 1024 * 1024;

#[test]
fn database_size_floor_ratio_and_clear_contract() {
    assert_eq!(ratio_of(2048 * MB, 100 * MB), Some(20.5));
    assert_eq!(size_text(2048 * MB), "2.0 GB");
    assert_eq!(size_text(512 * MB), "512.0 MB");
    let mut m = monitor();
    let check = |mon: &super::Monitor, live: serde_json::Value| {
        let (mut out, mut lines) = (Vec::new(), Vec::new());
        mon.database_events(1000, Ok(live), &[], &mut out, &mut lines);
        decided(mon, out)
    };
    // Under floor -> nothing; over floor & ratio -> fires; back under -> clears.
    assert!(
        check(
            &m,
            json!({"name": "spawn", "bytes": 512 * MB, "schemas": 0, "log_bytes": MB, "tables": []})
        )
        .is_empty()
    );
    let fired = check(
        &m,
        json!({"name": "spawn", "bytes": 2048 * MB, "schemas": 0, "log_bytes": 100 * MB, "tables": []}),
    );
    assert_eq!(fires(&fired).len(), 1);
    commit(&mut m, &fired);
    let cleared = check(
        &m,
        json!({"name": "spawn", "bytes": 2048 * MB, "schemas": 0, "log_bytes": 500 * MB, "tables": []}),
    );
    assert!(cleared.iter().any(|e| matches!(e, Event::Clear { .. })));
}

#[test]
fn backup_drilled_controllers_routes_fires_and_clears_contract() {
    let mut m = monitor();
    let red = feed(
        &mut m,
        101,
        1_000,
        json!({"type": "backup.drilled.controllers", "ok": false, "controller": "spawn",
               "failure_category": "missing_commit", "reason": "commit absent"}),
    );
    let red = decided(&m, red);
    assert_eq!(fires(&red), ["drill_failed:101"]);
    commit(&mut m, &red);

    let green = feed(
        &mut m,
        102,
        2_000,
        json!({"type": "backup.drilled.controllers", "ok": true, "controller": "spawn"}),
    );
    let green = decided(&m, green);
    assert!(
        green
            .iter()
            .any(|e| matches!(e, Event::Clear { key, .. } if key == "drill_failed:101"))
    );
}

#[test]
fn drill_failed_supersedes_prior_open_alert_within_scope_contract() {
    let mut m = monitor();
    let failed = |mon: &mut Monitor, event_id: i64, at_ms: i64, record: Value| {
        let raw = feed(mon, event_id, at_ms, record);
        let events = decided(mon, raw);
        commit(mon, &events);
        events
    };
    let first = failed(
        &mut m,
        301,
        1_000,
        json!({"type": "backup.drilled.controllers", "ok": false, "controller": "spawn",
               "failure_category": "missing_commit", "reason": "commit absent", "run": 1}),
    );
    assert_eq!(fires(&first), ["drill_failed:301"]);

    let second = failed(
        &mut m,
        302,
        2_000,
        json!({"type": "backup.drilled.controllers", "ok": false, "controller": "spawn",
               "failure_category": "missing_commit", "reason": "still absent", "run": 2}),
    );
    assert_eq!(fires(&second), ["drill_failed:302"]);
    assert!(
        second
            .iter()
            .any(|e| matches!(e, Event::Clear { key, evidence }
        if key == "drill_failed:301" && evidence["superseded_by"] == 302))
    );
    let open_drills = |m: &Monitor| {
        m.known
            .values()
            .filter(|row| row.kind == "drill_failed" && row.open())
            .count()
    };
    assert_eq!(open_drills(&m), 1);

    // Different DrillScope (another controller, another drill) stays independent.
    let other_controller = failed(
        &mut m,
        303,
        3_000,
        json!({"type": "backup.drilled.controllers", "ok": false, "controller": "other",
               "failure_category": "missing_commit", "reason": "absent", "run": 1}),
    );
    assert_eq!(fires(&other_controller), ["drill_failed:303"]);
    assert!(
        other_controller
            .iter()
            .all(|e| !matches!(e, Event::Clear { .. }))
    );
    let flat = failed(
        &mut m,
        304,
        4_000,
        json!({"type": "backup.drilled.missions", "ok": false, "reason": "mismatch", "run": 1}),
    );
    assert_eq!(fires(&flat), ["drill_failed:304"]);
    assert!(flat.iter().all(|e| !matches!(e, Event::Clear { .. })));
    assert_eq!(open_drills(&m), 3);
}

#[test]
fn backup_budget_reports_post_upload_total_and_clears_contract() {
    let mut m = monitor();
    let fired = feed(
        &mut m,
        201,
        1_000,
        json!({
            "type": "backup.dumped",
            "held_bytes": 79_964_821_727u64,
            "written_bytes": 250_000_000u64,
            "alert_bytes": 80_000_000_000u64,
            "limit_bytes": 100_000_000_000u64,
            "over_alert": true,
        }),
    );
    let fired = decided(&m, fired);
    assert_eq!(fires(&fired), ["backup_budget:201"]);
    match &fired[0] {
        Event::Fire { text, evidence, .. } => {
            assert_eq!(
                text,
                "R2 holds 80214821727 bytes, over its alert threshold of 80000000000 (031)"
            );
            assert_eq!(evidence["total_bytes"], json!(80_214_821_727u64));
        }
        other => panic!("expected Fire event, got {other:?}"),
    }
    commit(&mut m, &fired);

    let dup = feed(
        &mut m,
        202,
        2_000,
        json!({
            "type": "backup.bundled",
            "held_bytes": 80_214_821_727u64,
            "written_bytes": 500_000_000u64,
            "alert_bytes": 80_000_000_000u64,
            "limit_bytes": 100_000_000_000u64,
            "over_alert": true,
        }),
    );
    assert!(fires(&decided(&m, dup)).is_empty());

    let cleared = feed(
        &mut m,
        203,
        3_000,
        json!({
            "type": "backup.dumped",
            "held_bytes": 70_000_000_000u64,
            "written_bytes": 100_000_000u64,
            "alert_bytes": 80_000_000_000u64,
            "limit_bytes": 100_000_000_000u64,
            "over_alert": false,
        }),
    );
    let cleared = decided(&m, cleared);
    assert!(cleared.iter().any(|e| matches!(
        e,
        Event::Clear { key, evidence }
            if key == "backup_budget:201" && evidence["total_bytes"] == json!(70_100_000_000u64)
    )));
    commit(&mut m, &cleared);
}

#[test]
fn backup_budget_missing_written_and_saturates_contract() {
    let mut m = monitor();
    let missing_written = feed(
        &mut m,
        204,
        4_000,
        json!({
            "type": "backup.dumped",
            "held_bytes": 85_000_000_000u64,
            "alert_bytes": 80_000_000_000u64,
            "over_alert": true,
        }),
    );
    let missing_written = decided(&m, missing_written);
    assert_eq!(fires(&missing_written), ["backup_budget:204"]);
    match &missing_written[0] {
        Event::Fire { text, .. } => {
            assert_eq!(
                text,
                "R2 holds 85000000000 bytes, over its alert threshold of 80000000000 (031)"
            );
        }
        other => panic!("expected Fire event, got {other:?}"),
    }
    commit(&mut m, &missing_written);
    let cleared2 = feed(
        &mut m,
        205,
        5_000,
        json!({"type": "backup.dumped", "over_alert": false}),
    );
    let cleared2 = decided(&m, cleared2);
    commit(&mut m, &cleared2);

    let saturated = feed(
        &mut m,
        206,
        6_000,
        json!({
            "type": "backup.dumped",
            "held_bytes": u64::MAX,
            "written_bytes": 10u64,
            "alert_bytes": 80_000_000_000u64,
            "over_alert": true,
        }),
    );
    let saturated = decided(&m, saturated);
    assert_eq!(fires(&saturated), ["backup_budget:206"]);
    match &saturated[0] {
        Event::Fire { text, evidence, .. } => {
            assert_eq!(
                text,
                &format!(
                    "R2 holds {} bytes, over its alert threshold of 80000000000 (031)",
                    u64::MAX
                )
            );
            assert_eq!(evidence["total_bytes"], json!(u64::MAX));
        }
        other => panic!("expected Fire event, got {other:?}"),
    }
}

const HOUR: i64 = 3_600_000;

fn in_schema(name: &str, case: impl FnOnce(&PostgresStore, &mut postgres::Client)) {
    let schema = spawn_postgres::testing::TestSchema::new(name);
    let store = schema.store();
    let mut client = spawn_postgres::testing::common::admin(&schema);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        case(&store, &mut client);
    }));
    drop(client);
    drop(store);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

fn record(client: &mut postgres::Client, hours: i64, rec: &Value, same_xid: bool) -> (i64, i64) {
    let row = client
        .query_one(
            "with ins as (
                 insert into spawn_events (agent_id, session_id, execution_id, source,
                                            source_event_id, kind, session_seq, recorded_at_ms,
                                            commit_xid)
                 select 'agent_control', 'session_control', null, 'control', null,
                        jsonb_build_object('name', 'control.recorded',
                                           'detail', jsonb_build_object('record', $1::jsonb)),
                        coalesce((select max(session_seq) from spawn_events
                                   where session_id = 'session_control'), 0) + 1,
                        spawn_now_ms() - $2::bigint,
                        case when $3::bool
                             then (select commit_xid from spawn_events
                                    order by id desc limit 1)
                             else pg_current_xact_id() end
                 returning id, commit_xid
             )
             select id, commit_xid::text::bigint from ins",
            &[&rec, &(hours * HOUR), &same_xid],
        )
        .expect("control record");
    (row.get(0), row.get(1))
}

#[test]
fn startup_history_replay_pages_past_first_slice_contract() {
    in_schema("alerts_hist_page", |store, client| {
        for i in 1..=5_i64 {
            record(
                client,
                6 - i,
                &json!({
                    "type": "backup.drilled.controllers",
                    "ok": i == 5,
                    "controller": "spawn",
                    "reason": if i == 5 { "ok" } else { "fail" },
                    "failure_category": "missing_commit"
                }),
                i == 3,
            );
        }
        let mut m = Monitor::with(settings());
        let mut lines = Vec::new();
        m.start_with_history_page(store, &mut lines, 2).unwrap();
        let rows = store.alert_rows().unwrap();
        assert!(
            rows["rows"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["state"] != "open"),
            "paged replay must reach the final green drill: {rows}"
        );
    });
}

#[test]
fn host_fault_streak_threshold_update_and_clear_contract() {
    let mut m = Monitor::with(settings());
    let mut run = |rows: serde_json::Value| -> Vec<Event> {
        let mut out = Vec::new();
        m.host_fault_streaks(10_000, &rows, &mut out);
        let evs = decided(&m, out);
        commit(&mut m, &evs);
        evs
    };
    let row = |count: i64| {
        json!({"streaks": [{"mission": 7, "start_event": 50, "latest_event": 50 + count,
        "count": count, "main_red_count": count, "first_at_ms": 1_000, "last_at_ms": 9_000, "task": 11}]})
    };
    assert!(run(row(2)).is_empty(), "below threshold");
    let e1 = run(row(5));
    assert!(
        e1.iter()
            .any(|e| matches!(e, Event::Fire { kind, .. } if *kind == "host_fault_streak"))
    );
    let e2 = run(row(8));
    assert!(e2.iter().any(|e| matches!(e, Event::Update { .. })));
    let e3 = run(json!({"streaks": []}));
    assert!(e3.iter().any(|e| matches!(e, Event::Clear { .. })));
}

#[test]
fn node_gate_host_fault_fire_update_and_clear_contract() {
    let mut m = Monitor::with(settings());
    let mut run = |rows: serde_json::Value| -> Vec<Event> {
        let mut out = Vec::new();
        m.node_gate_host_faults(1_734_000_000_000, &rows, &mut out);
        let evs = decided(&m, out);
        commit(&mut m, &evs);
        evs
    };
    let fault = |job: &str, at: i64, scenario: &str, count: i64| {
        json!({"node": "n252", "node_id": "a".repeat(64), "job_id": job, "job_kind": "gate",
               "at_ms": at, "task_id": 1736, "mission_id": 10, "scenario": scenario,
               "runs": "failed twice on the candidate and on the base (4 runs)",
               "reason": "check-pa.sh failed twice on the candidate and on the base",
               "faults_24h": count, "scenarios_24h": [scenario],
               "gate_fault_strikes": count, "degraded": count >= 3})
    };
    assert!(run(json!({"nodes": []})).is_empty(), "nothing qualified");

    let fired = run(
        json!({"nodes": [fault("gate-aaaa1111-bb22cc33", 1_734_000_000_000, "check-pa.sh", 1)]}),
    );
    assert!(
        fired
            .iter()
            .any(|e| matches!(e, Event::Fire { key, kind, subject, .. }
            if key == "node_gate_host_fault:n252"
                && *kind == "node_gate_host_fault"
                && subject == "node n252")),
        "one node alert fires: {fired:?}"
    );
    let text = match &fired[0] {
        Event::Fire { text, .. } => text.clone(),
        _ => unreachable!(),
    };
    assert!(text.contains("check-pa.sh"), "{text}");
    assert!(text.contains("candidate and on the base"), "{text}");
    assert!(text.contains("node maintenance"), "{text}");
    assert!(text.contains("gate-aaaa1111-bb22cc33"), "{text}");

    // A second fault on the same node with a new job updates the open alert rather than refires.
    let updated = run(
        json!({"nodes": [fault("gate-bbbb2222-cc33dd44", 1_734_000_600_000, "check-tests.sh", 6)]}),
    );
    assert!(
        updated.iter().any(|e| matches!(e, Event::Update { key, .. }
            if key == "node_gate_host_fault:n252")),
        "a newer fault updates: {updated:?}"
    );

    // The node's latest gate is no longer this fault class: the reading drops it and clears.
    let cleared = run(json!({"nodes": []}));
    assert!(
        cleared.iter().any(|e| matches!(e, Event::Clear { key, .. }
            if key == "node_gate_host_fault:n252")),
        "recovery clears the node alert: {cleared:?}"
    );

    // Rows without a node name are ignored rather than keyed on an empty subject.
    assert!(run(json!({"nodes": [{"job_id": "gate-x", "at_ms": 1}]})).is_empty());
}

#[test]
fn gate_toolchain_unhealthy_fire_update_and_clear_contract() {
    use spawn_postgres::{
        NodeGateToolchain, NodeGateToolchainBeat, NodeGateToolchainReason, NodeGateToolchainState,
        NodeStatus, NodeV1,
    };
    let mut m = Monitor::with(settings());
    let target = NodeGateToolchain {
        seq: 4,
        version: "v1-20261216".into(),
        assets: std::collections::BTreeMap::new(),
        backoff: std::collections::BTreeMap::new(),
        updated_at_ms: 1,
    };
    let mk_node = |state: NodeGateToolchainState,
                   reason: Option<NodeGateToolchainReason>,
                   attempts: u64| NodeV1 {
        name: "n252".into(),
        status: NodeStatus::Active,
        spec: Some(json!({"capacities_total": {"gate_sandbox": 4}})),
        gate_toolchain: Some(NodeGateToolchainBeat {
            version: Some("v1-20261216".into()),
            sha256: None,
            state,
            seq: Some(4),
            probe_sha256: None,
            reason,
            attempts,
        }),
        ..NodeV1::default()
    };
    let mut run = |tc: Option<&NodeGateToolchain>, nodes: &[NodeV1]| -> Vec<Event> {
        let mut out = Vec::new();
        m.gate_toolchain_health(20_000, tc, nodes, &mut out);
        let evs = decided(&m, out);
        commit(&mut m, &evs);
        evs
    };
    // Below attempts threshold (<3) does not fire.
    let low = [mk_node(
        NodeGateToolchainState::Failed,
        Some(NodeGateToolchainReason::ProbeFailed),
        2,
    )];
    assert!(run(Some(&target), &low).is_empty());
    // At attempts >= 3 fires gate_toolchain_unhealthy.
    let failed3 = [mk_node(
        NodeGateToolchainState::Failed,
        Some(NodeGateToolchainReason::ProbeFailed),
        3,
    )];
    let fired = run(Some(&target), &failed3);
    assert!(fired.iter().any(|e| matches!(
        e,
        Event::Fire { key, kind, .. }
        if key == "gate_toolchain_unhealthy:n252" && *kind == "gate_toolchain_unhealthy"
    )));
    // Syncing retry keeps alert open without flapping.
    let syncing = [mk_node(NodeGateToolchainState::Syncing, None, 3)];
    assert!(run(Some(&target), &syncing).is_empty());
    // Further failure updates evidence.
    let failed4 = [mk_node(
        NodeGateToolchainState::Failed,
        Some(NodeGateToolchainReason::HashMismatch),
        4,
    )];
    assert!(
        run(Some(&target), &failed4)
            .iter()
            .any(|e| matches!(e, Event::Update { .. }))
    );
    // Ready auto-clears the open alert.
    let ready = [mk_node(NodeGateToolchainState::Ready, None, 0)];
    assert!(
        run(Some(&target), &ready)
            .iter()
            .any(|e| matches!(e, Event::Clear { .. }))
    );
}

#[test]
fn monitor_restart_rebuilds_open_alerts_and_clears_on_recovery_contract() {
    in_schema("alerts_restart_s36b", |store, client| {
        let source = "/live/missions/spawn.git";
        let commit = "a".repeat(40);
        let req_id = record(
            client,
            2,
            &json!({
                "type": "source.push_requested",
                "source": source,
                "commit": commit,
                "ref": format!("refs/spawn-owner/{commit}")
            }),
            false,
        )
        .0;

        let mut m1 = Monitor::with(settings());
        m1.check(store).unwrap();
        assert_eq!(
            store
                .open_alert_rows_of(&["owner_request_waiting"])
                .unwrap()
                .len(),
            1
        );

        let mut m2 = Monitor::with(settings());
        m2.check(store).unwrap();
        assert_eq!(
            store
                .open_alert_rows_of(&["owner_request_waiting"])
                .unwrap()
                .len(),
            1
        );

        record(
            client,
            0,
            &json!({
                "type": "source.moved",
                "source": source,
                "from": "0".repeat(40),
                "to": commit,
                "request": req_id,
                "by": "human"
            }),
            false,
        );
        let mut m3 = Monitor::with(settings());
        m3.check(store).unwrap();
        assert!(
            store
                .open_alert_rows_of(&["owner_request_waiting"])
                .unwrap()
                .is_empty()
        );
    });
}

#[test]
fn server_error_episode_key_fire_update_and_quiet_clear_contract() {
    let fp = "0123456789abcdef";
    let key = episode_key(Service::SpawnServe, fp, 1_000);
    assert_eq!(key, "server_error:serve:0123456789abcdef:1000");
    assert!(parse_episode_key(&key).is_some());
    assert!(parse_episode_key("server_error:serve:0123456789abcdef").is_some());

    let path = std::env::temp_dir().join(format!("se-s36b-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let spool = Spool::new(path.clone());
    let mk = |at_ms: i64| ServerErrorRecord {
        service: Service::SpawnServe,
        route: "/api/home".into(),
        status: 500,
        fingerprint: fp.into(),
        summary: "boom".into(),
        at_ms,
        build_sha: None,
    };
    spool.append(&mk(1_000)).unwrap();

    let mut cfg = settings();
    cfg.server_error_log = Some(path.clone());
    let mut m = Monitor::with(cfg);
    let mut run = |now: i64| -> Vec<Event> {
        let (mut out, mut lines) = (Vec::new(), Vec::new());
        m.read_server_errors(now, &mut out, &mut lines);
        let evs = decided(&m, out);
        commit(&mut m, &evs);
        evs
    };
    assert_eq!(fires(&run(2_000)), [key.as_str()]);
    spool.append(&mk(3_000)).unwrap();
    assert!(run(4_000).iter().any(|e| matches!(e, Event::Update { .. })));
    assert!(
        run(3_000 + 1_800_000)
            .iter()
            .any(|e| matches!(e, Event::Clear { .. }))
    );

    // Transient 503 (e.g. rolling deploy PG lock timeout) requires 3 hits within
    // the window, then clears after 3m quiet, not 30m.
    let fp_503 = "abcdef0123456789";
    let t_503 = 3_000 + 1_900_000;
    let mk_503 = |at_ms: i64| ServerErrorRecord {
        service: Service::SpawnServe,
        route: "/api/home".into(),
        status: 503,
        fingerprint: fp_503.into(),
        summary: "busy".into(),
        at_ms,
        build_sha: None,
    };
    let key_503 = episode_key(Service::SpawnServe, fp_503, t_503);
    spool.append(&mk_503(t_503)).unwrap();
    assert!(
        fires(&run(t_503 + 1_000)).is_empty(),
        "single 503 hit must not fire"
    );
    spool.append(&mk_503(t_503 + 10_000)).unwrap();
    assert!(
        fires(&run(t_503 + 11_000)).is_empty(),
        "two 503 hits must not fire"
    );
    spool.append(&mk_503(t_503 + 20_000)).unwrap();
    let fired = run(t_503 + 21_000);
    assert_eq!(fires(&fired), [key_503.as_str()]);
    assert!(
        fired
            .iter()
            .any(|e| matches!(e, Event::Fire { key, evidence, .. }
            if key == &key_503 && evidence["count"] == 3)),
        "third 503 hit fires with count 3"
    );
    assert!(
        run(t_503 + 20_000 + 179_000).is_empty(),
        "503 episode must stay open before transient quiet threshold"
    );
    assert!(
        run(t_503 + 20_000 + 180_000)
            .iter()
            .any(|e| matches!(e, Event::Clear { key, .. } if key == &key_503)),
        "503 episode must clear after 3m quiet"
    );
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(format!("{}.lock", path.display()));
}

#[test]
fn transient_503_below_threshold_hits_prune_without_firing() {
    fn step(m: &mut Monitor, now: i64) -> Vec<Event> {
        let (mut out, mut lines) = (Vec::new(), Vec::new());
        m.read_server_errors(now, &mut out, &mut lines);
        let evs = decided(m, out);
        commit(m, &evs);
        evs
    }
    let fp = "fedcba9876543210";
    let path = std::env::temp_dir().join(format!("se-503-prune-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let spool = Spool::new(path.clone());
    let mk = |at_ms: i64| ServerErrorRecord {
        service: Service::SpawnServe,
        route: "/api/home".into(),
        status: 503,
        fingerprint: fp.into(),
        summary: "busy".into(),
        at_ms,
        build_sha: None,
    };
    let mut cfg = settings();
    cfg.server_error_log = Some(path.clone());
    let mut m = Monitor::with(cfg);

    let t0 = 1_000;
    spool.append(&mk(t0)).unwrap();
    assert!(step(&mut m, t0 + 1_000).is_empty());
    spool.append(&mk(t0 + 10_000)).unwrap();
    assert!(step(&mut m, t0 + 11_000).is_empty());
    let first_key = episode_key(Service::SpawnServe, fp, t0);
    assert!(m.server_episodes.contains_key(&first_key));

    // Quiet for >= 180_000ms: the un-fired 1-2 hit episode is pruned without firing.
    assert!(step(&mut m, t0 + 10_000 + 180_000).is_empty());
    assert!(!m.server_episodes.contains_key(&first_key));
    assert!(!m.known.contains_key(&first_key));
    assert!(!m.server_shape_current.values().any(|k| k == &first_key));

    // A later single 503 starts a fresh episode and also does not fire.
    let t1 = t0 + 10_000 + 190_000;
    spool.append(&mk(t1)).unwrap();
    let fresh_key = episode_key(Service::SpawnServe, fp, t1);
    assert_ne!(fresh_key, first_key);
    assert!(step(&mut m, t1 + 1_000).is_empty());
    assert!(m.server_episodes.contains_key(&fresh_key));
    assert!(!m.known.contains_key(&fresh_key));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(format!("{}.lock", path.display()));
}

#[test]
fn source_main_red_fire_update_and_clear_contract() {
    let mut m = Monitor::with(settings());
    let mut run = |now: i64, val: serde_json::Value| -> Vec<Event> {
        let mut out = Vec::new();
        m.source_reds(now, &val, &mut out);
        let evs = decided(&m, out);
        commit(&mut m, &evs);
        evs
    };
    let row = |cnt: i64| {
        json!({"reds": [{
            "source": "/data01/spawn", "event": 42, "main": "a".repeat(40),
            "scenario": "check-tests.sh", "since_ms": 1_000, "red_ms": 2_000, "probed_ms": 3_000,
            "failure_count": cnt, "failure_names": ["t1"], "failure_classes": ["ClassA"],
            "tasks": [{"id": 3}], "missions": [3]
        }]})
    };
    assert!(
        run(5_000, row(2))
            .iter()
            .any(|e| matches!(e, Event::Fire { kind, .. } if *kind == "source_main_red"))
    );
    assert!(
        run(6_000, row(5))
            .iter()
            .any(|e| matches!(e, Event::Update { .. }))
    );
    assert!(
        run(7_000, json!({"reds": []}))
            .iter()
            .any(|e| matches!(e, Event::Clear { .. }))
    );
}

const T0: i64 = 1_760_000_000_000;

#[test]
fn retired_task_stalled_alerts_auto_clear_and_never_fire() {
    let mut m = monitor();
    m.seed_rows(&json!([
        {"key": "task_stalled:1:100", "kind": "task_stalled", "subject": "task #1", "state": "open", "evidence": {"task": 1}, "fired_event_id": 1, "fired_at_ms": T0},
        {"key": "task_revise_stalled:2:200", "kind": "task_revise_stalled", "subject": "task #2", "state": "open", "evidence": {"task": 2}, "fired_event_id": 2, "fired_at_ms": T0},
        {"key": "task_gate_wait_stalled:3:300", "kind": "task_gate_wait_stalled", "subject": "task #3", "state": "open", "evidence": {"task": 3}, "fired_event_id": 3, "fired_at_ms": T0},
        {"key": "agent_stuck:session_supervisor:400", "kind": "agent_stuck", "subject": "session_supervisor", "state": "open", "evidence": {"stuck": 0.5}, "fired_event_id": 4, "fired_at_ms": T0},
        {"key": "memory_low:1", "kind": "memory_low", "subject": "host", "state": "open", "evidence": {}, "fired_event_id": 5, "fired_at_ms": T0},
    ]));
    feed(
        &mut m,
        10,
        T0,
        json!({"type": "task.assigned", "id": 1, "mission_id": 4, "agent_id": "a", "objective": null}),
    );
    feed(
        &mut m,
        11,
        T0 + 1_000,
        json!({"type": "task.delivered", "id": 1}),
    );
    feed(
        &mut m,
        12,
        T0 + 2_000,
        json!({"type": "task.reported", "id": 1}),
    );

    let mut out = Vec::new();
    m.bounds(T0 + 86_400_000, &mut out);
    let evs = decided(&m, out);
    commit(&mut m, &evs);

    let cleared: Vec<&str> = evs
        .iter()
        .filter_map(|e| match e {
            Event::Clear { key, evidence }
                if evidence["reason"].as_str() == Some("retired alert kind") =>
            {
                Some(key.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        cleared,
        vec![
            "agent_stuck:session_supervisor:400",
            "task_gate_wait_stalled:3:300",
            "task_revise_stalled:2:200",
            "task_stalled:1:100",
        ]
    );
    assert!(fires(&evs).is_empty());
    assert!(m.is_open("memory_low:1"));
}

#[test]
fn alerts_judge_each_and_batched_sql_start_step_through_postgres_contract() {
    let schema = spawn_postgres::testing::TestSchema::new("alerts_store_s36b");
    let store = schema.store();

    for key in ["k:1", "k:2"] {
        store
            .alert_record(&json!({
                "type": "alert.fired", "key": key, "kind": "memory_low",
                "subject": "host", "evidence": {}, "text": "t", "notice": false,
            }))
            .unwrap();
    }
    let keys = |xs: &[&str]| xs.iter().map(ToString::to_string).collect::<Vec<_>>();
    let mut said = Vec::new();
    assert_eq!(
        judge_each(
            &store,
            &keys(&["k:1", "missing:key", "k:2"]),
            "stale",
            &mut |l| said.push(l)
        ),
        1
    );
    assert!(said[0].is_ok() && said[1].is_err() && said[2].is_ok());

    // Wave S2A batched SQL end-to-end: Monitor::start (`alert_startup` + `alert_changes`) and
    // Monitor::check (`alert_changes` + `alert_periodic`) run cleanly over real execution lifecycle.
    let agent = AgentId::new("agent_st_1").unwrap();
    let session = SessionId::new("session_st_1").unwrap();
    let exec = ExecutionId::new("exec_st_1").unwrap();
    store
        .append(NewEvent {
            agent_id: agent.clone(),
            session_id: session.clone(),
            execution_id: Some(exec.clone()),
            source: Source::Bridge,
            source_event_id: Some("st-1".into()),
            kind: EventKind::ExecutionStarted {
                engine: ENGINE.into(),
                workspace: WorkspaceId::new("1:/ws").unwrap(),
                command_id: CommandId(1),
                fork: None,
                model: ModelProfile::Default,
                transcript_from: None,
                launch: None,
            },
        })
        .unwrap();
    let obs = Observation::basic(
        SemanticState::Unknown,
        None,
        SessionSeq(1),
        Confidence::new(1.0).unwrap(),
        "jev",
    );
    store
        .append(NewEvent {
            agent_id: agent.clone(),
            session_id: session.clone(),
            execution_id: Some(exec.clone()),
            source: Source::Observer,
            source_event_id: Some("st-2".into()),
            kind: EventKind::ObservationRecorded { observation: obs },
        })
        .unwrap();

    let mut mon = Monitor::with(settings());
    let mut lines = Vec::new();
    mon.start(&store, &mut lines).unwrap();
    let _ = mon.check(&store);

    store
        .append(NewEvent {
            agent_id: agent,
            session_id: session,
            execution_id: Some(exec),
            source: Source::Bridge,
            source_event_id: Some("st-3".into()),
            kind: EventKind::ExecutionEnded {
                cause: EndCause::Stopped,
                exit_code: None,
                signal: None,
                evidence: None,
            },
        })
        .unwrap();
    let _ = mon.check(&store);
    assert!(
        store
            .open_alert_rows_of(&["agent_stuck"])
            .unwrap()
            .is_empty()
    );
}

fn write_healthy_graft_sample(dir: &std::path::Path, host: &str, at_ms: i64) {
    let sample = json!({
        "host": host,
        "ts": "2026-12-24T04:30:00Z",
        "at_ms": at_ms - 60_000,
        "active": true,
        "health_ok": true,
        "alerts": [],
    });
    std::fs::write(
        dir.join(format!("{host}.jsonl")),
        format!("{}\n", serde_json::to_string(&sample).unwrap()),
    )
    .unwrap();
}

fn write_graft_sample(
    dir: &std::path::Path,
    host: &str,
    at_ms: i64,
    alerts: &[&str],
    health_ok: bool,
    active: bool,
) {
    let sample = json!({
        "host": host,
        "ts": "2026-12-25T01:23:58Z",
        "at_ms": at_ms,
        "active": active,
        "health_ok": health_ok,
        "alerts": alerts,
    });
    std::fs::write(
        dir.join(format!("{host}.jsonl")),
        format!("{}\n", serde_json::to_string(&sample).unwrap()),
    )
    .unwrap();
}

fn fire_patrol_graft_alert(store: &PostgresStore, key: &str, text: &str) {
    store
        .alert_record(&json!({
            "type": "alert.fired", "key": key, "kind": "graft_unhealthy",
            "subject": "graftd",
            "evidence": {"source": "ops_patrol"},
            "text": text, "notice": false,
        }))
        .unwrap();
}

fn fire_graft_monitor_alert(
    store: &PostgresStore,
    key: &str,
    kind: &str,
    subject: &str,
    text: &str,
) {
    store
        .alert_record(&json!({
            "type": "alert.fired", "key": key, "kind": kind, "subject": subject,
            "evidence": {"source": "graft_monitor"}, "text": text, "notice": false,
        }))
        .unwrap();
}

fn graft_open_subjects(store: &PostgresStore) -> std::collections::BTreeMap<String, String> {
    store
        .open_alert_rows_of(&["graft_host_alert", "graft_watchdog_stale"])
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["key"].as_str().unwrap().to_string(),
                r["subject"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

/// Assert every open graft-monitor alert folded to `cleared` and that its
/// `alert.cleared` control record names the same non-empty key/kind/subject.
fn assert_graft_clears_accepted(
    client: &mut postgres::Client,
    open_subject: &std::collections::BTreeMap<String, String>,
) {
    let rows = client
        .query(
            "select key, kind, subject, state, cleared_at_ms is not null as cleared \
             from spawn_alerts \
             where key in ('graft_host_alert:desktop', 'graft_watchdog_stale:laptop') \
             order by key",
            &[],
        )
        .unwrap();
    assert_eq!(rows.len(), open_subject.len());
    for row in &rows {
        let key: String = row.get(0);
        let kind: String = row.get(1);
        let subject: String = row.get(2);
        let state: String = row.get(3);
        let cleared: bool = row.get(4);
        assert_eq!(state, "cleared", "{key}");
        assert!(cleared, "{key}");
        assert!(!key.is_empty() && !kind.is_empty() && !subject.is_empty());
        assert_eq!(subject, open_subject[&key]);
    }
    let records = client
        .query(
            "select e.kind -> 'detail' -> 'record' as rec \
             from spawn_events e \
             where e.event_name = 'control.recorded' \
               and e.kind -> 'detail' -> 'record' ->> 'type' = 'alert.cleared' \
             order by e.id",
            &[],
        )
        .unwrap();
    assert_eq!(
        records.len(),
        open_subject.len(),
        "one accepted clear per open alert"
    );
    for row in &records {
        let rec: Value = row.get::<_, Value>("rec");
        let key = rec["key"].as_str().expect("clear key");
        let kind = rec["kind"].as_str().expect("clear kind");
        let subject = rec["subject"].as_str().expect("clear subject");
        assert!(!key.is_empty(), "clear record must name a key: {rec}");
        assert!(!kind.is_empty(), "clear record must name a kind: {rec}");
        assert!(
            !subject.is_empty(),
            "clear record must name a subject: {rec}"
        );
        assert_eq!(subject, open_subject[key]);
        assert_eq!(rec["evidence"]["source"], json!("graft_monitor"));
    }
}

#[test]
fn graft_monitor_healthy_sync_records_subject_bearing_clears_contract() {
    // Regression (2026-12-24): the graft_monitor clear branch built
    // `alert.cleared` without `subject`, so `spawn_alert_record` rejected it
    // ("an alert record names a key, a kind and a subject") and the swallowed
    // error left `graft_host_alert` / `graft_watchdog_stale` open forever.
    let at_ms = 1_798_100_000_000_i64;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("spawn-gm-clear-{}-{nanos:x}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    write_healthy_graft_sample(&dir, "desktop", at_ms);
    write_healthy_graft_sample(&dir, "laptop", at_ms);

    in_schema("graft_clear_subject", |store, client| {
        // An open host alert and an open stale-watchdog alert, both recovered
        // by the fresh healthy samples written above.
        fire_graft_monitor_alert(
            store,
            "graft_host_alert:desktop",
            "graft_host_alert",
            "desktop",
            "graft host alert: graft_unhealthy_peers",
        );
        fire_graft_monitor_alert(
            store,
            "graft_watchdog_stale:laptop",
            "graft_watchdog_stale",
            "laptop",
            "graft watchdog on laptop stale for 20m",
        );
        let open_subject = graft_open_subjects(store);
        assert_eq!(open_subject["graft_host_alert:desktop"], "desktop");
        assert_eq!(open_subject["graft_watchdog_stale:laptop"], "laptop");

        super::sync_graft_monitor_alerts_in(
            store,
            &dir,
            at_ms,
            &["desktop".to_string(), "laptop".to_string()],
        );

        // Empty open set means both clear records were accepted by
        // `spawn_alert_record` (a rejection would leave the rows open).
        let open_after = store
            .open_alert_rows_of(&["graft_host_alert", "graft_watchdog_stale"])
            .unwrap();
        assert!(
            open_after.is_empty(),
            "healthy samples must clear both graft monitor alerts: {open_after:?}"
        );
        assert_graft_clears_accepted(client, &open_subject);

        // Second episode for desktop must fire with a distinct episode key (not collide
        // with the cleared legacy key `graft_host_alert:desktop`) and clear on recovery.
        let t2 = at_ms + 60_000;
        let bad = json!({
            "host": "desktop", "ts": "2026-12-24T04:31:00Z", "at_ms": t2,
            "active": true, "health_ok": false, "alerts": ["graft_unhealthy_peers"],
        });
        std::fs::write(
            dir.join("desktop.jsonl"),
            format!("{}\n", serde_json::to_string(&bad).unwrap()),
        )
        .unwrap();
        let hosts = ["desktop".to_string(), "laptop".to_string()];
        super::sync_graft_monitor_alerts_in(store, &dir, t2, &hosts);
        let open_ep2 = store.open_alert_rows_of(&["graft_host_alert"]).unwrap();
        assert_eq!(open_ep2.len(), 1, "second episode must fire: {open_ep2:?}");
        assert_eq!(open_ep2[0]["key"], format!("graft_host_alert:desktop:{t2}"));

        // Repeating sync while still unhealthy must not duplicate the open episode.
        super::sync_graft_monitor_alerts_in(store, &dir, t2 + 30_000, &hosts);
        assert_eq!(
            store
                .open_alert_rows_of(&["graft_host_alert"])
                .unwrap()
                .len(),
            1
        );

        let t3 = t2 + 60_000;
        write_healthy_graft_sample(&dir, "desktop", t3);
        super::sync_graft_monitor_alerts_in(store, &dir, t3, &hosts);
        assert!(
            store
                .open_alert_rows_of(&["graft_host_alert", "graft_watchdog_stale"])
                .unwrap()
                .is_empty()
        );
    });

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn graft_monitor_peers_alert_suppressed_when_patrol_alert_already_open() {
    // Regression (2026-12-25 01:23-02:00 UTC): one unhealthy-peers incident
    // fired both `graft_host_alert:desktop:<ts>` and
    // `graft_unhealthy:graftd:<ts>` and doubled the ops wakes. When the patrol
    // alert already owns the peers condition, the monitor sync must not emit a
    // duplicate host row; co-reported non-peers codes still alert independently.
    let at_ms = 1_798_162_112_000_i64;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("spawn-gm-dedup-{}-{nanos:x}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let hosts = ["desktop".to_string()];

    in_schema("graft_dup_patrol_open", |store, _client| {
        fire_patrol_graft_alert(
            store,
            &format!("graft_unhealthy:graftd:{at_ms}"),
            "unhealthy graft peers: thinkseek/spawn",
        );

        // Peers-only sample: no host alert, patrol row untouched.
        write_graft_sample(
            &dir,
            "desktop",
            at_ms,
            &["graft_unhealthy_peers"],
            false,
            true,
        );
        super::sync_graft_monitor_alerts_in(store, &dir, at_ms, &hosts);
        assert!(
            store
                .open_alert_rows_of(&["graft_host_alert"])
                .unwrap()
                .is_empty(),
            "peers-only host alert must be suppressed by the open patrol alert"
        );
        let patrol = store.open_alert_rows_of(&["graft_unhealthy"]).unwrap();
        assert_eq!(patrol.len(), 1);
        assert_eq!(patrol[0]["key"], format!("graft_unhealthy:graftd:{at_ms}"));

        // Mixed sample: rss_warn is an independent problem and still fires,
        // while the peers code is not duplicated into the host row.
        let t2 = at_ms + 60_000;
        write_graft_sample(
            &dir,
            "desktop",
            t2,
            &["graft_unhealthy_peers", "graft_rss_warn"],
            false,
            true,
        );
        super::sync_graft_monitor_alerts_in(store, &dir, t2, &hosts);
        let host = store.open_alert_rows_of(&["graft_host_alert"]).unwrap();
        assert_eq!(
            host.len(),
            1,
            "rss_warn must still raise a host alert: {host:?}"
        );
        let text = host[0]["text"].as_str().unwrap();
        assert!(text.contains("graft_rss_warn"), "{text}");
        assert!(
            !text.contains("graft_unhealthy_peers"),
            "peers code already owned by patrol, text={text}"
        );

        // Recovery (healthy sample) clears the independent rss host row; the
        // patrol row is owned and cleared by the patrol producer itself.
        let t3 = t2 + 60_000;
        write_healthy_graft_sample(&dir, "desktop", t3);
        super::sync_graft_monitor_alerts_in(store, &dir, t3, &hosts);
        assert!(
            store
                .open_alert_rows_of(&["graft_host_alert"])
                .unwrap()
                .is_empty(),
            "healthy sample must clear the host alert"
        );
        assert_eq!(
            store
                .open_alert_rows_of(&["graft_unhealthy"])
                .unwrap()
                .len(),
            1,
            "monitor sync must not clear patrol-owned alerts"
        );
    });

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn graft_monitor_peers_alert_fires_and_clears_without_patrol_alert() {
    let at_ms = 1_798_161_838_779_i64;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("spawn-gm-only-{}-{nanos:x}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let hosts = ["desktop".to_string()];

    in_schema("graft_only_monitor", |store, _client| {
        // Only the monitor source reports the condition: it fires normally.
        write_graft_sample(
            &dir,
            "desktop",
            at_ms,
            &["graft_unhealthy_peers"],
            false,
            true,
        );
        super::sync_graft_monitor_alerts_in(store, &dir, at_ms, &hosts);
        let open = store.open_alert_rows_of(&["graft_host_alert"]).unwrap();
        assert_eq!(
            open.len(),
            1,
            "monitor-only peers failure must alert: {open:?}"
        );
        assert_eq!(open[0]["key"], format!("graft_host_alert:desktop:{at_ms}"));
        assert_eq!(open[0]["text"], "graft host alert: graft_unhealthy_peers");

        // Recovery clears the monitor-owned row.
        let t2 = at_ms + 60_000;
        write_healthy_graft_sample(&dir, "desktop", t2);
        super::sync_graft_monitor_alerts_in(store, &dir, t2, &hosts);
        assert!(
            store
                .open_alert_rows_of(&["graft_host_alert"])
                .unwrap()
                .is_empty(),
            "healthy sample must clear the monitor alert"
        );
    });

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn controller_behind_alert_handles_multibyte_utf8_prefixes() {
    let mut m = monitor();
    m.settings.controller_behind_ms = 1_000;
    let mut behind = std::collections::BTreeMap::new();
    behind.insert(7, ("fix/1.0é".to_string(), "land/1.0é".to_string()));
    assert!(m.controller_events(&behind, 10_000).is_empty());
    let events = m.controller_events(&behind, 11_000);
    assert_eq!(fires(&events), ["controller_behind:7:10000"]);
    let text = events
        .iter()
        .find_map(|e| match e {
            Event::Fire { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .expect("fired text");
    assert!(
        text.contains("fix/1.0é") && text.contains("land/1.0 "),
        "{text}"
    );
}

fn write_graft_json(dir: &std::path::Path, host: &str, sample: &Value) {
    std::fs::write(
        dir.join(format!("{host}.jsonl")),
        format!("{}\n", serde_json::to_string(sample).unwrap()),
    )
    .unwrap();
}

#[test]
fn graft_host_alert_evidence_extracts_structured_fields_and_leaves_missing_absent() {
    let at_ms = 1_798_300_000_000_i64;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("spawn-gm-ev-{}-{nanos:x}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    write_graft_json(
        &dir,
        "n252",
        &json!({
            "host": "n252", "ts": "2026-12-30T17:00:00Z", "at_ms": at_ms,
            "active": true, "health_ok": false, "alerts": ["graft_unhealthy_peers"],
            "unhealthy_peers": ["thinkseek/spawn"], "repo": "thinkseek/spawn", "peer": "origin",
            "local_oid": "aaaa1111bbbb2222cccc3333dddd4444eeee5555",
            "peer_oid": "9999888877776666555544443333222211110000",
            "reason": "diverged push https://user:secretPass123@github.com/thinkseek/spawn.git",
        }),
    );
    write_graft_json(
        &dir,
        "desktop",
        &json!({
            "host": "desktop", "ts": "2026-12-30T17:00:00Z", "at_ms": at_ms,
            "active": true, "health_ok": false, "alerts": ["graft_unhealthy_peers"],
            "unhealthy_peers": ["thinkseek/graft"],
            "repos": [
                {"repo": "thinkseek/ok", "peer": {"state": {"kind": "synced"}}},
                {"repo": "thinkseek/graft", "peer": {
                    "name": "peer-east", "state": {"kind": "errored"}, "relation": {"kind": "diverged"},
                    "staged_oid": "1234abcd", "last_synced_oid": "5678ef01", "last_error": "fast-forward refused",
                }}
            ],
        }),
    );
    write_graft_json(
        &dir,
        "laptop",
        &json!({
            "host": "laptop", "ts": "2026-12-30T17:00:00Z", "at_ms": at_ms,
            "active": true, "health_ok": false, "alerts": [],
        }),
    );

    let hosts = [
        "n252".to_string(),
        "desktop".to_string(),
        "laptop".to_string(),
        "missing".to_string(),
    ];
    let entries = super::desired_graft_monitor_alert_entries(&dir, at_ms, &hosts);
    let by_key: std::collections::BTreeMap<&str, &serde_json::Value> = entries
        .iter()
        .map(|e| (e.key_prefix.as_str(), &e.evidence))
        .collect();

    let ev_n252 = by_key["graft_host_alert:n252"];
    assert_eq!(
        (
            &ev_n252["repo"],
            &ev_n252["peer"],
            &ev_n252["local_oid"],
            &ev_n252["peer_oid"]
        ),
        (
            &json!("thinkseek/spawn"),
            &json!("origin"),
            &json!("aaaa1111bbbb2222cccc3333dddd4444eeee5555"),
            &json!("9999888877776666555544443333222211110000"),
        )
    );
    let n252_reason = ev_n252["reason"].as_str().unwrap();
    assert!(n252_reason.contains("diverged push") && !n252_reason.contains("secretPass123"));

    let ev_desktop = by_key["graft_host_alert:desktop"];
    assert_eq!(
        (
            &ev_desktop["repo"],
            &ev_desktop["peer"],
            &ev_desktop["local_oid"],
            &ev_desktop["peer_oid"],
            &ev_desktop["reason"]
        ),
        (
            &json!("thinkseek/graft"),
            &json!("peer-east"),
            &json!("1234abcd"),
            &json!("5678ef01"),
            &json!("fast-forward refused"),
        )
    );

    let ev_laptop = by_key["graft_host_alert:laptop"];
    assert_eq!(ev_laptop["reason"], "graftd_health_check_failed");
    assert!(
        ["repo", "peer", "local_oid", "peer_oid"]
            .iter()
            .all(|k| ev_laptop.get(*k).is_none())
    );
    assert_eq!(
        by_key["graft_watchdog_stale:missing"]["reason"],
        "never_reported"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn graft_monitor_sync_persists_evidence_and_cleans_mixed_suppressed_evidence() {
    let at_ms = 1_798_300_000_000_i64;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("spawn-gm-ev-pg-{}-{nanos:x}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let hosts = ["desktop".to_string()];

    in_schema("graft_ev_persist", |store, _client| {
        fire_patrol_graft_alert(
            store,
            &format!("graft_unhealthy:graftd:{at_ms}"),
            "unhealthy graft peers: thinkseek/spawn",
        );
        let mixed = json!({
            "host": "desktop",
            "ts": "2026-12-30T17:00:00Z",
            "at_ms": at_ms,
            "active": true,
            "health_ok": false,
            "alerts": ["graft_unhealthy_peers", "graft_rss_warn"],
            "unhealthy_peers": ["thinkseek/spawn"],
        });
        std::fs::write(
            dir.join("desktop.jsonl"),
            format!("{}\n", serde_json::to_string(&mixed).unwrap()),
        )
        .unwrap();

        super::sync_graft_monitor_alerts_in(store, &dir, at_ms, &hosts);
        let rows = store.open_alert_rows_of(&["graft_host_alert"]).unwrap();
        assert_eq!(rows.len(), 1);
        let ev = &rows[0]["evidence"];
        assert_eq!(ev["source"], "graft_monitor");
        assert_eq!(ev["host"], "desktop");
        assert_eq!(ev["alerts"], json!(["graft_rss_warn"]));
        assert_eq!(ev["reason"], "graft_rss_warn");
        assert!(ev.get("unhealthy_peers").is_none());
        assert!(ev.get("repo").is_none());
        assert!(ev.get("peer").is_none());
        assert!(
            !super::graft_host_row_reports_unhealthy_peers(&rows[0]),
            "filtered mixed row must not falsely report unhealthy_peers: {}",
            rows[0]
        );
    });

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn monitor_sweep_notices_prunes_old_notices_and_keeps_open_and_known_consistent() {
    in_schema("alerts_sweep_notices", |store, client| {
        let now_ms: i64 = client
            .query_one("select spawn_now_ms()", &[])
            .unwrap()
            .get(0);
        let old_ms = now_ms - (20 * 86_400_000);
        store
            .alert_record(&json!({
                "type": "alert.fired", "key": "task_state:1:1", "kind": "task_state",
                "subject": "task #1", "evidence": {"task": 1}, "text": "old notice", "notice": true,
            }))
            .unwrap();
        store
            .alert_record(&json!({
                "type": "alert.fired", "key": "memory_low:1", "kind": "memory_low",
                "subject": "host", "evidence": {"mb": 100}, "text": "open alert", "notice": false,
            }))
            .unwrap();
        client
            .execute(
                "update spawn_alerts set fired_at_ms = $1 where key in ('task_state:1:1', 'memory_low:1')",
                &[&old_ms],
            )
            .unwrap();

        let mut m = monitor();
        m.known.insert(
            "task_state:1:1".to_string(),
            super::state::Row {
                kind: "task_state".to_string(),
                subject: "task #1".to_string(),
                state: "notice".to_string(),
                evidence: json!({}),
                fired_event_id: 1,
                fired_at_ms: old_ms,
            },
        );
        m.known.insert(
            "memory_low:1".to_string(),
            super::state::Row {
                kind: "memory_low".to_string(),
                subject: "host".to_string(),
                state: "open".to_string(),
                evidence: json!({}),
                fired_event_id: 2,
                fired_at_ms: old_ms,
            },
        );

        let mut lines = Vec::new();
        m.sweep_notices(store, now_ms, &mut lines);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("pruned 1 historical notices")),
            "{lines:?}"
        );
        assert!(!m.known.contains_key("task_state:1:1"));
        assert!(m.known.contains_key("memory_low:1"));

        let keys: Vec<String> = client
            .query("select key from spawn_alerts order by key", &[])
            .unwrap()
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(keys, vec!["memory_low:1"]);
    });
}

#[test]
fn external_alert_cleared_and_p0001_sync_known_state_contract() {
    let mut m = monitor();
    m.known.insert(
        "mission_idle:1:294778".to_string(),
        super::state::Row {
            kind: "mission_idle".to_string(),
            subject: "mission #1".to_string(),
            state: "open".to_string(),
            evidence: json!({"mission": 1, "event_id": 294_778}),
            fired_event_id: 294_779,
            fired_at_ms: 1_000,
        },
    );
    let mut out = Vec::new();
    m.feed(
        375_904,
        2_000,
        &json!({
            "type": "alert.cleared",
            "key": "mission_idle:1:294778",
            "kind": "mission_idle",
            "subject": "mission #1",
            "evidence": {"source": "alert_resolve"},
        }),
        &mut out,
    );
    assert!(out.is_empty());
    assert!(!m.is_open("mission_idle:1:294778"));
    assert!(m.open_keys("mission_idle", "mission #1").is_empty());

    // Defense in depth: if a concurrent external clear races with flush and
    // Postgres returns P0001 as StoreError::Backend, mark known cleared so
    // the monitor stops retrying on subsequent ticks.
    m.known.insert(
        "backup_budget:500".to_string(),
        super::state::Row {
            kind: "backup_budget".to_string(),
            subject: "r2".to_string(),
            state: "open".to_string(),
            evidence: json!({"event_id": 500}),
            fired_event_id: 501,
            fired_at_ms: 1_000,
        },
    );
    let mut lines = Vec::new();
    let clear_ev = vec![Event::clear(
        "backup_budget:500".to_string(),
        json!({"event_id": 502}),
    )];
    let mut writes = 0usize;
    m.flush_with(3_000, &clear_ev, &mut lines, |_| {
        writes += 1;
        Err(spawn_core::port::StoreError::Backend(
            "alert backup_budget:500 is not open: nothing to clear (P0001)".to_string(),
        ))
    });
    assert_eq!(writes, 1);
    assert!(!m.is_open("backup_budget:500"));

    // Second flush with the same clear event must now be a no-op (zero writes).
    m.flush_with(4_000, &clear_ev, &mut lines, |_| {
        writes += 1;
        Ok(999)
    });
    assert_eq!(writes, 1);
}
