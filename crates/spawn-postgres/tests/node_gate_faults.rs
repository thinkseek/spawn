//! Node-health alert reading: nodes whose latest finished gate failed the same scenario on
//! candidate AND base (`verdict_raw.on = 'candidate and base'`), excluding validator defects.

use std::collections::BTreeMap;

use postgres::Client;
use serde_json::{Value, json};
use spawn_postgres::{FaultNext, NodeEnroll, RemoteJobKind, RemoteJobSpec};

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

fn enroll_decay_node(
    store: &spawn_postgres::PostgresStore,
    name: &str,
    seed: u8,
    boot: &str,
    spec_sha: &str,
) -> String {
    let (tok, pubkey) = ([seed; 32], [seed.wrapping_add(100); 32]);
    store.node_enroll_token(name, None, &tok, 600_000).unwrap();
    let spec = json!({
        "v": 1, "name": name, "cell_id": "c0", "labels": ["linux", "sandbox:namespace"],
        "resources_total": {"cores": 8, "mem_mb": 16_000, "disk_mb": 100_000},
        "capacities_total": {"gate_sandbox": 4, "agent_claude": 8},
        "tmpfs_budget_mb": 1_000_000, "holds": {"pg": "16"},
        "versions": {"spawn-hc": "0.1.0", "agent-runtime": "2", "agent-jail": "bwrap 0.11"},
    });
    let req = NodeEnroll {
        token_sha256: &tok,
        pubkey: &pubkey,
        boot_id: boot,
        spec_sha256: spec_sha,
        spec: &spec,
    };
    let enrolled = store.node_gw_enroll(&req, |a| a["ok"] == true).unwrap();
    assert!(enrolled.committed, "enrolled: {}", enrolled.answer);
    enrolled.answer["node_id"].as_str().unwrap().to_string()
}

fn enqueue_decay_agent(store: &spawn_postgres::PostgresStore, id: &str) {
    let base = "c".repeat(40);
    store
        .remote_job_enqueue(&RemoteJobSpec {
            job_id: id.into(),
            cell_id: None,
            kind: RemoteJobKind::Agent,
            priority: None,
            judging_id: None,
            mission_id: None,
            task_id: None,
            spec: json!({"timeout_s": 3600, "inputs": {"engine": "claude", "terminal": id,
                "workspace": {"repo": "spawn", "base": base}, "prompt_mode": "oneshot"}}),
            requires: BTreeMap::new(),
            required_labels: Vec::new(),
            cost: BTreeMap::from([("agent_claude".into(), 1), ("tmpfs_mb".into(), 32_768)]),
            base_commit: Some(base),
            max_attempts: None,
            queue_wait_ms: None,
            attended_on: None,
        })
        .unwrap();
}

fn strike_counters(db: &mut Client, name: &str) -> (i32, i32, bool) {
    db.query_one(
        "select host_fault_strikes, gate_fault_strikes, degraded from spawn_node_state where name = $1",
        &[&name],
    )
    .map(|r| (r.get(0), r.get(1), r.get(2)))
    .unwrap()
}

fn fault_decay_job(
    store: &spawn_postgres::PostgresStore,
    db: &mut Client,
    job_id: &str,
    node_id: &str,
    evidence: &str,
) {
    db.execute(
        "update spawn_remote_jobs set state = 'completed', node_id = $1, lease_epoch = 1 where job_id = $2",
        &[&node_id, &job_id],
    )
    .unwrap();
    store
        .remote_job_fault(job_id, 1, evidence, true, FaultNext::Queued)
        .unwrap();
}

fn enqueue_decay_gate(store: &spawn_postgres::PostgresStore, id: &str) {
    store
        .remote_job_enqueue(&RemoteJobSpec {
            job_id: id.into(),
            cell_id: None,
            kind: RemoteJobKind::Gate,
            priority: None,
            judging_id: None,
            mission_id: None,
            task_id: None,
            spec: json!({"timeout_s": 600}),
            requires: BTreeMap::new(),
            required_labels: Vec::new(),
            cost: BTreeMap::from([("gate_sandbox".into(), 1), ("tmpfs_mb".into(), 8_192)]),
            base_commit: None,
            max_attempts: None,
            queue_wait_ms: None,
            attended_on: None,
        })
        .unwrap();
}

#[test]
fn sub_degraded_fault_strikes_decay_after_healthy_window_and_unblock_grants() {
    let (store, schema) = store("node_strike_decay");
    let mut db = admin(&schema);
    let spec_sha = "a".repeat(64);
    let boot = format!("{:016x}8796a5b4c3d2e1f0", 1u64);
    let stricken = enroll_decay_node(&store, "decay-n1", 25, &boot, &spec_sha);
    let peer = enroll_decay_node(&store, "decay-n2", 26, &boot, &spec_sha);
    let idle_beat = json!({
        "v": 1, "cell_id": "c0", "state": "idle", "spec_sha256": spec_sha,
        "capacities": {"gate_sandbox": {"free": 4, "total": 4}, "agent_claude": {"free": 8, "total": 8}},
        "tmpfs_budget_mb": {"free": 1_000_000, "total": 1_000_000},
        "scratch_budget_mb": {"free": 0, "total": 1},
        "leases": [], "lease_results_pending": [], "warm_bases": [], "edge": "timer",
        "load1_milli": 1000, "cpu_pct_tenths": 10,
    });

    enqueue_decay_agent(&store, "agent-decay-fault-01");
    fault_decay_job(
        &store,
        &mut db,
        "agent-decay-fault-01",
        &stricken,
        "exit_125",
    );
    enqueue_decay_gate(&store, "gate-decay-fault-01");
    fault_decay_job(
        &store,
        &mut db,
        "gate-decay-fault-01",
        &stricken,
        "gate_host_fault",
    );
    assert_eq!(strike_counters(&mut db, "decay-n1"), (1, 1, false));

    let _ = store
        .node_gw_beat(&peer, &boot, 1, &idle_beat, |_| true)
        .unwrap();
    enqueue_decay_agent(&store, "agent-decay-queued-01");
    let ans_fresh = store
        .node_gw_beat(&stricken, &boot, 1, &idle_beat, |_| true)
        .unwrap()
        .answer;
    assert!(ans_fresh["grants"].as_array().unwrap().is_empty());
    assert_eq!(strike_counters(&mut db, "decay-n1"), (1, 1, false));

    db.execute(
        "update spawn_node_state set host_fault_strike_at_ms = spawn_now_ms() - 1800001, \
         gate_fault_strike_at_ms = spawn_now_ms() - 1800001 where name = 'decay-n1'",
        &[],
    )
    .unwrap();
    let ans_decayed = store
        .node_gw_beat(&stricken, &boot, 2, &idle_beat, |_| true)
        .unwrap()
        .answer;
    assert_eq!(strike_counters(&mut db, "decay-n1"), (0, 0, false));
    assert!(
        ans_decayed["grants"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["job_id"] == json!("agent-decay-queued-01")),
        "expected decayed node to receive queued job, got {ans_decayed}"
    );

    db.execute(
        "update spawn_node_state set degraded = true, host_fault_strikes = 3, \
         host_fault_strike_at_ms = spawn_now_ms() - 3600000 where name = 'decay-n1'",
        &[],
    )
    .unwrap();
    let _ = store
        .node_gw_beat(&stricken, &boot, 3, &idle_beat, |_| true)
        .unwrap();
    assert_eq!(strike_counters(&mut db, "decay-n1"), (3, 0, true));
}
