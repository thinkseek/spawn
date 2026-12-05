//! End-to-end tests exercising the real `spawn context plan-waves` and
//! `spawn context verify-dag` binaries against valid, file-backed, refused,
//! malformed, unknown-field, and oversize `spawn-dag-v1` JSON.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use spawn_core::coord::dag::types::{
    DAG_SCHEMA_VERSION, DagBudget, DagEventEnvelope, DagEventKind, DagLeaseKind, DagLeaseSpec,
    DagPlan, GateEvidence, NodeKind, NodeSpec,
};
use spawn_core::coord::dag::wire_schema::DagVerifyRequest;
use spawn_core::coord::{LeaseMode, Sha256};
use spawn_core::id::CommitId;

/// A scratch JSON file under `/tmp`, removed when the test drops it.
struct ScratchFile(PathBuf);

impl ScratchFile {
    fn new(tag: &str, bytes: &[u8]) -> Self {
        let path = PathBuf::from(format!(
            "/tmp/spawn-dag-pipe-{tag}-{}.json",
            std::process::id()
        ));
        std::fs::write(&path, bytes).expect("write scratch dag json");
        Self(path)
    }
}

impl Drop for ScratchFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn commit() -> CommitId {
    CommitId::new("0123456789abcdef0123456789abcdef01234567").expect("commit")
}

fn budget() -> DagBudget {
    DagBudget {
        max_depth: 2,
        max_fanout: 2,
        max_nodes: 4,
        max_rework: 1,
    }
}

fn file_lease(path: &str) -> DagLeaseSpec {
    DagLeaseSpec {
        path: path.to_string(),
        kind: DagLeaseKind::File,
        mode: LeaseMode::Exclusive,
    }
}

fn node(id: &str, parent: Option<&str>, layer: u32, depends_on: &[&str], path: &str) -> NodeSpec {
    NodeSpec {
        id: id.to_string(),
        parent: parent.map(str::to_string),
        layer,
        kind: if parent.is_none() {
            NodeKind::ContractRoot
        } else {
            NodeKind::LeafUnit
        },
        depends_on: depends_on.iter().map(|item| (*item).to_string()).collect(),
        leases: vec![file_lease(path)],
        base_commit: commit(),
    }
}

fn plan(nodes: Vec<NodeSpec>) -> DagPlan {
    DagPlan {
        schema_version: DAG_SCHEMA_VERSION.to_string(),
        plan_id: "plan-pipe".to_string(),
        root_base: commit(),
        budget: budget(),
        nodes,
    }
}

/// A root and one leaf that hangs from it. Two waves, critical path of two.
fn valid_plan() -> DagPlan {
    plan(vec![
        node("root", None, 0, &[], "root.rs"),
        node("leaf", Some("root"), 1, &[], "leaf.rs"),
    ])
}

/// `root` depends on `leaf` and `leaf` depends on `root`: a two-node cycle.
fn cyclic_plan() -> DagPlan {
    plan(vec![
        node("root", None, 0, &["leaf"], "root.rs"),
        node("leaf", Some("root"), 1, &["root"], "leaf.rs"),
    ])
}

fn passing_gate() -> GateEvidence {
    GateEvidence::FmtClippyTest {
        clippy_warnings: 0,
        tests_passed: 1,
        tests_failed: 0,
        diagnostic_digest: Sha256::of(b"gate-pass"),
        reason: None,
    }
}

fn envelope(seq: u64, previous: Option<&Sha256>, kind: DagEventKind) -> DagEventEnvelope {
    DagEventEnvelope::sealed(seq, previous.copied(), kind)
}

fn start(node_id: &str, worker: &str) -> DagEventKind {
    DagEventKind::StartNode {
        node_id: node_id.to_string(),
        worker: worker.to_string(),
    }
}

fn record(node_id: &str, worker: &str, path: &str) -> DagEventKind {
    DagEventKind::RecordGate {
        node_id: node_id.to_string(),
        worker: worker.to_string(),
        head_commit: commit(),
        touched_paths: vec![path.to_string()],
        gate: passing_gate(),
    }
}

/// Chain `kinds` from sequence 1, each digest naming the envelope before it.
fn chain(kinds: Vec<DagEventKind>) -> Vec<DagEventEnvelope> {
    let mut events = Vec::new();
    for (index, kind) in kinds.into_iter().enumerate() {
        let seq = u64::try_from(index).unwrap_or(u64::MAX) + 1;
        let previous = events
            .last()
            .map(|event: &DagEventEnvelope| &event.event_digest);
        events.push(envelope(seq, previous, kind));
    }
    events
}

/// Start, gate, wave, and close both nodes: `StartNode`, `RecordGate`,
/// `VerifyWave`, then `FinalizeRollup`.
fn verified_request() -> DagVerifyRequest {
    DagVerifyRequest {
        schema_version: DAG_SCHEMA_VERSION.to_string(),
        plan: valid_plan(),
        events: chain(vec![
            start("root", "worker-a"),
            record("root", "worker-a", "root.rs"),
            start("leaf", "worker-b"),
            record("leaf", "worker-b", "leaf.rs"),
            DagEventKind::VerifyWave {
                wave: 1,
                node_ids: vec!["root".to_string(), "leaf".to_string()],
            },
            DagEventKind::FinalizeRollup {
                expected_verified_count: 2,
            },
        ]),
    }
}

fn request(events: Vec<DagEventEnvelope>) -> DagVerifyRequest {
    DagVerifyRequest {
        schema_version: DAG_SCHEMA_VERSION.to_string(),
        plan: valid_plan(),
        events,
    }
}

/// The same log, but it opens at sequence 2, so the chain never starts.
fn broken_chain_request() -> DagVerifyRequest {
    let mut request = verified_request();
    request.events[0].seq = 2;
    request
}

/// The leaf's gate touches a path its exclusive lease does not cover.
fn lease_violation_request() -> DagVerifyRequest {
    request(chain(vec![
        start("root", "worker-a"),
        record("root", "worker-a", "root.rs"),
        start("leaf", "worker-b"),
        record("leaf", "worker-b", "outside.rs"),
    ]))
}

fn run_stdin(verb: &str, input: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_spawn"))
        .args(["context", verb, "-"])
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn dag command");
    child
        .stdin
        .as_mut()
        .expect("piped stdin")
        .write_all(input)
        .expect("write dag json to stdin");
    child.wait_with_output().expect("wait for spawn")
}

fn run_file(verb: &str, path: &PathBuf) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spawn"))
        .arg("context")
        .arg(verb)
        .arg(path)
        .env_clear()
        .output()
        .expect("run dag command on file")
}

fn json_stdout(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).expect("stdout JSON")
}

/// A body the schema refuses: non-zero exit, nothing on stdout, a message on stderr.
fn assert_parse_error(output: &Output) {
    assert_ne!(output.status.code(), Some(0));
    assert!(output.stdout.is_empty(), "a parse error writes no stdout");
    assert!(
        !output.stderr.is_empty(),
        "a parse error writes a stderr message"
    );
}

#[test]
fn cli_plan_waves_schedules_a_valid_plan_and_refuses_a_cycle() {
    let valid = serde_json::to_vec(&valid_plan()).expect("serialize plan");
    let scheduled = run_stdin("plan-waves", &valid);
    assert_eq!(scheduled.status.code(), Some(0));
    assert!(scheduled.stderr.is_empty(), "unexpected stderr");
    let body = json_stdout(&scheduled);
    assert_eq!(body["ok"], true);
    assert_eq!(body["wave_count"], 2);
    assert_eq!(body["critical_path_len"], 2);
    assert_eq!(body["waves"][0]["nodes"][0], "root");
    assert_eq!(body["waves"][1]["nodes"][0], "leaf");

    let again = run_stdin("plan-waves", &valid);
    assert_eq!(again.status.code(), Some(0));
    assert_eq!(json_stdout(&again), body);

    let cyclic = serde_json::to_vec(&cyclic_plan()).expect("serialize cycle");
    let refused = run_stdin("plan-waves", &cyclic);
    assert_eq!(refused.status.code(), Some(1));
    let refusal = json_stdout(&refused);
    assert_eq!(refusal["ok"], false);
    assert_eq!(refusal["error_code"], "cycle_detected");

    let malformed = run_stdin("plan-waves", b"{not json");
    assert_parse_error(&malformed);

    let mut extra = serde_json::to_value(valid_plan()).expect("plan value");
    extra
        .as_object_mut()
        .expect("object")
        .insert("smuggled".to_string(), serde_json::json!(true));
    let unknown = run_stdin(
        "plan-waves",
        &serde_json::to_vec(&extra).expect("serialize unknown field"),
    );
    assert_parse_error(&unknown);
}

#[test]
fn cli_plan_waves_reads_a_plan_from_a_file() {
    let valid = serde_json::to_vec(&valid_plan()).expect("serialize plan");
    let scratch = ScratchFile::new("plan-ok", &valid);
    let from_file = run_file("plan-waves", &scratch.0);
    assert_eq!(from_file.status.code(), Some(0));
    assert!(from_file.stderr.is_empty(), "unexpected file stderr");
    let body = json_stdout(&from_file);
    assert_eq!(body["ok"], true);
    assert_eq!(body["wave_count"], 2);
    assert_eq!(body["critical_path_len"], 2);
}

#[test]
fn cli_verify_dag_folds_a_chain_and_refuses_a_break_or_a_lease() {
    let valid = serde_json::to_vec(&verified_request()).expect("serialize rollup");
    let folded = run_stdin("verify-dag", &valid);
    assert_eq!(folded.status.code(), Some(0));
    assert!(folded.stderr.is_empty(), "unexpected stderr");
    let body = json_stdout(&folded);
    assert_eq!(body["ok"], true);
    assert_eq!(body["verified_nodes"], 2);
    assert_eq!(body["processed_events"], 6);
    assert!(body["rollup_digest"].is_string());
    assert_eq!(body["nodes"]["root"]["status"], "verified");
    assert_eq!(body["nodes"]["leaf"]["status"], "verified");

    let again = run_stdin("verify-dag", &valid);
    assert_eq!(again.status.code(), Some(0));
    assert_eq!(json_stdout(&again)["rollup_digest"], body["rollup_digest"]);

    let broken = serde_json::to_vec(&broken_chain_request()).expect("serialize broken chain");
    let chain_refusal = run_stdin("verify-dag", &broken);
    assert_eq!(chain_refusal.status.code(), Some(1));
    let chain_body = json_stdout(&chain_refusal);
    assert_eq!(chain_body["ok"], false);
    assert_eq!(chain_body["error_code"], "broken_chain");

    let violated = serde_json::to_vec(&lease_violation_request()).expect("serialize lease");
    let lease_refusal = run_stdin("verify-dag", &violated);
    assert_eq!(lease_refusal.status.code(), Some(1));
    let lease_body = json_stdout(&lease_refusal);
    assert_eq!(lease_body["ok"], false);
    assert_eq!(lease_body["error_code"], "lease_violation");

    let malformed = run_stdin("verify-dag", b"{not json");
    assert_parse_error(&malformed);

    let mut extra = serde_json::to_value(verified_request()).expect("request value");
    extra
        .as_object_mut()
        .expect("object")
        .insert("smuggled".to_string(), serde_json::json!(true));
    let unknown = run_stdin(
        "verify-dag",
        &serde_json::to_vec(&extra).expect("serialize unknown field"),
    );
    assert_parse_error(&unknown);
}

#[test]
fn cli_verify_dag_reads_a_request_from_a_file() {
    let valid = serde_json::to_vec(&verified_request()).expect("serialize rollup");
    let scratch = ScratchFile::new("verify-ok", &valid);
    let from_file = run_file("verify-dag", &scratch.0);
    assert_eq!(from_file.status.code(), Some(0));
    assert!(from_file.stderr.is_empty(), "unexpected file stderr");
    let body = json_stdout(&from_file);
    assert_eq!(body["ok"], true);
    assert_eq!(body["verified_nodes"], 2);
    assert!(body["rollup_digest"].is_string());
}

#[test]
fn cli_dag_commands_refuse_a_file_above_the_cap() {
    let oversize = vec![b' '; 16 * 1024 * 1024 + 1];
    for verb in ["plan-waves", "verify-dag"] {
        let scratch = ScratchFile::new(&format!("oversize-{verb}"), &oversize);
        let output = run_file(verb, &scratch.0);
        assert_ne!(
            output.status.code(),
            Some(0),
            "{verb} accepted an oversize file"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("at most"),
            "{verb} unexpected stderr: {stderr}"
        );
    }
}

#[test]
fn cli_verify_dag_refuses_tampered_envelope_payload() {
    let mut forged = verified_request();
    forged.events[0].kind = start("root", "impostor");
    let output = run_stdin(
        "verify-dag",
        &serde_json::to_vec(&forged).expect("serialize forged"),
    );
    assert_eq!(output.status.code(), Some(1));
    let body = json_stdout(&output);
    assert_eq!(body["ok"], false);
    assert_eq!(body["error_code"], "broken_chain");
}
