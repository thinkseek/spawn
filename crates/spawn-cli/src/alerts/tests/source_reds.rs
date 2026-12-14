#![cfg(test)]
use super::super::{Event, Monitor};
use super::{commit, decided, settings};
use serde_json::json;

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
