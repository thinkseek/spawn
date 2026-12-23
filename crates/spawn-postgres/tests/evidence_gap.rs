//! Contract for the `gate_evidence_gap` host-fault evidence marker: an accepted
//! node verdict whose record lacks the contract's per-test evidence is named
//! with the missing evidence, accepted by the control-record trigger, and kept
//! out of the fleet `host_fault_streak` count (it is a gate/controller
//! contract gap, not a host fault).

use serde_json::json;
use spawn_postgres::PostgresStore;

mod common;
use common::store;

const SRC: &str = "/data01/spawn-evidence-gap-probe";

fn reported(store: &PostgresStore, mission: i64, worker: &str) -> i64 {
    let task = store
        .task_assign(mission, "ephemeral", worker, "brief", "default")
        .unwrap();
    store.task_delivered(task, 1).unwrap();
    assert!(store.task_reported(task, "done").unwrap());
    task
}

fn evidence_gap_record(task: i64, with_missing: bool) -> serde_json::Value {
    let mut record = json!({
        "type": "task.gated",
        "id": task,
        "revision": 0,
        "verdict": "host_fault",
        "base": "b1",
        "evidence": "gate_evidence_gap",
        "reason": "gate evidence contract mismatch",
        "backoff_ms": 300_000,
        "escalate": false,
        "passed": ["check-tests.sh"]
    });
    if with_missing {
        record["missing_evidence"] = json!(
            "gate verdict lacks verified test evidence for Test(cargo test -p spawn-cli --test verify_chain)"
        );
    }
    record
}

#[test]
fn gate_evidence_gap_requires_its_named_evidence_and_is_non_counting() {
    let (store, _schema) = store("evidence_gap");
    let mission = store.mission_add("m", &json!([SRC]), "human").unwrap();
    store
        .mission_configure(mission, Some("/s"), "gate", None, None, &[])
        .unwrap();

    let task = reported(&store, mission, "w1");

    // The trigger fails closed when the marker does not name what is missing.
    assert!(
        store
            .integrator_record(&evidence_gap_record(task, false))
            .is_err()
    );

    // A well-formed record is accepted and names the exact missing entry.
    store
        .integrator_record(&evidence_gap_record(task, true))
        .unwrap();

    // A lone evidence gap does not produce a host-fault streak.
    let streaks = store.alert_host_fault_streaks().unwrap()["streaks"]
        .as_array()
        .unwrap()
        .clone();
    assert!(
        streaks.is_empty(),
        "evidence-gap-only segment must not count as a host-fault streak: {streaks:?}"
    );

    // A genuine host fault in the same trailing run counts exactly once; the
    // evidence gap neither adds to the count nor is mislabeled as other fault.
    let task2 = reported(&store, mission, "w2");
    store
        .integrator_record(&json!({
            "type": "task.gated", "id": task2, "revision": 0,
            "verdict": "host_fault", "base": "b1", "evidence": "cannot_judge",
            "scenario": "040.sh", "reason": "no verdict", "backoff_ms": 1_000,
            "escalate": false
        }))
        .unwrap();
    let streaks = store.alert_host_fault_streaks().unwrap()["streaks"]
        .as_array()
        .unwrap()
        .clone();
    let mine = streaks
        .iter()
        .find(|s| s["mission"] == mission)
        .expect("the mission has a trailing streak");
    assert_eq!(mine["count"], 1, "only the real host fault counts: {mine}");
    assert_eq!(mine["other_host_faults"], 1);
    assert_eq!(mine["main_reds"], 0);
}
