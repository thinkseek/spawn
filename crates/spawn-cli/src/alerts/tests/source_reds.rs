//! Pure fold tests for `source_main_red`: fire at the first ledger reading,
//! stable episode key, bounded text/evidence, in-place update on movement,
//! clear when the ledger row is gone, key-based stale-episode clear when a
//! same-source new episode appears after a missed green pass, and
//! restart/judgement semantics.
//! The through-store SQL wiring is covered in
//! `crates/spawn-postgres/tests/alert_reds.rs`.

use super::super::state::Row;
use super::super::{Event, Monitor};
use super::{commit, decided, settings};
use serde_json::{Value, json};

const T0: i64 = 1_733_000_000_000; // 2026-12-01T00:00:00Z-ish
const SOURCE: &str = "/data01/spawn";
const SCENARIO: &str = "check-tests.sh";
const SINCE: i64 = T0;

fn red_row() -> Value {
    json!({
        "source": SOURCE,
        "event": 4242,
        "main": "6d8e10cbc0000000000000000000000000000000",
        "scenario": SCENARIO,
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

/// A second scenario red on the SAME source (the cardinality the source-only
/// ledger key used to collapse): `check-web.sh` with its own failure set and
/// its own episode time.
fn second_scenario_row() -> Value {
    json!({
        "source": SOURCE,
        "event": 4299,
        "main": "6d8e10cbc0000000000000000000000000000000",
        "scenario": "check-web.sh",
        "since_ms": SINCE + 5_000,
        "red_ms": T0 + 65_000,
        "probed_ms": null,
        "failure_count": 2,
        "failure_names": ["web_render::case_one", "web_render::case_two"],
        "failure_classes": ["Class::Work"],
        "tasks": [{"id": 9}],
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
    format!("source_main_red:{SOURCE}:{SCENARIO}:{SINCE}")
}

fn second_key() -> String {
    format!("source_main_red:{SOURCE}:check-web.sh:{}", SINCE + 5_000)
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
            format!("source_main_red:/data01/other:gate.sh:{}", T0 + 1_000),
            fire_key(),
        ]
    );

    // The other source goes green; the spawn source stays red.
    let next = read(&mut monitor, T0 + 3_600_000, &reading(&[red_row()]));
    assert_eq!(next.len(), 1);
    assert!(matches!(&next[0], Event::Clear { key, .. }
        if key == &format!("source_main_red:/data01/other:gate.sh:{}", T0 + 1_000)));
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
fn a_new_episode_clears_the_stale_open_old_key_and_fires_the_new_key_same_pass() {
    // R1 review B1 regression: the old episode key must be seeded OPEN, as
    // `alert_rows()` restores it after a restart — NOT already `cleared`
    // (the previous fixture seeded it past the defect and never exercised
    // the stale-key clear). The real incident shape: red(T1) -> green ->
    // red(T2), but the pass that would have seen the green deletion was
    // missed (restart during deploy / failed read tick), so the first
    // reading after restart lists only T2 while the store still holds T1
    // open. Key-based reconciliation must Clear T1 and Fire T2 in the
    // same pass; source-only reconciliation left T1 open and stacked two
    // critical alerts for one source.
    let mut monitor = Monitor::with(settings());
    let old_key = fire_key();
    monitor.known.insert(
        old_key.clone(),
        Row {
            kind: "source_main_red".to_string(),
            subject: SOURCE.to_string(),
            state: "open".to_string(),
            evidence: json!({
                "source": SOURCE,
                "main": "6d8e10cbc0000000000000000000000000000000",
                "scenario": "check-tests.sh",
                "since_ms": SINCE,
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

    // A later red episode: the fold starts a fresh ledger row with a new
    // since_ms (the old row was deleted by source.main_green).
    let new_since = T0 + 200 * 3_600_000;
    let new_key = format!("source_main_red:{SOURCE}:{SCENARIO}:{new_since}");
    let mut new_red = red_row();
    new_red["since_ms"] = json!(new_since);
    new_red["main"] = json!("cccccccccccccccccccccccccccccccccccccccc");

    let events = read(&mut monitor, new_since + 30_000, &reading(&[new_red]));

    // Exactly two decisions, in reconciliation order: the stale open key
    // clears first, then the new episode fires.
    assert_eq!(
        events.len(),
        2,
        "same pass must Clear old + Fire new: {events:?}"
    );
    match &events[0] {
        Event::Clear { key, evidence } => {
            assert_eq!(key, &old_key, "the stale T1 episode must clear");
            assert_eq!(evidence["source"], SOURCE);
            assert_eq!(evidence["red"], false);
            assert_eq!(evidence["reading_ms"], new_since + 30_000);
        }
        other => panic!("first event must be the stale-episode Clear: {other:?}"),
    }
    match &events[1] {
        Event::Fire {
            key, kind, subject, ..
        } => {
            assert_eq!(key, &new_key, "the T2 episode must fire");
            assert_eq!(*kind, "source_main_red");
            assert_eq!(subject, SOURCE);
        }
        other => panic!("second event must be the new-episode Fire: {other:?}"),
    }
    assert_eq!(
        super::fires(&events).as_slice(),
        std::slice::from_ref(&new_key)
    );

    // The commit simulation mirrors the store fold: T1 is now cleared and
    // T2 is the single open alert for the source.
    assert!(
        !monitor.is_open(&old_key),
        "old episode must be closed after the pass"
    );
    assert!(
        monitor.is_open(&new_key),
        "new episode must be open after the pass"
    );
    assert_eq!(monitor.known[&old_key].state, "cleared");
    assert_eq!(monitor.known[&new_key].state, "open");
}

#[test]
fn a_missed_green_pass_two_reads_reproduce_the_stale_episode() {
    // Faithful two-pass reproduction through the real `read`/`commit`
    // helpers: pass 1 fires and commits T1 as an open row (fired_event_id
    // 1, evidence carrying the T1 reading time); pass 2 sees only the T2
    // episode with NO intervening empty/green reading — the restart or
    // failed-tick path. This is the same defect as the seeded test above,
    // but the old open row is created by the production fold itself rather
    // than by a hand-built fixture.
    let mut monitor = Monitor::with(settings());
    let t1 = read(&mut monitor, T0 + 30_000, &reading(&[red_row()]));
    assert_eq!(super::fires(&t1), [fire_key()]);
    assert!(monitor.is_open(&fire_key()));

    let new_since = T0 + 200 * 3_600_000;
    let new_key = format!("source_main_red:{SOURCE}:{SCENARIO}:{new_since}");
    let mut new_red = red_row();
    new_red["since_ms"] = json!(new_since);
    new_red["main"] = json!("cccccccccccccccccccccccccccccccccccccccc");

    let t2 = read(
        &mut monitor,
        new_since + 30_000,
        &reading(std::slice::from_ref(&new_red)),
    );
    assert_eq!(t2.len(), 2, "pass 2 must Clear T1 and Fire T2: {t2:?}");
    assert!(
        matches!(&t2[0], Event::Clear { key, .. } if key == &fire_key()),
        "T1 must clear in pass 2: {t2:?}"
    );
    assert!(
        matches!(&t2[1], Event::Fire { key, .. } if key == &new_key),
        "T2 must fire in pass 2: {t2:?}"
    );
    assert!(!monitor.is_open(&fire_key()));
    assert!(monitor.is_open(&new_key));

    // A repeat of the T2 reading is a no-op and must not clear anything.
    let repeat = read(
        &mut monitor,
        new_since + 60_000,
        &reading(std::slice::from_ref(&new_red)),
    );
    assert!(repeat.is_empty(), "T2 repeat must be quiet: {repeat:?}");
}

#[test]
fn an_owner_cleared_old_episode_does_not_emit_a_redundant_clear() {
    // Contrast with the open-seed regression: if the owner already judged
    // the old episode (non-open row), the new episode still fires and no
    // Clear is synthesized for the judged key.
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
    let new_since = T0 + 200 * 3_600_000;
    let new_key = format!("source_main_red:{SOURCE}:{SCENARIO}:{new_since}");
    let mut new_red = red_row();
    new_red["since_ms"] = json!(new_since);
    new_red["main"] = json!("cccccccccccccccccccccccccccccccccccccccc");
    let events = read(&mut monitor, new_since + 30_000, &reading(&[new_red]));
    assert_eq!(
        super::fires(&events).as_slice(),
        std::slice::from_ref(&new_key)
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::Clear { key, .. } if key == &old_key)),
        "a judged old key must not produce another Clear: {events:?}"
    );
    assert!(monitor.is_open(&new_key));
}

/// Cardinality regression for the `mission_source_reds` identity fix: two
/// scenarios red on the SAME source concurrently are two episodes with two
/// distinct `(source, scenario, since)` keys, and each Fire carries its own
/// scenario, count and failure names. The old source-only key
/// (`source_main_red:<source>:<since>` with one row per source) collapsed
/// these: the SQL fold last-writer-won and the alert loop could only ever
/// see one episode per source.
#[test]
fn two_scenarios_on_one_source_fire_distinct_keys_with_their_own_evidence() {
    let mut monitor = Monitor::with(settings());
    let events = read(
        &mut monitor,
        T0 + 30_000,
        &reading(&[red_row(), second_scenario_row()]),
    );

    let mut keys = super::fires(&events);
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec![fire_key(), second_key()],
        "one Fire per scenario episode"
    );

    // Each Fire carries its own scenario, exact count and name list.
    let fires: Vec<&Event> = events
        .iter()
        .filter(|event| matches!(event, Event::Fire { .. }))
        .collect();
    assert_eq!(fires.len(), 2);
    for event in fires {
        let Event::Fire { key, evidence, .. } = event else {
            panic!("expected Fire");
        };
        if key == &fire_key() {
            assert_eq!(evidence["scenario"], SCENARIO);
            assert_eq!(evidence["failure_count"], 21);
            assert_eq!(evidence["failure_names"][0], "alpha_test");
            assert_eq!(evidence["failure_names"][4], "epsilon_test");
        } else {
            assert_eq!(key, &second_key());
            assert_eq!(evidence["scenario"], "check-web.sh");
            assert_eq!(evidence["failure_count"], 2);
            assert_eq!(evidence["failure_names"][0], "web_render::case_one");
            assert_eq!(evidence["failure_names"][1], "web_render::case_two");
        }
    }
    // Both episodes are open in the commit simulation.
    assert!(monitor.is_open(&fire_key()));
    assert!(monitor.is_open(&second_key()));
}

/// Per-scenario reconciliation through the real fold/commit helpers: pass 1
/// fires both scenario episodes; pass 2 lists only `check-tests.sh` (the web
/// scenario went green), so exactly the web key Clears and the tests key
/// stays open and quiet. Under the old source-only identity the two episodes
/// shared one key/row, so one scenario's green removed the source's only
/// alert.
#[test]
fn one_scenario_green_clears_only_that_scenarios_key() {
    let mut monitor = Monitor::with(settings());
    let fired = read(
        &mut monitor,
        T0 + 30_000,
        &reading(&[red_row(), second_scenario_row()]),
    );
    assert_eq!(super::fires(&fired).len(), 2);
    assert!(monitor.is_open(&fire_key()));
    assert!(monitor.is_open(&second_key()));

    let events = read(&mut monitor, T0 + 3_600_000, &reading(&[red_row()]));
    assert_eq!(events.len(), 1, "only the web episode clears: {events:?}");
    match &events[0] {
        Event::Clear { key, evidence } => {
            assert_eq!(key, &second_key(), "the green scenario's key clears");
            assert_eq!(evidence["source"], SOURCE);
        }
        other => panic!("expected the web Clear, got {other:?}"),
    }
    assert!(
        monitor.is_open(&fire_key()),
        "the surviving scenario stays open"
    );
    assert!(
        !monitor.is_open(&second_key()),
        "the green scenario's key is closed"
    );
    assert_eq!(monitor.known[&second_key()].state, "cleared");
    assert_eq!(monitor.known[&fire_key()].state, "open");

    // A repeat of the surviving episode is a no-op (signature stable).
    let repeat = read(&mut monitor, T0 + 4 * 3_600_000, &reading(&[red_row()]));
    assert!(
        repeat.is_empty(),
        "surviving episode repeat must be quiet: {repeat:?}"
    );
}

/// Same source, same `since_ms`, different scenario must still be two keys:
/// the scenario segment is what disambiguates episodes that start in the
/// same millisecond (two gates reporting in one pass).
#[test]
fn same_since_different_scenario_keys_do_not_collide() {
    let row_a = red_row();
    let mut row_b = second_scenario_row();
    row_b["since_ms"] = json!(SINCE);
    row_b["event"] = json!(4298);
    let key_b = format!("source_main_red:{SOURCE}:check-web.sh:{SINCE}");

    let mut monitor = Monitor::with(settings());
    let events = read(&mut monitor, T0 + 30_000, &reading(&[row_a, row_b]));
    let mut keys = super::fires(&events);
    keys.sort_unstable();
    assert_eq!(keys, vec![fire_key(), key_b.clone()]);
    assert_ne!(fire_key(), key_b);
    assert!(monitor.is_open(&fire_key()));
    assert!(monitor.is_open(&key_b));
}
