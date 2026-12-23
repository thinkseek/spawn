//! Node-health alert reading: nodes whose latest finished gate failed the same scenario on
//! candidate AND base (`verdict_raw.on = 'candidate and base'`), excluding validator defects.

use postgres::Client;
use serde_json::{Value, json};

mod common;
use common::{admin, store};

fn node_id(seed: u8) -> String {
    format!("{seed:064x}")
}

fn add_node(db: &mut Client, name: &str, id: &str, strikes: i32, degraded: bool) {
    db.execute(
        "insert into spawn_node_state (name, node_id, pubkey, status, gate_fault_strikes, degraded)
         values ($1, $2, decode($3, 'hex'), 'active', $4, $5)",
        &[&name, &id, &id, &strikes, &degraded],
    )
    .unwrap();
}

fn verdict(on: &str, scenario: &str, evidence: &str) -> Value {
    let line = json!({
        "v": 1,
        "verdict": "host_fault",
        "host_fault": true,
        "on": on,
        "scenario": scenario,
        "runs": "failed twice on the candidate and on the base (4 runs)",
        "reason": format!("{scenario} failed twice on the candidate and on the base"),
        "evidence": evidence,
    })
    .to_string();
    json!({"verdict_raw": line})
}

/// Insert a finished gate job. `age_ms` offsets `spawn_now_ms()`; `result` is the stored metadata.
fn add_gate(
    db: &mut Client,
    job_id: &str,
    node: &str,
    state: &str,
    age_ms: i64,
    result: Option<&Value>,
) {
    db.execute(
        "insert into spawn_remote_jobs
             (job_id, kind, state, node_id, enqueued_at_ms, finished_at_ms, spec, result)
         values ($1, 'gate', $2, $3, 1, spawn_now_ms() - $4, '{}'::jsonb, $5)",
        &[&job_id, &state, &node, &age_ms, &result],
    )
    .unwrap();
}

fn nodes(store: &spawn_postgres::PostgresStore) -> Vec<Value> {
    store.alert_node_gate_host_faults().unwrap()["nodes"]
        .as_array()
        .unwrap()
        .clone()
}

#[test]
fn candidate_and_base_fault_is_a_node_health_alert_until_a_later_gate_recovers() {
    let (store, schema) = store("node_gate_faults_basic");
    let mut db = admin(&schema);
    let n252 = node_id(252);
    let n199 = node_id(199);
    add_node(&mut db, "n252", &n252, 6, true);
    add_node(&mut db, "n199", &n199, 0, false);

    assert!(nodes(&store).is_empty());

    // n252's latest gate is the plain candidate-and-base fault.
    add_gate(
        &mut db,
        "gate-n252-fault-01",
        &n252,
        "fallback_local",
        3_600_000,
        Some(&verdict("candidate and base", "check-pa.sh", "")),
    );
    let got = nodes(&store);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0]["node"], json!("n252"));
    assert_eq!(got[0]["job_id"], json!("gate-n252-fault-01"));
    assert_eq!(got[0]["scenario"], json!("check-pa.sh"));
    assert_eq!(got[0]["faults_24h"], json!(1));
    assert_eq!(got[0]["scenarios_24h"], json!(["check-pa.sh"]));
    assert_eq!(got[0]["gate_fault_strikes"], json!(6));
    assert_eq!(got[0]["degraded"], json!(true));

    // A second, older fault in the window raises the 24 h count and scenarios.
    add_gate(
        &mut db,
        "gate-n252-fault-02",
        &n252,
        "fallback_local",
        7_200_000,
        Some(&verdict("candidate and base", "check-tests.sh", "gate")),
    );
    // The newer job stays the latest (smaller age); re-read keeps the latest scenario.
    let got = nodes(&store);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0]["job_id"], json!("gate-n252-fault-01"));
    assert_eq!(got[0]["faults_24h"], json!(2));
    let scenarios: Vec<String> = got[0]["scenarios_24h"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(scenarios, vec!["check-pa.sh", "check-tests.sh"]);

    // A later gate on the same node that reaches a verdict clears the node from the reading.
    add_gate(
        &mut db,
        "gate-n252-ok-03",
        &n252,
        "completed",
        60_000,
        Some(&json!({"verdict_raw": r#"{"v":1,"verdict":"accepted","reason":"ok"}"#})),
    );
    assert!(nodes(&store).is_empty());

    // n199's latest gate is the same signature: independent node alert.
    add_gate(
        &mut db,
        "gate-n199-fault-01",
        &n199,
        "fallback_local",
        120_000,
        Some(&verdict("candidate and base", "check-tests.sh", "")),
    );
    let got = nodes(&store);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0]["node"], json!("n199"));
}

#[test]
fn excludes_validator_defects_base_only_and_malformed_facts() {
    let (store, schema) = store("node_gate_faults_exclude");
    let mut db = admin(&schema);
    let vd = node_id(11);
    let base = node_id(22);
    let bad = node_id(33);
    let room = node_id(44);
    add_node(&mut db, "n-vd", &vd, 1, false);
    add_node(&mut db, "n-base", &base, 1, false);
    add_node(&mut db, "n-bad", &bad, 1, false);
    add_node(&mut db, "n-room", &room, 1, false);

    // Validator defect: a scenario defect, not a node-health fault.
    add_gate(
        &mut db,
        "gate-vd-0000001",
        &vd,
        "fallback_local",
        1000,
        Some(&verdict(
            "candidate and base",
            "check-oge-tests.sh",
            "validator_defect",
        )),
    );
    // Base-only failure is the base/main class, not the candidate-and-base node signature.
    add_gate(
        &mut db,
        "gate-base-00001",
        &base,
        "fallback_local",
        1000,
        Some(&verdict("base", "check-tests.sh", "gate")),
    );
    // Malformed verdict text must not fail the reading or qualify the node.
    add_gate(
        &mut db,
        "gate-bad-00001",
        &bad,
        "fallback_local",
        1000,
        Some(&json!({"verdict_raw": "{not json"})),
    );
    add_gate(&mut db, "gate-bad-00002", &bad, "fallback_local", 900, None);
    // A no_room fact is a different node condition and not this alert.
    add_gate(
        &mut db,
        "gate-room-0001",
        &room,
        "fallback_local",
        1000,
        Some(&json!({"verdict_raw": r#"{"no_room":true,"check":"disk","free_kb":4178850}"#})),
    );

    assert!(nodes(&store).is_empty());
}

#[test]
fn latest_gate_wins_over_older_candidate_and_base_faults() {
    let (store, schema) = store("node_gate_faults_latest");
    let mut db = admin(&schema);
    let id = node_id(77);
    add_node(&mut db, "n77", &id, 2, false);

    add_gate(
        &mut db,
        "gate-old-fault-001",
        &id,
        "fallback_local",
        7_200_000,
        Some(&verdict("candidate and base", "check-pa.sh", "")),
    );
    // The newest finished gate is a base-only fault: the candidate-and-base episode is no longer
    // the node's latest state, so no candidate-and-base alert is qualified.
    add_gate(
        &mut db,
        "gate-new-base-001",
        &id,
        "fallback_local",
        1000,
        Some(&verdict("base", "check-e2e.sh", "gate")),
    );
    assert!(nodes(&store).is_empty());

    // And a newer candidate-and-base fault re-qualifies with the new scenario.
    add_gate(
        &mut db,
        "gate-new-cb-0001",
        &id,
        "fallback_local",
        500,
        Some(&verdict(
            "candidate and base",
            "check-credential-health.sh",
            "",
        )),
    );
    let got = nodes(&store);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0]["scenario"], json!("check-credential-health.sh"));
}

#[test]
fn stale_fault_on_healthy_node_expires_while_degraded_persists() {
    let (store, schema) = store("node_gate_faults_stale_expiry");
    let mut db = admin(&schema);
    let healthy = node_id(88);
    let degraded = node_id(89);
    add_node(&mut db, "n-healthy", &healthy, 2, false);
    add_node(&mut db, "n-degraded", &degraded, 6, true);

    // Both nodes' last gate failed 5 hours ago (> 4h expiry window).
    for (job, node) in [("gate-stale-ok", &healthy), ("gate-stale-deg", &degraded)] {
        add_gate(
            &mut db,
            job,
            node,
            "fallback_local",
            5 * 3_600_000,
            Some(&verdict("candidate and base", "check-j12-hold-told.sh", "")),
        );
    }
    let got = nodes(&store);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0]["node"], json!("n-degraded"));
}
