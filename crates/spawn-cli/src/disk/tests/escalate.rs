#![cfg(test)]
//! The supervisor's digest items: a path's latest record, and a gate's long
//! run without room.

use super::{GIB, escalations, gate_room_escalations};
use crate::dispatch::Why;
use serde_json::json;

/// A path's latest record is an item: `low` until the path recovers,
/// whatever its age (a condition); `recovered` for a day (news).
#[test]
fn a_low_path_is_an_item_until_it_recovers_and_a_recovery_is_news_for_a_day() {
    let day = 86_400_000;
    let records = [
        json!({"type": "host.disk", "label": "tmpdir", "path": "/tmp", "state": "low",
               "free_bytes": 5 * GIB, "warn_bytes": 20 * GIB, "floor_bytes": 2 * GIB,
               "event_id": 7, "at_ms": 10 * day}),
        json!({"type": "host.disk", "label": "workspace", "path": "/ws", "state": "recovered",
               "free_bytes": 30 * GIB, "event_id": 9, "at_ms": 10 * day + 5}),
        json!({"type": "host.disk", "label": "workspace", "path": "/old", "state": "low",
               "free_bytes": 1, "event_id": 3, "at_ms": 8 * day}),
        json!({"type": "host.disk", "label": "workspace", "path": "/back", "state": "recovered",
               "free_bytes": 40 * GIB, "event_id": 2, "at_ms": 8 * day}),
    ];
    let items = escalations(&records, 11 * day - 1);
    let summary: Vec<(String, Why, String)> = items
        .iter()
        .map(|item| (item.id.clone(), item.why, item.tag()))
        .collect();
    assert_eq!(
        summary,
        [
            ("disk-7".to_string(), Why::Disk, "host disk-7".to_string()),
            (
                "disk-9".to_string(),
                Why::DiskRecovered,
                "host disk-9".to_string()
            ),
            ("disk-3".to_string(), Why::Disk, "host disk-3".to_string()),
        ],
        "a recovery older than a day is stale news; a path low for three days still is"
    );
    assert!(
        items[0]
            .line
            .contains("/tmp has 5.0 GiB free, under 20.0 GiB")
    );
    assert!(
        items[0]
            .line
            .contains("Under 2.0 GiB no new executions start")
    );
    assert_eq!(items[1].line, "workspace /ws has 30.0 GiB free again");
    assert_eq!(items[2].since_ms, Some(8 * day));
}

#[test]
fn a_gate_without_room_for_hours_is_told_with_the_free_space_and_tmpdir() {
    let day: i64 = 86_400_000;
    let records = [
        json!({"type": "task.gated", "verdict": "no_room", "escalate": true, "id": 4,
               "free_kb": 3 * 1_048_576, "min_gb": 10, "tmpdir": "/data/tmp",
               "event_id": 12, "at_ms": 10 * day, "mission": 7}),
        json!({"type": "task.gated", "verdict": "no_room", "escalate": true, "id": 5,
               "free_kb": 1, "min_gb": 10, "tmpdir": "/old", "event_id": 2,
               "at_ms": 8 * day, "mission": 3}),
    ];
    // The store returns only the untold ones; their age does not matter.
    let items = gate_room_escalations(&records);
    assert_eq!(items.len(), 2, "a record older than a day is still told");
    assert_eq!(items[1].tag(), "host gate-room-2");
    assert_eq!(items[0].why, Why::GateRoom);
    assert_eq!(items[0].tag(), "host gate-room-12");
    assert!(
        items[0].line.contains(
            "the gate of mission 7 has had no room to judge for over two hours: 3.0 GiB \
free in TMPDIR /data/tmp, under SPAWN_GATE_MIN_FREE_GB=10"
        ),
        "{}",
        items[0].line
    );
    assert!(
        items[0].line.starts_with("disk check: "),
        "{}",
        items[0].line
    );
}

/// Objective 018: the item names the check that fell short, its measure
/// and its threshold: memory and the test database too.
#[test]
fn a_gate_without_room_is_told_with_its_check_measure_and_threshold() {
    let records = [
        json!({"type": "task.gated", "verdict": "no_room", "escalate": true, "id": 4,
               "check": "memory", "measured": 1500, "threshold": 2048,
               "event_id": 21, "mission": 7}),
        json!({"type": "task.gated", "verdict": "no_room", "escalate": true, "id": 5,
               "check": "database",
               "measured": "ERROR: could not resize shared memory segment (53100)",
               "threshold": "a parallel query within 10 s",
               "server": "/run/test-pg:5432/spawn_test", "event_id": 22, "mission": 8}),
        json!({"type": "task.gated", "verdict": "no_room", "escalate": true, "id": 6,
               "check": "disk", "measured": 1_048_576, "threshold": 10_485_760,
               "free_kb": 1_048_576, "min_gb": 10, "tmpdir": "/tmp",
               "event_id": 23, "mission": 9}),
    ];
    let items = gate_room_escalations(&records);
    let lines: Vec<&str> = items.iter().map(|item| item.line.as_str()).collect();
    assert_eq!(
        lines[0],
        "memory check: the gate of mission 7 has had no room to judge for over two hours: \
1500 MiB of memory available, under SPAWN_GATE_MIN_FREE_MEMORY_MB=2048. Its work waits (no halt \
counts); free memory on this host or tell the owner."
    );
    assert!(
        lines[1].starts_with(
            "database check: the gate of mission 8 has had no room to judge for over two \
hours: the test database (/run/test-pg:5432/spawn_test) failed the probe \"a parallel query \
within 10 s\": ERROR: could not resize shared memory segment (53100)."
        ),
        "{}",
        lines[1]
    );
    assert!(
        lines[2].starts_with(
            "disk check: the gate of mission 9 has had no room to judge for over two hours: \
1.0 GiB free in TMPDIR /tmp, under SPAWN_GATE_MIN_FREE_GB=10."
        ),
        "{}",
        lines[2]
    );
    assert!(items.iter().all(|item| item.why == Why::GateRoom));
    assert_eq!(items[1].tag(), "host gate-room-22");
}

/// A gate that gave up waiting for a host scenario slot is short of
/// room too, and the escalation says what the owner can act on: the
/// wait, the budget, and what holds the slots.
#[test]
fn a_gate_without_a_host_scenario_slot_is_told_with_its_wait_and_the_budget() {
    let records = [
        json!({"type": "task.gated", "verdict": "no_room", "escalate": true,
                          "id": 7, "check": "host scenario slot", "measured": 1_800_000,
                          "threshold": 2, "event_id": 24, "mission": 10}),
    ];
    let items = gate_room_escalations(&records);
    assert_eq!(items.len(), 1);
    assert_eq!(
        items[0].line,
        "host scenario slot check: the gate of mission 10 has had no room to judge for \
over two hours: a scenario run waited 30.0 min for one of SPAWN_GATE_HOST_JOBS=2 scenario \
slots (other gates on this host were running, or a hand-run gate was left waiting). Its work \
waits (no halt counts); find what holds the slots (another mission's gate, an owner gate left \
waiting in its log) and finish or stop it, or raise SPAWN_GATE_HOST_JOBS if this host can \
serve more scenarios or tell the owner."
    );
    assert_eq!(items[0].why, Why::GateRoom);
    assert_eq!(items[0].tag(), "host gate-room-24");
}
