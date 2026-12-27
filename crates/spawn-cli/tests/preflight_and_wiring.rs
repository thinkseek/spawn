//! Real-binary offline tests for `spawn context preflight`, `plan-waves`, and
//! `verify-dag`: workspace impact slicing, ADR-013 checks, lease/protected/registry
//! invariants, `DagPlan` validation/impact, chain verification, and malformed/oversize inputs.

mod common;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use common::Scratch;
use serde_json::{Value, json};
use spawn_core::coord::dag::types::{
    DAG_SCHEMA_VERSION, DagBudget, DagEventEnvelope, DagEventKind, DagLeaseKind, DagLeaseSpec,
    DagPlan, GateEvidence, NodeKind, NodeSpec,
};
use spawn_core::coord::dag::wire_schema::DagVerifyRequest;
use spawn_core::coord::{LeaseMode, Sha256};
use spawn_core::id::CommitId;

struct ScratchDir(Scratch);
impl ScratchDir {
    fn new(tag: &str) -> Self {
        Self(Scratch::new("preflight", tag))
    }
    fn write(&self, rel: &str, bytes: &[u8]) -> PathBuf {
        let p = self.0.join(rel);
        if let Some(par) = p.parent() {
            std::fs::create_dir_all(par).unwrap();
        }
        std::fs::write(&p, bytes).unwrap();
        p
    }
}

fn commit() -> CommitId {
    CommitId::new("0123456789abcdef0123456789abcdef01234567").unwrap()
}

fn run_ctx(sub: &str, args: &[&str], stdin: Option<&[u8]>, extra_env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_spawn"));
    cmd.env_clear()
        .envs(extra_env.iter().copied())
        .args(["context", sub])
        .args(args);
    if let Some(b) = stdin {
        let mut ch = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        ch.stdin.take().unwrap().write_all(b).unwrap();
        ch.wait_with_output().unwrap()
    } else {
        cmd.output().unwrap()
    }
}

fn preflight(args: &[&str], stdin: Option<&[u8]>, env: &[(&str, &str)]) -> (i32, Value) {
    let out = run_ctx("preflight", args, stdin, env);
    (
        out.status.code().unwrap(),
        serde_json::from_slice(&out.stdout).expect("json"),
    )
}

fn json_out(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).expect("json")
}

fn strs(v: &Value) -> Vec<&str> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap())
        .collect()
}

fn has_code(v: &Value, code: &str) -> bool {
    v["violations"]
        .as_array()
        .unwrap()
        .iter()
        .any(|x| x["code"] == code)
}

fn dag_node(
    id: &str,
    parent: Option<&str>,
    layer: u32,
    kind: NodeKind,
    deps: &[&str],
    lease: Option<&str>,
) -> NodeSpec {
    NodeSpec {
        id: id.into(),
        parent: parent.map(str::to_owned),
        layer,
        kind,
        depends_on: deps.iter().map(|s| (*s).into()).collect(),
        leases: lease
            .into_iter()
            .map(|p| DagLeaseSpec {
                path: p.into(),
                kind: DagLeaseKind::File,
                mode: LeaseMode::Exclusive,
            })
            .collect(),
        base_commit: commit(),
    }
}

#[test]
fn preflight_workspace_impact_and_dag_plan_contracts() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let (c1, b1) = preflight(
        &[
            "--touched",
            "crates/spawn-cli/src/coord_cli/preflight.rs",
            "--repo-root",
            &root,
        ],
        None,
        &[],
    );
    assert_eq!(
        (
            c1,
            &b1["ok"],
            strs(&b1["workspace_impact"]["impacted_crates"])
        ),
        (0, &json!(true), vec!["spawn-cli"])
    );
    assert!(
        b1["elapsed_ms"].as_u64().unwrap() < 5_000,
        "offline preflight must stay far below the heavy-gate budget even under load: {} ms",
        b1["elapsed_ms"]
    );
    let un1 = strs(&b1["workspace_impact"]["unaffected_crates"]);
    for c in [
        "spawn-core",
        "spawn-postgres",
        "spawn-host",
        "spawn-cas",
        "spawn-kdf",
    ] {
        assert!(un1.contains(&c));
    }

    let (c2, b2) = preflight(
        &[
            "--touched",
            "crates/spawn-core/src/coord/dag/mod.rs",
            "--repo-root",
            &root,
        ],
        None,
        &[],
    );
    assert_eq!(
        (c2, strs(&b2["workspace_impact"]["direct_crates"])),
        (0, vec!["spawn-core"])
    );
    let ds = strs(&b2["workspace_impact"]["downstream_crates"]);
    let un2 = strs(&b2["workspace_impact"]["unaffected_crates"]);
    assert!(
        ds.contains(&"spawn-cli")
            && ds.contains(&"spawn-postgres")
            && un2.contains(&"spawn-cas")
            && un2.contains(&"spawn-kdf")
    );
}

#[test]
fn preflight_dag_plan_cycle_and_slice_contracts() {
    let budget = DagBudget {
        max_depth: 3,
        max_fanout: 4,
        max_nodes: 8,
        max_rework: 1,
    };
    let mk_plan = |id: &str, nodes| DagPlan {
        schema_version: DAG_SCHEMA_VERSION.into(),
        plan_id: id.into(),
        root_base: commit(),
        budget: budget.clone(),
        nodes,
    };
    let cyclic = mk_plan(
        "cyc",
        vec![
            dag_node("root", None, 0, NodeKind::ContractRoot, &[], None),
            dag_node(
                "a",
                Some("root"),
                1,
                NodeKind::LeafUnit,
                &["b"],
                Some("src/a.rs"),
            ),
            dag_node(
                "b",
                Some("root"),
                1,
                NodeKind::LeafUnit,
                &["a"],
                Some("src/b.rs"),
            ),
        ],
    );
    let (cc, bc) = preflight(
        &["--plan", "-"],
        Some(&serde_json::to_vec(&cyclic).unwrap()),
        &[],
    );
    assert_eq!((cc, &bc["ok"]), (1, &json!(false)));
    assert!(
        bc["violations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["check"] == "dag")
    );

    let sliced = mk_plan(
        "slice",
        vec![
            dag_node("root", None, 0, NodeKind::ContractRoot, &[], None),
            dag_node(
                "a",
                Some("root"),
                1,
                NodeKind::DomainCore,
                &[],
                Some("src/a.rs"),
            ),
            dag_node("b", Some("a"), 2, NodeKind::LeafUnit, &[], Some("src/b.rs")),
            dag_node(
                "c",
                Some("root"),
                1,
                NodeKind::LeafUnit,
                &[],
                Some("src/c.rs"),
            ),
        ],
    );
    let (cs, bs) = preflight(
        &["--plan", "-", "--changed-node", "a"],
        Some(&serde_json::to_vec(&sliced).unwrap()),
        &[],
    );
    let imp = strs(&bs["dag_impact"]["impacted"]);
    assert!(
        cs == 0
            && bs["ok"] == true
            && imp.contains(&"a")
            && imp.contains(&"b")
            && strs(&bs["dag_impact"]["unchanged"]).contains(&"c")
    );
}

#[test]
fn preflight_pure_plan_runs_outside_git_repo() {
    let plan = DagPlan {
        schema_version: DAG_SCHEMA_VERSION.into(),
        plan_id: "nongit".into(),
        root_base: commit(),
        budget: DagBudget {
            max_depth: 2,
            max_fanout: 2,
            max_nodes: 4,
            max_rework: 1,
        },
        nodes: vec![
            dag_node("root", None, 0, NodeKind::ContractRoot, &[], None),
            dag_node(
                "a",
                Some("root"),
                1,
                NodeKind::LeafUnit,
                &[],
                Some("src/a.rs"),
            ),
        ],
    };
    let non_git = ScratchDir::new("plan-nongit");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_spawn"));
    cmd.env_clear()
        .current_dir(&non_git.0)
        .args(["context", "preflight", "--plan", "-", "--changed-node", "a"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut ch = cmd.spawn().unwrap();
    ch.stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&plan).unwrap())
        .unwrap();
    let out = ch.wait_with_output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(json_out(&out)["ok"], true);
}

#[test]
fn preflight_adr013_lease_protected_registry_and_broken_config_matrix() {
    let sc = ScratchDir::new("matrix");
    let rs = sc.0.to_str().unwrap();

    sc.write(
        "src/bad.rs",
        b"pub fn leak() -> Option<String> { std::env::var(\"SPAWN_FAKE_TEST_OVERRIDE\").ok() }\n",
    );
    let (c, b) = preflight(&["--touched", "src/bad.rs", "--repo-root", rs], None, &[]);
    assert_eq!((c, has_code(&b, "test_env_in_production")), (1, true));

    let c_lease = sc.write("c-lease.json", serde_json::to_string(&json!({"goal": "g", "leases": [{"path": {"file": "src/allowed.rs"}, "mode": "exclusive"}]})).unwrap().as_bytes());
    let flag_prot = sc.write("flag-prot.txt", b"scripts/\n");
    sc.write("scripts/gate.sh", b"#!/bin/sh\n");
    sc.write("src/other.rs", b"pub fn ok() {}\n");
    let (c, b) = preflight(
        &[
            "--contract",
            c_lease.to_str().unwrap(),
            "--protected",
            flag_prot.to_str().unwrap(),
            "--touched",
            "scripts/gate.sh,src/other.rs",
            "--repo-root",
            rs,
        ],
        None,
        &[],
    );
    assert_eq!(
        (
            c,
            has_code(&b, "touched_outside_scope"),
            has_code(&b, "protected_path_touched")
        ),
        (1, true, true)
    );

    sc.write("c-prot.txt", b"scripts/\n");
    let c_both = sc.write("c-both.json", serde_json::to_string(&json!({"goal": "g", "protected": "c-prot.txt", "leases": [{"path": {"dir": "scripts"}, "mode": "exclusive"}], "invariants": [{"type": "protected_paths_untouched", "list": Sha256::of(b"scripts/\n").to_string()}]})).unwrap().as_bytes());
    let v_prot = sc.write("vendor-prot.txt", b"vendor/\n");
    let (c, b) = preflight(
        &[
            "--contract",
            c_both.to_str().unwrap(),
            "--protected",
            v_prot.to_str().unwrap(),
            "--touched",
            "scripts/gate.sh",
            "--repo-root",
            rs,
        ],
        None,
        &[],
    );
    assert_eq!((c, has_code(&b, "protected_path_touched")), (1, true));

    let c_miss = sc.write("c-miss.json", serde_json::to_string(&json!({"goal": "g", "leases": [{"path": {"file": "src/other.rs"}, "mode": "exclusive"}], "invariants": [{"type": "protected_paths_untouched", "list": Sha256::of(b"unregistered").to_string()}]})).unwrap().as_bytes());
    let (c, b) = preflight(
        &[
            "--contract",
            c_miss.to_str().unwrap(),
            "--protected",
            v_prot.to_str().unwrap(),
            "--touched",
            "src/other.rs",
            "--repo-root",
            rs,
        ],
        None,
        &[],
    );
    assert_eq!((c, has_code(&b, "missing_protected_list")), (1, true));

    let c_reg = sc.write("c-reg.json", serde_json::to_string(&json!({"goal": "g", "leases": [{"path": {"file": "src/other.rs"}, "mode": "exclusive"}], "invariants": [{"type": "registry_covers_files"}]})).unwrap().as_bytes());
    let (c, b) = preflight(
        &[
            "--contract",
            c_reg.to_str().unwrap(),
            "--touched",
            "src/other.rs",
            "--repo-root",
            rs,
        ],
        None,
        &[],
    );
    assert_eq!((c, has_code(&b, "missing_feature_registry")), (1, true));

    let (c, b) = preflight(
        &["--touched", "src/other.rs", "--repo-root", rs],
        None,
        &[("SPAWN_CONFIG", "/nonexistent/broken.toml")],
    );
    assert_eq!((c, &b["ok"]), (0, &json!(true)));
}

fn chain(kinds: Vec<DagEventKind>) -> Vec<DagEventEnvelope> {
    let mut events = Vec::new();
    for (i, kind) in kinds.into_iter().enumerate() {
        let prev = events.last().map(|e: &DagEventEnvelope| e.event_digest);
        events.push(DagEventEnvelope::sealed(i as u64 + 1, prev, kind));
    }
    events
}

fn start(n: &str, w: &str) -> DagEventKind {
    DagEventKind::StartNode {
        node_id: n.into(),
        worker: w.into(),
    }
}

fn gate(n: &str, w: &str, p: &str) -> DagEventKind {
    DagEventKind::RecordGate {
        node_id: n.into(),
        worker: w.into(),
        head_commit: commit(),
        touched_paths: vec![p.into()],
        gate: GateEvidence::FmtClippyTest {
            clippy_warnings: 0,
            tests_passed: 1,
            tests_failed: 0,
            diagnostic_digest: Sha256::of(b"ok"),
            reason: None,
        },
    }
}

fn pipe_plan(nodes: Vec<NodeSpec>) -> DagPlan {
    DagPlan {
        schema_version: DAG_SCHEMA_VERSION.into(),
        plan_id: "plan-pipe".into(),
        root_base: commit(),
        budget: DagBudget {
            max_depth: 2,
            max_fanout: 2,
            max_nodes: 4,
            max_rework: 1,
        },
        nodes,
    }
}

#[test]
fn dag_pipe_plan_waves_and_verify_dag_e2e_matrix() {
    let sc = ScratchDir::new("dag-pipe");
    let valid_plan = pipe_plan(vec![
        dag_node(
            "root",
            None,
            0,
            NodeKind::ContractRoot,
            &[],
            Some("root.rs"),
        ),
        dag_node(
            "leaf",
            Some("root"),
            1,
            NodeKind::LeafUnit,
            &[],
            Some("leaf.rs"),
        ),
    ]);
    let valid_b = serde_json::to_vec(&valid_plan).unwrap();
    let s1 = run_ctx("plan-waves", &["-"], Some(&valid_b), &[]);
    let pf = sc.write("plan.json", &valid_b);
    let s2 = run_ctx("plan-waves", &[pf.to_str().unwrap()], None, &[]);
    let b1 = json_out(&s1);
    assert_eq!(
        (
            s1.status.code(),
            s2.status.code(),
            &b1["ok"],
            &b1["wave_count"],
            &b1["critical_path_len"]
        ),
        (Some(0), Some(0), &json!(true), &json!(2), &json!(2))
    );
    assert_eq!(json_out(&s2), b1);

    let cyc = pipe_plan(vec![
        dag_node(
            "root",
            None,
            0,
            NodeKind::ContractRoot,
            &["leaf"],
            Some("root.rs"),
        ),
        dag_node(
            "leaf",
            Some("root"),
            1,
            NodeKind::LeafUnit,
            &["root"],
            Some("leaf.rs"),
        ),
    ]);
    let cyc_out = run_ctx(
        "plan-waves",
        &["-"],
        Some(&serde_json::to_vec(&cyc).unwrap()),
        &[],
    );
    assert_eq!(
        (cyc_out.status.code(), &json_out(&cyc_out)["error_code"]),
        (Some(1), &json!("cycle_detected"))
    );

    let verified = DagVerifyRequest {
        schema_version: DAG_SCHEMA_VERSION.into(),
        plan: valid_plan.clone(),
        events: chain(vec![
            start("root", "wa"),
            gate("root", "wa", "root.rs"),
            start("leaf", "wb"),
            gate("leaf", "wb", "leaf.rs"),
            DagEventKind::VerifyWave {
                wave: 1,
                node_ids: vec!["root".into(), "leaf".into()],
            },
            DagEventKind::FinalizeRollup {
                expected_verified_count: 2,
            },
        ]),
    };
    let ver_b = serde_json::to_vec(&verified).unwrap();
    let v1 = run_ctx("verify-dag", &["-"], Some(&ver_b), &[]);
    let vf = sc.write("ver.json", &ver_b);
    let v2 = run_ctx("verify-dag", &[vf.to_str().unwrap()], None, &[]);
    let vb = json_out(&v1);
    assert_eq!(
        (
            v1.status.code(),
            v2.status.code(),
            &vb["ok"],
            &vb["verified_nodes"],
            &vb["processed_events"]
        ),
        (Some(0), Some(0), &json!(true), &json!(2), &json!(6))
    );
    assert_eq!(json_out(&v2)["rollup_digest"], vb["rollup_digest"]);
    verify_bad_dag_and_malformed(&sc, &valid_plan, &verified);
}

fn verify_bad_dag_and_malformed(
    sc: &ScratchDir,
    valid_plan: &DagPlan,
    verified: &DagVerifyRequest,
) {
    let mut bad_seq = verified.clone();
    bad_seq.events[0].seq = 2;
    let mut forged = verified.clone();
    forged.events[0].kind = start("root", "impostor");
    let lease_bad = DagVerifyRequest {
        schema_version: DAG_SCHEMA_VERSION.into(),
        plan: valid_plan.clone(),
        events: chain(vec![
            start("root", "wa"),
            gate("root", "wa", "root.rs"),
            start("leaf", "wb"),
            gate("leaf", "wb", "outside.rs"),
        ]),
    };
    for (req, code) in [
        (&bad_seq, "broken_chain"),
        (&forged, "broken_chain"),
        (&lease_bad, "lease_violation"),
    ] {
        assert_eq!(
            json_out(&run_ctx(
                "verify-dag",
                &["-"],
                Some(&serde_json::to_vec(req).unwrap()),
                &[]
            ))["error_code"],
            code
        );
    }
    let over = sc.write("over.json", &vec![b' '; 16 * 1024 * 1024 + 1]);
    for (verb, sample) in [
        ("plan-waves", serde_json::to_value(valid_plan).unwrap()),
        ("verify-dag", serde_json::to_value(verified).unwrap()),
    ] {
        let mal = run_ctx(verb, &["-"], Some(b"{not json"), &[]);
        assert!(mal.status.code() != Some(0) && mal.stdout.is_empty() && !mal.stderr.is_empty());
        let mut extra = sample;
        extra
            .as_object_mut()
            .unwrap()
            .insert("smuggled".into(), json!(true));
        let unk = run_ctx(
            verb,
            &["-"],
            Some(&serde_json::to_vec(&extra).unwrap()),
            &[],
        );
        assert!(unk.status.code() != Some(0) && unk.stdout.is_empty());
        let ov = run_ctx(verb, &[over.to_str().unwrap()], None, &[]);
        assert!(!ov.status.success() && String::from_utf8_lossy(&ov.stderr).contains("at most"));
    }
}
