//! Strict JSON contract of the coordination DAG's two wire entry points.
//!
//! [`plan_waves_json`] and [`evaluate_dag_json`] answer in one of two ways: a
//! string that is not the schema at all is `Err`, and a value that parses but
//! the domain refuses comes back as `Ok` carrying `{"ok": false, ...}`. These
//! tests pin both answers, plus the keys a passing response must carry.

use serde_json::{Value, json};

use crate::coord::dag::{
    DAG_SCHEMA_VERSION, DagBudget, DagEventEnvelope, DagEventKind, DagLeaseKind, DagLeaseSpec,
    DagPlan, DagVerifyRequest, GateEvidence, NodeKind, NodeSpec, evaluate_dag_json,
    plan_waves_json,
};
use crate::coord::{LeaseMode, Sha256};
use crate::id::CommitId;

const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const ROLLUP_PREFIX: &str = "sha256:";
/// `sha256:` plus 64 lowercase hex digits.
const ROLLUP_LEN: usize = 71;

fn commit(raw: &str) -> CommitId {
    CommitId::new(raw).expect("commit")
}

fn digest(bytes: &[u8]) -> Sha256 {
    Sha256::of(bytes)
}

const fn budget() -> DagBudget {
    DagBudget {
        max_depth: 7,
        max_fanout: 64,
        max_nodes: 256,
        max_rework: 8,
    }
}

fn lease(path: &str) -> DagLeaseSpec {
    DagLeaseSpec {
        path: path.to_owned(),
        kind: DagLeaseKind::Dir,
        mode: LeaseMode::Exclusive,
    }
}

fn node(id: &str, parent: Option<&str>, layer: u32, path: &str) -> NodeSpec {
    let kind = if parent.is_none() {
        NodeKind::ContractRoot
    } else {
        NodeKind::LeafUnit
    };
    NodeSpec {
        id: id.to_owned(),
        parent: parent.map(str::to_owned),
        layer,
        kind,
        depends_on: Vec::new(),
        leases: vec![lease(path)],
        base_commit: commit(BASE),
    }
}

fn two_node_plan() -> DagPlan {
    DagPlan {
        schema_version: DAG_SCHEMA_VERSION.to_owned(),
        plan_id: "plan-1".to_owned(),
        root_base: commit(BASE),
        budget: budget(),
        nodes: vec![
            node("root", None, 0, "root"),
            node("leaf", Some("root"), 1, "leaf"),
        ],
    }
}

fn passed() -> GateEvidence {
    GateEvidence::BoundaryGuard {
        violations: 0,
        diagnostic_digest: digest(b"gate"),
        reason: None,
    }
}

fn envelope(seq: u64, prev: Option<Sha256>, kind: DagEventKind) -> DagEventEnvelope {
    DagEventEnvelope {
        seq,
        prev_digest: prev,
        event_digest: digest(format!("event-{seq}").as_bytes()),
        kind,
    }
}

fn chain(kinds: Vec<DagEventKind>) -> Vec<DagEventEnvelope> {
    let mut events = Vec::new();
    for kind in kinds {
        let seq = u64::try_from(events.len()).unwrap_or(u64::MAX) + 1;
        let prev = events
            .last()
            .map(|event: &DagEventEnvelope| event.event_digest);
        events.push(envelope(seq, prev, kind));
    }
    events
}

fn start(node_id: &str) -> DagEventKind {
    DagEventKind::StartNode {
        node_id: node_id.to_owned(),
        worker: "worker".to_owned(),
    }
}

fn record(node_id: &str, path: &str) -> DagEventKind {
    DagEventKind::RecordGate {
        node_id: node_id.to_owned(),
        worker: "worker".to_owned(),
        head_commit: commit(HEAD),
        touched_paths: vec![format!("{path}/a.rs")],
        gate: passed(),
    }
}

fn happy_chain() -> Vec<DagEventEnvelope> {
    chain(vec![
        start("root"),
        record("root", "root"),
        start("leaf"),
        record("leaf", "leaf"),
        DagEventKind::VerifyWave {
            wave: 1,
            node_ids: vec!["root".to_owned(), "leaf".to_owned()],
        },
        DagEventKind::FinalizeRollup {
            expected_verified_count: 2,
        },
    ])
}

fn request() -> DagVerifyRequest {
    DagVerifyRequest {
        schema_version: DAG_SCHEMA_VERSION.to_owned(),
        plan: two_node_plan(),
        events: happy_chain(),
    }
}

fn json_of(value: &impl serde::Serialize) -> String {
    serde_json::to_string(value).expect("encode")
}

fn parsed(body: &str) -> Value {
    serde_json::from_str(body).expect("response json")
}

/// A refusal the domain reports as JSON, not as `Err`.
fn assert_domain_refusal(body: &str, error_code: &str) {
    let value = parsed(body);
    assert_eq!(value["ok"], false, "{value}");
    assert_eq!(value["error_code"], error_code, "{value}");
    let message = value["message"].as_str().expect("message");
    assert!(!message.is_empty(), "{value}");
}

/// `input` with `"extra": 1` planted at `path` (`[]` is the root object).
fn with_extra(input: &impl serde::Serialize, path: &[&str]) -> String {
    let mut value = serde_json::to_value(input).expect("encode");
    let mut cursor = &mut value;
    for key in path {
        cursor = if cursor.is_array() {
            let idx: usize = key.parse().expect("array index");
            &mut cursor[idx]
        } else {
            &mut cursor[*key]
        };
    }
    cursor
        .as_object_mut()
        .expect("object")
        .insert("extra".to_owned(), json!(1));
    value.to_string()
}

#[test]
fn malformed_json_is_refused_by_both_entry_points() {
    for input in ["", "{", "[]", "123"] {
        let plan_error = plan_waves_json(input).expect_err(input);
        assert!(
            plan_error.starts_with("invalid DagPlan JSON:"),
            "{input}: {plan_error}"
        );
        let verify_error = evaluate_dag_json(input).expect_err(input);
        assert!(
            verify_error.starts_with("invalid DagVerifyRequest JSON:"),
            "{input}: {verify_error}"
        );
    }
}

#[test]
fn plan_waves_json_refuses_an_unknown_top_level_field() {
    let error = plan_waves_json(&with_extra(&two_node_plan(), &[])).expect_err("extra");
    assert!(error.starts_with("invalid DagPlan JSON:"), "{error}");
}

#[test]
fn plan_waves_json_refuses_an_unknown_budget_field() {
    let error = plan_waves_json(&with_extra(&two_node_plan(), &["budget"])).expect_err("extra");
    assert!(error.starts_with("invalid DagPlan JSON:"), "{error}");
}

#[test]
fn plan_waves_json_refuses_an_unknown_node_field() {
    let error = plan_waves_json(&with_extra(&two_node_plan(), &["nodes", "0"])).expect_err("extra");
    assert!(error.starts_with("invalid DagPlan JSON:"), "{error}");
}

#[test]
fn plan_waves_json_refuses_an_unknown_lease_field() {
    let error = plan_waves_json(&with_extra(
        &two_node_plan(),
        &["nodes", "0", "leases", "0"],
    ))
    .expect_err("extra");
    assert!(error.starts_with("invalid DagPlan JSON:"), "{error}");
}

#[test]
fn evaluate_dag_json_refuses_an_unknown_request_field() {
    let error = evaluate_dag_json(&with_extra(&request(), &[])).expect_err("extra");
    assert!(
        error.starts_with("invalid DagVerifyRequest JSON:"),
        "{error}"
    );
}

#[test]
fn evaluate_dag_json_refuses_an_unknown_envelope_field() {
    let error = evaluate_dag_json(&with_extra(&request(), &["events", "0"])).expect_err("extra");
    assert!(
        error.starts_with("invalid DagVerifyRequest JSON:"),
        "{error}"
    );
}

#[test]
fn evaluate_dag_json_refuses_an_unknown_field_on_every_event_kind() {
    let events = [
        start("root"),
        record("root", "root"),
        DagEventKind::EscalateNode {
            node_id: "root".to_owned(),
            reason: "given up".to_owned(),
        },
        DagEventKind::VerifyWave {
            wave: 0,
            node_ids: vec!["root".to_owned()],
        },
        DagEventKind::FinalizeRollup {
            expected_verified_count: 1,
        },
    ];
    for kind in events {
        let req = DagVerifyRequest {
            schema_version: DAG_SCHEMA_VERSION.to_owned(),
            plan: two_node_plan(),
            events: vec![envelope(1, None, kind)],
        };
        let body = with_extra(&req, &["events", "0", "kind"]);
        let error = evaluate_dag_json(&body).expect_err("extra");
        assert!(
            error.starts_with("invalid DagVerifyRequest JSON:"),
            "{error}"
        );
    }
}

#[test]
fn evaluate_dag_json_refuses_an_unknown_gate_field() {
    let error = evaluate_dag_json(&with_extra(&request(), &["events", "1", "kind", "gate"]))
        .expect_err("extra");
    assert!(
        error.starts_with("invalid DagVerifyRequest JSON:"),
        "{error}"
    );
}

#[test]
fn a_wrong_schema_version_is_a_domain_refusal() {
    let mut wrong = request();
    wrong.schema_version = "wrong-v0".to_owned();
    let body = evaluate_dag_json(&json_of(&wrong)).expect("domain refusal");
    assert_domain_refusal(&body, "invalid_input");
    assert!(
        parsed(&body)["message"]
            .as_str()
            .expect("message")
            .contains("wrong-v0"),
        "{body}"
    );
}

#[test]
fn an_unknown_node_is_a_domain_refusal() {
    let mut unknown = two_node_plan();
    unknown.nodes[1].depends_on = vec!["missing".to_owned()];
    let body = plan_waves_json(&json_of(&unknown)).expect("domain refusal");
    assert_domain_refusal(&body, "unknown_node");
}

#[test]
fn a_cycle_is_a_domain_refusal() {
    let mut cycled = two_node_plan();
    cycled.nodes[1].depends_on = vec!["leaf".to_owned()];
    let body = plan_waves_json(&json_of(&cycled)).expect("domain refusal");
    assert_domain_refusal(&body, "cycle_detected");
}

#[test]
fn plan_waves_json_round_trips_a_two_node_plan() {
    let body = plan_waves_json(&json_of(&two_node_plan())).expect("plan");
    let value = parsed(&body);
    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(value["schema_version"], DAG_SCHEMA_VERSION);
    assert_eq!(value["plan_id"], "plan-1");
    assert_eq!(value["node_count"], 2);
    assert_eq!(value["wave_count"], 2);
    assert_eq!(value["max_wave_width"], 1);
    assert_eq!(value["critical_path_len"], 2);
    let waves = value["waves"].as_array().expect("waves");
    assert_eq!(waves.len(), 2);
    assert_eq!(waves[0]["nodes"][0], "root");
    assert_eq!(waves[1]["nodes"][0], "leaf");
}

#[test]
fn evaluate_dag_json_round_trips_a_verified_chain() {
    let body = evaluate_dag_json(&json_of(&request())).expect("verify");
    let value = parsed(&body);
    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(value["schema_version"], DAG_SCHEMA_VERSION);
    assert_eq!(value["plan_id"], "plan-1");
    assert_eq!(value["processed_events"], 6);
    assert_eq!(value["verified_nodes"], 2);
    let rollup = value["rollup_digest"].as_str().expect("rollup");
    assert_eq!(rollup.len(), ROLLUP_LEN, "{rollup}");
    assert!(rollup.starts_with(ROLLUP_PREFIX), "{rollup}");
    for node_id in ["root", "leaf"] {
        assert_eq!(value["nodes"][node_id]["status"], "verified", "{node_id}");
        assert_eq!(value["nodes"][node_id]["attempts"], 1, "{node_id}");
    }
}
