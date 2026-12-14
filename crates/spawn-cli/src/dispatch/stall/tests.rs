//! Dispatch stall detection contract matrix: delivery stall bounds and `next_due`.

use serde_json::json;

use super::{Bounds, Stalls, items, next_due};
use crate::deliver::Work;
use crate::dispatch::Why;

const NOW: i64 = 50_000_000;

#[test]
fn dispatch_stall_bounds_and_next_due_contract() {
    let bounds = Bounds::default();
    let work = Work {
        tasks: serde_json::from_value(json!([
            {"id": 1, "mission_id": 1, "kind": "resident", "agent_id": "agent_resident_core",
             "session_id": "session_resident_core", "brief": "b", "state": "assigned",
             "revisions": 0, "mission_text": "m", "resident": "core", "charter": "c"}
        ]))
        .unwrap(),
        ..Work::default()
    };
    let stalls = Stalls {
        now_ms: NOW,
        tasks: serde_json::from_value(json!([
            {"id": 1, "mission_id": 1, "kind": "resident", "session_id": "session_resident_core",
             "state": "assigned",
             "record": {"id": 10, "type": "task.assigned", "at_ms": NOW - bounds.delivery - 1}}
        ]))
        .unwrap(),
        ..Stalls::default()
    };
    let escs = items(&[], &work, &stalls, &bounds);
    assert_eq!((escs.len(), escs[0].why), (1, Why::Stalled));

    let fresh = Stalls {
        now_ms: NOW,
        tasks: serde_json::from_value(json!([
            {"id": 1, "mission_id": 1, "kind": "resident", "session_id": "session_resident_core",
             "state": "assigned",
             "record": {"id": 10, "type": "task.assigned", "at_ms": NOW - 1_000}}
        ]))
        .unwrap(),
        ..Stalls::default()
    };
    assert!(items(&[], &work, &fresh, &bounds).is_empty());
    assert_eq!(
        next_due(&[], &work, &fresh, &bounds),
        Some(NOW - 1_000 + bounds.delivery)
    );
}
