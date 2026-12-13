#![cfg(test)]
//! The watch over the configured places: a crossing recorded once and its
//! recovery past the margin, a restart, a path no longer watched, and the
//! floor that holds new executions.

use super::{
    GIB, Monitor, RECOVERY_MARGIN, THRESHOLDS, Thresholds, escalations, hold_new_executions, place,
    reading,
};
use crate::dispatch::Order;
use serde_json::json;
use spawn_core::command::CommandAction;

fn order(action: CommandAction) -> Order {
    Order {
        agent_id: "agent_worker_a".to_string(),
        session_id: "session_worker_a".to_string(),
        key: "k".to_string(),
        action,
        task: None,
    }
}

#[test]
fn a_crossing_is_recorded_once_and_its_recovery_once_past_the_margin() {
    let mut monitor = Monitor::with(vec![place("/ws")], THRESHOLDS);
    let mut states = Vec::new();
    let mut at = 0;
    for free in [
        25 * GIB,                       // fine: nothing
        19 * GIB,                       // low
        10 * GIB,                       // still low: nothing
        20 * GIB,                       // back at the threshold: nothing yet
        20 * GIB + RECOVERY_MARGIN - 1, // inside the margin: nothing
        20 * GIB + RECOVERY_MARGIN,     // recovered
        21 * GIB + RECOVERY_MARGIN,     // fine: nothing
        19 * GIB,                       // low again
    ] {
        at += 1;
        for record in monitor.observe(vec![reading("/ws", free)]) {
            states.push(record["state"].as_str().unwrap_or_default().to_string());
            monitor.remember(record, at, at);
        }
    }
    assert_eq!(states, ["low", "recovered", "low"]);
}

#[test]
fn a_path_the_log_last_saw_low_is_not_recorded_low_again_after_a_restart() {
    let mut monitor = Monitor::with(vec![place("/ws")], THRESHOLDS);
    monitor.remember(json!({"path": "/ws", "state": "low"}), 1, 1);
    assert!(monitor.observe(vec![reading("/ws", GIB)]).is_empty());
    let recovered = monitor.observe(vec![reading("/ws", 30 * GIB)]);
    assert_eq!(recovered[0]["state"], "recovered");
    assert_eq!(recovered[0]["free_bytes"], json!(30 * GIB));
    assert_eq!(recovered[0]["warn_bytes"], json!(20 * GIB));
}

/// GitHub #16 item 7: the workspace root or `TMPDIR` changed while a
/// path was low. Nothing reads the old path again, so no `recovered`
/// record would ever replace its `low` one: the monitor closes it.
#[test]
fn a_low_record_of_a_path_no_longer_watched_is_closed_and_is_no_item() {
    let low = |path: &str| {
        json!({"type": "host.disk", "label": "workspace", "path": path, "state": "low",
               "free_bytes": 5 * GIB, "warn_bytes": 20 * GIB, "floor_bytes": 2 * GIB})
    };
    let ids = |monitor: &Monitor| -> Vec<String> {
        monitor
            .escalations(1000)
            .into_iter()
            .map(|item| item.id)
            .collect()
    };
    let mut monitor = Monitor::with(vec![place("/ws")], THRESHOLDS);
    monitor.remember(low("/old"), 3, 10);
    monitor.remember(low("/ws"), 4, 20);
    monitor.remember(
        json!({"type": "host.disk", "label": "tmpdir", "path": "/gone", "state": "recovered",
               "free_bytes": 30 * GIB}),
        5,
        30,
    );

    let closing = monitor.unwatched();
    assert_eq!(
        closing,
        [
            json!({"type": "host.disk", "label": "workspace", "path": "/old",
                   "state": "recovered", "reason": "unwatched", "free_bytes": 5 * GIB,
                   "warn_bytes": 20 * GIB, "floor_bytes": 2 * GIB})
        ],
        "only the low record of the path not watched"
    );
    for record in closing {
        monitor.remember(record, 6, 40);
    }
    assert_eq!(
        ids(&monitor),
        ["disk-4", "disk-5"],
        "the watched path is still low; a recovery that was read stays news"
    );
    assert!(monitor.unwatched().is_empty(), "closed once");
    // Whoever reads the log (the attention queue) sees it closed too,
    // and not as a recovery to tell: nothing was read there.
    assert!(
        escalations(
            &[
                json!({"type": "host.disk", "label": "workspace", "path": "/old",
                     "state": "recovered", "reason": "unwatched", "free_bytes": 5 * GIB,
                     "event_id": 6, "at_ms": 40})
            ],
            1000
        )
        .is_empty()
    );
}

/// A path closed as unwatched and watched again later starts over: low
/// is recorded again when it is.
#[test]
fn a_path_watched_again_after_it_was_closed_is_recorded_low_again() {
    let mut monitor = Monitor::with(vec![place("/old")], THRESHOLDS);
    monitor.remember(
        json!({"type": "host.disk", "label": "workspace", "path": "/old",
               "state": "recovered", "reason": "unwatched", "free_bytes": GIB}),
        6,
        40,
    );
    assert!(monitor.unwatched().is_empty());
    let records = monitor.observe(vec![reading("/old", GIB)]);
    assert_eq!(records[0]["state"], "low");
    assert_eq!(records[0].get("reason"), None);
}

/// The same against the real store, as the loop's check runs it: the
/// closing record is written, so the latest record of the removed path
/// in the log is no longer `low` for any reader.
#[test]
fn the_check_closes_a_removed_paths_low_record_in_the_log() {
    let schema = spawn_postgres::testing::TestSchema::new("disk_unwatched");
    let store = schema.store();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let low = store
            .host_record(&json!({"type": "host.disk", "label": "workspace",
                "path": "/removed/workspaces", "state": "low", "free_bytes": 5 * GIB,
                "warn_bytes": 20 * GIB, "floor_bytes": 2 * GIB}))
            .expect("the old root was low");
        // The loop restarts with another root, which has room.
        let roomy = Thresholds { warn: 0, floor: 0 };
        let mut monitor = Monitor::with(vec![place("/")], roomy);
        let lines = monitor.check(&store).expect("checked");
        assert_eq!(
            lines,
            ["disk: /removed/workspaces is no longer watched: its low record is closed"]
        );
        assert!(monitor.escalations(i64::MAX).is_empty());
        let latest = store.host_disk().expect("the log");
        assert_eq!(latest.as_array().map(Vec::len), Some(1));
        assert_eq!(latest[0]["path"], "/removed/workspaces");
        assert_eq!(latest[0]["state"], "recovered");
        assert_eq!(latest[0]["reason"], "unwatched");
        assert!(latest[0]["event_id"].as_i64().is_some_and(|id| id > low));
        assert!(
            escalations(latest.as_array().expect("records"), i64::MAX).is_empty(),
            "no item for a reader of the log"
        );
        // The next loop finds it closed and writes nothing more.
        let mut next = Monitor::with(vec![place("/")], roomy);
        assert!(next.check(&store).expect("checked").is_empty());
        assert_eq!(store.host_disk().expect("the log"), latest);
    }));
    drop(store);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[test]
fn under_the_floor_new_executions_are_held_and_running_ones_are_not_touched() {
    let mut monitor = Monitor::with(vec![place("/ws"), place("/tmp")], THRESHOLDS);
    assert!(!monitor.below_floor(), "nothing read yet: nothing held");
    monitor.observe(vec![reading("/ws", 30 * GIB), reading("/tmp", 2 * GIB)]);
    assert!(!monitor.below_floor(), "at the floor is not under it");
    monitor.observe(vec![reading("/ws", 30 * GIB), reading("/tmp", 2 * GIB - 1)]);
    assert!(monitor.below_floor(), "one place under the floor is enough");

    let mut orders = vec![
        order(CommandAction::Start {
            engine: "claude".to_string(),
            prompt: "go".to_string(),
            parent_session_id: None,
            from: None,
            model: None,
            charter: None,
            model_label: None,
        }),
        order(CommandAction::Input {
            text: "next".to_string(),
            tags: Vec::new(),
        }),
        order(CommandAction::Resume {
            prompt: None,
            model: None,
        }),
        order(CommandAction::Stop {}),
    ];
    assert_eq!(hold_new_executions(&mut orders), 2);
    let kept: Vec<&CommandAction> = orders.iter().map(|order| &order.action).collect();
    assert_eq!(
        kept,
        [
            &CommandAction::Input {
                text: "next".to_string(),
                tags: Vec::new(),
            },
            &CommandAction::Stop {}
        ]
    );
}
