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

#[test]
fn remote_cancelled_ephemeral_task_reports_lease_fence_instead_of_missing_retire() {
    use crate::dispatch::Facts;

    let bounds = Bounds::default();
    let work = Work::default();
    let job = "agent-e3ebb71d7e40-u2acqg96";
    let stalls = Stalls {
        now_ms: NOW,
        tasks: serde_json::from_value(json!([
            {
                "id": 1744, "mission_id": 7, "kind": "ephemeral",
                "session_id": "session-1744", "state": "cancelled",
                "record": {
                    "id": 900, "type": "task.cancelled",
                    "at_ms": NOW - bounds.stop - 1_000,
                    "remote_job": job, "remote_state": "leased"
                }
            }
        ]))
        .unwrap(),
        ..Stalls::default()
    };
    let facts: Facts = serde_json::from_value(json!({
        "session_id": "session-1744", "agent_id": "agent-1744",
        "live": true, "execution_id": "exec-1744",
        "dispatched": []
    }))
    .unwrap();

    let escs = items(&[facts], &work, &stalls, &bounds);
    assert_eq!(escs.len(), 1, "one stop escalation: {escs:?}");
    let line = &escs[0].line;
    assert!(line.contains("remote agent job"), "{line}");
    assert!(line.contains(job), "{line}");
    assert!(line.contains("fenced"), "{line}");
    assert!(line.contains("not_held"), "{line}");
    assert!(
        !line.contains("`retire-task-1744` not sent"),
        "remote jobs never get a local retire command: {line}"
    );
    assert!(line.contains("no local `retire-task-1744`"), "{line}");
}

#[test]
fn local_cancelled_ephemeral_task_keeps_the_retire_command_wording() {
    let bounds = Bounds::default();
    let work = Work::default();
    let stalls = Stalls {
        now_ms: NOW,
        tasks: serde_json::from_value(json!([
            {
                "id": 1745, "mission_id": 7, "kind": "ephemeral",
                "session_id": "session-1745", "state": "cancelled",
                "record": {
                    "id": 901, "type": "task.cancelled",
                    "at_ms": NOW - bounds.stop - 1_000
                }
            }
        ]))
        .unwrap(),
        ..Stalls::default()
    };
    let facts: crate::dispatch::Facts = serde_json::from_value(json!({
        "session_id": "session-1745", "agent_id": "agent-1745",
        "live": true, "execution_id": "exec-1745", "dispatched": []
    }))
    .unwrap();

    let escs = items(&[facts], &work, &stalls, &bounds);
    assert_eq!(escs.len(), 1);
    assert!(
        escs[0].line.contains("`retire-task-1745` not sent"),
        "local task keeps the retire wording: {}",
        escs[0].line
    );
}
