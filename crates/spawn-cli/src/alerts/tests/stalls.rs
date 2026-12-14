#![cfg(test)]
use super::super::{Event, Monitor, Settings};
use super::{commit, decided, feed, fires, settings};
use serde_json::json;

const T0: i64 = 1_760_000_000_000;

#[test]
fn task_revise_and_gate_wait_stalls_fire_and_clear_contract() {
    let mut m = Monitor::with(Settings {
        revise_stall_ms: 10_000,
        reported_stall_ms: 10_000,
        ..settings()
    });
    let check = |mon: &mut Monitor, now: i64| -> Vec<Event> {
        let mut out = Vec::new();
        mon.task_stall_bounds(now, &mut out);
        let evs = decided(mon, out);
        commit(mon, &evs);
        evs
    };
    feed(
        &mut m,
        1,
        T0,
        json!({"type": "task.assigned", "id": 1, "mission_id": 4, "agent_id": "a", "objective": null}),
    );
    feed(
        &mut m,
        2,
        T0 + 1_000,
        json!({"type": "task.delivered", "id": 1}),
    );
    feed(
        &mut m,
        3,
        T0 + 2_000,
        json!({"type": "task.reported", "id": 1}),
    );
    assert!(check(&mut m, T0 + 5_000).is_empty());
    let gate_fire = check(&mut m, T0 + 15_000);
    assert!(
        fires(&gate_fire)
            .iter()
            .any(|k| k.starts_with("task_gate_wait_stalled:1:"))
    );

    let raw_rej = feed(
        &mut m,
        4,
        T0 + 16_000,
        json!({"type": "task.gated", "id": 1, "revision": 0, "verdict": "rejected"}),
    );
    let rej = decided(&m, raw_rej);
    commit(&mut m, &rej);
    let after_rej = check(&mut m, T0 + 17_000);
    assert!(rej.iter().chain(&after_rej).any(
        |e| matches!(e, Event::Clear { key, .. } if key.starts_with("task_gate_wait_stalled:1:"))
    ));
    let rev_fire = check(&mut m, T0 + 30_000);
    assert!(
        fires(&rev_fire)
            .iter()
            .any(|k| k.starts_with("task_revise_stalled:1:"))
    );
}
