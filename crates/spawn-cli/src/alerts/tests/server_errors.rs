#![cfg(test)]
//! Tests for the `server_error` alert condition (issue #444, R2): the
//! four-part episode keys with recurrence re-fire, immutable seed
//! watermarks and same-ms counting, the `(dev, ino, offset)` rotation drain
//! from `<spool>.1`, raw-byte carry with UTF-8 split and the 64 KiB junk
//! cap, the 256-shape overflow bucket, explicit sync/retry at EOF, the
//! quiet-only clear (the racy newer-build auto-clear is gone), redaction
//! evidence and test-temp hygiene.

use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::json;
use spawn_core::port::StoreError;
use spawn_core::server_error::{ServerErrorRecord, Service, Spool, build_record};

use super::super::server_errors::{
    EpisodeSync, MAX_SHAPES_PER_SERVICE, OVERFLOW_FINGERPRINT, SpoolWatch, episode_key,
    parse_episode_key, read_spool_appended,
};
use super::super::{Event, Monitor, Settings};
use super::{commit, decided, fires, monitor, settings};

const FP_A: &str = "0123456789abcdef";
const FP_B: &str = "fedcba9876543210";
/// The four-part key for the FP_A episode whose first record is at 1 000 ms.
const KEY_A: &str = "server_error:serve:0123456789abcdef:1000";
/// The four-part key for the gateway FP_B episode whose first record is at
/// 1 001 ms.
const KEY_B: &str = "server_error:node-gateway:fedcba9876543210:1001";
/// The legacy three-part R1 key, accepted for seeded-row alignment.
const KEY_A_LEGACY: &str = "server_error:serve:0123456789abcdef";

/// A unique spool path under the process temp directory, removed with its
/// rotation backup and advisory lock when the guard drops.
struct TempSpool {
    path: PathBuf,
}

impl TempSpool {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let path = std::env::temp_dir().join(format!(
            "server-error-alerts-r2-{tag}-{}-{nanos}.jsonl",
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

    fn lock(&self) -> PathBuf {
        PathBuf::from(format!("{}.lock", self.path.display()))
    }
}

impl Drop for TempSpool {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        let _ = fs::remove_file(self.backup());
        let _ = fs::remove_file(self.lock());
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

fn raw_line(service: &str, fingerprint: &str, at_ms: i64, marker: &str) -> Vec<u8> {
    format!(
        r#"{{"service":"{service}","route":"/r","status":500,"fingerprint":"{fingerprint}","summary":"{marker}","at_ms":{at_ms},"build_sha":null}}"#
    )
    .into_bytes()
}

/// Episode keys are the four-part form and the parser accepts the legacy
/// three-part shape key for upgrade alignment.
#[test]
fn episode_key_round_trips_and_parses_legacy_keys() {
    let key = episode_key(Service::SpawnServe, FP_A, 1_000);
    assert_eq!(key, KEY_A);
    assert_eq!(
        parse_episode_key(&key),
        Some((Service::SpawnServe, FP_A.to_owned(), Some(1_000)))
    );
    assert_eq!(
        parse_episode_key(KEY_A_LEGACY),
        Some((Service::SpawnServe, FP_A.to_owned(), None))
    );
    assert_eq!(
        parse_episode_key("server_error:node-gateway:fedcba9876543210:2000"),
        Some((Service::SpawnNodeGateway, FP_B.to_owned(), Some(2_000)))
    );
    assert!(parse_episode_key("other:serve:abc:1").is_none());
    assert!(parse_episode_key("server_error:unknown-svc:abc:1").is_none());
    assert!(parse_episode_key("server_error:serve:abc:not-a-time").is_none());
    assert!(parse_episode_key("server_error:serve:abc:1:extra").is_none());
}

/// One episode fires one four-part key; later records of the same shape
/// inside the quiet window update the open episode instead of firing again.
#[test]
fn one_episode_fires_once_and_grows_by_update() {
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
    assert!(!*notice);
    assert_eq!(evidence["service"], "serve");
    assert_eq!(evidence["fingerprint"], FP_A);
    assert_eq!(evidence["episode_key"], KEY_A);
    assert_eq!(evidence["count"], 1);
    assert_eq!(evidence["first_at_ms"], 1_000);
    assert_eq!(evidence["last_at_ms"], 1_000);
    assert_eq!(evidence["route"], "/api/things");
    assert_eq!(evidence["status"], 500);
    assert_eq!(evidence["sample"], "database connection refused");
    assert_eq!(evidence["build_sha"], "sha-one");
    assert_eq!(evidence["reading_ms"], 1_000);
    assert!(!evidence["overflow"].as_bool().unwrap_or(true));
    assert!(text.contains("serve server error 500 on /api/things"));
    assert!(text.contains("fingerprint 0123456789abcdef"));
    commit(&mut monitor, &events);
    assert_eq!(
        monitor.server_episodes[KEY_A].sync,
        EpisodeSync::Dirty,
        "the harness commit bypasses the flush hook"
    );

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
    assert_eq!(
        events.len(),
        1,
        "one update per touched episode: {events:?}"
    );
    assert!(
        matches!(&events[0], Event::Update { key, evidence, .. }
            if key == KEY_A && evidence["count"] == 3 && evidence["last_at_ms"] == 2_001),
        "{events:?}"
    );
    commit(&mut monitor, &events);
    assert!(monitor.known[KEY_A].open());
    assert_eq!(monitor.known[KEY_A].evidence["count"], 3);

    // A third read with no new lines emits nothing (and still runs the
    // derivation, proving EOF ticks are harmless).
    assert!(read(&mut monitor, 3_000).is_empty());
}

/// Different fingerprints and services are distinct episode keys, emitted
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

/// The quiet window clears an open episode only once its newest record is at
/// least `SPAWN_ALERT_SERVER_ERROR_QUIET_SECS` old; the clear is decided on
/// a normal EOF reading tick.
#[test]
fn quiet_clear_holds_before_the_window_and_clears_at_it() {
    let tmp = TempSpool::new("quiet");
    let key = episode_key(Service::SpawnServe, FP_A, 1_000_000);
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
    assert_eq!(fires(&fired), [key.as_str()]);
    commit(&mut monitor, &fired);

    // Inside the window, even with an EOF read, nothing is decided.
    assert!(
        read_decided(&mut monitor, 1_000_000 + 1_799_999).is_empty(),
        "inside the quiet window"
    );

    // At the boundary the EOF tick derives the Clear.
    let cleared = read_decided(&mut monitor, 1_000_000 + 1_800_000);
    assert_eq!(cleared.len(), 1, "{cleared:?}");
    assert!(
        matches!(&cleared[0], Event::Clear { key: clear_key, evidence }
            if clear_key == &key
                && evidence["reason"] == "quiet"
                && evidence["quiet_secs"] == 1800
                && evidence["quiet_threshold_secs"] == 1800
                && evidence["episode_key"] == key
                && evidence["last_at_ms"] == 1_000_000
                && evidence["count"] == 1),
        "{cleared:?}"
    );
    commit(&mut monitor, &cleared);
    assert!(!monitor.known[&key].open());

    // The cleared row is not cleared again.
    assert!(read(&mut monitor, 1_000_000 + 1_800_001).is_empty());
}

/// P1#1: after a quiet clear, a later recurrence is a NEW four-part episode
/// key and fires a second alert row, including across the in-memory state.
#[test]
fn recurrence_after_quiet_clear_fires_as_distinct_episode() {
    let tmp = TempSpool::new("recur");
    let first_key = episode_key(Service::SpawnServe, FP_A, 1_000_000);
    let recurrence_key = episode_key(Service::SpawnServe, FP_A, 3_000_000);
    write_spool(
        tmp.path(),
        &[record(
            Service::SpawnServe,
            FP_A,
            "/q",
            500,
            "first episode",
            1_000_000,
            None,
        )],
    );
    let mut monitor = monitor_for(tmp.path());
    let fired = read_decided(&mut monitor, 1_000_000);
    commit(&mut monitor, &fired);
    let cleared = read_decided(&mut monitor, 2_800_000);
    assert_eq!(cleared.len(), 1);
    commit(&mut monitor, &cleared);
    assert!(!monitor.known[&first_key].open());

    // The same shape recurs after the quiet gap.
    write_spool(
        tmp.path(),
        &[record(
            Service::SpawnServe,
            FP_A,
            "/q",
            500,
            "recurring episode",
            3_000_000,
            None,
        )],
    );
    let events = read_decided(&mut monitor, 3_000_000);
    assert_eq!(fires(&events), [recurrence_key.as_str()], "{events:?}");
    commit(&mut monitor, &events);

    assert!(monitor.known.contains_key(&first_key));
    assert!(monitor.known.contains_key(&recurrence_key));
    assert!(!monitor.known[&first_key].open());
    assert!(monitor.known[&recurrence_key].open());
    let first = &monitor.server_episodes[&first_key];
    let second = &monitor.server_episodes[&recurrence_key];
    assert_eq!(first.first_at_ms, 1_000_000);
    assert_eq!(second.first_at_ms, 3_000_000);
    assert_eq!(second.count, 1);
    assert_eq!(
        monitor.server_shape_current[&("serve".to_owned(), FP_A.to_owned())],
        recurrence_key
    );
}

/// P2#2: with no seeded watermark, two records sharing a millisecond both
/// count into the one episode (the startup dedup must not move a cursor).
#[test]
fn fresh_monitor_counts_two_same_millisecond_records() {
    let tmp = TempSpool::new("same-ms");
    write_spool(
        tmp.path(),
        &[
            record(Service::SpawnServe, FP_A, "/j", 500, "one", 1_000, None),
            record(Service::SpawnServe, FP_A, "/j", 500, "two", 1_000, None),
        ],
    );
    let mut monitor = monitor_for(tmp.path());
    let events = read_decided(&mut monitor, 1_000);
    assert_eq!(fires(&events), [KEY_A]);
    let Event::Fire { evidence, .. } = &events[0] else {
        panic!("one fire: {events:?}");
    };
    assert_eq!(evidence["count"], 2);
    assert_eq!(evidence["first_at_ms"], 1_000);
    assert_eq!(evidence["last_at_ms"], 1_000);
}

/// P1#1/P2#2: restart seeding loads open episodes AND every cleared
/// generation's last time as an immutable per-shape watermark. The first
/// tail read skips overlap records at or below the watermark; a cleared
/// shape's later recurrence creates a fresh episode and fires.
#[test]
#[allow(clippy::too_many_lines)] // seed rows + overlap/recurrence/event-order assertions
fn seed_watermarks_dedup_overlap_and_cleared_recurrence_refires() {
    let open_key = episode_key(Service::SpawnServe, FP_A, 1_000);
    let cleared_key = episode_key(Service::SpawnNodeGateway, FP_B, 1_000);
    // The recurrence is newer than the seeded open episode's new record
    // (6 000 ms), so at the open episode's quiet boundary only it clears.
    let recurrence_key = episode_key(Service::SpawnNodeGateway, FP_B, 6_100);
    let rows = json!([
        {"key": open_key, "kind": "server_error", "subject": "serve", "state": "open",
         "fired_event_id": 11, "fired_at_ms": 0,
         "evidence": {"service": "serve", "fingerprint": FP_A, "count": 7,
                      "first_at_ms": 1_000, "last_at_ms": 5_000, "route": "/seed",
                      "status": 500, "sample": "seed sample", "build_sha": "oldbuild",
                      "reading_ms": 5_000}},
        {"key": cleared_key, "kind": "server_error", "subject": "node-gateway", "state": "cleared",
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

    // The open row rebuilds an episode; the cleared row sets only a watermark.
    let open_episode = &monitor.server_episodes[&open_key];
    assert_eq!(open_episode.count, 7);
    assert_eq!(open_episode.last_at_ms, 5_000);
    assert_eq!(open_episode.seed_last_at_ms, Some(5_000));
    assert_eq!(open_episode.sync, EpisodeSync::Synced);
    assert!(!monitor.server_episodes.contains_key(&cleared_key));
    assert_eq!(
        monitor.server_seed_watermarks[&("serve".to_owned(), FP_A.to_owned())],
        5_000
    );
    assert_eq!(
        monitor.server_seed_watermarks[&("node-gateway".to_owned(), FP_B.to_owned())],
        2_000
    );
    assert_eq!(
        monitor.server_shape_current[&("serve".to_owned(), FP_A.to_owned())],
        open_key
    );

    // Tail: the seeded last record (overlap) plus one genuinely newer record
    // for the open shape, and an overlap + recurrence for the cleared shape.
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
            record(
                Service::SpawnNodeGateway,
                FP_B,
                "/jobs",
                500,
                "gateway boom",
                2_000,
                None,
            ),
            record(
                Service::SpawnNodeGateway,
                FP_B,
                "/jobs",
                500,
                "gateway recurrence",
                6_100,
                None,
            ),
        ],
    );
    let events = read_decided(&mut monitor, 6_000);
    // The open episode updates once (count 8); the cleared shape's
    // recurrence fires a fresh episode.
    let fires = fires(&events);
    assert_eq!(
        fires,
        [recurrence_key.as_str()],
        "fresh recurrence fire: {events:?}"
    );
    let updates: Vec<&Event> = events
        .iter()
        .filter(|event| matches!(event, Event::Update { .. }))
        .collect();
    assert_eq!(
        updates.len(),
        1,
        "one update for the seeded open episode: {events:?}"
    );
    assert!(
        matches!(&updates[0], Event::Update { key, evidence, .. }
            if key == &open_key && evidence["count"] == 8 && evidence["last_at_ms"] == 6_000),
        "{events:?}"
    );
    assert_eq!(monitor.server_episodes[&recurrence_key].count, 1);
    commit(&mut monitor, &events);

    // The seeded open episode still clears through the quiet window on a
    // later EOF tick (no newer-build auto-clear exists anymore).
    let cleared = read_decided(&mut monitor, 6_000 + 1_800_000);
    assert_eq!(cleared.len(), 1, "{cleared:?}");
    assert!(matches!(&cleared[0], Event::Clear { key, .. } if key == &open_key));
    commit(&mut monitor, &cleared);
    assert!(!monitor.known[&open_key].open());
}

/// A legacy three-part R1 seed key keeps aligning with the store: overlap is
/// deduped and the newer record updates the SAME legacy key.
#[test]
fn legacy_three_part_seed_key_keeps_alignment() {
    let rows = json!([
        {"key": KEY_A_LEGACY, "kind": "server_error", "subject": "serve", "state": "open",
         "fired_event_id": 21, "fired_at_ms": 0,
         "evidence": {"service": "serve", "fingerprint": FP_A, "count": 3,
                      "first_at_ms": 1_000, "last_at_ms": 4_000, "route": "/old",
                      "status": 500, "sample": "old", "build_sha": null,
                      "reading_ms": 4_000}},
    ]);
    let tmp = TempSpool::new("legacy-seed");
    let mut monitor = monitor_for(tmp.path());
    monitor.seed_rows(&rows);
    assert_eq!(monitor.server_episodes[KEY_A_LEGACY].key, KEY_A_LEGACY);

    write_spool(
        tmp.path(),
        &[
            record(Service::SpawnServe, FP_A, "/old", 500, "old", 4_000, None),
            record(Service::SpawnServe, FP_A, "/old", 500, "new", 4_100, None),
        ],
    );
    let events = read_decided(&mut monitor, 4_100);
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(
        matches!(&events[0], Event::Update { key, evidence, .. }
            if key == KEY_A_LEGACY && evidence["count"] == 4 && evidence["last_at_ms"] == 4_100),
        "{events:?}"
    );
}

/// P1#5: on rotation, the reader drains the saved `[offset..]` tail from
/// `<spool>.1` when that backup carries the saved `(dev, ino)` identity, in
/// line order, before reading the new active generation.
#[test]
fn rotation_drains_unread_tail_of_matching_backup_before_new_active() {
    let tmp = TempSpool::new("rot-drain");
    let path = tmp.path().to_path_buf();
    let mut first = raw_line("serve", "aaaa", 2, "line-two");
    let mut second = raw_line("serve", "aaaa", 3, "line-three");
    let mut all = raw_line("serve", "aaaa", 1, "line-one");
    all.push(b'\n');
    first.push(b'\n');
    second.push(b'\n');
    fs::write(&path, [all, first, second].concat()).unwrap();
    let metadata = fs::metadata(&path).unwrap();
    let bytes = fs::read(&path).unwrap();
    let first_newline = bytes.iter().position(|byte| *byte == b'\n').unwrap() + 1;

    let mut watch = SpoolWatch::new();
    watch.seated = true;
    watch.dev = metadata.dev();
    watch.ino = metadata.ino();
    watch.offset = first_newline as u64;

    fs::rename(&path, tmp.backup()).unwrap();
    let active_line = raw_line("node-gateway", FP_B, 9, "after-rotation");
    fs::write(&path, [active_line, b"\n".to_vec()].concat()).unwrap();

    let read = read_spool_appended(&path, &mut watch)
        .unwrap()
        .expect("a read happened");
    assert_eq!(read.lines.len(), 3, "backup tail then new active: {read:?}");
    assert!(read.lines[0].contains("\"at_ms\":2"), "{}", read.lines[0]);
    assert!(read.lines[1].contains("\"at_ms\":3"), "{}", read.lines[1]);
    assert!(read.lines[2].contains("\"at_ms\":9"), "{}", read.lines[2]);
    assert_eq!(watch.ino, fs::metadata(&path).unwrap().ino());
    assert_eq!(watch.dev, fs::metadata(&path).unwrap().dev());
}

/// P1#5: a sibling `.1` whose identity does not match the cursor is a stale
/// generation and must not be drained; only the new active file is read.
#[test]
fn rotation_skips_backup_when_identity_does_not_match_cursor() {
    let tmp = TempSpool::new("rot-stale");
    let path = tmp.path().to_path_buf();
    let old = raw_line("serve", FP_A, 1, "old");
    fs::write(&path, [old, b"\n".to_vec()].concat()).unwrap();

    let mut watch = SpoolWatch::new();
    watch.seated = true;
    watch.dev = 0;
    watch.ino = 0;
    watch.offset = 0;

    fs::rename(&path, tmp.backup()).unwrap();
    let new = raw_line("serve", FP_A, 9, "new-active");
    fs::write(&path, [new, b"\n".to_vec()].concat()).unwrap();

    let read = read_spool_appended(&path, &mut watch)
        .unwrap()
        .expect("a read happened");
    assert_eq!(read.lines.len(), 1);
    assert!(read.lines[0].contains("\"at_ms\":9"), "{}", read.lines[0]);
}

/// P2#3: partial UTF-8 is kept as raw bytes across reads and decoded only
/// once the newline completes the line; a newline-free carry over 64 KiB is
/// discarded as oversized junk and resynchronizes at the next newline.
#[test]
fn byte_carry_keeps_split_utf8_and_caps_oversized_junk() {
    let tmp = TempSpool::new("carry");
    let path = tmp.path().to_path_buf();
    // `é` is U+00E9 = 0xC3 0xA9; split the two bytes across reads.
    fs::write(&path, b"hello-\xc3").unwrap();
    let mut watch = SpoolWatch::new();
    let first = read_spool_appended(&path, &mut watch)
        .unwrap()
        .expect("read");
    assert!(first.lines.is_empty());
    assert_eq!(&watch.carry[..], b"hello-\xc3");

    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(b"\xa9\nworld\n").unwrap();
    drop(file);
    let second = read_spool_appended(&path, &mut watch)
        .unwrap()
        .expect("read");
    assert_eq!(second.lines, vec!["hello-é".to_owned(), "world".to_owned()]);

    let capped = TempSpool::new("carry-cap");
    let capped_path = capped.path().to_path_buf();
    fs::write(&capped_path, vec![b'x'; 64 * 1024 + 10]).unwrap();
    let mut capped_watch = SpoolWatch::new();
    let junk_read = read_spool_appended(&capped_path, &mut capped_watch)
        .unwrap()
        .expect("read");
    assert!(junk_read.lines.is_empty());
    assert!(
        capped_watch.carry.is_empty(),
        "oversized carry is discarded"
    );

    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(&capped_path)
        .unwrap();
    file.write_all(b"after\n").unwrap();
    drop(file);
    let after = read_spool_appended(&capped_path, &mut capped_watch)
        .unwrap()
        .expect("read");
    assert_eq!(after.lines, vec!["after".to_owned()]);
}

/// P1#8: at most 256 distinct normal shapes per service get episodes; the
/// 257th and later excess shapes fold into one bounded `overflow` episode,
/// which keeps growing on subsequent batches.
#[test]
fn shape_cap_routes_excess_into_one_overflow_episode() {
    assert_eq!(MAX_SHAPES_PER_SERVICE, 256);
    let tmp = TempSpool::new("cap");
    let mut records = Vec::new();
    // Indices 0..=255 are the 256 admitted normal shapes; index 256 is the
    // 257th distinct shape and folds into the overflow bucket.
    for index in 0..=MAX_SHAPES_PER_SERVICE {
        let fingerprint = format!("{index:016x}");
        records.push(record(
            Service::SpawnServe,
            &fingerprint,
            &format!("/shape/{index}"),
            500,
            &format!("shape {index}"),
            1_000,
            None,
        ));
    }
    write_spool(tmp.path(), &records);
    let mut monitor = monitor_for(tmp.path());
    let events = read_decided(&mut monitor, 1_000);

    let fire_keys = fires(&events);
    let overflow_key = episode_key(Service::SpawnServe, OVERFLOW_FINGERPRINT, 1_000);
    assert_eq!(fire_keys.len(), MAX_SHAPES_PER_SERVICE + 1);
    assert!(
        fire_keys.contains(&overflow_key.as_str()),
        "the excess bucket fires: {fire_keys:?}"
    );
    let normal_fires = fire_keys
        .iter()
        .filter(|key| !key.contains(&format!(":{OVERFLOW_FINGERPRINT}:")))
        .count();
    assert_eq!(normal_fires, MAX_SHAPES_PER_SERVICE);
    let overflow = &monitor.server_episodes[&overflow_key];
    assert!(overflow.overflow);
    assert_eq!(overflow.count, 1);
    assert_eq!(
        monitor.server_episodes.len(),
        MAX_SHAPES_PER_SERVICE + 1,
        "one episode per normal shape plus the single overflow bucket"
    );
    commit(&mut monitor, &events);

    // Three more brand-new shapes in a later batch all join the SAME
    // overflow episode and produce exactly one Update.
    let mut later = Vec::new();
    for index in (MAX_SHAPES_PER_SERVICE + 1)..(MAX_SHAPES_PER_SERVICE + 4) {
        let fingerprint = format!("{index:016x}");
        later.push(record(
            Service::SpawnServe,
            &fingerprint,
            &format!("/shape/{index}"),
            500,
            &format!("shape {index}"),
            2_000,
            None,
        ));
    }
    write_spool(tmp.path(), &later);
    let events = read_decided(&mut monitor, 2_000);
    assert_eq!(
        events.len(),
        1,
        "only the overflow bucket updates: {events:?}"
    );
    assert!(
        matches!(&events[0], Event::Update { key, evidence, .. }
            if key == &overflow_key && evidence["count"] == 4 && evidence["overflow"] == true),
        "{events:?}"
    );
    assert_eq!(monitor.server_episodes[&overflow_key].count, 4);
    // The cap still bounds normal episodes at 256.
    let normal = monitor
        .server_episodes
        .values()
        .filter(|episode| !episode.overflow)
        .count();
    assert_eq!(normal, MAX_SHAPES_PER_SERVICE);
}

/// P1#6: a transient store failure leaves the episode Dirty and the event is
/// regenerated on the next tick even at spool EOF; a later Ok moves the
/// marker to Synced. The same retry applies to the quiet Clear.
#[test]
fn unsynced_events_retry_at_eof_until_store_accepts() {
    let tmp = TempSpool::new("retry");
    let key = episode_key(Service::SpawnServe, FP_A, 1_000_000);
    write_spool(
        tmp.path(),
        &[record(
            Service::SpawnServe,
            FP_A,
            "/r",
            500,
            "retry boom",
            1_000_000,
            None,
        )],
    );
    let mut monitor = monitor_for(tmp.path());

    let mut events = Vec::new();
    let mut read_lines = Vec::new();
    monitor.read_server_errors(1_000_000, &mut events, &mut read_lines);
    assert!(read_lines.is_empty());
    assert_eq!(fires(&events), [key.as_str()]);
    assert_eq!(monitor.server_episodes[&key].sync, EpisodeSync::Dirty);

    let mut flush_lines = Vec::new();
    monitor.flush_with(1_000_000, &events, &mut flush_lines, |_record| {
        Err(StoreError::Unreachable("connection reset".to_owned()))
    });
    assert!(
        !monitor.known.contains_key(&key),
        "failed Fire is not known"
    );
    assert_eq!(monitor.server_episodes[&key].sync, EpisodeSync::Dirty);
    assert!(
        flush_lines
            .iter()
            .any(|line| line.contains("connection reset"))
    );

    // EOF tick with no new spool bytes regenerates the Fire.
    let retry = read(&mut monitor, 1_000_000);
    assert_eq!(fires(&retry), [key.as_str()], "Fire retried at EOF");
    let mut flush_lines = Vec::new();
    monitor.flush_with(1_000_000, &retry, &mut flush_lines, |_record| Ok(7));
    assert!(monitor.known[&key].open());
    assert_eq!(monitor.known[&key].fired_event_id, 7);
    assert_eq!(monitor.server_episodes[&key].sync, EpisodeSync::Synced);

    // Quiet Clear: first flush fails transiently, the next EOF tick
    // regenerates it, then Ok records it and marks Synced.
    let clears = read(&mut monitor, 2_800_000);
    assert_eq!(clears.len(), 1, "{clears:?}");
    assert!(matches!(&clears[0], Event::Clear { key: ck, .. } if ck == &key));
    assert_eq!(monitor.server_episodes[&key].sync, EpisodeSync::Dirty);
    let mut flush_lines = Vec::new();
    monitor.flush_with(2_800_000, &clears, &mut flush_lines, |_record| {
        Err(StoreError::Backend("disk on fire".to_owned()))
    });
    assert!(monitor.known[&key].open(), "failed Clear stays open");
    assert_eq!(monitor.server_episodes[&key].sync, EpisodeSync::Dirty);

    let retry_clear = read(&mut monitor, 2_800_000);
    assert_eq!(
        retry_clear.len(),
        1,
        "Clear retried at EOF: {retry_clear:?}"
    );
    let mut flush_lines = Vec::new();
    monitor.flush_with(2_800_000, &retry_clear, &mut flush_lines, |_record| Ok(8));
    assert_eq!(monitor.known[&key].state, "cleared");
    assert_eq!(monitor.server_episodes[&key].sync, EpisodeSync::Synced);
    assert!(flush_lines.iter().any(|line| line.contains("cleared")));
}

/// The mock-writer flush seam records the Fire and then the quiet Clear
/// through the same `record_of`/`after` logic the PostgreSQL store uses.
#[test]
fn flush_with_mock_writer_records_fire_then_quiet_clear() {
    let tmp = TempSpool::new("flush");
    let key = episode_key(Service::SpawnServe, FP_A, 1_000_000);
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
    assert!(monitor.known[&key].open());
    assert_eq!(monitor.known[&key].fired_event_id, 1);
    assert_eq!(monitor.server_episodes[&key].sync, EpisodeSync::Synced);

    let clears = read(&mut monitor, 1_000_000 + 1_800_000);
    assert_eq!(clears.len(), 1);
    monitor.flush_with(2_800_000, &clears, &mut lines, |_record| Ok(1));
    assert_eq!(monitor.known[&key].state, "cleared");
    assert!(
        lines
            .iter()
            .any(|line| line.contains("cleared") && line.contains(&key))
    );
}

/// A missing spool is silent (no events, no loop lines); once it appears the
/// next read tails it. A test-driven rotation/rename to `<file>.1` resets
/// the cursor and reads the new active file from its start.
#[test]
fn missing_then_rotated_spool_is_handled_silently() {
    let missing = TempSpool::new("never-created");
    let mut monitor = monitor_for(missing.path());
    let mut out = Vec::new();
    let mut lines = Vec::new();
    monitor.read_server_errors(1_000, &mut out, &mut lines);
    assert!(
        out.is_empty() && lines.is_empty(),
        "missing spool is normal"
    );

    let tmp = TempSpool::new("rotate");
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
    let first_key = episode_key(Service::SpawnServe, FP_A, 1_000);
    assert_eq!(fires(&events), [first_key.as_str()]);
    commit(&mut monitor, &events);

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
    let after_key = episode_key(Service::SpawnNodeGateway, FP_B, 2_000);
    assert_eq!(fires(&events), [after_key.as_str()]);
    // The rotated-away generation's content remains in .1 for the identity
    // drain path; it is not re-emitted as new episodes here because the
    // cursor had reached EOF before the rename.
    assert!(tmp.backup().exists());
    assert!(
        fs::read_to_string(tmp.backup())
            .unwrap()
            .contains("before rotation")
    );
}

/// With no configured spool path the condition reads nothing; derivation
/// over an empty episode map stays silent.
#[test]
fn no_spool_path_means_no_read() {
    let mut monitor = monitor();
    let mut out = Vec::new();
    let mut lines = Vec::new();
    monitor.read_server_errors(1_000, &mut out, &mut lines);
    assert!(out.is_empty() && lines.is_empty());
}

/// The evidence sample is the already-redacted spool summary: a DSN password
/// and glued credential shapes captured by the core helpers never reach the
/// alert evidence or the rendered JSON.
#[test]
fn alert_evidence_carries_only_redacted_sample() {
    let tmp = TempSpool::new("redact");
    let raw = build_record(
        Service::SpawnServe,
        "/api/secret?token=plaintext-token#fragment",
        500,
        "connect postgres://spawn:hunter2secret@db:5432/spawn failed; \
         Authorization:Basic dXNlcjpwYXNz; Cookie: session=abc123",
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
    assert!(!sample.contains("dXNlcjpwYXNz"), "{sample}");
    assert!(!sample.contains("abc123"), "{sample}");
    assert_eq!(evidence["route"], "/api/secret");
    let rendered = evidence.to_string();
    assert!(!rendered.contains("hunter2secret"));
    assert!(!rendered.contains("dXNlcjpwYXNz"));
    assert!(!rendered.contains("plaintext-token"));
    assert!(!rendered.contains("fragment"));
}
