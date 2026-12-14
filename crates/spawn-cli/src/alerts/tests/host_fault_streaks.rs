#![cfg(test)]
use super::super::{Event, Monitor};
use super::{commit, decided, settings};
use serde_json::json;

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
