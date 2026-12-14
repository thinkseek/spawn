#![cfg(test)]
#![allow(clippy::disallowed_methods)]
use super::cli::{line, window_ms};
use super::host::{Crossing, crossing};
use super::postgres_log::crash_stamp;
use super::scrub::scrub_value;
use super::sources::host_sources;
use super::state::Row;
use super::time::{civil, days_from_civil, parse_span};
use super::{Dispatch, Event, Monitor, Settings, TMPFS_MAGIC, fs_type, scrub, time_text};
use serde_json::{Value, json};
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
        stuck_idle_dwell_ms: 60_000,
        stuck_quiet_dwell_ms: 180_000,
        task_stalled_ms: 1_200_000,
        revise_stall_ms: 3_600_000,
        reported_stall_ms: 7_800_000,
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
    let _ = Dispatch::default();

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

mod archive_failed;
mod database_size;
mod drilled;
mod history_paging;
mod host_fault_streaks;
mod restarts;
mod server_errors;
mod source_reds;
mod stalls;
mod through_the_store;
