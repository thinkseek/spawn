#![cfg(test)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::super::cairn_proof::{summarize_embedded, summarize_root};

static SEQ: AtomicU64 = AtomicU64::new(0);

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

/// A minimal sealed tree: one unit/op source plus the three pinned artifacts.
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
        std::fs::create_dir_all(&intent).unwrap();
        std::fs::create_dir_all(root.join("crates/spawn-core/src/verified")).unwrap();

        let source = b"unit demo.thing v1\n\ntype V = A | B\n\nop run(x: i32) -> V\n  budget mem <= 0B, steps <= 4\n  trace  forbid io\n{\n  return A;\n}\n";
        std::fs::write(intent.join("thing.ca"), source).unwrap();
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
            "sources": [{"path": "thing.ca", "sha256": sha256_hex(source)}],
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

#[test]
fn real_sealed_tree_reports_four_units_four_ops_and_gate_policy() {
    let summary = summarize_root(&workspace_root());
    assert_eq!(summary["verified_ok"], json!(true), "{summary}");
    assert_eq!(summary["units"], json!(4));
    assert_eq!(summary["ops_count"], json!(4));
    assert_eq!(
        summary["ir_sha256"],
        json!("cfd0231b7b39381adcd5ba6164b4c8d07920126d55bb9915255c284c27070edb")
    );
    assert_eq!(summary["verified_cases"], json!(1588));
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
}

#[test]
fn fixture_tree_verifies_and_counts_declarations() {
    let fixture = Fixture::new();
    let summary = summarize_root(&fixture.root);
    assert_eq!(summary["verified_ok"], json!(true), "{summary}");
    assert_eq!(summary["units"], json!(1));
    assert_eq!(summary["ops_count"], json!(1));
    assert_eq!(summary["unit_names"], json!(["demo.thing"]));
    assert_eq!(summary["ir_sha256"], json!("a".repeat(64)));
}

#[test]
fn tampered_source_fails_closed() {
    let fixture = Fixture::new();
    std::fs::write(
        fixture.root.join("spec/intent/thing.ca"),
        b"unit demo.thing v1\nop run(x: i32) -> V { return B; }\n",
    )
    .unwrap();
    let summary = summarize_root(&fixture.root);
    assert_eq!(summary["verified_ok"], json!(false));
    assert_eq!(summary["sources_verified"], json!(0));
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
    assert_eq!(summarize_root(&fixture.root)["verified_ok"], json!(false));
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
    assert!(summary["ir_sha256"].is_null());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn path_traversal_source_entry_is_rejected() {
    let fixture = Fixture::new();
    let mut proof = fixture.proof_mut();
    proof["sources"][0]["path"] = json!("../../etc/passwd");
    fixture.write_proof(&proof);
    assert_eq!(summarize_root(&fixture.root)["verified_ok"], json!(false));
}

#[test]
fn bad_schema_still_fails() {
    let fixture = Fixture::new();
    let mut proof = fixture.proof_mut();
    proof["schema"] = json!("cairn.proof.v9");
    fixture.write_proof(&proof);
    assert_eq!(summarize_root(&fixture.root)["verified_ok"], json!(false));
}

#[test]
fn embedded_fallback_verifies_four_units_four_ops_and_1588_cases() {
    let summary = summarize_embedded();
    assert_eq!(summary["verified_ok"], json!(true), "{summary}");
    assert_eq!(summary["units"], json!(4));
    assert_eq!(summary["ops_count"], json!(4));
    assert_eq!(summary["verified_cases"], json!(1588));
    assert_eq!(summary["sources_verified"], json!(4));
}
