#![cfg(test)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::super::cairn_proof::{summarize_embedded, summarize_root};

static SEQ: AtomicU64 = AtomicU64::new(0);

const INTENT_KERNELS: [&str; 4] = [
    "gate_policy",
    "node_upgrade",
    "quota_routing",
    "task_lifecycle",
];

const SPEC_KERNELS: [(&str, &str); 11] = [
    (
        "agent_control_lease",
        "crates/spawn-cli/src/serve/agent_lease_verified.rs",
    ),
    (
        "baseline_ttl_fence",
        "crates/spawn-cli/src/serve/feature_map/baseline_ttl_fence_verified.rs",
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
        "feature_truth_rollup",
        "crates/spawn-cli/src/serve/feature_map/feature_truth_rollup_verified.rs",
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
        "result_outcome",
        "crates/spawn-core/src/node_proto/result_outcome_verified.rs",
    ),
    (
        "task_recovery_aimd",
        "crates/spawn-core/src/task_recovery_verified.rs",
    ),
    (
        "tier_watermarks",
        "crates/spawn-core/src/node_proto/tier_watermarks_verified.rs",
    ),
];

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

/// Minimal sealed 15-kernel tree: 4 intent sources + 3 intent artifacts + 11 spec/cairn kernels.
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

fn assert_all_eleven_real_ok(summary: &Value) {
    // 14 sealed kernels verify ok; baseline_ttl_fence awaits cairnc IR sealing (fail-closed).
    assert_eq!(summary["verified_ok"], json!(false), "{summary}");
    assert_eq!(summary["reason"], json!("kernel_failed"));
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
    assert_eq!(summary["kernels_ok"], json!(14));
    assert_eq!(summary["kernels_total"], json!(15));
    assert_eq!(summary["kernels"].as_array().unwrap().len(), 15);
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
        assert_eq!(
            entry["proof"],
            json!(format!("spec/cairn/{name}.proof.json"))
        );
        assert_eq!(entry["sources_ok"], json!(1));
        assert_eq!(entry["sources_total"], json!(1));
        assert_eq!(entry["artifacts_ok"], json!(1));
        assert_eq!(entry["artifacts_total"], json!(1));
        assert!(entry["rust_sha256"].is_string(), "{entry}");
        if name == "baseline_ttl_fence" {
            assert_eq!(entry["verified_ok"], json!(false), "{entry}");
            assert_eq!(entry["reason"], json!("bad_ir_hash"), "{entry}");
            assert!(entry["canonical_ir_sha256"].is_null(), "{entry}");
            assert!(entry["release_llvm_ir_sha256"].is_null(), "{entry}");
            assert!(entry["verified_cases"].is_null(), "{entry}");
        } else {
            assert_eq!(entry["verified_ok"], json!(true), "{entry}");
            assert!(entry["reason"].is_null(), "{entry}");
            assert!(entry["verified_cases"].is_u64(), "{entry}");
            assert!(entry["canonical_ir_sha256"].is_string(), "{entry}");
            assert!(entry["release_llvm_ir_sha256"].is_string(), "{entry}");
        }
    }
    assert!(find_kernel(summary, "lease_fence")["go_sha256"].is_string());
    assert!(find_kernel(summary, "cas_gc_fence")["go_sha256"].is_null());
}

#[test]
fn real_sealed_tree_reports_four_units_four_ops_and_gate_policy() {
    assert_all_eleven_real_ok(&summarize_root(&workspace_root()));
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
    assert_eq!(summary["kernels_ok"], json!(15));
    assert_eq!(summary["kernels_total"], json!(15));
    assert_eq!(summary["ir_sha256"], json!("a".repeat(64)));
    assert_eq!(
        find_kernel(&summary, "lease_fence")["verified_cases"],
        json!(80)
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
    assert_eq!(summary["kernels_ok"], json!(14));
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
    assert_eq!(summary["kernels_ok"], json!(11));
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
    assert_eq!(summary["kernels_ok"], json!(14));
    assert_eq!(summary["kernels_total"], json!(15));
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
    assert_eq!(summary["kernels_ok"], json!(14));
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
    assert_eq!(summary["kernels_ok"], json!(14));
    assert_eq!(summary["kernels_total"], json!(15));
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
    assert_eq!(summary["kernels_total"], json!(15));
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
    assert_eq!(summary["kernels_total"], json!(15));
    assert_eq!(summary["kernels_ok"], json!(14));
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
fn embedded_fallback_verifies_four_units_four_ops_and_1588_cases() {
    assert_all_eleven_real_ok(&summarize_embedded());
}
