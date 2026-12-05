//! Real-binary offline tests for `spawn context preflight` wiring,
//! `coord_store::dag` workspace impact slicing, lease/protected/`ADR-013`
//! checks, and `DagPlan` validation/impact slicing.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use spawn_core::coord::LeaseMode;
use spawn_core::coord::dag::types::{
    DAG_SCHEMA_VERSION, DagBudget, DagLeaseKind, DagLeaseSpec, DagPlan, NodeKind, NodeSpec,
};
use spawn_core::id::CommitId;

static NEXT_DIR_ID: AtomicU64 = AtomicU64::new(1);

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(tag: &str) -> Self {
        let seq = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "spawn-preflight-{tag}-{}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        Self(dir)
    }

    fn write(&self, rel: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent dirs");
        }
        std::fs::write(&path, bytes).expect("write scratch file");
        path
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("spawn-cli sits under <repo>/crates/spawn-cli")
        .to_path_buf()
}

fn run_preflight(args: &[&str], stdin_bytes: Option<&[u8]>) -> (i32, Value, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_spawn"));
    cmd.env_clear().args(["context", "preflight"]).args(args);
    let output: Output = if let Some(input) = stdin_bytes {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn preflight binary");
        {
            let mut pipe = child.stdin.take().expect("stdin handle");
            pipe.write_all(input).expect("write stdin bytes");
        }
        child.wait_with_output().expect("wait preflight binary")
    } else {
        cmd.output().expect("run preflight binary")
    };
    let code = output.status.code().expect("process exit code");
    let stdout = String::from_utf8(output.stdout).expect("utf8 stdout");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let parsed: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|err| panic!("invalid JSON stdout ({err}): {stdout}\nstderr: {stderr}"));
    (code, parsed, stderr)
}

fn string_list(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("json string array")
        .iter()
        .map(|item| item.as_str().expect("string element").to_owned())
        .collect()
}

fn commit() -> CommitId {
    CommitId::new("0123456789abcdef0123456789abcdef01234567").expect("commit")
}

fn leaf_lease(path: &str) -> DagLeaseSpec {
    DagLeaseSpec {
        path: path.to_owned(),
        kind: DagLeaseKind::File,
        mode: LeaseMode::Exclusive,
    }
}

#[test]
fn preflight_isolated_spawn_cli_touch_is_fast_and_minimal() {
    let root = repo_root();
    let root_str = root.to_str().expect("utf8 repo root");
    let (code, body, stderr) = run_preflight(
        &[
            "--touched",
            "crates/spawn-cli/src/coord_cli/preflight.rs",
            "--repo-root",
            root_str,
        ],
        None,
    );
    assert_eq!(code, 0, "stderr: {stderr}, body: {body}");
    assert_eq!(body["ok"], true);
    let elapsed_ms = body["elapsed_ms"].as_u64().expect("elapsed_ms");
    assert!(elapsed_ms < 500, "elapsed_ms={elapsed_ms}, body={body}");
    assert_eq!(
        string_list(&body["workspace_impact"]["impacted_crates"]),
        ["spawn-cli"]
    );
    let unaffected = string_list(&body["workspace_impact"]["unaffected_crates"]);
    for expected in [
        "spawn-core",
        "spawn-postgres",
        "spawn-host",
        "spawn-cas",
        "spawn-kdf",
    ] {
        assert!(
            unaffected.iter().any(|name| name == expected),
            "expected {expected} unaffected in {unaffected:?}"
        );
    }
}

#[test]
fn preflight_spawn_core_touch_propagates_downstream_only() {
    let root = repo_root();
    let root_str = root.to_str().expect("utf8 repo root");
    let (code, body, stderr) = run_preflight(
        &[
            "--touched",
            "crates/spawn-core/src/coord/dag/mod.rs",
            "--repo-root",
            root_str,
        ],
        None,
    );
    assert_eq!(code, 0, "stderr: {stderr}, body: {body}");
    assert_eq!(body["ok"], true);
    assert_eq!(
        string_list(&body["workspace_impact"]["direct_crates"]),
        ["spawn-core"]
    );
    let downstream = string_list(&body["workspace_impact"]["downstream_crates"]);
    for expected in ["spawn-cli", "spawn-postgres"] {
        assert!(
            downstream.iter().any(|name| name == expected),
            "expected {expected} downstream in {downstream:?}"
        );
    }
    let unaffected = string_list(&body["workspace_impact"]["unaffected_crates"]);
    for expected in ["spawn-cas", "spawn-kdf"] {
        assert!(
            unaffected.iter().any(|name| name == expected),
            "expected {expected} unaffected in {unaffected:?}"
        );
    }
}

#[test]
fn preflight_rejects_adr013_test_env_in_production() {
    let scratch = ScratchDir::new("adr013");
    scratch.write(
        "src/bad.rs",
        b"pub fn leak() -> Option<String> { std::env::var(\"SPAWN_FAKE_TEST_OVERRIDE\").ok() }\n",
    );
    let root_str = scratch.0.to_str().expect("utf8 tmp root");
    let (code, body, stderr) =
        run_preflight(&["--touched", "src/bad.rs", "--repo-root", root_str], None);
    assert_eq!(code, 1, "stderr: {stderr}, body: {body}");
    assert_eq!(body["ok"], false);
    let violations = body["violations"].as_array().expect("violations array");
    assert!(
        violations
            .iter()
            .any(|v| v["check"] == "adr_013" && v["code"] == "test_env_in_production"),
        "{body}"
    );
}

#[test]
fn preflight_rejects_out_of_lease_and_protected_paths() {
    let scratch = ScratchDir::new("scope-prot");
    let contract_json = serde_json::to_vec(&json!({
        "goal": "check lease and protected list",
        "leases": [
            {
                "path": { "file": "src/allowed.rs" },
                "mode": "exclusive"
            }
        ]
    }))
    .expect("serialize contract");
    let contract_path = scratch.write("contract.json", &contract_json);
    let protected_path = scratch.write("protected.txt", b"scripts/\n");
    scratch.write("scripts/gate.sh", b"#!/bin/sh\necho ok\n");
    scratch.write("src/other.rs", b"pub fn clean() {}\n");

    let (code, body, stderr) = run_preflight(
        &[
            "--contract",
            contract_path.to_str().expect("utf8 contract"),
            "--protected",
            protected_path.to_str().expect("utf8 protected"),
            "--touched",
            "scripts/gate.sh,src/other.rs",
            "--repo-root",
            scratch.0.to_str().expect("utf8 tmp root"),
        ],
        None,
    );
    assert_eq!(code, 1, "stderr: {stderr}, body: {body}");
    assert_eq!(body["ok"], false);
    let violations = body["violations"].as_array().expect("violations array");
    assert!(
        violations
            .iter()
            .any(|v| v["code"] == "touched_outside_scope"),
        "{body}"
    );
    assert!(
        violations
            .iter()
            .any(|v| v["code"] == "protected_path_touched"),
        "{body}"
    );
}

#[test]
fn preflight_rejects_cyclic_dag_and_slices_changed_node() {
    let base = commit();
    let budget = DagBudget {
        max_depth: 3,
        max_fanout: 4,
        max_nodes: 8,
        max_rework: 1,
    };

    let cyclic = DagPlan {
        schema_version: DAG_SCHEMA_VERSION.to_owned(),
        plan_id: "cyclic-preflight".to_owned(),
        root_base: base.clone(),
        budget: budget.clone(),
        nodes: vec![
            NodeSpec {
                id: "root".to_owned(),
                parent: None,
                layer: 0,
                kind: NodeKind::ContractRoot,
                depends_on: Vec::new(),
                leases: Vec::new(),
                base_commit: base.clone(),
            },
            NodeSpec {
                id: "a".to_owned(),
                parent: Some("root".to_owned()),
                layer: 1,
                kind: NodeKind::LeafUnit,
                depends_on: vec!["b".to_owned()],
                leases: vec![leaf_lease("src/a.rs")],
                base_commit: base.clone(),
            },
            NodeSpec {
                id: "b".to_owned(),
                parent: Some("root".to_owned()),
                layer: 1,
                kind: NodeKind::LeafUnit,
                depends_on: vec!["a".to_owned()],
                leases: vec![leaf_lease("src/b.rs")],
                base_commit: base.clone(),
            },
        ],
    };
    let cyclic_bytes = serde_json::to_vec(&cyclic).expect("serialize cyclic plan");
    let (code, body, stderr) = run_preflight(&["--plan", "-"], Some(&cyclic_bytes));
    assert_eq!(code, 1, "stderr: {stderr}, body: {body}");
    assert_eq!(body["ok"], false);
    assert!(
        body["violations"]
            .as_array()
            .expect("violations array")
            .iter()
            .any(|v| v["check"] == "dag"),
        "{body}"
    );

    let sliced = DagPlan {
        schema_version: DAG_SCHEMA_VERSION.to_owned(),
        plan_id: "sliced-preflight".to_owned(),
        root_base: base.clone(),
        budget,
        nodes: vec![
            NodeSpec {
                id: "root".to_owned(),
                parent: None,
                layer: 0,
                kind: NodeKind::ContractRoot,
                depends_on: Vec::new(),
                leases: Vec::new(),
                base_commit: base.clone(),
            },
            NodeSpec {
                id: "a".to_owned(),
                parent: Some("root".to_owned()),
                layer: 1,
                kind: NodeKind::DomainCore,
                depends_on: Vec::new(),
                leases: vec![leaf_lease("src/a.rs")],
                base_commit: base.clone(),
            },
            NodeSpec {
                id: "b".to_owned(),
                parent: Some("a".to_owned()),
                layer: 2,
                kind: NodeKind::LeafUnit,
                depends_on: Vec::new(),
                leases: vec![leaf_lease("src/b.rs")],
                base_commit: base.clone(),
            },
            NodeSpec {
                id: "c".to_owned(),
                parent: Some("root".to_owned()),
                layer: 1,
                kind: NodeKind::LeafUnit,
                depends_on: Vec::new(),
                leases: vec![leaf_lease("src/c.rs")],
                base_commit: base,
            },
        ],
    };
    let sliced_bytes = serde_json::to_vec(&sliced).expect("serialize sliced plan");
    let (code, body, stderr) =
        run_preflight(&["--plan", "-", "--changed-node", "a"], Some(&sliced_bytes));
    assert_eq!(code, 0, "stderr: {stderr}, body: {body}");
    assert_eq!(body["ok"], true);
    let impacted = string_list(&body["dag_impact"]["impacted"]);
    assert!(impacted.iter().any(|n| n == "a"), "{body}");
    assert!(impacted.iter().any(|n| n == "b"), "{body}");
    let unchanged = string_list(&body["dag_impact"]["unchanged"]);
    assert!(unchanged.iter().any(|n| n == "c"), "{body}");
}
