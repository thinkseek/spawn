#![cfg(test)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::super::cairn_proof::{
    is_embedded, registered_spec_kernels, summarize_embedded, summarize_root,
};

static SEQ: AtomicU64 = AtomicU64::new(0);

const INTENT_KERNELS: [&str; 4] = [
    "gate_policy",
    "node_upgrade",
    "quota_routing",
    "task_lifecycle",
];

const SPEC_KERNELS: [(&str, &str); 17] = [
    (
        "agent_control_lease",
        "crates/spawn-cli/src/serve/agent_lease_verified.rs",
    ),
    (
        "baseline_ttl_fence",
        "crates/spawn-cli/src/serve/feature_map/baseline_ttl_fence_verified.rs",
    ),
    (
        "canary_routing",
        "crates/spawn-cli/src/grading/canary_routing_verified.rs",
    ),
    (
        "cas_gc_fence",
        "crates/spawn-cas/src/cas_gc_fence_verified.rs",
    ),
    (
        "effect_scoring",
        "crates/spawn-core/src/grading/resource_router/effect_scoring_verified.rs",
    ),
    (
        "feature_priority",
        "crates/spawn-core/src/feature_priority_verified.rs",
    ),
    (
        "feature_truth_rollup",
        "crates/spawn-cli/src/serve/feature_map/feature_truth_rollup_verified.rs",
    ),
    (
        "gate_pregate_scheduler",
        "crates/spawn-cli/src/integrate/gate_pregate_scheduler_verified.rs",
    ),
    (
        "grading_calibration",
        "crates/spawn-core/src/grading/calibration_verified.rs",
    ),
    (
        "l0_budget",
        "crates/spawn-core/src/l0_budget/cairn_verified.rs",
    ),
    (
        "lease_fence",
        "crates/spawn-core/src/node_proto/lease_fence_verified.rs",
    ),
    (
        "mission_halt_fence",
        "crates/spawn-core/src/verified/mission_halt_fence.rs",
    ),
    (
        "ops_triage",
        "crates/spawn-cli/src/ops/ops_triage_verified.rs",
    ),
    (
        "result_outcome",
        "crates/spawn-core/src/node_proto/result_outcome_verified.rs",
    ),
    (
        "task_recovery_aimd",
        "crates/spawn-core/src/task_recovery_verified.rs",
    ),
    (
        "three_pillar_score",
        "crates/spawn-cli/src/grading/three_pillar_score_verified.rs",
    ),
    (
        "tier_watermarks",
        "crates/spawn-core/src/node_proto/tier_watermarks_verified.rs",
    ),
];

const TOTAL_KERNELS: usize = INTENT_KERNELS.len() + SPEC_KERNELS.len();

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn find_kernel<'a>(summary: &'a Value, name: &str) -> &'a Value {
    summary["kernels"]
        .as_array()
        .expect("kernels array")
        .iter()
        .find(|k| k["kernel"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("missing kernel entry {name} in {summary}"))
}

/// Minimal sealed tree: 4 intent sources + 3 intent artifacts + all registered spec/cairn kernels.
struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "spawn-cairn-proof-{}-{n}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let intent = root.join("spec/intent");
        let cairn = root.join("spec/cairn");
        std::fs::create_dir_all(&intent).unwrap();
        std::fs::create_dir_all(&cairn).unwrap();
        std::fs::create_dir_all(root.join("crates/spawn-core/src/verified")).unwrap();

        let mut sources = Vec::new();
        for name in INTENT_KERNELS {
            let src = format!(
                "unit spawn.{name} v1\n\nop run_{name}(x: i32) -> i32\n  budget mem <= 0B, steps <= 4\n{{\n  return x;\n}}\n"
            );
            std::fs::write(intent.join(format!("{name}.ca")), src.as_bytes()).unwrap();
            sources
                .push(json!({"path": format!("{name}.ca"), "sha256": sha256_hex(src.as_bytes())}));
        }
        let header = b"// cairn header\n";
        let release = b"; release ir\n";
        let rust = b"// generated rust\n";
        std::fs::write(intent.join("cairn.h"), header).unwrap();
        std::fs::write(intent.join("cairn.release.ll"), release).unwrap();
        std::fs::write(
            root.join("crates/spawn-core/src/verified/cairn_verified.rs"),
            rust,
        )
        .unwrap();

        let proof = json!({
            "schema": "cairn.proof.v1",
            "sources": sources,
            "canonical_ir_sha256": "a".repeat(64),
            "header_sha256": sha256_hex(header),
            "release_llvm_ir_sha256": sha256_hex(release),
            "rust_sha256": sha256_hex(rust),
            "verified_cases": 7,
        });
        std::fs::write(
            intent.join("cairn.proof.json"),
            serde_json::to_vec(&proof).unwrap(),
        )
        .unwrap();

        for (i, (name, rust_rel)) in SPEC_KERNELS.iter().enumerate() {
            let ca = format!("unit spawn.{name} v1\n");
            let rs = format!("// verified {name}\n");
            std::fs::write(cairn.join(format!("{name}.ca")), ca.as_bytes()).unwrap();
            let rust_path = root.join(rust_rel);
            std::fs::create_dir_all(rust_path.parent().unwrap()).unwrap();
            std::fs::write(&rust_path, rs.as_bytes()).unwrap();
            let kproof = json!({
                "schema": "cairn.proof.v1",
                "sources": [{"path": format!("{name}.ca"), "sha256": sha256_hex(ca.as_bytes())}],
                "canonical_ir_sha256": "b".repeat(64),
                "release_llvm_ir_sha256": "c".repeat(64),
                "rust_sha256": sha256_hex(rs.as_bytes()),
                "verified_cases": (i + 1) * 10,
            });
            std::fs::write(
                cairn.join(format!("{name}.proof.json")),
                serde_json::to_vec(&kproof).unwrap(),
            )
            .unwrap();
        }
        Self { root }
    }

    fn proof_mut(&self) -> Value {
        serde_json::from_slice(
            &std::fs::read(self.root.join("spec/intent/cairn.proof.json")).unwrap(),
        )
        .unwrap()
    }

    fn write_proof(&self, proof: &Value) {
        std::fs::write(
            self.root.join("spec/intent/cairn.proof.json"),
            serde_json::to_vec(proof).unwrap(),
        )
        .unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn assert_all_real_ok(summary: &Value) {
    let root = workspace_root();
    assert_eq!(summary["verified_ok"], json!(true), "{summary}");
    assert_eq!(summary["units"], json!(4));
    assert_eq!(summary["ops_count"], json!(5));
    assert_eq!(
        summary["ir_sha256"],
        json!("97f00d5f1d2b358b19cab52e288f450973c898e63a32635bdb7a9246c969226b")
    );
    assert_eq!(summary["verified_cases"], json!(1652));
    let names: Vec<&str> = summary["unit_names"]
        .as_array()
        .unwrap()
        .iter()
        .map(Value::as_str)
        .map(Option::unwrap)
        .collect();
    assert!(names.contains(&"spawn.gate_policy"));
    assert!(names.contains(&"spawn.node_upgrade"));
    assert!(names.contains(&"spawn.quota_routing"));
    assert!(names.contains(&"spawn.task_lifecycle"));
    assert_eq!(summary["sources_verified"], json!(4));
    assert_eq!(summary["kernels_ok"], json!(TOTAL_KERNELS));
    assert_eq!(summary["kernels_total"], json!(TOTAL_KERNELS));
    assert_eq!(summary["kernels"].as_array().unwrap().len(), TOTAL_KERNELS);
    for name in INTENT_KERNELS {
        let entry = find_kernel(summary, name);
        assert_eq!(entry["verified_ok"], json!(true), "{entry}");
        assert_eq!(entry["proof"], json!("spec/intent/cairn.proof.json"));
        assert!(entry["reason"].is_null(), "{entry}");
        assert_eq!(entry["sources_ok"], json!(1));
        assert_eq!(entry["sources_total"], json!(1));
        assert_eq!(entry["artifacts_ok"], json!(3));
        assert_eq!(entry["artifacts_total"], json!(3));
    }
    for (name, _) in SPEC_KERNELS {
        let entry = find_kernel(summary, name);
        let proof_rel = format!("spec/cairn/{name}.proof.json");
        let proof: Value =
            serde_json::from_slice(&std::fs::read(root.join(&proof_rel)).unwrap()).unwrap();
        assert_eq!(entry["verified_ok"], json!(true), "{entry}");
        assert_eq!(entry["proof"], json!(proof_rel));
        assert!(entry["reason"].is_null(), "{entry}");
        assert_eq!(entry["sources_ok"], json!(1));
        assert_eq!(entry["sources_total"], json!(1));
        assert_eq!(entry["artifacts_ok"], json!(1));
        assert_eq!(entry["artifacts_total"], json!(1));
        assert!(entry["rust_sha256"].is_string(), "{entry}");
        assert_eq!(
            entry["verified_cases"].is_u64(),
            proof["verified_cases"].is_u64(),
            "{entry}"
        );
        assert_eq!(
            entry["canonical_ir_sha256"].is_string(),
            proof["canonical_ir_sha256"].is_string(),
            "{entry}"
        );
        assert_eq!(
            entry["release_llvm_ir_sha256"].is_string(),
            proof["release_llvm_ir_sha256"].is_string(),
            "{entry}"
        );
    }
    assert!(find_kernel(summary, "lease_fence")["go_sha256"].is_string());
    assert!(find_kernel(summary, "cas_gc_fence")["go_sha256"].is_null());
}

#[test]
fn real_sealed_tree_reports_four_units_four_ops_and_gate_policy() {
    assert_all_real_ok(&summarize_root(&workspace_root()));
}

#[test]
fn fixture_tree_verifies_and_counts_declarations() {
    let fixture = Fixture::new();
    let summary = summarize_root(&fixture.root);
    assert_eq!(summary["verified_ok"], json!(true), "{summary}");
    assert_eq!(summary["units"], json!(4));
    assert_eq!(summary["ops_count"], json!(4));
    let names: Vec<&str> = summary["unit_names"]
        .as_array()
        .unwrap()
        .iter()
        .map(Value::as_str)
        .map(Option::unwrap)
        .collect();
    for unit in INTENT_KERNELS {
        assert!(
            names.contains(&format!("spawn.{unit}").as_str()),
            "{names:?}"
        );
    }
    assert_eq!(summary["kernels_ok"], json!(TOTAL_KERNELS));
    assert_eq!(summary["kernels_total"], json!(TOTAL_KERNELS));
    assert_eq!(summary["ir_sha256"], json!("a".repeat(64)));
    let lease_idx = SPEC_KERNELS
        .iter()
        .position(|(n, _)| *n == "lease_fence")
        .unwrap();
    assert_eq!(
        find_kernel(&summary, "lease_fence")["verified_cases"],
        json!((lease_idx + 1) * 10)
    );
}

#[test]
fn tampered_source_fails_closed() {
    let fixture = Fixture::new();
    std::fs::write(
        fixture.root.join("spec/intent/gate_policy.ca"),
        b"unit spawn.gate_policy v1\n",
    )
    .unwrap();
    let summary = summarize_root(&fixture.root);
    assert_eq!(summary["verified_ok"], json!(false));
    assert_eq!(summary["sources_verified"], json!(3));
    assert_eq!(summary["kernels_ok"], json!(TOTAL_KERNELS - 1));
    assert_eq!(
        find_kernel(&summary, "gate_policy")["verified_ok"],
        json!(false)
    );
    assert_eq!(
        find_kernel(&summary, "gate_policy")["reason"],
        json!("source_mismatch")
    );
    assert_eq!(
        find_kernel(&summary, "node_upgrade")["verified_ok"],
        json!(true)
    );
    assert_eq!(
        find_kernel(&summary, "lease_fence")["verified_ok"],
        json!(true)
    );
}

#[test]
fn tampered_generated_rust_fails_closed() {
    let fixture = Fixture::new();
    std::fs::write(
        fixture
            .root
            .join("crates/spawn-core/src/verified/cairn_verified.rs"),
        b"// drifted\n",
    )
    .unwrap();
    let summary = summarize_root(&fixture.root);
    assert_eq!(summary["verified_ok"], json!(false));
    assert_eq!(summary["kernels_ok"], json!(SPEC_KERNELS.len()));
    assert_eq!(
        find_kernel(&summary, "gate_policy")["reason"],
        json!("artifact_mismatch")
    );
    assert_eq!(
        find_kernel(&summary, "lease_fence")["verified_ok"],
        json!(true)
    );
}

#[test]
fn tampered_spec_cairn_source_isolates_failure_to_one_kernel() {
    let fixture = Fixture::new();
    std::fs::write(
        fixture.root.join("spec/cairn/lease_fence.ca"),
        b"unit spawn.lease_fence v9\n",
    )
    .unwrap();
    let summary = summarize_root(&fixture.root);
    assert_eq!(summary["verified_ok"], json!(false));
    assert_eq!(summary["kernels_ok"], json!(TOTAL_KERNELS - 1));
    assert_eq!(summary["kernels_total"], json!(TOTAL_KERNELS));
    assert_eq!(
        find_kernel(&summary, "lease_fence")["verified_ok"],
        json!(false)
    );
    assert_eq!(
        find_kernel(&summary, "lease_fence")["reason"],
        json!("source_mismatch")
    );
    assert_eq!(
        find_kernel(&summary, "l0_budget")["verified_ok"],
        json!(true)
    );
    assert_eq!(
        find_kernel(&summary, "gate_policy")["verified_ok"],
        json!(true)
    );
}

#[test]
fn tampered_spec_cairn_rust_artifact_isolates_failure_to_one_kernel() {
    let fixture = Fixture::new();
    std::fs::write(
        fixture
            .root
            .join("crates/spawn-cas/src/cas_gc_fence_verified.rs"),
        b"// drifted\n",
    )
    .unwrap();
    let summary = summarize_root(&fixture.root);
    assert_eq!(summary["verified_ok"], json!(false));
    assert_eq!(summary["kernels_ok"], json!(TOTAL_KERNELS - 1));
    assert_eq!(
        find_kernel(&summary, "cas_gc_fence")["verified_ok"],
        json!(false)
    );
    assert_eq!(
        find_kernel(&summary, "cas_gc_fence")["reason"],
        json!("artifact_mismatch")
    );
    assert_eq!(
        find_kernel(&summary, "cas_gc_fence")["artifacts_ok"],
        json!(0)
    );
    assert_eq!(
        find_kernel(&summary, "result_outcome")["verified_ok"],
        json!(true)
    );
}

#[test]
fn missing_spec_cairn_proof_fails_closed_without_panicking() {
    let fixture = Fixture::new();
    std::fs::remove_file(fixture.root.join("spec/cairn/l0_budget.proof.json")).unwrap();
    let summary = summarize_root(&fixture.root);
    assert_eq!(summary["verified_ok"], json!(false));
    assert_eq!(summary["kernels_ok"], json!(TOTAL_KERNELS - 1));
    assert_eq!(summary["kernels_total"], json!(TOTAL_KERNELS));
    assert_eq!(
        find_kernel(&summary, "l0_budget")["verified_ok"],
        json!(false)
    );
    assert_eq!(
        find_kernel(&summary, "l0_budget")["reason"],
        json!("proof_missing")
    );
    assert_eq!(
        find_kernel(&summary, "tier_watermarks")["verified_ok"],
        json!(true)
    );
}

#[test]
fn missing_proof_reports_unverified_without_panicking() {
    let root = std::env::temp_dir().join(format!(
        "spawn-cairn-proof-empty-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&root).unwrap();
    let summary = summarize_root(&root);
    assert_eq!(summary["verified_ok"], json!(false));
    assert_eq!(summary["units"], json!(0));
    assert_eq!(summary["kernels_ok"], json!(0));
    assert_eq!(summary["kernels_total"], json!(TOTAL_KERNELS));
    assert_eq!(summary["reason"], json!("proof_missing"));
    assert!(summary["ir_sha256"].is_null());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn path_traversal_source_entry_is_rejected() {
    let fixture = Fixture::new();
    let mut proof = fixture.proof_mut();
    proof["sources"][0]["path"] = json!("../../etc/passwd");
    fixture.write_proof(&proof);
    let summary = summarize_root(&fixture.root);
    assert_eq!(summary["verified_ok"], json!(false));
    assert_eq!(
        find_kernel(&summary, "gate_policy")["reason"],
        json!("source_missing")
    );
}

#[test]
fn dropped_intent_source_still_reports_eleven_kernels_and_fails_closed() {
    let fixture = Fixture::new();
    let mut proof = fixture.proof_mut();
    proof["sources"].as_array_mut().unwrap().pop();
    fixture.write_proof(&proof);
    let summary = summarize_root(&fixture.root);
    assert_eq!(summary["verified_ok"], json!(false));
    assert_eq!(summary["kernels_total"], json!(TOTAL_KERNELS));
    assert_eq!(summary["kernels_ok"], json!(TOTAL_KERNELS - 1));
    assert_eq!(
        find_kernel(&summary, "task_lifecycle")["reason"],
        json!("source_missing")
    );
}

#[test]
fn bad_schema_still_fails() {
    let fixture = Fixture::new();
    let mut proof = fixture.proof_mut();
    proof["schema"] = json!("cairn.proof.v9");
    fixture.write_proof(&proof);
    let summary = summarize_root(&fixture.root);
    assert_eq!(summary["verified_ok"], json!(false));
    assert_eq!(
        find_kernel(&summary, "gate_policy")["reason"],
        json!("bad_schema")
    );
}

#[test]
fn malformed_spec_ir_hash_fails_closed() {
    let fixture = Fixture::new();
    let proof_path = fixture.root.join("spec/cairn/canary_routing.proof.json");
    let mut proof: Value = serde_json::from_slice(&std::fs::read(&proof_path).unwrap()).unwrap();
    proof["canonical_ir_sha256"] = json!("not-a-hex64");
    std::fs::write(&proof_path, serde_json::to_vec(&proof).unwrap()).unwrap();
    let summary = summarize_root(&fixture.root);
    assert_eq!(summary["verified_ok"], json!(false));
    assert_eq!(
        find_kernel(&summary, "canary_routing")["reason"],
        json!("bad_ir_hash")
    );
}

#[test]
fn embedded_fallback_verifies_four_units_four_ops_and_1588_cases() {
    assert_all_real_ok(&summarize_embedded());
}

#[test]
fn all_spec_cairn_proofs_are_registered_embedded_and_verified() {
    let root = workspace_root();
    let cairn_dir = root.join("spec/cairn");
    let mut proof_files: Vec<PathBuf> = std::fs::read_dir(&cairn_dir)
        .expect("read spec/cairn directory")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".proof.json"))
        })
        .collect();
    proof_files.sort();
    assert!(
        !proof_files.is_empty(),
        "no spec/cairn/*.proof.json files found under {}",
        cairn_dir.display()
    );

    let registered: std::collections::BTreeMap<&str, &str> =
        registered_spec_kernels().into_iter().collect();
    let root_summary = summarize_root(&root);
    let embedded_summary = summarize_embedded();
    let mut issues = Vec::new();

    for proof_path in proof_files {
        let file_name = proof_path.file_name().unwrap().to_str().unwrap();
        let stem = file_name.strip_suffix(".proof.json").unwrap();
        let ca_rel = format!("spec/cairn/{stem}.ca");
        let proof_rel = format!("spec/cairn/{stem}.proof.json");
        let ca_path = root.join(&ca_rel);

        let unit_name = std::fs::read_to_string(&ca_path).ok().and_then(|text| {
            text.lines()
                .map(str::trim)
                .find_map(|line| line.strip_prefix("unit spawn."))
                .and_then(|rest| rest.split_whitespace().next())
                .map(str::to_owned)
        });
        let kernel_name = unit_name.as_deref().unwrap_or(stem);
        if unit_name.as_deref() != Some(stem) {
            issues.push(format!(
                "{stem}: expected `unit spawn.{stem}` in {ca_rel}, found {unit_name:?}"
            ));
        }

        let Some(rust_rel) = registered.get(kernel_name).copied() else {
            issues.push(format!(
                "{kernel_name}: missing from SPEC_KERNELS in cairn_proof.rs ({proof_rel})"
            ));
            continue;
        };

        for rel in [proof_rel.as_str(), ca_rel.as_str(), rust_rel] {
            if !is_embedded(rel) {
                issues.push(format!(
                    "{kernel_name}: artifact {rel} is not embedded in cairn_proof.rs"
                ));
            }
        }
        if !root.join(rust_rel).is_file() {
            issues.push(format!(
                "{kernel_name}: generated Rust module missing at {rust_rel}"
            ));
        }

        for (label, summary) in [("root", &root_summary), ("embedded", &embedded_summary)] {
            match summary["kernels"].as_array().and_then(|arr| {
                arr.iter()
                    .find(|k| k["kernel"].as_str() == Some(kernel_name))
            }) {
                None => issues.push(format!(
                    "{kernel_name}: absent from {label} cairn_proof summary"
                )),
                Some(entry) if entry["verified_ok"] != true => issues.push(format!(
                    "{kernel_name}: {label} summary not verified (reason={})",
                    entry["reason"]
                )),
                Some(_) => {}
            }
        }
    }

    assert!(
        issues.is_empty(),
        "Cairn registry drift detected ({} issue(s)):\n  - {}",
        issues.len(),
        issues.join("\n  - ")
    );
}
