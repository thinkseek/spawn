#![cfg(test)]
use super::super::Event;
use super::{commit, decided, feed, fires, monitor};
use serde_json::json;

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
