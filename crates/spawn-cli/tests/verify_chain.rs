//! Real-binary E2E tests for `spawn context verify-chain` across valid, signed,
//! tampered, untrusted, >1 MiB, oversize, missing-digest, and malformed chain bundles.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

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
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let p = PathBuf::from(format!(
            "/tmp/spawn-verify-chain-{tag}-{}-{}.json",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&p, bytes).unwrap();
        Self(p)
    }
}
impl Drop for ScratchFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn write_anchors(id: &str, key: &SigningKey, digest: Option<Sha256>) -> ScratchFile {
    let mut j = serde_json::json!({"gate_keys": {id: key.public_key().to_b64u()}, "review_keys": {}, "producer_keys": {}});
    if let Some(d) = digest {
        j["gate_verifier_digests"] = serde_json::json!({id: [d.to_string()]});
    }
    ScratchFile::new("anchors", &serde_json::to_vec(&j).unwrap())
}

fn sample_contract_and_handoff(
    base: &BaseRef,
    result: &BaseRef,
    target: &RepoPath,
) -> (TaskContract, HandoffPacket) {
    let contract = TaskContract {
        task: 700,
        revision: 1,
        mission: 12,
        source: Text::new("spawn").unwrap(),
        base: base.clone(),
        goal: Text::new("Verify signed chain").unwrap(),
        non_goals: vec![],
        leases: BTreeSet::from([FileLockLease {
            path: LeasePath::File(target.clone()),
            mode: LeaseMode::Exclusive,
        }]),
        invariants: BTreeSet::from([Invariant::LeasesRespected {}]),
        acceptance: NonEmpty::new(vec![Acceptance::Check {
            name: Text::new("tests").unwrap(),
        }])
        .unwrap(),
        context: ContextRef {
            bundle: Sha256::of(b"bundle"),
            through_event: 1,
        },
        split_from: None,
        intent: None,
    };
    let handoff = HandoffPacket {
        task: 700,
        contract: contract.digest().unwrap(),
        commit: result.commit.clone(),
        outcome: Outcome::Done {},
        summary: Text::new("done").unwrap(),
        facts: vec![],
        artifacts: vec![],
        touched: BTreeSet::from([target.clone()]),
        open: vec![],
    };
    (contract, handoff)
}

fn build_signed_bundle(
    source_text: &str,
    key: &SigningKey,
) -> (ChainBundle, TaskContract, ChainLink) {
    let base = BaseRef {
        commit: CommitId::new("0000000000000000000000000000000000000001").unwrap(),
        snapshot: Sha256::of(b"snap-0"),
    };
    let result = BaseRef {
        commit: CommitId::new("0000000000000000000000000000000000000002").unwrap(),
        snapshot: Sha256::of(b"snap-1"),
    };
    let target = RepoPath::new("crates/spawn-core/src/coord/chain.rs").unwrap();
    let (contract, handoff) = sample_contract_and_handoff(&base, &result, &target);
    let (cdig, hdig) = (contract.digest().unwrap(), handoff.digest().unwrap());
    let merkle_changes = vec![MerkleFileChange::Added {
        path: target.clone(),
        result_blob: Sha256::of(source_text.as_bytes()),
    }];
    let sources = vec![ProductionSource {
        path: target,
        content: source_text.into(),
    }];
    let (vdig, edig) = (Sha256::of(b"gate-bin"), Sha256::of(b"gate-log"));
    let (verifier, producer) = (
        Text::new("gate-cli").unwrap(),
        Text::new("worker-cli").unwrap(),
    );
    let stmt = AttestationStatement {
        contract: cdig,
        handoff: hdig,
        producer: producer.clone(),
        producer_model: None,
        result: result.clone(),
        result_merge: ResultMerge::Direct {},
        acceptance: contract.acceptance.clone(),
        merkle_changes_digest: merkle_changes_digest(&merkle_changes),
        signer: verifier.clone(),
        kind: AttestationKind::Gate {
            verifier_digest: vdig,
            evidence_digest: edig,
        },
    };
    let att = ChainAttestation::Gate {
        verifier,
        verifier_digest: vdig,
        evidence_digest: edig,
        signature: Text::new(key.sign_b64u(&attestation_statement_bytes(&stmt).unwrap())).unwrap(),
    };
    let proof = compute_proof_digest(&ProofInputs {
        contract: &cdig,
        handoff: &hdig,
        result: &result,
        result_merge: &ResultMerge::Direct {},
        producer: &producer,
        producer_model: None,
        attestation: &att,
        merkle_changes: &merkle_changes,
        sources: &sources,
    })
    .unwrap();
    let link = ChainLink {
        contract: contract.clone(),
        handoff,
        result,
        result_merge: ResultMerge::Direct {},
        producer,
        producer_model: None,
        attestation: att,
        proof,
        merkle_changes,
        touched_production_sources: sources,
    };
    let bundle = ChainBundle {
        anchor: base,
        links: NonEmpty::new(vec![link.clone()]).unwrap(),
        protected_paths: vec![],
        protected_lists: BTreeMap::new(),
    };
    (bundle, contract, link)
}

fn run_stdin(anchors: &Path, input: &[u8]) -> Output {
    let mut ch = Command::new(env!("CARGO_BIN_EXE_spawn"))
        .args(["context", "verify-chain", "--trust-anchors"])
        .arg(anchors)
        .arg("-")
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    ch.stdin.as_mut().unwrap().write_all(input).unwrap();
    ch.wait_with_output().unwrap()
}

fn run_file(anchors: &Path, file: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spawn"))
        .args(["context", "verify-chain", "--trust-anchors"])
        .arg(anchors)
        .arg(file)
        .env_clear()
        .output()
        .unwrap()
}

#[test]
fn verify_chain_cli_receipt_negative_tamper_size_and_anchor_contracts() {
    let key = SigningKey::from_seed(&[42u8; 32]).unwrap();
    let anchors = write_anchors("gate-cli", &key, Some(Sha256::of(b"gate-bin")));
    let (bundle, mut bad_contract, link) = build_signed_bundle("pub fn verified() {}\n", &key);
    let valid_json = serde_json::to_vec(&bundle).unwrap();

    // 1. Deterministic receipt across stdin x2 and file.
    let f1 = run_stdin(&anchors.0, &valid_json);
    let f2 = run_stdin(&anchors.0, &valid_json);
    let f3 = run_file(&anchors.0, &ScratchFile::new("ok", &valid_json).0);
    let (j1, j2, j3): (serde_json::Value, serde_json::Value, serde_json::Value) = (
        serde_json::from_slice(&f1.stdout).unwrap(),
        serde_json::from_slice(&f2.stdout).unwrap(),
        serde_json::from_slice(&f3.stdout).unwrap(),
    );
    assert_eq!(
        (f1.status.code(), f2.status.code(), f3.status.code()),
        (Some(0), Some(0), Some(0))
    );
    assert_eq!(
        (
            &j1["ok"],
            &j1["receipt"]["chain_digest"],
            &j1["receipt"]["chain_digest"]
        ),
        (
            &serde_json::json!(true),
            &j2["receipt"]["chain_digest"],
            &j3["receipt"]["chain_digest"]
        )
    );

    // 2. Missing anchors, wrong key, tampered contract, malformed JSON, missing verifier digests.
    assert!(
        !Command::new(env!("CARGO_BIN_EXE_spawn"))
            .args(["context", "verify-chain", "-"])
            .env_clear()
            .stdin(Stdio::null())
            .output()
            .unwrap()
            .status
            .success()
    );
    let wrong = write_anchors(
        "gate-cli",
        &SigningKey::from_seed(&[99u8; 32]).unwrap(),
        Some(Sha256::of(b"gate-bin")),
    );
    let forged = run_stdin(&wrong.0, &valid_json);
    assert_eq!(forged.status.code(), Some(1));
    assert!(
        serde_json::from_slice::<serde_json::Value>(&forged.stdout).unwrap()["violations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["type"] == "invalid_attestation_signature")
    );

    bad_contract.goal = Text::new("Tampered goal").unwrap();
    let tampered = ChainBundle {
        links: NonEmpty::new(vec![ChainLink {
            contract: bad_contract,
            ..link
        }])
        .unwrap(),
        ..bundle
    };
    let tamp_out = run_stdin(&anchors.0, &serde_json::to_vec(&tampered).unwrap());
    let tamp_j: serde_json::Value = serde_json::from_slice(&tamp_out.stdout).unwrap();
    let vtypes: Vec<&str> = tamp_j["violations"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["type"].as_str())
        .collect();
    assert_eq!(tamp_out.status.code(), Some(1));
    assert!(
        vtypes.contains(&"contract_digest_mismatch") && vtypes.contains(&"proof_digest_mismatch")
    );
    assert!(!run_stdin(&anchors.0, b"{not json").status.success());

    let no_dig = write_anchors("gate-cli", &key, None);
    let no_dig_out = run_stdin(&no_dig.0, &valid_json);
    assert!(
        !no_dig_out.status.success()
            && String::from_utf8_lossy(&no_dig_out.stderr).contains("gate_verifier_digests")
    );

    // 3. >1 MiB bundle accepted; >16 MiB bundle refused.
    let (big_b, _, _) = build_signed_bundle(&"// clean production line\n".repeat(65_000), &key);
    let big_json = serde_json::to_vec(&big_b).unwrap();
    assert!(big_json.len() > 1024 * 1024);
    let big_out = run_file(&anchors.0, &ScratchFile::new("big", &big_json).0);
    assert_eq!(
        (
            big_out.status.code(),
            &serde_json::from_slice::<serde_json::Value>(&big_out.stdout).unwrap()["ok"]
        ),
        (Some(0), &serde_json::json!(true))
    );
    let over = run_file(
        &anchors.0,
        &ScratchFile::new("over", &vec![b' '; 16 * 1024 * 1024 + 1]).0,
    );
    assert!(!over.status.success() && String::from_utf8_lossy(&over.stderr).contains("at most"));
}
