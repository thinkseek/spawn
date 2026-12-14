#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use super::{DIGEST_TEXT_MAX, Parts, compose};
use serde_json::{Value, json};

fn parts() -> Parts {
    Parts {
        sessions: vec![
            json!({"session_id": "session_supervisor", "observation": {"state": "WORKING"}}),
            json!({"session_id": "session_worker_a", "observation": {"state": "WAITING"}}),
            json!({"session_id": "session_worker_b", "observation": {"state": "WORKING"}}),
            json!({"session_id": "session_worker_c", "observation": null}),
        ],
        live: 3,
        nodes: json!([
            {"name": "mac24", "state": "live", "heartbeat": {"load1": 1.5, "mem_available": 8},
             "power": {"on_ac": false, "battery_pct": 12, "charging": false, "remaining_mins": 20},
             "low_battery_drain": true, "effective_drained": true, "schedulable": false,
             "ssh": "ckl@mac24"},
            {"name": "runner", "state": "drained", "heartbeat": null, "power": null,
             "low_battery_drain": false, "effective_drained": true, "schedulable": false},
        ]),
        board: json!({"missions": [
            {"id": 7, "text": "Issue 91 P1a\nlong body", "state": "active",
             "halt": {"event": 1, "reason": "3 rejections", "at_ms": 1},
             "tasks": [{"id": 70, "state": "landed"}, {"id": 71, "state": "gating"},
                       {"id": 72, "state": "assigned"}]},
            {"id": 6, "text": "Old", "state": "done", "halt": null, "tasks": []},
        ]}),
        gates: json!({
            "70": {"verdict": "accepted", "at_ms": 30},
            "71": {"verdict": "rejected", "reason": "check-tests failed: 2 tests", "at_ms": 20},
            "72": {"verdict": "aborted", "reason": "timeout", "at_ms": 10},
        }),
        approvals: vec![json!({"id": "session_worker_a:1", "kind": "permission",
                               "session_id": "session_worker_a", "label": "Do you want to proceed?",
                               "excerpt": "long"})],
        for_owner: json!([
            {"text": "deploy ffc9fe7", "at_ms": 5, "settled": false},
            {"text": "review T12", "at_ms": 4, "settled": true},
        ]),
        coord_view_inputs: None,
        warnings: vec!["digest: something".to_string()],
    }
}

#[test]
fn the_digest_keeps_a_few_facts_of_every_board() {
    let digest = compose(&parts(), 99);
    assert_eq!(digest["generated_at_ms"], 99);
    assert_eq!(
        digest["fleet"],
        json!({"sessions": 4, "live": 3, "states": {"UNJUDGED": 1, "WAITING": 1, "WORKING": 2}})
    );
    assert_eq!(digest["nodes"][0]["low_battery_drain"], true);
    assert_eq!(digest["nodes"][0]["power"]["battery_pct"], 12);
    assert!(digest["nodes"][0].get("ssh").is_none(), "no destination");
    assert_eq!(digest["nodes"][1]["effective_drained"], true);
    let missions = digest["missions"].as_array().expect("missions");
    assert_eq!(missions.len(), 1, "a closed mission is left out");
    assert_eq!(missions[0]["title"], "Issue 91 P1a");
    assert_eq!(missions[0]["open_tasks"], 2);
    assert_eq!(missions[0]["halted"], "3 rejections");
    assert_eq!(
        missions[0]["last_gate_failure"],
        json!({"task": 71, "verdict": "rejected", "reason": "check-tests failed: 2 tests", "at_ms": 20})
    );
    assert_eq!(
        digest["approvals"],
        json!([{"id": "session_worker_a:1", "kind": "permission",
                "session_id": "session_worker_a", "label": "Do you want to proceed?"}])
    );
    assert_eq!(
        digest["for_owner"],
        json!([{"text": "deploy ffc9fe7", "at_ms": 5}])
    );
    assert_eq!(digest["warnings"], json!(["digest: something"]));
    let text = digest["digest_text"].as_str().expect("text");
    for line in [
        "## Spawn digest",
        "- Fleet: 4 sessions, 3 live (UNJUDGED 1, WAITING 1, WORKING 2)",
        "- mac24 live, load 1.50, battery 12%, LOW-BATTERY soft-drain",
        "- runner drained, drained",
        "- #7 Issue 91 P1a (active, 2 open tasks) HALTED: 3 rejections",
        "  - last gate failure: task 71 rejected: check-tests failed: 2 tests",
        "### Pending approvals (1)",
        "- [permission] session_worker_a: Do you want to proceed?",
        "### For the owner",
        "- deploy ffc9fe7",
    ] {
        assert!(text.contains(line), "{line:?} in\n{text}");
    }
}

#[test]
fn the_markdown_block_stays_under_its_bound_and_masks_secrets() {
    let mut big = parts();
    big.approvals = (0..10)
        .map(|n| json!({"id": n, "kind": "choice", "session_id": format!("session_{n}"), "label": "x".repeat(400)}))
        .collect();
    big.for_owner = Value::Array(
        (0..6)
            .map(|_| json!({"text": format!("rotate sk-ant-api03-{} {}", "k".repeat(40), "y".repeat(400))}))
            .collect(),
    );
    big.nodes = Value::Array(
        (0..60)
            .map(|n| json!({"name": format!("node-{n}-{}", "z".repeat(40)), "state": "live"}))
            .collect(),
    );
    let digest = compose(&big, 1);
    let text = digest["digest_text"].as_str().expect("text");
    assert!(
        text.len() < 4096 && text.len() <= DIGEST_TEXT_MAX,
        "{}",
        text.len()
    );
    assert!(
        text.ends_with("- (cut short: see /api/context/digest)\n"),
        "{text}"
    );
    assert!(
        !digest.to_string().contains("sk-ant-api03-kkkk"),
        "a key is masked"
    );
    assert_eq!(digest["approvals"].as_array().map(Vec::len), Some(10));
}

#[test]
fn empty_parts_still_make_a_digest() {
    let digest = compose(&Parts::default(), 0);
    assert_eq!(digest["fleet"]["sessions"], 0);
    assert_eq!(digest["missions"], json!([]));
    assert_eq!(digest["nodes"], json!([]));
    assert!(digest["dag"].is_null());
    let text = digest["digest_text"].as_str().expect("text");
    assert!(text.contains("### Pending approvals (0)"), "{text}");
}

#[test]
fn coordination_dag_inputs_populate_digest_dag_and_markdown() {
    let mut p = parts();
    p.coord_view_inputs = Some(json!({"tasks": [
        {"id": 1, "mission": 7, "state": "delivered", "session_id": "s1",
         "leases": [{"kind": "dir", "path": "crates/a", "mode": "exclusive"}]},
        {"id": 2, "mission": 7, "state": "assigned", "session_id": "s2", "predecessor": 1,
         "leases": [{"kind": "dir", "path": "crates/b", "mode": "exclusive"}]}
    ]}));
    let digest = compose(&p, 100);
    assert_eq!(
        (
            &digest["dag"]["node_count"],
            &digest["dag"]["wave_count"],
            &digest["dag"]["critical_path_len"]
        ),
        (&json!(2), &json!(2), &json!(2))
    );
    let text = digest["digest_text"].as_str().expect("text");
    assert!(text.contains("### Coordination DAG"), "{text}");
    assert!(
        text.contains("- 2 node(s), 2 wave(s) (max width 1), critical path 2, 0 lease conflict(s)"),
        "{text}"
    );
}

#[test]
fn digest_serves_complete_parts_under_a_single_slot_reader_pool() {
    use std::time::Duration;
    use zeroize::Zeroizing;

    let Ok(url) = std::env::var("SPAWN_TEST_DATABASE_URL") else {
        eprintln!("SPAWN_TEST_DATABASE_URL unset; skipping POOL=1 digest regression");
        return;
    };
    let schema = spawn_postgres::testing::TestSchema::new("serve_digest_pool1");
    spawn_postgres::PostgresStore::connect_in_schema_with_options(
        &url,
        schema.name(),
        &spawn_postgres::testing::test_connect_options(),
    )
    .expect("migrate digest single-slot schema");
    let sep = if url.contains('?') { '&' } else { '?' };
    let owner = format!("{url}{sep}options=-csearch_path%3D{}", schema.name());
    let pool = crate::serve::ipc::RoleConnPool::new(
        "reads-digest-pool1-test",
        Zeroizing::new(owner),
        1,
        Duration::from_millis(500),
    );
    let value = crate::serve::run_with_reader_pool_status(
        &pool,
        false,
        super::digest,
        Result::is_err,
        |err| Err(format!("single-slot reader pool busy fallback: {err}")),
    )
    .expect("digest must succeed with a size-1 reader pool");
    let joined = value["warnings"]
        .as_array()
        .expect("warnings")
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(" | ");
    assert!(
        !joined.contains("the sessions")
            && !joined.contains("pool saturated")
            && !joined.contains("busy:"),
        "POOL=1 digest hit contention: {joined}"
    );
    for key in [
        "fleet",
        "nodes",
        "missions",
        "approvals",
        "for_owner",
        "digest_text",
    ] {
        assert!(
            value.get(key).is_some(),
            "digest payload missing {key}: {value}"
        );
    }
}
