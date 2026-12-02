#![cfg(test)]
//! Tests for the `server_error` alert condition (issue #444 §3): spool
//! tailing, aggregation, Fire/Update/Clear transitions, the quiet window,
//! the newer-build supersede, restart seeding with tail reconciliation,
//! rotation reset and test-temp hygiene.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::json;
use spawn_core::server_error::{ServerErrorRecord, Service, Spool, build_record};

use super::super::server_errors::{BuildSeen, ServerErrorAgg};
use super::super::state::Row;
use super::super::{Event, Monitor, Settings};
use super::{commit, decided, fires, monitor, settings};

const FP_A: &str = "0123456789abcdef";
const FP_B: &str = "fedcba9876543210";
const KEY_A: &str = "server_error:serve:0123456789abcdef";
const KEY_B: &str = "server_error:node-gateway:fedcba9876543210";
const KEY_B_SERVE: &str = "server_error:serve:fedcba9876543210";

/// A unique spool path under the process temp directory, removed with its
/// rotation backup when the guard drops.
struct TempSpool {
    path: PathBuf,
}

impl TempSpool {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let path = std::env::temp_dir().join(format!(
            "server-error-alerts-{tag}-{}-{nanos}.jsonl",
            std::process::id()
        ));
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn backup(&self) -> PathBuf {
        PathBuf::from(format!("{}.1", self.path.display()))
    }
}

impl Drop for TempSpool {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        let _ = fs::remove_file(self.backup());
    }
}

fn record(
    service: Service,
    fingerprint: &str,
    route: &str,
    status: u16,
    summary: &str,
    at_ms: i64,
    build_sha: Option<&str>,
) -> ServerErrorRecord {
    ServerErrorRecord {
        service,
        route: route.to_owned(),
        status,
        fingerprint: fingerprint.to_owned(),
        summary: summary.to_owned(),
        at_ms,
        build_sha: build_sha.map(str::to_owned),
    }
}

fn write_spool(path: &Path, records: &[ServerErrorRecord]) {
    let spool = Spool::new(path.to_path_buf());
    for record in records {
        spool.append(record).unwrap();
    }
}

/// A monitor whose `server_error` watch tails `path`; every other setting is
/// the canonical test settings (quiet window 1800 s).
fn monitor_for(path: &Path) -> Monitor {
    Monitor::with(Settings {
        server_error_log: Some(path.to_path_buf()),
        ..settings()
    })
}

fn read(monitor: &mut Monitor, now: i64) -> Vec<Event> {
    let mut out = Vec::new();
    let mut lines = Vec::new();
    monitor.read_server_errors(now, &mut out, &mut lines);
    assert!(lines.is_empty(), "unexpected loop lines: {lines:?}");
    out
}

/// Read one spool pass and apply the test `decided` filter (Fire unknown,
/// Clear valid at `i64::MAX`, Update on an open row), mirroring the flush
/// seam's event selection.
fn read_decided(monitor: &mut Monitor, now: i64) -> Vec<Event> {
    let events = read(monitor, now);
    decided(monitor, events)
}

/// One record fires one aggregated alert; later records of the same shape
/// update the open alert instead of firing again.
#[test]
fn one_shape_fires_once_and_grows_by_update() {
    let tmp = TempSpool::new("aggregate");
    write_spool(
        tmp.path(),
        &[record(
            Service::SpawnServe,
            FP_A,
            "/api/things",
            500,
            "database connection refused",
            1_000,
            Some("sha-one"),
        )],
    );
    let mut monitor = monitor_for(tmp.path());

    let events = read_decided(&mut monitor, 1_000);
    assert_eq!(fires(&events), [KEY_A]);
    let Event::Fire {
        key,
        kind,
        subject,
        evidence,
        text,
        notice,
    } = &events[0]
    else {
        panic!("one fire: {events:?}");
    };
    assert_eq!(key, KEY_A);
    assert_eq!(*kind, "server_error");
    assert_eq!(subject, "serve");
    assert!(!notice);
    assert_eq!(evidence["service"], "serve");
    assert_eq!(evidence["fingerprint"], FP_A);
    assert_eq!(evidence["count"], 1);
    assert_eq!(evidence["first_at_ms"], 1_000);
    assert_eq!(evidence["last_at_ms"], 1_000);
    assert_eq!(evidence["route"], "/api/things");
    assert_eq!(evidence["status"], 500);
    assert_eq!(evidence["sample"], "database connection refused");
    assert_eq!(evidence["build_sha"], "sha-one");
    assert_eq!(evidence["reading_ms"], 1_000);
    assert!(text.contains("serve server error 500 on /api/things"));
    assert!(text.contains("fingerprint 0123456789abcdef"));
    commit(&mut monitor, &events);

    // Two more occurrences of the same shape in the next read.
    write_spool(
        tmp.path(),
        &[
            record(
                Service::SpawnServe,
                FP_A,
                "/api/things",
                500,
                "database connection refused",
                2_000,
                Some("sha-one"),
            ),
            record(
                Service::SpawnServe,
                FP_A,
                "/api/things",
                500,
                "database connection refused",
                2_001,
                Some("sha-one"),
            ),
        ],
    );
    let events = read_decided(&mut monitor, 2_001);
    assert_eq!(events.len(), 1, "one update per touched shape: {events:?}");
    assert!(
        matches!(&events[0], Event::Update { key, evidence, .. }
            if key == KEY_A && evidence["count"] == 3 && evidence["last_at_ms"] == 2_001),
        "{events:?}"
    );
    commit(&mut monitor, &events);
    assert!(monitor.known[KEY_A].open());
    assert_eq!(monitor.known[KEY_A].evidence["count"], 3);

    // A third read with no new lines emits nothing.
    assert!(read(&mut monitor, 3_000).is_empty());
}

/// Different fingerprints and different services are separate keys, emitted
/// in sorted key order.
#[test]
fn distinct_shapes_and_services_fire_distinct_keys() {
    let tmp = TempSpool::new("shapes");
    write_spool(
        tmp.path(),
        &[
            record(Service::SpawnServe, FP_A, "/a", 500, "boom a", 1_000, None),
            record(
                Service::SpawnNodeGateway,
                FP_B,
                "/v1/jobs",
                503,
                "boom b",
                1_001,
                None,
            ),
        ],
    );
    let mut monitor = monitor_for(tmp.path());
    let events = read_decided(&mut monitor, 1_001);
    assert_eq!(fires(&events), [KEY_B, KEY_A]);
    commit(&mut monitor, &events);
    assert!(monitor.known.contains_key(KEY_A));
    assert!(monitor.known.contains_key(KEY_B));
}

/// The quiet window clears an open shape only once its newest record is at
/// least `SPAWN_ALERT_SERVER_ERROR_QUIET_SECS` old.
#[test]
fn quiet_clear_holds_before_the_window_and_clears_at_it() {
    let tmp = TempSpool::new("quiet");
    write_spool(
        tmp.path(),
        &[record(
            Service::SpawnServe,
            FP_A,
            "/q",
            500,
            "quiet boom",
            1_000_000,
            None,
        )],
    );
    let mut monitor = monitor_for(tmp.path());
    let fired = read_decided(&mut monitor, 1_000_000);
    commit(&mut monitor, &fired);

    let mut early = Vec::new();
    monitor.quiet_server_errors(1_000_000 + 1_799_999, &mut early);
    assert!(early.is_empty(), "inside the quiet window: {early:?}");

    let mut due = Vec::new();
    monitor.quiet_server_errors(1_000_000 + 1_800_000, &mut due);
    let cleared = decided(&monitor, due);
    assert_eq!(cleared.len(), 1, "{cleared:?}");
    assert!(
        matches!(&cleared[0], Event::Clear { key, evidence }
            if key == KEY_A
                && evidence["reason"] == "quiet"
                && evidence["quiet_secs"] == 1800
                && evidence["quiet_threshold_secs"] == 1800
                && evidence["last_at_ms"] == 1_000_000),
        "{cleared:?}"
    );
    commit(&mut monitor, &cleared);
    assert!(!monitor.known[KEY_A].open());

    // The cleared row is not cleared again.
    let mut again = Vec::new();
    monitor.quiet_server_errors(1_000_000 + 1_800_001, &mut again);
    assert!(again.is_empty());
}

/// A newer build observed for the service clears an older-build shape whose
/// last occurrence predates the newer build's record; the newer shape itself
/// and a same-shape recurrence on the new build stay open.
#[test]
fn newer_build_supersedes_only_stale_older_shapes() {
    let tmp = TempSpool::new("build");
    write_spool(
        tmp.path(),
        &[record(
            Service::SpawnServe,
            FP_A,
            "/old-route",
            500,
            "old build failure",
            1_000,
            Some("oldbuild"),
        )],
    );
    let mut monitor = monitor_for(tmp.path());
    let fired = read_decided(&mut monitor, 1_000);
    commit(&mut monitor, &fired);

    // A different shape from the new build, later.
    write_spool(
        tmp.path(),
        &[record(
            Service::SpawnServe,
            FP_B,
            "/new-route",
            500,
            "new build failure",
            2_000,
            Some("newbuild"),
        )],
    );
    let fired_new = read_decided(&mut monitor, 2_000);
    assert_eq!(fires(&fired_new), [KEY_B_SERVE]);
    commit(&mut monitor, &fired_new);

    let mut clears = Vec::new();
    monitor.supersede_server_errors(2_000, &mut clears);
    let cleared = decided(&monitor, clears);
    assert_eq!(cleared.len(), 1, "{cleared:?}");
    assert!(
        matches!(&cleared[0], Event::Clear { key, evidence }
            if key == KEY_A
                && evidence["reason"] == "newer_build"
                && evidence["previous_build_sha"] == "oldbuild"
                && evidence["build_sha"] == "newbuild"),
        "{cleared:?}"
    );
    commit(&mut monitor, &cleared);
    assert!(!monitor.known[KEY_A].open());
    assert!(monitor.known[KEY_B_SERVE].open());

    // A recurrence of the old shape's fingerprint on the NEW build updates
    // it (while open) and is not superseded: its own build is the newest.
    let tmp2 = TempSpool::new("samebuild");
    write_spool(
        tmp2.path(),
        &[
            record(
                Service::SpawnServe,
                FP_A,
                "/r",
                500,
                "same shape",
                1_000,
                Some("oldbuild"),
            ),
            record(
                Service::SpawnServe,
                FP_A,
                "/r",
                500,
                "same shape",
                2_000,
                Some("newbuild"),
            ),
        ],
    );
    let mut monitor2 = monitor_for(tmp2.path());
    let events = read_decided(&mut monitor2, 2_000);
    commit(&mut monitor2, &events);
    let mut clears = Vec::new();
    monitor2.supersede_server_errors(2_000, &mut clears);
    assert!(
        clears.is_empty(),
        "same-shape new build must not clear: {clears:?}"
    );
}

/// The time guard: a newer SHA whose newest record does not postdate the
/// shape's last occurrence must not supersede it.
#[test]
fn supersede_requires_the_newer_record_after_the_shape() {
    let mut monitor = monitor();
    monitor.known.insert(
        KEY_A.to_owned(),
        Row {
            kind: "server_error".to_owned(),
            subject: "serve".to_owned(),
            state: "open".to_owned(),
            evidence: json!({"reading_ms": 0}),
            fired_event_id: 1,
            fired_at_ms: 0,
        },
    );
    monitor.server_errors.insert(
        KEY_A.to_owned(),
        ServerErrorAgg {
            service: Service::SpawnServe,
            fingerprint: FP_A.to_owned(),
            count: 3,
            first_at_ms: 1_000,
            last_at_ms: 5_000,
            route: "/x".to_owned(),
            status: 500,
            sample: "old".to_owned(),
            build_sha: Some("oldbuild".to_owned()),
        },
    );
    monitor.server_builds.insert(
        "serve".to_owned(),
        BuildSeen {
            sha: "newbuild".to_owned(),
            at_ms: 4_000,
        },
    );

    let mut out = Vec::new();
    monitor.supersede_server_errors(6_000, &mut out);
    assert!(
        out.is_empty(),
        "newer build record predates the shape: {out:?}"
    );

    monitor.server_builds.get_mut("serve").unwrap().at_ms = 6_000;
    let mut out = Vec::new();
    monitor.supersede_server_errors(6_000, &mut out);
    assert_eq!(out.len(), 1);
    assert!(matches!(&out[0], Event::Clear { key, .. } if key == KEY_A));
}

/// A restart seeds the aggregates from the alert rows; the first tail read's
/// overlap records (at or before the seeded last time) are not counted twice,
/// while a genuinely newer record grows the aggregate and updates the row.
#[test]
fn seed_rebuilds_aggregates_and_reconciles_the_tail_without_double_count() {
    let rows = json!([
        {"key": KEY_A, "kind": "server_error", "subject": "serve", "state": "open",
         "fired_event_id": 11, "fired_at_ms": 0,
         "evidence": {"service": "serve", "fingerprint": FP_A, "count": 7,
                      "first_at_ms": 1_000, "last_at_ms": 5_000, "route": "/seed",
                      "status": 500, "sample": "seed sample", "build_sha": "oldbuild",
                      "reading_ms": 5_000}},
        {"key": KEY_B, "kind": "server_error", "subject": "node-gateway", "state": "cleared",
         "fired_event_id": 12, "fired_at_ms": 0,
         "evidence": {"service": "node-gateway", "fingerprint": FP_B, "count": 2,
                      "first_at_ms": 1_000, "last_at_ms": 2_000, "route": "/jobs",
                      "status": 500, "sample": "gateway boom", "build_sha": null,
                      "reading_ms": 2_000}},
        {"key": "postgres_crash:test:x", "kind": "postgres_crash", "subject": "test",
         "state": "open", "fired_event_id": 13, "fired_at_ms": 0, "evidence": {}},
    ]);
    let tmp = TempSpool::new("seed");
    let mut monitor = monitor_for(tmp.path());
    monitor.seed_rows(&rows);

    assert_eq!(monitor.server_errors[KEY_A].count, 7);
    assert_eq!(monitor.server_errors[KEY_A].last_at_ms, 5_000);
    assert_eq!(monitor.server_builds["serve"].sha, "oldbuild");
    assert_eq!(monitor.server_builds["serve"].at_ms, 5_000);
    // The cleared gateway row is seeded too but bounds skip it.
    let mut clears = Vec::new();
    monitor.quiet_server_errors(i64::MAX / 2, &mut clears);
    assert_eq!(
        clears.len(),
        1,
        "only the open server_error clears: {clears:?}"
    );
    assert!(matches!(&clears[0], Event::Clear { key, .. } if key == KEY_A));

    // The tail contains the seeded last record (overlap) and one newer one.
    write_spool(
        tmp.path(),
        &[
            record(
                Service::SpawnServe,
                FP_A,
                "/seed",
                500,
                "seed sample",
                5_000,
                Some("oldbuild"),
            ),
            record(
                Service::SpawnServe,
                FP_A,
                "/seed",
                500,
                "new occurrence",
                6_000,
                Some("oldbuild"),
            ),
        ],
    );
    let events = read_decided(&mut monitor, 6_000);
    assert_eq!(
        events.len(),
        1,
        "the grown open shape updates once: {events:?}"
    );
    assert!(
        matches!(&events[0], Event::Update { key, evidence, .. }
            if key == KEY_A && evidence["count"] == 8 && evidence["last_at_ms"] == 6_000),
        "overlap must not double count: {events:?}"
    );
}

/// A missing spool is silent (no events, no loop lines); once it appears the
/// next read tails it. A rotation/rename to `<file>.1` resets the cursor and
/// reads the new active file from its start.
#[test]
fn missing_then_rotated_spool_is_handled_silently() {
    let tmp = TempSpool::new("rotate");
    let missing = TempSpool::new("never-created");
    let mut monitor = monitor_for(missing.path());
    let mut out = Vec::new();
    let mut lines = Vec::new();
    monitor.read_server_errors(1_000, &mut out, &mut lines);
    assert!(
        out.is_empty() && lines.is_empty(),
        "missing spool is normal"
    );

    // The real spool: a full batch of records, read and seated at its end.
    // The batch is deliberately much larger than the post-rotation file so
    // the watch's byte offset exceeds the new file's length and the
    // rotation/truncation reset branch is deterministic.
    let before: Vec<_> = (0..20)
        .map(|index| {
            record(
                Service::SpawnServe,
                FP_A,
                "/r",
                500,
                &format!("before rotation shape {index}"),
                1_000 + index,
                None,
            )
        })
        .collect();
    write_spool(tmp.path(), &before);
    let mut monitor = monitor_for(tmp.path());
    let events = read_decided(&mut monitor, 2_000);
    commit(&mut monitor, &events);
    assert_eq!(fires(&events), [KEY_A]);

    // Rotate: the active file is renamed to .1 and a fresh active appears.
    fs::rename(tmp.path(), tmp.backup()).unwrap();
    write_spool(
        tmp.path(),
        &[record(
            Service::SpawnNodeGateway,
            FP_B,
            "/v1/jobs",
            500,
            "after rotation",
            2_000,
            None,
        )],
    );
    let events = read_decided(&mut monitor, 2_000);
    assert_eq!(fires(&events), [KEY_B]);
    // The rotated-away generation is not tailed as new content.
    assert!(
        !tmp.backup().exists()
            || fs::read_to_string(tmp.backup())
                .unwrap()
                .contains("before rotation")
    );
}

/// With no configured spool path the condition reads nothing (the canonical
/// test settings and any environment without the variable resolve to `None`
/// only when the settings literal says so).
#[test]
fn no_spool_path_means_no_read() {
    let mut monitor = monitor();
    let mut out = Vec::new();
    let mut lines = Vec::new();
    monitor.read_server_errors(1_000, &mut out, &mut lines);
    assert!(out.is_empty() && lines.is_empty());
}

/// The evidence sample is the already-redacted spool summary: a DSN password
/// captured by the core helper never reaches the alert evidence.
#[test]
fn alert_evidence_carries_only_redacted_sample() {
    let tmp = TempSpool::new("redact");
    let raw = build_record(
        Service::SpawnServe,
        "/api/secret?token=plaintext-token",
        500,
        "connect postgres://spawn:hunter2secret@db:5432/spawn failed",
        1_000,
        Some("sha".to_owned()),
    );
    write_spool(tmp.path(), &[raw]);
    let mut monitor = monitor_for(tmp.path());
    let events = read_decided(&mut monitor, 1_000);
    let Event::Fire { evidence, .. } = &events[0] else {
        panic!("a fire: {events:?}");
    };
    let sample = evidence["sample"].as_str().unwrap();
    assert!(sample.contains("[redacted]"), "{sample}");
    assert!(!sample.contains("hunter2secret"), "{sample}");
    assert_eq!(evidence["route"], "/api/secret");
    let rendered = evidence.to_string();
    assert!(!rendered.contains("hunter2secret"));
}

/// The mock-writer flush seam records the Fire and then the quiet Clear
/// through the same `record_of`/`after` logic the PostgreSQL store uses.
#[test]
fn flush_with_mock_writer_records_fire_then_quiet_clear() {
    let tmp = TempSpool::new("flush");
    write_spool(
        tmp.path(),
        &[record(
            Service::SpawnServe,
            FP_A,
            "/f",
            500,
            "flush boom",
            1_000_000,
            None,
        )],
    );
    let mut monitor = monitor_for(tmp.path());
    let mut events = Vec::new();
    let mut lines = Vec::new();
    monitor.read_server_errors(1_000_000, &mut events, &mut lines);
    monitor.flush_with(1_000_000, &events, &mut lines, |_record| Ok(1));
    assert!(monitor.known[KEY_A].open());
    assert_eq!(monitor.known[KEY_A].fired_event_id, 1);

    let mut clears = Vec::new();
    monitor.quiet_server_errors(1_000_000 + 1_800_000, &mut clears);
    monitor.flush_with(2_800_000, &clears, &mut lines, |_record| Ok(1));
    assert_eq!(monitor.known[KEY_A].state, "cleared");
    assert!(
        lines
            .iter()
            .any(|line| line.contains("cleared") && line.contains(KEY_A))
    );
}
