#![cfg(test)]
use super::super::Event;
use super::{commit, decided, fires, monitor};
use serde_json::json;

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
