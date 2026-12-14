#![cfg(test)]

//! Positive idempotence checks, 6 permanent adversarial fixtures, and Codex R1

use std::collections::{BTreeMap, BTreeSet};

use super::samples::{lease, path, sha, text};
use crate::coord::fission::MAX_CHILDREN_PER_SPLIT;
use crate::coord::{
    Acceptance, Artifact, AttestationKind, AttestationStatement, BaseRef, Canonical,
    ChainAttestation, ChainBundle, ChainLink, ChainReceipt, ChainViolation, ContextRef,
    ContractSplitRef, FileLockLease, FileMode, HandoffPacket, Invariant, LeaseMode, LeasePath,
    MergeCandidateBinding, MerkleFileChange, NonEmpty, Outcome, PrincipalRole, ProductionSource,
    ProofInputs, RepoPath, ResultMerge, ReviewAttestationStatement, Sha256, SplitEdge,
    TaskContract, Text, TrustPolicy, attestation_statement_bytes, compute_proof_digest,
    find_test_env_in_production, is_documentation_path, merkle_changes_digest,
    review_attestation_statement_bytes, verify_chain,
};
use crate::id::CommitId;

const PROTECTED_LIST_TEXT: &str = "scripts/rsi/gate.sh\nrsi/scenarios/protected\n!docs/\n";
const SAMPLE_PROD_CODE: &str = "pub fn verify_chain() -> bool { true }\n";
const CHAIN_RS: &str = "crates/spawn-core/src/coord/chain.rs";
const MOD_RS: &str = "crates/spawn-core/src/coord/mod.rs";
const GATE_SH: &str = "scripts/rsi/gate.sh";

fn commit(id: &str) -> CommitId {
    CommitId::new(id).expect("valid commit")
}

fn base_ref(commit_hex: &str, snap_label: &str) -> BaseRef {
    BaseRef {
        commit: commit(commit_hex),
        snapshot: sha(snap_label),
    }
}

fn protected_list_sha() -> Sha256 {
    Sha256::of(PROTECTED_LIST_TEXT.as_bytes())
}

fn default_protected_lists() -> BTreeMap<Sha256, String> {
    BTreeMap::from([(protected_list_sha(), PROTECTED_LIST_TEXT.to_string())])
}

fn full_invariants() -> BTreeSet<Invariant> {
    BTreeSet::from([
        Invariant::ProtectedPathsUntouched {
            list: protected_list_sha(),
        },
        Invariant::RegistryCoversFiles {},
        Invariant::BaseTestsKept {},
        Invariant::NoBuildTimeCode {},
        Invariant::LeasesRespected {},
    ])
}

fn file_lease(rel: &str) -> BTreeSet<FileLockLease> {
    BTreeSet::from([lease(LeasePath::File(path(rel)), LeaseMode::Exclusive)])
}

fn dir_lease(rel: &str) -> BTreeSet<FileLockLease> {
    BTreeSet::from([lease(LeasePath::Dir(path(rel)), LeaseMode::Exclusive)])
}

fn check_acc(name: &str) -> Vec<Acceptance> {
    vec![Acceptance::Check { name: text(name) }]
}

fn bundle_of(anchor: BaseRef, links: Vec<ChainLink>) -> ChainBundle {
    ChainBundle {
        anchor,
        links: NonEmpty::new(links).expect("non-empty links"),
        parent_contracts: Vec::new(),
        splits: Vec::new(),
        protected_paths: Vec::new(),
        protected_lists: default_protected_lists(),
    }
}

fn with_link(base: &ChainBundle, link: ChainLink) -> ChainBundle {
    ChainBundle {
        links: NonEmpty::new(vec![link]).expect("non-empty"),
        ..base.clone()
    }
}

fn split_edge(
    parent_contract: Sha256,
    parent_depth: u8,
    parent_budget: u64,
    children: Vec<Sha256>,
    child_budgets: Vec<u64>,
) -> SplitEdge {
    SplitEdge {
        parent_contract,
        parent_depth,
        parent_budget,
        children,
        child_budgets,
    }
}

fn single_child_split(parent_contract: Sha256, parent_depth: u8, child: Sha256) -> SplitEdge {
    split_edge(parent_contract, parent_depth, 100, vec![child], vec![100])
}

pub(super) fn test_pubkey(label: &str) -> [u8; 32] {
    *sha(&format!("pubkey:{label}")).as_bytes()
}

pub(super) fn b64u_encode_64(bytes: &[u8; 64]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(86);
    for g in bytes.chunks_exact(3) {
        for idx in [
            g[0] >> 2,
            ((g[0] & 0x03) << 4) | (g[1] >> 4),
            ((g[1] & 0x0f) << 2) | (g[2] >> 6),
            g[2] & 0x3f,
        ] {
            out.push(char::from(ALPHABET[usize::from(idx)]));
        }
    }
    let last = bytes[63];
    out.push(char::from(ALPHABET[usize::from(last >> 2)]));
    out.push(char::from(ALPHABET[usize::from((last & 0x03) << 4)]));
    out
}

pub(super) fn keyed_tag(pubkey: &[u8; 32], message: &[u8]) -> [u8; 64] {
    let mut pre = Vec::with_capacity(32 + message.len());
    pre.extend_from_slice(pubkey);
    pre.extend_from_slice(message);
    let h1 = Sha256::of(&pre);
    let mut second = [0u8; 64];
    second[..32].copy_from_slice(h1.as_bytes());
    second[32..].copy_from_slice(pubkey);
    let h2 = Sha256::of(&second);
    let mut sig = [0u8; 64];
    sig[..32].copy_from_slice(h1.as_bytes());
    sig[32..].copy_from_slice(h2.as_bytes());
    sig
}

pub(super) fn test_verify_sig(pubkey: &[u8; 32], message: &[u8], sig: &[u8]) -> bool {
    sig == keyed_tag(pubkey, message)
}

fn sign_bytes(pubkey_label: &str, bytes: &[u8]) -> Text<128> {
    text(&b64u_encode_64(&keyed_tag(
        &test_pubkey(pubkey_label),
        bytes,
    )))
}

pub(super) fn sign_statement(pubkey_label: &str, statement: &AttestationStatement) -> Text<128> {
    sign_bytes(
        pubkey_label,
        &attestation_statement_bytes(statement).expect("statement bytes"),
    )
}

fn sign_review_statement(pubkey_label: &str, statement: &ReviewAttestationStatement) -> Text<128> {
    sign_bytes(
        pubkey_label,
        &review_attestation_statement_bytes(statement).expect("review statement bytes"),
    )
}

fn default_trust() -> TrustPolicy {
    let mut trust = TrustPolicy::default();
    trust.insert_gate_key("gate-n252", test_pubkey("gate-n252"));
    for tag in [
        "leaf-101",
        "c1",
        "c2",
        "c3",
        "1",
        "2",
        "scope",
        "401",
        "600",
        "600-clean",
        "m0",
        "m1",
        "mode-0",
        "wave-0",
        "wave-1",
        "honest-c3",
        "mixed-gate",
        "eq-1",
        "bin-1",
    ] {
        trust.insert_gate_verifier_digest("gate-n252", sha(&format!("verifier:{tag}")));
    }
    for r in [
        "codex-reviewer",
        "independent-reviewer",
        "independent-human",
    ] {
        trust.insert_review_key(r, test_pubkey(r));
    }
    for p in ["worker-alpha", "author-agent", "worker-cli"] {
        trust.insert_producer_key(p, test_pubkey(p));
    }
    trust
}

fn make_contract(
    task: i64,
    base: BaseRef,
    goal: &str,
    leases: BTreeSet<FileLockLease>,
    invariants: BTreeSet<Invariant>,
    acceptance: Vec<Acceptance>,
) -> TaskContract {
    TaskContract {
        task,
        revision: 1,
        mission: 11,
        source: text("spawn"),
        base,
        goal: text(goal),
        non_goals: vec![text("no unrelated edits")],
        leases,
        invariants,
        acceptance: NonEmpty::new(acceptance).expect("non-empty acceptance"),
        context: ContextRef {
            bundle: sha("bundle mission 11"),
            through_event: 42,
        },
        split_from: None,
    }
}

fn scoped_contract(task: i64, base: BaseRef, lease_path: LeasePath) -> TaskContract {
    make_contract(
        task,
        base,
        &format!("Scoped task {task}"),
        BTreeSet::from([lease(lease_path, LeaseMode::Exclusive)]),
        full_invariants(),
        check_acc("tests"),
    )
}

fn with_split_ref(
    mut contract: TaskContract,
    parent_contract: Sha256,
    parent_depth: u8,
    parent_budget: u64,
    allocated_budget: u64,
) -> TaskContract {
    contract.split_from = Some(ContractSplitRef {
        parent_contract,
        parent_depth,
        parent_budget,
        allocated_budget,
    });
    contract
}

struct SealParams<'a> {
    contract: TaskContract,
    result: BaseRef,
    result_merge: ResultMerge,
    producer: &'a str,
    merkle_changes: Vec<MerkleFileChange>,
    sources: Vec<ProductionSource>,
}

impl<'a> SealParams<'a> {
    fn from_link(link: &'a ChainLink, result_merge: ResultMerge) -> Self {
        Self {
            contract: link.contract.clone(),
            result: link.result.clone(),
            result_merge,
            producer: link.producer.as_str(),
            merkle_changes: link.merkle_changes.clone(),
            sources: link.touched_production_sources.clone(),
        }
    }

    fn code(
        contract: TaskContract,
        result: BaseRef,
        result_merge: ResultMerge,
        producer: &'a str,
        rel: &str,
        code: &str,
    ) -> Self {
        let merkle_changes = vec![modified_change(rel, code)];
        let sources = sources_for_changes(&merkle_changes, code);
        Self {
            contract,
            result,
            result_merge,
            producer,
            merkle_changes,
            sources,
        }
    }
}

fn sources_for_changes(changes: &[MerkleFileChange], content: &str) -> Vec<ProductionSource> {
    changes
        .iter()
        .filter_map(|ch| match ch {
            MerkleFileChange::Added { path, .. }
            | MerkleFileChange::Modified { path, .. }
            | MerkleFileChange::ModeChanged { path, .. }
                if !is_documentation_path(path) =>
            {
                Some(ProductionSource {
                    path: path.clone(),
                    content: content.to_string(),
                })
            }
            _ => None,
        })
        .collect()
}

fn modified_change(rel: &str, content: &str) -> MerkleFileChange {
    MerkleFileChange::Modified {
        path: path(rel),
        base_blob: sha(&format!("base:{rel}")),
        result_blob: Sha256::of(content.as_bytes()),
    }
}

fn make_handoff(
    params: &SealParams<'_>,
    contract_digest: Sha256,
    summary: &str,
    with_artifact: bool,
) -> (HandoffPacket, Sha256) {
    let handoff_commit = match &params.result_merge {
        ResultMerge::Direct {} | ResultMerge::Rebased { .. } => params.result.commit.clone(),
        ResultMerge::Merged(m) => m.handoff_commit.clone(),
    };
    let touched: BTreeSet<RepoPath> = params
        .merkle_changes
        .iter()
        .map(|c| c.path().clone())
        .collect();
    let artifacts = if with_artifact {
        let first = touched
            .iter()
            .next()
            .cloned()
            .unwrap_or_else(|| path(CHAIN_RS));
        vec![Artifact {
            blob: sha(&format!("blob:{first}")),
            path: first,
        }]
    } else {
        Vec::new()
    };
    let handoff = HandoffPacket {
        task: params.contract.task,
        contract: contract_digest,
        commit: handoff_commit,
        outcome: Outcome::Done {},
        summary: text(summary),
        facts: Vec::new(),
        artifacts,
        touched,
        open: Vec::new(),
    };
    let digest = handoff.digest().expect("handoff digest");
    (handoff, digest)
}

fn make_stmt(
    params: &SealParams<'_>,
    contract: Sha256,
    handoff: Sha256,
    signer: &str,
    kind: AttestationKind,
) -> AttestationStatement {
    AttestationStatement {
        contract,
        handoff,
        producer: text(params.producer),
        result: params.result.clone(),
        result_merge: params.result_merge.clone(),
        acceptance: params.contract.acceptance.clone(),
        merkle_changes_digest: merkle_changes_digest(&params.merkle_changes),
        signer: text(signer),
        kind,
    }
}

fn seal_with_gate(params: SealParams<'_>, verifier: &str, tag: &str) -> ChainLink {
    let contract_digest = params.contract.digest().expect("contract digest");
    let (handoff, handoff_digest) =
        make_handoff(&params, contract_digest, "completed scoped slice", true);
    let (verifier_digest, evidence_digest) = (
        sha(&format!("verifier:{tag}")),
        sha(&format!("evidence:{tag}")),
    );
    let stmt = make_stmt(
        &params,
        contract_digest,
        handoff_digest,
        verifier,
        AttestationKind::Gate {
            verifier_digest,
            evidence_digest,
        },
    );
    let attestation = ChainAttestation::Gate {
        verifier: text(verifier),
        verifier_digest,
        evidence_digest,
        signature: sign_statement(verifier, &stmt),
    };
    finalize_link(params, handoff, handoff_digest, attestation)
}

fn seal_with_review(
    params: SealParams<'_>,
    reviewer: &str,
    key_label: &str,
    tag: &str,
) -> ChainLink {
    let contract_digest = params.contract.digest().expect("contract digest");
    let (handoff, handoff_digest) =
        make_handoff(&params, contract_digest, "completed review slice", false);
    let evidence_digest = sha(&format!("review:{tag}"));
    let stmt = make_stmt(
        &params,
        contract_digest,
        handoff_digest,
        reviewer,
        AttestationKind::Review { evidence_digest },
    );
    let attestation = ChainAttestation::Review {
        reviewer: text(reviewer),
        evidence_digest,
        signature: sign_statement(key_label, &stmt),
    };
    finalize_link(params, handoff, handoff_digest, attestation)
}

fn seal_with_gate_and_review(
    params: SealParams<'_>,
    verifier: &str,
    reviewer: &str,
    reviewer_key_label: &str,
    tag: &str,
) -> ChainLink {
    let contract_digest = params.contract.digest().expect("contract digest");
    let (handoff, handoff_digest) =
        make_handoff(&params, contract_digest, "completed mixed slice", false);
    let handoff_ref = match &params.result_merge {
        ResultMerge::Merged(m) => BaseRef {
            commit: m.handoff_commit.clone(),
            snapshot: m.handoff_snapshot,
        },
        ResultMerge::Direct {} | ResultMerge::Rebased { .. } => params.result.clone(),
    };
    let (verifier_digest, gate_evidence_digest, review_evidence_digest) = (
        sha(&format!("verifier:{tag}")),
        sha(&format!("evidence:{tag}")),
        sha(&format!("review:{tag}")),
    );
    let gate_stmt = make_stmt(
        &params,
        contract_digest,
        handoff_digest,
        verifier,
        AttestationKind::Gate {
            verifier_digest,
            evidence_digest: gate_evidence_digest,
        },
    );
    let rev_stmt = ReviewAttestationStatement {
        contract: contract_digest,
        handoff: handoff_digest,
        producer: text(params.producer),
        handoff_ref,
        acceptance: params.contract.acceptance.clone(),
        reviewer: text(reviewer),
        evidence_digest: review_evidence_digest,
    };
    let attestation = ChainAttestation::GateAndReview {
        verifier: text(verifier),
        verifier_digest,
        gate_evidence_digest,
        gate_signature: sign_statement(verifier, &gate_stmt),
        reviewer: text(reviewer),
        review_evidence_digest,
        review_signature: sign_review_statement(reviewer_key_label, &rev_stmt),
    };
    finalize_link(params, handoff, handoff_digest, attestation)
}

fn proof_of(link: &ChainLink) -> Sha256 {
    let contract = link.contract.digest().expect("c");
    let handoff = link.handoff.digest().expect("h");
    compute_proof_digest(&ProofInputs {
        contract: &contract,
        handoff: &handoff,
        result: &link.result,
        result_merge: &link.result_merge,
        producer: &link.producer,
        attestation: &link.attestation,
        merkle_changes: &link.merkle_changes,
        sources: &link.touched_production_sources,
    })
    .expect("proof")
}

fn finalize_link(
    params: SealParams<'_>,
    handoff: HandoffPacket,
    handoff_digest: Sha256,
    attestation: ChainAttestation,
) -> ChainLink {
    let contract_digest = params.contract.digest().expect("contract digest");
    let producer = text(params.producer);
    let proof = compute_proof_digest(&ProofInputs {
        contract: &contract_digest,
        handoff: &handoff_digest,
        result: &params.result,
        result_merge: &params.result_merge,
        producer: &producer,
        attestation: &attestation,
        merkle_changes: &params.merkle_changes,
        sources: &params.sources,
    })
    .expect("proof digest");
    ChainLink {
        contract: params.contract,
        handoff,
        result: params.result,
        result_merge: params.result_merge,
        producer,
        attestation,
        proof,
        merkle_changes: params.merkle_changes,
        touched_production_sources: params.sources,
    }
}

fn reseal_existing_link(mut link: ChainLink, attestation: ChainAttestation) -> ChainLink {
    link.attestation = attestation;
    link.proof = proof_of(&link);
    link
}

fn single_leaf_bundle() -> ChainBundle {
    let anchor = base_ref("0000000000000000000000000000000000000001", "snap-0");
    let result = base_ref("0000000000000000000000000000000000000002", "snap-1");
    let contract = make_contract(
        101,
        anchor.clone(),
        "Add stateless verify-chain pure check",
        file_lease(CHAIN_RS),
        full_invariants(),
        vec![Acceptance::Test {
            name: text("coord::tests::chain"),
        }],
    );
    let link = seal_with_gate(
        SealParams::code(
            contract,
            result,
            ResultMerge::Direct {},
            "worker-alpha",
            CHAIN_RS,
            SAMPLE_PROD_CODE,
        ),
        "gate-n252",
        "leaf-101",
    );
    let mut b = bundle_of(anchor, vec![link]);
    b.protected_paths = vec![path(GATE_SH), path("rsi/scenarios/protected")];
    b
}

#[test]
fn valid_single_leaf_and_split_chain_verify_and_are_idempotent() {
    let trust = default_trust();
    let leaf = single_leaf_bundle();
    let r1 = verify_chain(&leaf, &trust, test_verify_sig).expect("single leaf verifies");
    let r2 = verify_chain(&leaf, &trust, test_verify_sig).expect("repeated check is idempotent");
    assert_eq!(r1, r2);
    assert_eq!(r1.link_count, 1);

    let anchor_rev = base_ref("1111111111111111111111111111111111111111", "rev-0");
    let res_rev = base_ref("2222222222222222222222222222222222222222", "rev-1");
    let doc_path = "docs/provenance.md";
    let rev_bundle = bundle_of(
        anchor_rev.clone(),
        vec![seal_with_review(
            SealParams {
                contract: make_contract(
                    102,
                    anchor_rev,
                    "Document chain invariants",
                    file_lease(doc_path),
                    full_invariants(),
                    vec![Acceptance::Review {}],
                ),
                result: res_rev,
                result_merge: ResultMerge::Direct {},
                producer: "author-agent",
                merkle_changes: vec![MerkleFileChange::Added {
                    path: path(doc_path),
                    result_blob: sha("doc"),
                }],
                sources: Vec::new(),
            },
            "codex-reviewer",
            "codex-reviewer",
            "102",
        )],
    );
    assert!(verify_chain(&rev_bundle, &trust, test_verify_sig).is_ok());

    let (split_bundle, expected_head) = build_three_child_split_bundle();
    let receipt_a =
        verify_chain(&split_bundle, &trust, test_verify_sig).expect("3-child split verifies");
    let receipt_b =
        verify_chain(&split_bundle, &trust, test_verify_sig).expect("repeated split matches");
    assert_eq!(receipt_a, receipt_b);
    assert_eq!(receipt_a.link_count, 3);
    assert_eq!(receipt_a.head, expected_head);
}

fn sealed_split_link(
    contract: TaskContract,
    result: BaseRef,
    rel: &str,
    producer: &str,
    tag: &str,
) -> ChainLink {
    seal_with_gate(
        SealParams::code(
            contract,
            result,
            ResultMerge::Direct {},
            producer,
            rel,
            SAMPLE_PROD_CODE,
        ),
        "gate-n252",
        tag,
    )
}

fn split_child_contract(
    task: i64,
    base: BaseRef,
    goal: &str,
    lease_item: FileLockLease,
    accept: Acceptance,
    parent_digest: Sha256,
    allocated_budget: u64,
) -> TaskContract {
    with_split_ref(
        make_contract(
            task,
            base,
            goal,
            BTreeSet::from([lease_item]),
            full_invariants(),
            vec![accept],
        ),
        parent_digest,
        0,
        100,
        allocated_budget,
    )
}

fn build_three_child_split_bundle() -> (ChainBundle, BaseRef) {
    let [s0, s1, s2, s3] = ["aa", "bb", "cc", "dd"]
        .into_iter()
        .enumerate()
        .map(|(i, p)| base_ref(&p.repeat(20), &format!("s{i}")))
        .collect::<Vec<_>>()
        .try_into()
        .expect("4 refs");
    let parent = make_contract(
        200,
        s0.clone(),
        "Implement verify-chain end to end",
        dir_lease("crates/spawn-core/src/coord"),
        full_invariants(),
        vec![Acceptance::Scenario {
            name: text("check-tests"),
        }],
    );
    let parent_digest = parent.digest().expect("parent digest");
    let c3_path = "crates/spawn-core/src/coord/tests/chain.rs";
    let child1 = split_child_contract(
        201,
        s0.clone(),
        "Core verifier",
        lease(LeasePath::File(path(CHAIN_RS)), LeaseMode::Exclusive),
        Acceptance::Check {
            name: text("clippy"),
        },
        parent_digest,
        40,
    );
    let child2 = split_child_contract(
        202,
        s1.clone(),
        "Wire exports",
        lease(LeasePath::File(path(MOD_RS)), LeaseMode::Exclusive),
        Acceptance::Check {
            name: text("clippy"),
        },
        parent_digest,
        30,
    );
    let child3 = split_child_contract(
        203,
        s2.clone(),
        "Unit tests",
        lease(
            LeasePath::Dir(path("crates/spawn-core/src/coord/tests")),
            LeaseMode::Exclusive,
        ),
        Acceptance::Test {
            name: text("coord::tests::chain"),
        },
        parent_digest,
        30,
    );
    let child_digests = vec![
        child1.digest().expect("c1"),
        child2.digest().expect("c2"),
        child3.digest().expect("c3"),
    ];
    let mut bundle = bundle_of(
        s0,
        vec![
            sealed_split_link(child1, s1, CHAIN_RS, "resident-a", "c1"),
            sealed_split_link(child2, s2, MOD_RS, "ephemeral-b", "c2"),
            sealed_split_link(child3, s3.clone(), c3_path, "resident-c", "c3"),
        ],
    );
    bundle.parent_contracts = vec![parent];
    bundle.splits = vec![split_edge(
        parent_digest,
        0,
        100,
        child_digests,
        vec![40, 30, 30],
    )];
    bundle.protected_paths = vec![path(GATE_SH)];
    (bundle, s3)
}

#[test]
fn adversarial_1_broken_chain_and_skipped_base_refused() {
    let trust = default_trust();
    let s0 = base_ref("0000000000000000000000000000000000000001", "s0");
    let s1 = base_ref("0000000000000000000000000000000000000002", "s1");
    let s2 = base_ref("0000000000000000000000000000000000000003", "s2");
    let broken = bundle_of(
        s0.clone(),
        vec![
            sealed_split_link(
                scoped_contract(1, s0.clone(), LeasePath::File(path(CHAIN_RS))),
                s1.clone(),
                CHAIN_RS,
                "w1",
                "1",
            ),
            sealed_split_link(
                scoped_contract(2, s0.clone(), LeasePath::File(path(MOD_RS))),
                s2,
                MOD_RS,
                "w2",
                "2",
            ),
        ],
    );
    let violations =
        verify_chain(&broken, &trust, test_verify_sig).expect_err("broken chain fails");
    assert!(violations.contains(&ChainViolation::BrokenChainLink {
        index: 1,
        expected_base: s1,
        actual_base: s0,
    }));

    let mut bad_anchor = single_leaf_bundle();
    let expected = base_ref("ffffffffffffffffffffffffffffffffffffffff", "wrong");
    let actual = bad_anchor.anchor.clone();
    bad_anchor.anchor = expected.clone();
    let anchor_violations =
        verify_chain(&bad_anchor, &trust, test_verify_sig).expect_err("anchor mismatch fails");
    assert!(anchor_violations.contains(&ChainViolation::AnchorMismatch { expected, actual }));
}

fn assert_fanout_and_depth_refused(trust: &TrustPolicy) {
    let mut s = single_leaf_bundle();
    let parent = scoped_contract(
        300,
        s.anchor.clone(),
        LeasePath::Dir(path("crates/spawn-core/src")),
    );
    let parent_digest = parent.digest().expect("parent");
    let children: Vec<_> = (0..=MAX_CHILDREN_PER_SPLIT)
        .map(|i| {
            let id = 301 + i64::try_from(i).expect("small index");
            let file = LeasePath::File(path(&format!("crates/spawn-core/src/f_{i}.rs")));
            scoped_contract(id, s.anchor.clone(), file)
        })
        .collect();
    let child_digests = children
        .iter()
        .map(|c| c.digest().expect("child"))
        .collect();
    s.parent_contracts.push(parent);
    s.parent_contracts.extend(children);
    s.splits
        .push(split_edge(parent_digest, 2, 50, child_digests, vec![10; 5]));
    let fanout_errs = verify_chain(&s, trust, test_verify_sig).expect_err("fan-out > 4 must fail");
    assert!(fanout_errs.contains(&ChainViolation::FanOutOutOfRange {
        parent: parent_digest,
        count: 5,
        min: 1,
        max: 4,
    }));
    assert!(fanout_errs.contains(&ChainViolation::DepthLimitExceeded {
        parent: parent_digest,
        parent_depth: 2,
        max_depth: 2,
    }));
}

#[test]
fn adversarial_2_fanout_scope_and_sibling_conflicts_refused() {
    let trust = default_trust();
    assert_fanout_and_depth_refused(&trust);

    let anchor = base_ref("0000000000000000000000000000000000000010", "a");
    let res = base_ref("0000000000000000000000000000000000000011", "b");
    let changes = vec![
        modified_change(CHAIN_RS, SAMPLE_PROD_CODE),
        modified_change(GATE_SH, "echo gate\n"),
    ];
    let mut sources = sources_for_changes(&[changes[0].clone()], SAMPLE_PROD_CODE);
    sources.push(ProductionSource {
        path: path(GATE_SH),
        content: "echo gate\n".to_string(),
    });
    let mut out_of_scope = bundle_of(
        anchor.clone(),
        vec![seal_with_gate(
            SealParams {
                contract: scoped_contract(310, anchor, LeasePath::File(path(CHAIN_RS))),
                result: res,
                result_merge: ResultMerge::Direct {},
                producer: "worker",
                merkle_changes: changes,
                sources,
            },
            "gate-n252",
            "scope",
        )],
    );
    out_of_scope.protected_paths = vec![path(GATE_SH)];
    let scope_errs =
        verify_chain(&out_of_scope, &trust, test_verify_sig).expect_err("out-of-scope must fail");
    assert!(scope_errs.contains(&ChainViolation::TouchedOutsideScope {
        index: 0,
        path: path(GATE_SH)
    }));
    assert!(scope_errs.contains(&ChainViolation::ProtectedPathTouched {
        index: 0,
        path: path(GATE_SH)
    }));

    let mut conflict = single_leaf_bundle();
    let root = scoped_contract(
        320,
        conflict.anchor.clone(),
        LeasePath::Dir(path("crates/spawn-core/src")),
    );
    let shared_sib = |id, name| {
        make_contract(
            id,
            conflict.anchor.clone(),
            name,
            BTreeSet::from([lease(LeasePath::File(path(CHAIN_RS)), LeaseMode::Shared)]),
            full_invariants(),
            check_acc("tests"),
        )
    };
    let (sib_a, sib_b) = (shared_sib(321, "Sib A"), shared_sib(322, "Sib B"));
    let (root_d, d_a, d_b) = (
        root.digest().expect("root"),
        sib_a.digest().expect("a"),
        sib_b.digest().expect("b"),
    );
    conflict.parent_contracts = vec![root, sib_a, sib_b];
    conflict.splits = vec![split_edge(root_d, 0, 20, vec![d_a, d_b], vec![10, 10])];
    let sib_errs = verify_chain(&conflict, &trust, test_verify_sig)
        .expect_err("shared overlapping siblings must fail");
    assert!(sib_errs.contains(&ChainViolation::SiblingLeaseConflict {
        parent: root_d,
        left_child: d_a,
        right_child: d_b,
    }));
}

#[test]
fn adversarial_3_child_drops_parent_invariant_refused() {
    let trust = default_trust();
    let anchor = base_ref("0000000000000000000000000000000000000020", "a");
    let res = base_ref("0000000000000000000000000000000000000021", "b");
    let parent = scoped_contract(
        400,
        anchor.clone(),
        LeasePath::Dir(path("crates/spawn-core/src/coord")),
    );
    let parent_d = parent.digest().expect("parent");
    let mut weakened = full_invariants();
    weakened.remove(&(Invariant::NoBuildTimeCode {}));
    let child = make_contract(
        401,
        anchor.clone(),
        "Child drops NoBuildTimeCode",
        file_lease(CHAIN_RS),
        weakened,
        check_acc("tests"),
    );
    let child_d = child.digest().expect("child");
    let mut bundle = bundle_of(
        anchor,
        vec![sealed_split_link(child, res, CHAIN_RS, "worker", "401")],
    );
    bundle.parent_contracts = vec![parent];
    bundle.splits = vec![split_edge(parent_d, 0, 10, vec![child_d], vec![10])];
    let errs =
        verify_chain(&bundle, &trust, test_verify_sig).expect_err("dropped invariant must fail");
    assert!(errs.contains(&ChainViolation::InvariantWeakened {
        parent: parent_d,
        child: child_d,
        missing: Invariant::NoBuildTimeCode {},
    }));
}

#[test]
fn adversarial_4_self_verification_unverified_and_ungated_refused() {
    let trust = default_trust();
    let base = single_leaf_bundle();
    let link0 = &base.links[0];

    let unv_errs = verify_chain(
        &with_link(
            &base,
            reseal_existing_link(link0.clone(), ChainAttestation::Unverified {}),
        ),
        &trust,
        test_verify_sig,
    )
    .expect_err("Unverified must fail");
    assert!(unv_errs.contains(&ChainViolation::MissingIndependentVerification { index: 0 }));

    let self_link = seal_with_review(
        SealParams::from_link(link0, ResultMerge::Direct {}),
        link0.producer.as_str(),
        link0.producer.as_str(),
        "self",
    );
    let self_errs = verify_chain(&with_link(&base, self_link), &trust, test_verify_sig)
        .expect_err("self verification must fail");
    assert!(self_errs.contains(&ChainViolation::SelfVerification {
        index: 0,
        producer: link0.producer.clone(),
    }));
    assert!(self_errs.contains(&ChainViolation::MachineAcceptanceNotGated { index: 0 }));

    let review_link = seal_with_review(
        SealParams::from_link(link0, ResultMerge::Direct {}),
        "independent-human",
        "independent-human",
        "lgtm",
    );
    let ungated_errs = verify_chain(&with_link(&base, review_link), &trust, test_verify_sig)
        .expect_err("review-only for Test must fail");
    assert!(ungated_errs.contains(&ChainViolation::MachineAcceptanceNotGated { index: 0 }));
}

#[test]
fn adversarial_5_mutated_spec_reusing_old_proof_refused() {
    let trust = default_trust();
    let original = single_leaf_bundle();
    let orig = &original.links[0];
    let old_contract_digest = orig.contract.digest().expect("old digest");
    let old_proof = orig.proof;

    let mut mutated_link = orig.clone();
    mutated_link.contract.goal = text("Silently widened goal reusing old proof");
    let new_contract_digest = mutated_link.contract.digest().expect("new digest");
    let expected_new_proof = proof_of(&mutated_link);

    let errs = verify_chain(&with_link(&original, mutated_link), &trust, test_verify_sig)
        .expect_err("mutated spec with old proof must fail");
    assert!(errs.contains(&ChainViolation::ContractDigestMismatch {
        index: 0,
        expected: new_contract_digest,
        actual: old_contract_digest,
    }));
    assert!(errs.contains(&ChainViolation::ProofDigestMismatch {
        index: 0,
        expected: expected_new_proof,
        actual: old_proof,
    }));
}

#[test]
fn adversarial_6_production_test_env_var_refused_while_test_code_allowed() {
    let trust = default_trust();
    let anchor = base_ref("0000000000000000000000000000000000000030", "a");
    let res = base_ref("0000000000000000000000000000000000000031", "b");
    let prod_file = "crates/spawn-cli/src/integrate.rs";
    let contract = scoped_contract(600, anchor.clone(), LeasePath::File(path(prod_file)));
    let bad_src = "pub fn run() { if let Ok(_) = std::env::var(\"SPAWN_GATE_TEST_PG_FAIL\") {} }\n";
    let bad_bundle = bundle_of(
        anchor.clone(),
        vec![seal_with_gate(
            SealParams::code(
                contract.clone(),
                res.clone(),
                ResultMerge::Direct {},
                "worker",
                prod_file,
                bad_src,
            ),
            "gate-n252",
            "600",
        )],
    );
    let errs =
        verify_chain(&bad_bundle, &trust, test_verify_sig).expect_err("test env in prod must fail");
    assert!(errs.contains(&ChainViolation::TestEnvInProduction {
        index: 0,
        path: path(prod_file),
        variable: "SPAWN_GATE_TEST_PG_FAIL".to_string(),
    }));

    let safe_cfg_test = "pub fn run() -> bool { true }\n\
// comment naming SPAWN_GATE_TEST_PG_FAIL is ignored\n\
#[cfg(test)]\n\
mod tests {\n\
    const KEY: &str = \"SPAWN_GATE_TEST_PG_FAIL\";\n\
    fn braces_in_str() { let _ = \"}\"; }\n\
}\n";
    assert_eq!(
        find_test_env_in_production(&path(prod_file), safe_cfg_test),
        None
    );
    assert_eq!(
        find_test_env_in_production(
            &path("crates/spawn-cli/src/coord_cli/tests.rs"),
            "#![cfg(test)]\nconst K: &str = \"SPAWN_GATE_TEST_PG_FAIL\";\n"
        ),
        None
    );
    assert_eq!(
        find_test_env_in_production(
            &path("crates/spawn-cli/src/coord_cli/fake_tests.rs"),
            "pub const K: &str = \"SPAWN_GATE_TEST_PG_FAIL\";\n"
        )
        .as_deref(),
        Some("SPAWN_GATE_TEST_PG_FAIL")
    );

    let clean_bundle = bundle_of(
        anchor,
        vec![seal_with_gate(
            SealParams::code(
                contract,
                res,
                ResultMerge::Direct {},
                "worker",
                prod_file,
                safe_cfg_test,
            ),
            "gate-n252",
            "600-clean",
        )],
    );
    assert!(verify_chain(&clean_bundle, &trust, test_verify_sig).is_ok());
}

#[test]
fn split_graph_integrity_refuses_cycles_multi_parent_dup_edges_budgets_and_depth_lies() {
    assert_split_cycle_and_self_loop_refused();
    assert_shared_child_and_duplicate_parent_refused();
    assert_depth_lie_refused_while_two_level_tree_passes();
    assert_split_budgets_enforced();
}

fn assert_split_cycle_and_self_loop_refused() {
    let trust = default_trust();
    let mut bundle = single_leaf_bundle();
    let p = scoped_contract(
        701,
        bundle.anchor.clone(),
        LeasePath::Dir(path("crates/spawn-core/src")),
    );
    let c = scoped_contract(
        702,
        bundle.anchor.clone(),
        LeasePath::Dir(path("crates/spawn-core/src")),
    );
    let (p_d, c_d) = (p.digest().expect("p"), c.digest().expect("c"));
    bundle.parent_contracts = vec![p, c];
    bundle.splits = vec![
        split_edge(p_d, 0, 10, vec![c_d], vec![10]),
        split_edge(c_d, 1, 10, vec![p_d], vec![10]),
    ];
    let cycle_errs =
        verify_chain(&bundle, &trust, test_verify_sig).expect_err("2-node split cycle fails");
    assert!(
        cycle_errs
            .iter()
            .any(|e| matches!(e, ChainViolation::SplitCycle { .. }))
    );

    bundle.splits = vec![split_edge(p_d, 0, 10, vec![p_d], vec![10])];
    let self_errs = verify_chain(&bundle, &trust, test_verify_sig).expect_err("self-loop fails");
    assert!(self_errs.contains(&ChainViolation::SplitCycle { contract: p_d }));
}

fn assert_shared_child_and_duplicate_parent_refused() {
    let trust = default_trust();
    let base_leaf = single_leaf_bundle();
    let p1 = scoped_contract(
        710,
        base_leaf.anchor.clone(),
        LeasePath::Dir(path("crates/spawn-core/src")),
    );
    let p2 = scoped_contract(
        711,
        base_leaf.anchor.clone(),
        LeasePath::Dir(path("crates/spawn-core/src/coord")),
    );
    let (p1_d, p2_d, c_d) = (
        p1.digest().expect("p1"),
        p2.digest().expect("p2"),
        base_leaf.links[0].contract.digest().expect("c"),
    );

    let shared_child = ChainBundle {
        parent_contracts: vec![p1.clone(), p2],
        splits: vec![
            split_edge(p1_d, 0, 10, vec![c_d], vec![10]),
            split_edge(p2_d, 0, 10, vec![c_d], vec![10]),
        ],
        ..base_leaf.clone()
    };
    let shared_errs =
        verify_chain(&shared_child, &trust, test_verify_sig).expect_err("shared child fails");
    assert!(
        shared_errs.contains(&ChainViolation::SplitChildMultipleParents {
            child: c_d,
            first_parent: p1_d,
            second_parent: p2_d,
        })
    );

    let children: Vec<_> = (0_i64..6)
        .map(|idx| {
            scoped_contract(
                720 + idx,
                base_leaf.anchor.clone(),
                LeasePath::File(path(&format!("crates/spawn-core/src/part_{idx}.rs"))),
            )
        })
        .collect();
    let digests: Vec<_> = children
        .iter()
        .map(|c| c.digest().expect("child"))
        .collect();
    let mut parents = vec![p1];
    parents.extend(children);
    let dup_parent = ChainBundle {
        parent_contracts: parents,
        splits: vec![
            split_edge(p1_d, 0, 30, digests[..3].to_vec(), vec![10, 10, 10]),
            split_edge(p1_d, 0, 30, digests[3..].to_vec(), vec![10, 10, 10]),
        ],
        ..base_leaf
    };
    let dup_errs =
        verify_chain(&dup_parent, &trust, test_verify_sig).expect_err("dup parent fails");
    assert!(dup_errs.contains(&ChainViolation::DuplicateSplitParent { parent: p1_d }));
}

fn assert_depth_lie_refused_while_two_level_tree_passes() {
    let trust = default_trust();
    let base_leaf = single_leaf_bundle();
    let anchor = base_leaf.anchor.clone();
    let p0 = scoped_contract(
        730,
        anchor.clone(),
        LeasePath::Dir(path("crates/spawn-core")),
    );
    let c1 = scoped_contract(
        731,
        anchor.clone(),
        LeasePath::Dir(path("crates/spawn-core/src")),
    );
    let c2 = scoped_contract(
        732,
        anchor,
        LeasePath::Dir(path("crates/spawn-core/src/coord")),
    );
    let c3 = base_leaf.links[0].contract.clone();
    let (p0_d, c1_d, c2_d, c3_d) = (
        p0.digest().expect("p0"),
        c1.digest().expect("c1"),
        c2.digest().expect("c2"),
        c3.digest().expect("c3"),
    );

    let dishonest = ChainBundle {
        parent_contracts: vec![p0.clone(), c1.clone(), c2],
        splits: vec![
            single_child_split(p0_d, 0, c1_d),
            single_child_split(c1_d, 0, c2_d),
            single_child_split(c2_d, 0, c3_d),
        ],
        ..base_leaf.clone()
    };
    let errs =
        verify_chain(&dishonest, &trust, test_verify_sig).expect_err("dishonest depth fails");
    assert!(errs.contains(&ChainViolation::SplitDepthMismatch {
        parent: c1_d,
        declared_depth: 0,
        derived_depth: 1,
    }));
    assert!(errs.contains(&ChainViolation::DepthLimitExceeded {
        parent: c2_d,
        parent_depth: 2,
        max_depth: 2,
    }));

    let honest_c1 = with_split_ref(c1, p0_d, 0, 100, 100);
    let honest_c1_d = honest_c1.digest().expect("honest c1");
    let honest_c3 = with_split_ref(c3, honest_c1_d, 1, 100, 100);
    let honest_c3_d = honest_c3.digest().expect("honest c3");
    let mut params = SealParams::from_link(&base_leaf.links[0], ResultMerge::Direct {});
    params.contract = honest_c3;
    let honest = ChainBundle {
        links: NonEmpty::new(vec![seal_with_gate(params, "gate-n252", "honest-c3")]).expect("1"),
        parent_contracts: vec![p0, honest_c1],
        splits: vec![
            single_child_split(p0_d, 0, honest_c1_d),
            single_child_split(honest_c1_d, 1, honest_c3_d),
        ],
        ..base_leaf
    };
    assert!(verify_chain(&honest, &trust, test_verify_sig).is_ok());
}

fn assert_split_budgets_enforced() {
    let trust = default_trust();
    let base_leaf = single_leaf_bundle();
    let anchor = base_leaf.anchor.clone();
    let p0 = scoped_contract(
        740,
        anchor.clone(),
        LeasePath::Dir(path("crates/spawn-core")),
    );
    let c1 = scoped_contract(741, anchor, LeasePath::Dir(path("crates/spawn-core/src")));
    let (leaf_d, p0_d, c1_d) = (
        base_leaf.links[0].contract.digest().expect("leaf"),
        p0.digest().expect("p0"),
        c1.digest().expect("c1"),
    );

    let exceeded = ChainBundle {
        parent_contracts: vec![p0.clone(), c1.clone()],
        splits: vec![
            split_edge(p0_d, 0, 50, vec![c1_d], vec![20]),
            split_edge(c1_d, 1, 25, vec![leaf_d], vec![30]),
        ],
        ..base_leaf.clone()
    };
    let errs = verify_chain(&exceeded, &trust, test_verify_sig).expect_err("budget must fail");
    assert!(errs.contains(&ChainViolation::SplitBudgetExceeded {
        parent: c1_d,
        parent_budget: 25,
    }));
    assert!(errs.contains(&ChainViolation::SplitBudgetParentMismatch {
        parent: c1_d,
        declared_budget: 25,
        allocated_budget: 20,
    }));

    let overflow_zero = ChainBundle {
        parent_contracts: vec![p0, c1],
        splits: vec![split_edge(
            p0_d,
            0,
            u64::MAX,
            vec![c1_d, leaf_d],
            vec![u64::MAX, 1],
        )],
        ..base_leaf
    };
    let over_errs =
        verify_chain(&overflow_zero, &trust, test_verify_sig).expect_err("overflow must fail");
    assert!(over_errs.contains(&ChainViolation::SplitBudgetExceeded {
        parent: p0_d,
        parent_budget: u64::MAX,
    }));
}

#[test]
fn handoff_source_and_bundle_mutations_bind_proof_and_chain_digest() {
    let trust = default_trust();
    let base = single_leaf_bundle();
    let base_receipt = verify_chain(&base, &trust, test_verify_sig).expect("baseline valid");
    let orig = &base.links[0];

    let mut summary_tamper = orig.clone();
    summary_tamper.handoff.summary = text("TAMPERED summary reusing old proof");
    let summary_errs = verify_chain(&with_link(&base, summary_tamper), &trust, test_verify_sig)
        .expect_err("tampered handoff summary fails");
    assert!(
        summary_errs
            .iter()
            .any(|e| matches!(e, ChainViolation::ProofDigestMismatch { index: 0, .. }))
    );

    let mut src_tamper = orig.clone();
    src_tamper.touched_production_sources.clear();
    let src_errs = verify_chain(&with_link(&base, src_tamper), &trust, test_verify_sig)
        .expect_err("dropped touched source must fail");
    assert!(src_errs.contains(&ChainViolation::MissingProductionSource {
        index: 0,
        path: path(CHAIN_RS),
    }));

    let mut protected_mod = base;
    protected_mod.protected_paths.push(path("deploy/prod.sh"));
    let prot_receipt = verify_chain(&protected_mod, &trust, test_verify_sig).expect("valid");
    assert_ne!(prot_receipt.chain_digest, base_receipt.chain_digest);
}

#[test]
fn principal_identity_and_forged_key_checks() {
    let trust = default_trust();
    assert!(
        verify_test_review(
            &trust,
            "worker-cli",
            "independent-reviewer",
            "independent-reviewer"
        )
        .is_ok()
    );

    let untrusted = verify_test_review(&trust, "worker-cli", "rogue-signer", "rogue-signer")
        .expect_err("untrusted signer fails");
    assert!(
        untrusted.contains(&ChainViolation::UntrustedAttestationSigner {
            index: 0,
            role: PrincipalRole::Reviewer,
            identity: text("rogue-signer"),
        })
    );

    let bad_sig = verify_test_review(&trust, "worker-cli", "independent-reviewer", "wrong-key")
        .expect_err("bad signature fails");
    assert!(
        bad_sig.contains(&ChainViolation::InvalidAttestationSignature {
            index: 0,
            role: PrincipalRole::Reviewer,
            identity: text("independent-reviewer"),
        })
    );

    let mut key_alias_trust = trust;
    key_alias_trust.insert_review_key("alias-reviewer", test_pubkey("worker-cli"));
    let alias_errs = verify_test_review(
        &key_alias_trust,
        "worker-cli",
        "alias-reviewer",
        "worker-cli",
    )
    .expect_err("producer key under reviewer alias must fail");
    assert!(alias_errs.contains(&ChainViolation::SelfVerification {
        index: 0,
        producer: text("worker-cli"),
    }));
}

fn verify_test_review(
    trust: &TrustPolicy,
    producer: &str,
    reviewer: &str,
    key_label: &str,
) -> Result<ChainReceipt, Vec<ChainViolation>> {
    let anchor = base_ref("0000000000000000000000000000000000000040", "id-0");
    let res = base_ref("0000000000000000000000000000000000000041", "id-1");
    let doc = "docs/spec.md";
    let link = seal_with_review(
        SealParams {
            contract: make_contract(
                800,
                anchor.clone(),
                "Verify principal identity checks",
                file_lease(doc),
                full_invariants(),
                vec![Acceptance::Review {}],
            ),
            result: res,
            result_merge: ResultMerge::Direct {},
            producer,
            merkle_changes: vec![MerkleFileChange::Added {
                path: path(doc),
                result_blob: sha("doc"),
            }],
            sources: Vec::new(),
        },
        reviewer,
        key_label,
        "id",
    );
    verify_chain(&bundle_of(anchor, vec![link]), trust, test_verify_sig)
}

#[test]
fn merkle_deletions_protected_list_and_d6_merge_continuity() {
    let trust = default_trust();
    let s0 = base_ref("1000000000000000000000000000000000000000", "m-0");
    let s1 = base_ref("2000000000000000000000000000000000000000", "m-1");
    let s2 = base_ref("3000000000000000000000000000000000000000", "m-2");
    let handoff_c0 = commit("4000000000000000000000000000000000000000");
    let handoff_snap0 = sha("h-snap-0");

    let ch0 = vec![
        modified_change(CHAIN_RS, SAMPLE_PROD_CODE),
        MerkleFileChange::Deleted {
            path: path("crates/spawn-core/src/coord/old_dead.rs"),
            base_blob: sha("old"),
        },
    ];
    let l0 = seal_with_gate(
        SealParams {
            contract: scoped_contract(
                901,
                s0.clone(),
                LeasePath::Dir(path("crates/spawn-core/src/coord")),
            ),
            result: s1.clone(),
            result_merge: ResultMerge::Merged(MergeCandidateBinding {
                base_snapshot: s0.snapshot,
                judged_base: s0.clone(),
                handoff_commit: handoff_c0,
                handoff_snapshot: handoff_snap0,
                result_parents: NonEmpty::new(vec![s0.snapshot, handoff_snap0]).expect("parents"),
            }),
            producer: "worker-alpha",
            sources: sources_for_changes(&ch0, SAMPLE_PROD_CODE),
            merkle_changes: ch0,
        },
        "gate-n252",
        "m0",
    );
    let target1 = "docs/updated.md";
    let l1 = seal_with_gate(
        SealParams {
            contract: make_contract(
                902,
                s1,
                "Excepted docs path after D6 merge",
                file_lease(target1),
                full_invariants(),
                check_acc("docs"),
            ),
            result: s2,
            result_merge: ResultMerge::Direct {},
            producer: "worker-alpha",
            merkle_changes: vec![MerkleFileChange::Added {
                path: path(target1),
                result_blob: sha("doc"),
            }],
            sources: Vec::new(),
        },
        "gate-n252",
        "m1",
    );
    let receipt = verify_chain(&bundle_of(s0, vec![l0, l1]), &trust, test_verify_sig)
        .expect("D6 merge + proven deletion + !docs/ exception must verify");
    assert_eq!(receipt.link_count, 2);

    let mut missing_list = single_leaf_bundle();
    missing_list.protected_lists.clear();
    let list_errs = verify_chain(&missing_list, &trust, test_verify_sig)
        .expect_err("missing protected list must fail");
    assert!(list_errs.contains(&ChainViolation::MissingProtectedList {
        index: 0,
        list: protected_list_sha(),
    }));
}

#[test]
fn adr013_decoded_rust_escapes_and_serde_empty_struct_variants() {
    let rs = path("crates/spawn-core/src/lib.rs");
    for evasive in [
        "pub fn k() -> &'static str { \"SPAWN_GA\\x54E_\\u{54}EST_PG_FAIL\" }\n",
        "pub fn k() -> &'static str { \"SPAWN_GATE_\\\n    TEST_PG_FAIL\" }\n",
        "pub static K: &[u8] = b\"SPAWN_GA\\x54E_TEST_PG_FAIL\";\n",
        "pub static K: &core::ffi::CStr = c\"SPAWN_GA\\x54E_\\u{54}EST_PG_FAIL\";\n",
    ] {
        assert_eq!(
            find_test_env_in_production(&rs, evasive).as_deref(),
            Some("SPAWN_GATE_TEST_PG_FAIL"),
            "failed to catch {evasive}"
        );
    }
    assert_eq!(
        find_test_env_in_production(&rs, "pub static JPEG: &[u8] = b\"\\xff\\xd8\";\n"),
        None
    );

    assert!(serde_json::from_str::<Outcome>(r#"{"type":"done","rogue":1}"#).is_err());
    assert!(serde_json::from_str::<Acceptance>(r#"{"type":"review","rogue":1}"#).is_err());
    assert!(serde_json::from_str::<Invariant>(r#"{"type":"leases_respected","rogue":1}"#).is_err());
    assert!(
        serde_json::from_str::<ChainAttestation>(r#"{"type":"unverified","rogue":1}"#).is_err()
    );
    assert!(serde_json::from_str::<ResultMerge>(r#"{"type":"direct","rogue":1}"#).is_err());
}

#[test]
fn adr013_scanner_blocks_shell_ts_go_py_and_ignores_docs() {
    for (p, src, expected) in [
        (
            "scripts/deploy.sh",
            "echo ${x:-#} $SPAWN_GATE_TEST_PG_FAIL\n",
            Some("SPAWN_GATE_TEST_PG_FAIL"),
        ),
        (
            "scripts/deploy.sh",
            "# SPAWN_GATE_TEST_PG_FAIL\necho ok\n",
            None,
        ),
        (
            "web/src/app.ts",
            "const re = /^https?:\\/\\//; process.env.SPAWN_GATE_TEST_PG_FAIL = \"1\";\n",
            Some("SPAWN_GATE_TEST_PG_FAIL"),
        ),
        (
            "cmd/agent/main.go",
            "p := `C:\\`; _ = os.Getenv(\"SPAWN_GATE_TEST_PG_FAIL\")\n",
            Some("SPAWN_GATE_TEST_PG_FAIL"),
        ),
        (
            "scripts/check.py",
            "s = \"\"\"#\"\"\"; x = os.environ[\"SPAWN_GATE_TEST_PG_FAIL\"]\n",
            Some("SPAWN_GATE_TEST_PG_FAIL"),
        ),
        ("docs/guide.md", "SPAWN_GATE_TEST_PG_FAIL=1", None),
        (
            "docs/helper.sh",
            "SPAWN_GATE_TEST_PG_FAIL=1\n",
            Some("SPAWN_GATE_TEST_PG_FAIL"),
        ),
    ] {
        assert_eq!(
            find_test_env_in_production(&path(p), src).as_deref(),
            expected
        );
    }
}

#[test]
fn producer_mutation_invalidates_attestation_signature() {
    let trust = default_trust();
    let bundle = single_leaf_bundle();
    let mut link = bundle.links[0].clone();
    link.producer = text("spoofed-worker");
    link.proof = proof_of(&link);
    let errs = verify_chain(&with_link(&bundle, link), &trust, test_verify_sig)
        .expect_err("mutating producer after signing must break Ed25519 signature");
    assert!(errs.contains(&ChainViolation::InvalidAttestationSignature {
        index: 0,
        role: PrincipalRole::Verifier,
        identity: text("gate-n252"),
    }));
}

#[test]
fn untrusted_gate_verifier_digest_refused() {
    let mut trust = TrustPolicy::default();
    trust.insert_gate_key("gate-n252", test_pubkey("gate-n252"));
    let errs = verify_chain(&single_leaf_bundle(), &trust, test_verify_sig)
        .expect_err("unapproved verifier_digest must be rejected even with valid gate key");
    assert!(errs.contains(&ChainViolation::UntrustedVerifierDigest {
        index: 0,
        verifier: text("gate-n252"),
        verifier_digest: sha("verifier:leaf-101"),
    }));
}

fn mode_bundle(
    task: i64,
    s0: BaseRef,
    s1: BaseRef,
    rel: &str,
    result_mode: FileMode,
) -> ChainBundle {
    let ch = vec![MerkleFileChange::ModeChanged {
        path: path(rel),
        blob: Sha256::of(SAMPLE_PROD_CODE.as_bytes()),
        base_mode: FileMode::Regular,
        result_mode,
    }];
    bundle_of(
        s0.clone(),
        vec![seal_with_gate(
            SealParams {
                contract: scoped_contract(task, s0, LeasePath::File(path(rel))),
                result: s1,
                result_merge: ResultMerge::Direct {},
                producer: "worker-alpha",
                sources: sources_for_changes(&ch, SAMPLE_PROD_CODE),
                merkle_changes: ch,
            },
            "gate-n252",
            "mode-0",
        )],
    )
}

#[test]
fn mode_changed_merkle_checks_and_noop_refused() {
    let trust = default_trust();
    let s0 = base_ref("0000000000000000000000000000000000000070", "mode-0");
    let s1 = base_ref("0000000000000000000000000000000000000071", "mode-1");
    assert!(
        verify_chain(
            &mode_bundle(771, s0.clone(), s1.clone(), CHAIN_RS, FileMode::Executable),
            &trust,
            test_verify_sig
        )
        .is_ok()
    );

    let noop_errs = verify_chain(
        &mode_bundle(771, s0, s1, CHAIN_RS, FileMode::Regular),
        &trust,
        test_verify_sig,
    )
    .expect_err("no-op ModeChanged must fail");
    assert!(noop_errs.contains(&ChainViolation::MerkleDiffMismatch {
        index: 0,
        path: path(CHAIN_RS),
    }));
}

#[test]
fn mode_changed_protected_path_refused() {
    let trust = default_trust();
    let s0 = base_ref("0000000000000000000000000000000000000072", "mode-p0");
    let s1 = base_ref("0000000000000000000000000000000000000073", "mode-p1");
    let prot_errs = verify_chain(
        &mode_bundle(772, s0, s1, GATE_SH, FileMode::Executable),
        &trust,
        test_verify_sig,
    )
    .expect_err("protected chmod must fail");
    assert!(prot_errs.contains(&ChainViolation::ProtectedPathTouched {
        index: 0,
        path: path(GATE_SH),
    }));
}

fn wave_advance_bundle(
    trust: &TrustPolicy,
    rebased: bool,
) -> Result<ChainReceipt, Vec<ChainViolation>> {
    let m0 = base_ref("a000000000000000000000000000000000000000", "wave-m0");
    let m1 = base_ref("a100000000000000000000000000000000000000", "wave-m1");
    let m2 = base_ref("a200000000000000000000000000000000000000", "wave-m2");
    let l0 = sealed_split_link(
        scoped_contract(801, m0.clone(), LeasePath::File(path(MOD_RS))),
        m1.clone(),
        MOD_RS,
        "worker-alpha",
        "wave-0",
    );
    let h2_s = sha("wave-h2-snap");
    let merge_mode = if rebased {
        ResultMerge::Rebased { judged_base: m1 }
    } else {
        ResultMerge::Merged(MergeCandidateBinding {
            base_snapshot: m0.snapshot,
            judged_base: m1.clone(),
            handoff_commit: commit("b200000000000000000000000000000000000000"),
            handoff_snapshot: h2_s,
            result_parents: NonEmpty::new(vec![m1.snapshot, h2_s]).expect("parents"),
        })
    };
    let l1 = seal_with_gate(
        SealParams::code(
            scoped_contract(802, m0.clone(), LeasePath::File(path(CHAIN_RS))),
            m2,
            merge_mode,
            "worker-cli",
            CHAIN_RS,
            SAMPLE_PROD_CODE,
        ),
        "gate-n252",
        "wave-1",
    );
    verify_chain(&bundle_of(m0, vec![l0, l1]), trust, test_verify_sig)
}

#[test]
fn multi_wave_advance_continuity_rebased_and_merged() {
    let trust = default_trust();
    assert_eq!(
        wave_advance_bundle(&trust, false)
            .expect("wave Merged verifies")
            .link_count,
        2
    );
    assert_eq!(
        wave_advance_bundle(&trust, true)
            .expect("wave Rebased verifies")
            .link_count,
        2
    );

    let m0 = base_ref("c000000000000000000000000000000000000000", "c-m0");
    let rogue = base_ref("cf00000000000000000000000000000000000000", "c-rogue");
    let bad_rebased = bundle_of(
        m0.clone(),
        vec![seal_with_gate(
            SealParams::code(
                scoped_contract(803, m0.clone(), LeasePath::File(path(MOD_RS))),
                rogue,
                ResultMerge::Rebased { judged_base: m0 },
                "worker-alpha",
                MOD_RS,
                SAMPLE_PROD_CODE,
            ),
            "gate-n252",
            "wave-0",
        )],
    );
    let errs = verify_chain(&bad_rebased, &trust, test_verify_sig)
        .expect_err("Rebased with judged_base == contract.base must fail");
    assert!(
        errs.iter()
            .any(|e| matches!(e, ChainViolation::InvalidMergeBinding { index: 0, .. }))
    );
}

#[test]
fn multi_wave_advance_rejects_foreign_contract_base() {
    let trust = default_trust();
    let m0 = base_ref("d000000000000000000000000000000000000000", "d-m0");
    let m1 = base_ref("d100000000000000000000000000000000000000", "d-m1");
    let m2 = base_ref("d200000000000000000000000000000000000000", "d-m2");
    let unknown_base = base_ref("df00000000000000000000000000000000000000", "d-unknown");
    let l0 = sealed_split_link(
        scoped_contract(804, m0.clone(), LeasePath::File(path(MOD_RS))),
        m1.clone(),
        MOD_RS,
        "worker-alpha",
        "wave-0",
    );
    let l1 = seal_with_gate(
        SealParams::code(
            scoped_contract(805, unknown_base.clone(), LeasePath::File(path(CHAIN_RS))),
            m2,
            ResultMerge::Rebased {
                judged_base: m1.clone(),
            },
            "worker-cli",
            CHAIN_RS,
            SAMPLE_PROD_CODE,
        ),
        "gate-n252",
        "wave-1",
    );
    let foreign_errs = verify_chain(&bundle_of(m0, vec![l0, l1]), &trust, test_verify_sig)
        .expect_err("foreign contract.base outside seen_heads must fail");
    assert!(foreign_errs.contains(&ChainViolation::BrokenChainLink {
        index: 1,
        expected_base: m1,
        actual_base: unknown_base,
    }));
}

#[test]
fn adr013_rust_under_src_tests_requires_cfg_test() {
    for (p, src, expected) in [
        (
            "crates/spawn-core/src/tests/rogue.rs",
            "pub fn leak() -> &'static str { \"SPAWN_GATE_TEST_PG_FAIL\" }\n",
            Some("SPAWN_GATE_TEST_PG_FAIL"),
        ),
        (
            "crates/spawn-core/src/tests/unit.rs",
            "#![cfg(test)]\nconst K: &str = \"SPAWN_GATE_TEST_PG_FAIL\";\n",
            None,
        ),
        (
            "crates/spawn-cli/tests/helper.rs",
            "const K: &str = \"SPAWN_GATE_TEST_PG_FAIL\";\n",
            None,
        ),
    ] {
        assert_eq!(
            find_test_env_in_production(&path(p), src).as_deref(),
            expected
        );
    }
}

#[test]
fn gate_and_review_mixed_contract_verification_and_refusals() {
    let trust = default_trust();
    let anchor = base_ref("1000000000000000000000000000000000000001", "mix-0");
    let h_ref = base_ref("2000000000000000000000000000000000000002", "mix-h");
    let res = base_ref("3000000000000000000000000000000000000003", "mix-1");
    let contract = make_contract(
        901,
        anchor.clone(),
        "Mixed check + review",
        file_lease(CHAIN_RS),
        full_invariants(),
        vec![
            Acceptance::Check {
                name: text("tests"),
            },
            Acceptance::Review {},
        ],
    );
    let merge = ResultMerge::Merged(MergeCandidateBinding {
        base_snapshot: anchor.snapshot,
        judged_base: anchor.clone(),
        handoff_commit: h_ref.commit,
        handoff_snapshot: h_ref.snapshot,
        result_parents: NonEmpty::new(vec![anchor.snapshot, h_ref.snapshot]).expect("parents"),
    });
    let good_link = seal_with_gate_and_review(
        SealParams::code(
            contract,
            res,
            merge.clone(),
            "worker-alpha",
            CHAIN_RS,
            SAMPLE_PROD_CODE,
        ),
        "gate-n252",
        "independent-human",
        "independent-human",
        "mixed-gate",
    );
    let bundle = bundle_of(anchor, vec![good_link.clone()]);
    assert!(verify_chain(&bundle, &trust, test_verify_sig).is_ok());

    let gate_only_err = verify_chain(
        &with_link(
            &bundle,
            seal_with_gate(
                SealParams::from_link(&good_link, merge),
                "gate-n252",
                "mixed-gate",
            ),
        ),
        &trust,
        test_verify_sig,
    )
    .expect_err("Gate alone on mixed contract must fail");
    assert!(gate_only_err.contains(&ChainViolation::ReviewAcceptanceNotReviewed { index: 0 }));

    let rev_only_err = verify_chain(
        &with_link(
            &bundle,
            seal_with_review(
                SealParams::from_link(&good_link, ResultMerge::Direct {}),
                "independent-human",
                "independent-human",
                "mixed-rev",
            ),
        ),
        &trust,
        test_verify_sig,
    )
    .expect_err("Review alone on mixed contract must fail");
    assert!(rev_only_err.contains(&ChainViolation::MachineAcceptanceNotGated { index: 0 }));

    let self_err = verify_chain(
        &with_link(
            &bundle,
            seal_with_gate_and_review(
                SealParams::from_link(&good_link, good_link.result_merge.clone()),
                "gate-n252",
                "worker-alpha",
                "worker-alpha",
                "mixed-gate",
            ),
        ),
        &trust,
        test_verify_sig,
    )
    .expect_err("self-review in GateAndReview must fail");
    assert!(self_err.contains(&ChainViolation::SelfVerification {
        index: 0,
        producer: text("worker-alpha"),
    }));
}

#[test]
fn snapshot_equivocation_across_links_and_handoff_is_refused() {
    let trust = default_trust();
    let base_commit = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let anchor = base_ref(base_commit, "snap-a");
    let equivocal = base_ref(base_commit, "snap-b");
    let link = sealed_split_link(
        scoped_contract(902, anchor.clone(), LeasePath::File(path(CHAIN_RS))),
        equivocal,
        CHAIN_RS,
        "worker-alpha",
        "eq-1",
    );
    let errs = verify_chain(&bundle_of(anchor, vec![link]), &trust, test_verify_sig)
        .expect_err("same commit with two snapshots must fail");
    assert!(errs.contains(&ChainViolation::SnapshotEquivocation {
        index: 0,
        role: "result".to_owned(),
        commit: commit(base_commit),
        first_snapshot: sha("snap-a"),
        second_snapshot: sha("snap-b"),
    }));
}

#[test]
fn split_from_missing_proof_and_ref_mismatch_are_refused() {
    let trust = default_trust();
    let mut bundle = single_leaf_bundle();
    let parent_digest = sha("fake-parent-contract");
    let forged_child = with_split_ref(bundle.links[0].contract.clone(), parent_digest, 0, 50, 25);
    let forged_digest = forged_child.digest().expect("digest");
    let mut params = SealParams::from_link(&bundle.links[0], ResultMerge::Direct {});
    params.contract = forged_child;
    bundle.links = NonEmpty::new(vec![seal_with_gate(params, "gate-n252", "leaf-101")]).expect("1");
    let missing_errs =
        verify_chain(&bundle, &trust, test_verify_sig).expect_err("missing SplitEdge fails");
    assert!(missing_errs.contains(&ChainViolation::MissingSplitProof {
        contract: forged_digest,
        parent_contract: parent_digest,
    }));

    let parent = scoped_contract(
        903,
        bundle.anchor.clone(),
        LeasePath::Dir(path("crates/spawn-core/src/coord")),
    );
    let real_parent_d = parent.digest().expect("p");
    bundle.parent_contracts = vec![parent];
    bundle.splits = vec![split_edge(
        real_parent_d,
        0,
        50,
        vec![forged_digest],
        vec![25],
    )];
    let mismatch_errs =
        verify_chain(&bundle, &trust, test_verify_sig).expect_err("wrong parent ref fails");
    assert!(
        mismatch_errs.contains(&ChainViolation::SplitParentRefMismatch {
            parent: real_parent_d,
            child: forged_digest,
        })
    );
}

#[test]
fn binary_assets_are_exempt_from_production_source_snapshots() {
    let trust = default_trust();
    let anchor = base_ref("4000000000000000000000000000000000000001", "bin-0");
    let res = base_ref("4000000000000000000000000000000000000002", "bin-1");
    let png = "web/public/logo.png";
    let link = seal_with_gate(
        SealParams {
            contract: scoped_contract(904, anchor.clone(), LeasePath::File(path(png))),
            result: res,
            result_merge: ResultMerge::Direct {},
            producer: "worker-alpha",
            merkle_changes: vec![MerkleFileChange::Added {
                path: path(png),
                result_blob: sha("png-bytes"),
            }],
            sources: Vec::new(),
        },
        "gate-n252",
        "bin-1",
    );
    assert!(verify_chain(&bundle_of(anchor, vec![link]), &trust, test_verify_sig).is_ok());
}

fn adv(task: i64, base: &BaseRef, judged: &BaseRef, res: &BaseRef, gate: bool) -> ChainLink {
    let hs = sha(&format!("h-{task}"));
    let result_merge = if gate {
        ResultMerge::Merged(MergeCandidateBinding {
            base_snapshot: base.snapshot,
            judged_base: judged.clone(),
            handoff_commit: commit(&format!("{task:0>40}")),
            handoff_snapshot: hs,
            result_parents: NonEmpty::new(vec![judged.snapshot, hs]).expect("parents"),
        })
    } else {
        ResultMerge::Rebased {
            judged_base: judged.clone(),
        }
    };
    let params = SealParams::code(
        scoped_contract(task, base.clone(), LeasePath::File(path(MOD_RS))),
        res.clone(),
        result_merge,
        "worker-cli",
        MOD_RS,
        SAMPLE_PROD_CODE,
    );
    if gate {
        seal_with_gate(params, "gate-n252", "wave-0")
    } else {
        seal_with_review(params, "codex-reviewer", "codex-reviewer", "adv")
    }
}

fn verify_at(anchor: &BaseRef, links: Vec<ChainLink>) -> Result<ChainReceipt, Vec<ChainViolation>> {
    let mut bundle = single_leaf_bundle();
    (bundle.anchor, bundle.links) = (anchor.clone(), NonEmpty::new(links).expect("links"));
    verify_chain(&bundle, &default_trust(), test_verify_sig)
}

fn ext_refs() -> [BaseRef; 4] {
    ["e0", "e1", "e2", "e3"].map(|h| base_ref(&format!("{h:0<40}"), h))
}

#[test]
fn link0_merged_gate_external_advance_anchors_at_judged_base() {
    let [m0, m_ext, r1, _] = ext_refs();
    assert_eq!(
        verify_at(&m_ext, vec![adv(901, &m0, &m_ext, &r1, true)])
            .expect("ok")
            .anchor,
        m_ext
    );
}

#[test]
fn link0_rebased_review_only_cannot_advance_judged_base() {
    let [m0, m_ext, r1, _] = ext_refs();
    let errs = verify_at(&m_ext, vec![adv(902, &m0, &m_ext, &r1, false)]).expect_err("refused");
    let reason = "link 0 advanced judged_base requires a Gate attestation".to_string();
    assert!(errs.contains(&ChainViolation::InvalidMergeBinding { index: 0, reason }));
}

#[test]
fn standalone_and_chained_siblings_with_stale_contract_base_verify() {
    let [m0, m_ext, r1, r2] = ext_refs();
    let c2 = adv(904, &m0, &r1, &r2, true);
    assert_eq!(verify_at(&r1, vec![c2.clone()]).expect("[c2]").anchor, r1);
    let c1 = adv(903, &m0, &m_ext, &r1, true);
    assert_eq!(
        verify_at(&m_ext, vec![c1, c2])
            .expect("[c1, c2]")
            .link_count,
        2
    );
}
