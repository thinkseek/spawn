//! Pure fold tests for `source_main_red`: fire at the first ledger reading,
//! stable episode key, bounded text/evidence, in-place update on movement,
//! clear when the ledger row is gone, and restart/judgement semantics.
//! The through-store SQL wiring is covered in
//! `crates/spawn-postgres/tests/alert_reds.rs`.

use super::super::state::Row;
use super::super::{Event, Monitor};
use super::{commit, decided, settings};
use serde_json::{Value, json};

const T0: i64 = 1_733_000_000_000; // 2026-12-01T00:00:00Z-ish
const SOURCE: &str = "/data01/spawn";
const SINCE: i64 = T0;

fn red_row() -> Value {
    json!({
        "source": SOURCE,
        "event": 4242,
        "main": "6d8e10cbc0000000000000000000000000000000",
        "scenario": "check-tests.sh",
        "since_ms": SINCE,
        "red_ms": T0 + 60_000,
        "probed_ms": T0 + 120_000,
        "failure_count": 21,
        "failure_names": ["alpha_test", "beta_test", "gamma_test", "delta_test", "epsilon_test"],
        "failure_classes": ["ClassA", "ClassB"],
        "tasks": [{"id": 3}],
        "missions": [3],
    })
}

fn reading(reds: &[Value]) -> Value {
    json!({"reds": reds})
}

/// Run one reading through the decision + the store-side commit simulation.
fn read(monitor: &mut Monitor, now: i64, value: &Value) -> Vec<Event> {
    let mut out = Vec::new();
    monitor.source_reds(now, value, &mut out);
    let out = decided(monitor, out);
    commit(monitor, &out);
    out
}

fn fire_key() -> String {
    format!("source_main_red:{SOURCE}:{SINCE}")
}

#[test]
fn fires_once_at_the_first_reading_with_the_stable_key_and_rich_evidence() {
    let mut monitor = Monitor::with(settings());
    let events = read(&mut monitor, T0 + 30_000, &reading(&[red_row()]));

    let keys = super::fires(&events);
    assert_eq!(keys, [fire_key()]);
    let Event::Fire {
        key,
        kind,
        subject,
        evidence,
        text,
        notice,
    } = &events[0]
    else {
        panic!("expected one Fire, got {events:?}");
    };
    assert_eq!(key, &fire_key());
    assert_eq!(*kind, "source_main_red");
    assert_eq!(subject, SOURCE);
    assert!(!notice);
    // The hour-1 shape: scenario, duration, exact count, three names and
    // the remainder counted; the fourth/fifth SQL-bounded names never show.
    assert!(text.contains("check-tests.sh"), "{text}");
    assert!(text.contains("for 30 s"), "{text}");
    assert!(text.contains("21 failing tests"), "{text}");
    assert!(
        text.contains("first 3: alpha_test, beta_test, gamma_test"),
        "{text}"
    );
    assert!(text.contains("18 more"), "{text}");
    assert!(!text.contains("delta_test"), "{text}");
    assert!(text.contains("6d8e10cb"), "{text}");
    assert!(text.contains("no candidate can get a verdict"), "{text}");
    // Evidence keeps the exact count and the SQL-bounded name list.
    assert_eq!(evidence["failure_count"], 21);
    assert_eq!(evidence["failure_names"].as_array().unwrap().len(), 5);
    assert_eq!(evidence["missions"], json!([3]));
    assert_eq!(evidence["since_ms"], SINCE);
}

#[test]
fn an_unchanged_reading_is_a_noop() {
    let mut monitor = Monitor::with(settings());
    let first = read(&mut monitor, T0 + 30_000, &reading(&[red_row()]));
    assert_eq!(super::fires(&first).len(), 1);

    // Same episode at a later pass: the derived span moved but the signature
    // did not, so no Update is emitted (the store would otherwise write
    // every 30 s).
    let second = read(&mut monitor, T0 + 3_600_000, &reading(&[red_row()]));
    assert!(
        second.is_empty(),
        "unchanged reading must decide nothing: {second:?}"
    );
    assert_eq!(monitor.known.len(), 1);
}

#[test]
fn a_moved_red_episode_updates_the_same_alert_in_place() {
    let mut monitor = Monitor::with(settings());
    let first = read(&mut monitor, T0 + 30_000, &reading(&[red_row()]));
    assert_eq!(super::fires(&first), [fire_key()]);

    // The fold moves main/scenario/failures while preserving since_ms.
    let mut moved = red_row();
    moved["main"] = json!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    moved["scenario"] = json!("check-tests.sh");
    moved["failure_count"] = json!(4);
    moved["failure_names"] = json!(["new_one", "new_two", "new_three", "new_four"]);
    let updates = read(
        &mut monitor,
        T0 + 5 * 3_600_000,
        &reading(std::slice::from_ref(&moved)),
    );
    assert_eq!(updates.len(), 1, "one update: {updates:?}");
    match &updates[0] {
        Event::Update {
            key,
            evidence,
            text,
        } => {
            assert_eq!(key, &fire_key(), "the episode key is stable");
            assert_eq!(evidence["main"], "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
            assert_eq!(evidence["failure_count"], 4);
            assert!(text.contains("4 failing tests"), "{text}");
            assert!(
                text.contains("first 3: new_one, new_two, new_three"),
                "{text}"
            );
            assert!(text.contains("1 more"), "{text}");
        }
        other => panic!("expected Update, got {other:?}"),
    }

    // The committed evidence now matches the new signature; a repeat is a noop.
    let repeat = read(&mut monitor, T0 + 6 * 3_600_000, &reading(&[moved]));
    assert!(
        repeat.is_empty(),
        "repeat after update must be quiet: {repeat:?}"
    );
}

#[test]
fn the_alert_clears_when_the_ledger_row_disappears() {
    let mut monitor = Monitor::with(settings());
    let fired = read(&mut monitor, T0 + 30_000, &reading(&[red_row()]));
    assert_eq!(super::fires(&fired).len(), 1);

    let cleared = read(&mut monitor, T0 + 70 * 3_600_000, &reading(&[]));
    assert_eq!(cleared.len(), 1);
    match &cleared[0] {
        Event::Clear { key, evidence } => {
            assert_eq!(key, &fire_key());
            assert_eq!(evidence["source"], SOURCE);
            assert_eq!(evidence["reading_ms"], T0 + 70 * 3_600_000);
        }
        other => panic!("expected Clear, got {other:?}"),
    }

    // A further empty reading does not clear again.
    let again = read(&mut monitor, T0 + 71 * 3_600_000, &reading(&[]));
    assert!(
        again.is_empty(),
        "double clear must not be emitted: {again:?}"
    );
}

#[test]
fn multiple_sources_each_get_one_alert_and_only_the_gone_one_clears() {
    let mut monitor = Monitor::with(settings());
    let other = json!({
        "source": "/data01/other",
        "event": 4243,
        "main": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        "scenario": "gate.sh",
        "since_ms": T0 + 1_000,
        "red_ms": T0 + 2_000,
        "failure_count": 1,
        "failure_names": ["only_test"],
        "failure_classes": ["Class::Work"],
        "tasks": [],
        "missions": [7],
    });
    let events = read(&mut monitor, T0 + 60_000, &reading(&[red_row(), other]));
    let mut keys = super::fires(&events);
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec![
            format!("source_main_red:/data01/other:{}", T0 + 1_000),
            fire_key(),
        ]
    );

    // The other source goes green; the spawn source stays red.
    let next = read(&mut monitor, T0 + 3_600_000, &reading(&[red_row()]));
    assert_eq!(next.len(), 1);
    assert!(matches!(&next[0], Event::Clear { key, .. }
        if key == &format!("source_main_red:/data01/other:{}", T0 + 1_000)));
}

#[test]
fn a_restart_rebuilds_the_open_row_and_does_not_refire() {
    let mut monitor = Monitor::with(settings());
    let key = fire_key();
    // What `alert_rows()` restores: the open row with the evidence the loop
    // last flushed (including the reading time).
    monitor.known.insert(
        key.clone(),
        Row {
            kind: "source_main_red".to_string(),
            subject: SOURCE.to_string(),
            state: "open".to_string(),
            evidence: json!({
                "source": SOURCE, "main": "6d8e10cbc0000000000000000000000000000000",
                "scenario": "check-tests.sh", "since_ms": SINCE,
                "failure_count": 21,
                "failure_names": ["alpha_test", "beta_test", "gamma_test", "delta_test", "epsilon_test"],
                "failure_classes": ["ClassA", "ClassB"],
                "missions": [3],
                "reading_ms": T0 + 30_000,
            }),
            fired_event_id: 77,
            fired_at_ms: T0 + 30_000,
        },
    );

    let mut out = Vec::new();
    monitor.source_reds(T0 + 31_000, &reading(&[red_row()]), &mut out);
    assert!(
        out.is_empty(),
        "restart with the same episode must not refire/update: {out:?}"
    );
    assert_eq!(monitor.known.len(), 1);
}

#[test]
fn an_owner_judged_episode_key_is_never_refired() {
    let mut monitor = Monitor::with(settings());
    let key = fire_key();
    monitor.known.insert(
        key.clone(),
        Row {
            kind: "source_main_red".to_string(),
            subject: SOURCE.to_string(),
            state: "cleared".to_string(),
            evidence: json!({"source": SOURCE, "reading_ms": T0 + 30_000}),
            fired_event_id: 77,
            fired_at_ms: T0 + 30_000,
        },
    );
    let mut out = Vec::new();
    monitor.source_reds(T0 + 3_600_000, &reading(&[red_row()]), &mut out);
    assert!(out.is_empty(), "a judged episode stays judged: {out:?}");
}

#[test]
fn a_new_episode_after_green_uses_a_new_since_key_and_fires() {
    let mut monitor = Monitor::with(settings());
    let old_key = fire_key();
    monitor.known.insert(
        old_key.clone(),
        Row {
            kind: "source_main_red".to_string(),
            subject: SOURCE.to_string(),
            state: "cleared".to_string(),
            evidence: json!({"source": SOURCE, "reading_ms": T0 + 70 * 3_600_000}),
            fired_event_id: 77,
            fired_at_ms: T0 + 30_000,
        },
    );
    // A later red episode: the fold starts a fresh ledger row with a new
    // since_ms (the old row was deleted by source.main_green first).
    let mut new_red = red_row();
    let new_since = T0 + 200 * 3_600_000;
    new_red["since_ms"] = json!(new_since);
    new_red["main"] = json!("cccccccccccccccccccccccccccccccccccccccc");
    let events = read(&mut monitor, new_since + 30_000, &reading(&[new_red]));
    assert_eq!(
        super::fires(&events),
        [format!("source_main_red:{SOURCE}:{new_since}")]
    );
}
