//! End-to-end tests exercising the real `spawn context verify-chain` CLI
//! binary against valid, signed, tampered, untrusted, oversized, and malformed
//! chain bundles.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use spawn_core::coord::{
    Acceptance, AttestationKind, AttestationStatement, BaseRef, Canonical, ChainAttestation,
    ChainBundle, ChainLink, ContextRef, FileLockLease, HandoffPacket, Invariant, LeaseMode,
    LeasePath, MerkleFileChange, NonEmpty, Outcome, ProductionSource, ProofInputs, RepoPath,
    ResultMerge, Sha256, TaskContract, Text, attestation_statement_bytes, compute_proof_digest,
    merkle_changes_digest,
};
use spawn_core::id::CommitId;
use spawn_node_proto::SigningKey;

struct ScratchFile(PathBuf);

impl ScratchFile {
    fn new(tag: &str, bytes: &[u8]) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let path = PathBuf::from(format!(
            "/tmp/spawn-verify-chain-{tag}-{}-{nanos:x}.json",
            std::process::id()
        ));
        std::fs::write(&path, bytes).expect("write scratch file");
        Self(path)
    }
}

impl Drop for ScratchFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn gate_signing_key() -> SigningKey {
    SigningKey::from_seed(&[42u8; 32]).expect("signing key")
}

fn write_trust_anchors_with_digests(
    gate_identity: &str,
    key: &SigningKey,
    verifier_digest: Option<Sha256>,
) -> ScratchFile {
    let mut anchors = serde_json::json!({
        "gate_keys": {
            gate_identity: key.public_key().to_b64u(),
        },
        "review_keys": {},
        "producer_keys": {},
    });
    if let Some(digest) = verifier_digest {
        anchors["gate_verifier_digests"] = serde_json::json!({
            gate_identity: [digest.to_string()],
        });
    }
    ScratchFile::new(
        "trust-anchors",
        serde_json::to_vec(&anchors)
            .expect("serialize trust anchors")
            .as_slice(),
    )
}

fn write_trust_anchors(gate_identity: &str, key: &SigningKey) -> ScratchFile {
    write_trust_anchors_with_digests(gate_identity, key, Some(Sha256::of(b"gate-bin")))
}

fn build_contract_and_handoff(
    base: &BaseRef,
    result: &BaseRef,
    target: &RepoPath,
) -> (TaskContract, HandoffPacket) {
    let contract = TaskContract {
        task: 700,
        revision: 1,
        mission: 12,
        source: Text::new("spawn").expect("source"),
        base: base.clone(),
        goal: Text::new("Verify signed chain from real spawn binary").expect("goal"),
        non_goals: Vec::new(),
        leases: BTreeSet::from([FileLockLease {
            path: LeasePath::File(target.clone()),
            mode: LeaseMode::Exclusive,
        }]),
        invariants: BTreeSet::from([Invariant::LeasesRespected {}]),
        acceptance: NonEmpty::new(vec![Acceptance::Check {
            name: Text::new("tests").expect("check"),
        }])
        .expect("acceptance"),
        context: ContextRef {
            bundle: Sha256::of(b"bundle"),
            through_event: 1,
        },
        split_from: None,
    };
    let contract_digest = contract.digest().expect("digest");
    let handoff = HandoffPacket {
        task: 700,
        contract: contract_digest,
        commit: result.commit.clone(),
        outcome: Outcome::Done {},
        summary: Text::new("done").expect("summary"),
        facts: Vec::new(),
        artifacts: Vec::new(),
        touched: BTreeSet::from([target.clone()]),
        open: Vec::new(),
    };
    (contract, handoff)
}

fn build_signed_bundle(
    source_text: &str,
    key: &SigningKey,
) -> (ChainBundle, TaskContract, ChainLink) {
    let base = BaseRef {
        commit: CommitId::new("0000000000000000000000000000000000000001").expect("base commit"),
        snapshot: Sha256::of(b"snap-0"),
    };
    let result = BaseRef {
        commit: CommitId::new("0000000000000000000000000000000000000002").expect("result commit"),
        snapshot: Sha256::of(b"snap-1"),
    };
    let target = RepoPath::new("crates/spawn-core/src/coord/chain.rs").expect("path");
    let (contract, handoff) = build_contract_and_handoff(&base, &result, &target);
    let contract_digest = contract.digest().expect("digest");
    let handoff_digest = handoff.digest().expect("handoff digest");
    let merkle_changes = vec![MerkleFileChange::Added {
        path: target.clone(),
        result_blob: Sha256::of(source_text.as_bytes()),
    }];
    let sources = vec![ProductionSource {
        path: target,
        content: source_text.to_string(),
    }];
    let verifier_digest = Sha256::of(b"gate-bin");
    let evidence_digest = Sha256::of(b"gate-log");
    let verifier = Text::new("gate-cli").expect("verifier");
    let producer = Text::new("worker-cli").expect("producer");
    let statement = AttestationStatement {
        contract: contract_digest,
        handoff: handoff_digest,
        producer: producer.clone(),
        result: result.clone(),
        result_merge: ResultMerge::Direct {},
        acceptance: contract.acceptance.clone(),
        merkle_changes_digest: merkle_changes_digest(&merkle_changes),
        signer: verifier.clone(),
        kind: AttestationKind::Gate {
            verifier_digest,
            evidence_digest,
        },
    };
    let sig = key.sign_b64u(&attestation_statement_bytes(&statement).expect("statement bytes"));
    let attestation = ChainAttestation::Gate {
        verifier,
        verifier_digest,
        evidence_digest,
        signature: Text::new(sig).expect("signature"),
    };
    let proof = compute_proof_digest(&ProofInputs {
        contract: &contract_digest,
        handoff: &handoff_digest,
        result: &result,
        result_merge: &ResultMerge::Direct {},
        producer: &producer,
        attestation: &attestation,
        merkle_changes: &merkle_changes,
        sources: &sources,
    })
    .expect("proof digest");
    let link = ChainLink {
        contract: contract.clone(),
        handoff,
        result,
        result_merge: ResultMerge::Direct {},
        producer,
        attestation,
        proof,
        merkle_changes,
        touched_production_sources: sources,
    };
    let bundle = ChainBundle {
        anchor: base,
        links: NonEmpty::new(vec![link.clone()]).expect("links"),
        parent_contracts: Vec::new(),
        splits: Vec::new(),
        protected_paths: Vec::new(),
        protected_lists: BTreeMap::new(),
    };
    (bundle, contract, link)
}

fn run_verify_stdin(anchors_path: &std::path::Path, input: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_spawn"))
        .arg("context")
        .arg("verify-chain")
        .arg("--trust-anchors")
        .arg(anchors_path)
        .arg("-")
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn verify-chain");
    child
        .stdin
        .as_mut()
        .expect("piped stdin")
        .write_all(input)
        .expect("write bundle to stdin");
    child.wait_with_output().expect("wait for spawn")
}

#[test]
fn cli_verify_chain_stdin_and_file_return_deterministic_receipt() {
    let key = gate_signing_key();
    let anchors = write_trust_anchors("gate-cli", &key);
    let (bundle, _, _) = build_signed_bundle("pub fn verified() {}\n", &key);
    let valid_json = serde_json::to_vec(&bundle).expect("serialize valid bundle");

    let first = run_verify_stdin(&anchors.0, &valid_json);
    assert_eq!(
        first.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(first.stderr.is_empty(), "unexpected stderr");
    let first_json: serde_json::Value = serde_json::from_slice(&first.stdout).expect("stdout JSON");
    assert_eq!(first_json["ok"], true);
    assert_eq!(first_json["receipt"]["link_count"], 1);

    let second = run_verify_stdin(&anchors.0, &valid_json);
    assert_eq!(second.status.code(), Some(0));
    let second_json: serde_json::Value =
        serde_json::from_slice(&second.stdout).expect("stdout JSON");
    assert_eq!(
        first_json["receipt"]["chain_digest"],
        second_json["receipt"]["chain_digest"]
    );

    let scratch = ScratchFile::new("ok", &valid_json);
    let from_file = Command::new(env!("CARGO_BIN_EXE_spawn"))
        .arg("context")
        .arg("verify-chain")
        .arg("--trust-anchors")
        .arg(&anchors.0)
        .arg(&scratch.0)
        .env_clear()
        .output()
        .expect("run verify-chain file");
    assert_eq!(from_file.status.code(), Some(0));
    assert!(from_file.stderr.is_empty(), "unexpected file stderr");
    let file_json: serde_json::Value =
        serde_json::from_slice(&from_file.stdout).expect("file stdout JSON");
    assert_eq!(
        first_json["receipt"]["chain_digest"],
        file_json["receipt"]["chain_digest"]
    );
}

#[test]
fn cli_verify_chain_requires_anchors_and_refuses_untrusted_tampered_or_malformed() {
    let key = gate_signing_key();
    let anchors = write_trust_anchors("gate-cli", &key);
    let (bundle, mut tampered_contract, link) = build_signed_bundle("pub fn clean() {}\n", &key);
    let valid_json = serde_json::to_vec(&bundle).expect("serialize valid");

    let missing_anchors = Command::new(env!("CARGO_BIN_EXE_spawn"))
        .args(["context", "verify-chain", "-"])
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn without anchors")
        .wait_with_output()
        .expect("wait");
    assert!(!missing_anchors.status.success());

    let wrong_key = SigningKey::from_seed(&[99u8; 32]).expect("other key");
    let wrong_anchors = write_trust_anchors("gate-cli", &wrong_key);
    let forged_out = run_verify_stdin(&wrong_anchors.0, &valid_json);
    assert_eq!(forged_out.status.code(), Some(1));
    let forged_body: serde_json::Value =
        serde_json::from_slice(&forged_out.stdout).expect("forged JSON");
    let forged_types: Vec<&str> = forged_body["violations"]
        .as_array()
        .expect("violations")
        .iter()
        .filter_map(|v| v.get("type").and_then(serde_json::Value::as_str))
        .collect();
    assert!(
        forged_types.contains(&"invalid_attestation_signature"),
        "{forged_types:?}"
    );

    tampered_contract.goal = Text::new("Tampered goal without resealing").expect("goal");
    let tampered = ChainBundle {
        links: NonEmpty::new(vec![ChainLink {
            contract: tampered_contract,
            ..link
        }])
        .expect("links"),
        ..bundle
    };
    let tampered_json = serde_json::to_vec(&tampered).expect("serialize tampered");
    let output = run_verify_stdin(&anchors.0, &tampered_json);
    assert_eq!(output.status.code(), Some(1));
    let body: serde_json::Value = serde_json::from_slice(&output.stdout).expect("stdout JSON");
    assert_eq!(body["ok"], false);
    let types: Vec<&str> = body["violations"]
        .as_array()
        .expect("violations array")
        .iter()
        .filter_map(|item| item.get("type").and_then(serde_json::Value::as_str))
        .collect();
    assert!(types.contains(&"contract_digest_mismatch"), "{types:?}");
    assert!(types.contains(&"proof_digest_mismatch"), "{types:?}");

    let malformed = run_verify_stdin(&anchors.0, b"{not json");
    assert!(!malformed.status.success());
}

#[test]
fn cli_verify_chain_accepts_bundle_above_one_mib_and_refuses_above_cap() {
    let key = gate_signing_key();
    let anchors = write_trust_anchors("gate-cli", &key);
    let large_text = "// clean production line\n".repeat(65_000);
    let (large_bundle, _, _) = build_signed_bundle(&large_text, &key);
    let large_json = serde_json::to_vec(&large_bundle).expect("serialize large bundle");
    assert!(
        large_json.len() > 1024 * 1024,
        "expected >1 MiB test bundle, got {} bytes",
        large_json.len()
    );

    let large_file = ScratchFile::new("above-1mib", &large_json);
    let large_out = Command::new(env!("CARGO_BIN_EXE_spawn"))
        .arg("context")
        .arg("verify-chain")
        .arg(&large_file.0)
        .arg("--trust-anchors")
        .arg(&anchors.0)
        .env_clear()
        .output()
        .expect("run verify-chain on >1 MiB bundle");
    assert_eq!(large_out.status.code(), Some(0));
    assert!(large_out.stderr.is_empty(), "unexpected stderr");
    let body: serde_json::Value =
        serde_json::from_slice(&large_out.stdout).expect("large stdout JSON");
    assert_eq!(body["ok"], true);
    assert_eq!(body["receipt"]["link_count"], 1);

    let oversize_bytes = vec![b' '; 16 * 1024 * 1024 + 1];
    let oversize_file = ScratchFile::new("oversize", &oversize_bytes);
    let oversize_out = Command::new(env!("CARGO_BIN_EXE_spawn"))
        .arg("context")
        .arg("verify-chain")
        .arg("--trust-anchors")
        .arg(&anchors.0)
        .arg(&oversize_file.0)
        .env_clear()
        .output()
        .expect("run verify-chain on oversize file");
    assert!(!oversize_out.status.success());
    let stderr = String::from_utf8_lossy(&oversize_out.stderr);
    assert!(stderr.contains("at most"), "unexpected stderr: {stderr}");
}

#[test]
fn cli_verify_chain_refuses_gate_key_without_gate_verifier_digests() {
    let key = gate_signing_key();
    let bad_anchors = write_trust_anchors_with_digests("gate-cli", &key, None);
    let (bundle, _, _) = build_signed_bundle("pub fn clean() {}\n", &key);
    let bundle_json = serde_json::to_vec(&bundle).expect("serialize bundle");
    let out = run_verify_stdin(&bad_anchors.0, &bundle_json);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("gate_verifier_digests"),
        "expected gate_verifier_digests error, got stderr: {stderr}"
    );
}
