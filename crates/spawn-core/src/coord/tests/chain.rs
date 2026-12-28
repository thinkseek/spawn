#![cfg(test)]

//! Positive idempotence checks, 6 permanent adversarial fixtures, and Codex R1

use std::collections::{BTreeMap, BTreeSet};

use super::samples::{lease, path, sha, text};
use crate::coord::fission::MAX_CHILDREN_PER_SPLIT;
use crate::coord::{
    Acceptance, Artifact, AttestationKind, AttestationStatement, BaseRef, Blocker, Canonical,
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
const GATE: &str = "gate-n252";
const WORKER: &str = "worker-alpha";
const ENV_VAR: &str = "SPAWN_GATE_TEST_PG_FAIL";

fn commit(id: &str) -> CommitId {
    CommitId::new(id).expect("valid commit")
}

fn base_ref(commit_hex: &str, snap_label: &str) -> BaseRef {
    BaseRef {
        commit: commit(commit_hex),
        snapshot: sha(snap_label),
    }
}

fn num_ref(n: u64, snap_label: &str) -> BaseRef {
    base_ref(&format!("{n:0>40x}"), snap_label)
}

fn pref_ref(prefix: &str, snap_label: &str) -> BaseRef {
    base_ref(&format!("{prefix:0<40}"), snap_label)
}

fn digest(c: &TaskContract) -> Sha256 {
    c.digest().expect("contract digest")
}

fn protected_list_sha() -> Sha256 {
    Sha256::of(PROTECTED_LIST_TEXT.as_bytes())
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
        protected_lists: BTreeMap::from([(protected_list_sha(), PROTECTED_LIST_TEXT.to_string())]),
    }
}

fn with_link(base: &ChainBundle, link: ChainLink) -> ChainBundle {
    ChainBundle {
        links: NonEmpty::new(vec![link]).expect("non-empty"),
        ..base.clone()
    }
}

fn with_splits(
    base: &ChainBundle,
    parents: Vec<TaskContract>,
    splits: Vec<SplitEdge>,
) -> ChainBundle {
    ChainBundle {
        parent_contracts: parents,
        splits,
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

fn merged_binding(
    base_snapshot: Sha256,
    judged_base: BaseRef,
    handoff_commit: CommitId,
    handoff_snapshot: Sha256,
) -> ResultMerge {
    let result_parents =
        NonEmpty::new(vec![judged_base.snapshot, handoff_snapshot]).expect("parents");
    ResultMerge::Merged(MergeCandidateBinding {
        base_snapshot,
        judged_base,
        handoff_commit,
        handoff_snapshot,
        result_parents,
    })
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
    trust.insert_gate_key(GATE, test_pubkey(GATE));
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
        trust.insert_gate_verifier_digest(GATE, sha(&format!("verifier:{tag}")));
    }
    for r in [
        "codex-reviewer",
        "independent-reviewer",
        "independent-human",
    ] {
        trust.insert_review_key(r, test_pubkey(r));
    }
    for p in [WORKER, "author-agent", "worker-cli"] {
        trust.insert_producer_key(p, test_pubkey(p));
    }
    trust
}

fn check(bundle: &ChainBundle) -> Result<ChainReceipt, Vec<ChainViolation>> {
    verify_chain(bundle, &default_trust(), test_verify_sig)
}

fn expect_errs(bundle: &ChainBundle, expected: &[ChainViolation]) {
    let errs = check(bundle).expect_err("expected chain verification failure");
    for v in expected {
        assert!(errs.contains(v), "missing {v:?} in {errs:?}");
    }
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
        intent: None,
    }
}

fn scoped_file(task: i64, base: BaseRef, rel: &str) -> TaskContract {
    make_contract(
        task,
        base,
        &format!("Scoped task {task}"),
        file_lease(rel),
        full_invariants(),
        check_acc("tests"),
    )
}

fn scoped_dir(task: i64, base: BaseRef, rel: &str) -> TaskContract {
    make_contract(
        task,
        base,
        &format!("Scoped task {task}"),
        dir_lease(rel),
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

    fn added_non_prod(
        contract: TaskContract,
        result: BaseRef,
        producer: &'a str,
        rel: &str,
        blob_label: &str,
    ) -> Self {
        Self {
            contract,
            result,
            result_merge: ResultMerge::Direct {},
            producer,
            merkle_changes: vec![MerkleFileChange::Added {
                path: path(rel),
                result_blob: sha(blob_label),
            }],
            sources: Vec::new(),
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
    let contract_digest = digest(&params.contract);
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
    finalize_link(
        params,
        handoff,
        ChainAttestation::Gate {
            verifier: text(verifier),
            verifier_digest,
            evidence_digest,
            signature: sign_statement(verifier, &stmt),
        },
    )
}

fn seal_with_review(
    params: SealParams<'_>,
    reviewer: &str,
    key_label: &str,
    tag: &str,
) -> ChainLink {
    let contract_digest = digest(&params.contract);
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
    finalize_link(
        params,
        handoff,
        ChainAttestation::Review {
            reviewer: text(reviewer),
            evidence_digest,
            signature: sign_statement(key_label, &stmt),
        },
    )
}

fn seal_with_gate_and_review(
    params: SealParams<'_>,
    verifier: &str,
    reviewer: &str,
    reviewer_key_label: &str,
    tag: &str,
) -> ChainLink {
    let contract_digest = digest(&params.contract);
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
    finalize_link(
        params,
        handoff,
        ChainAttestation::GateAndReview {
            verifier: text(verifier),
            verifier_digest,
            gate_evidence_digest,
            gate_signature: sign_statement(verifier, &gate_stmt),
            reviewer: text(reviewer),
            review_evidence_digest,
            review_signature: sign_review_statement(reviewer_key_label, &rev_stmt),
        },
    )
}

fn proof_of(link: &ChainLink) -> Sha256 {
    let contract = digest(&link.contract);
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
    attestation: ChainAttestation,
) -> ChainLink {
    let mut link = ChainLink {
        contract: params.contract,
        handoff,
        result: params.result,
        result_merge: params.result_merge,
        producer: text(params.producer),
        attestation,
        proof: Sha256::of(b""),
        merkle_changes: params.merkle_changes,
        touched_production_sources: params.sources,
    };
    link.proof = proof_of(&link);
    link
}

fn reseal_existing_link(mut link: ChainLink, attestation: ChainAttestation) -> ChainLink {
    link.attestation = attestation;
    link.proof = proof_of(&link);
    link
}

fn gated_code_link(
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
        GATE,
        tag,
    )
}

fn single_leaf_bundle() -> ChainBundle {
    let (anchor, result) = (num_ref(1, "snap-0"), num_ref(2, "snap-1"));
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
    let link = gated_code_link(contract, result, CHAIN_RS, WORKER, "leaf-101");
    let mut b = bundle_of(anchor, vec![link]);
    b.protected_paths = vec![path(GATE_SH), path("rsi/scenarios/protected")];
    b
}

#[test]
fn valid_single_leaf_and_split_chain_verify_and_are_idempotent() {
    let leaf = single_leaf_bundle();
    let r1 = check(&leaf).expect("single leaf verifies");
    assert_eq!(r1, check(&leaf).expect("repeated check is idempotent"));
    assert_eq!(r1.link_count, 1);

    let (anchor_rev, res_rev) = (
        base_ref(&"1".repeat(40), "rev-0"),
        base_ref(&"2".repeat(40), "rev-1"),
    );
    let doc_path = "docs/provenance.md";
    let contract = make_contract(
        102,
        anchor_rev.clone(),
        "Document chain invariants",
        file_lease(doc_path),
        full_invariants(),
        vec![Acceptance::Review {}],
    );
    let rev_link = seal_with_review(
        SealParams::added_non_prod(contract, res_rev, "author-agent", doc_path, "doc"),
        "codex-reviewer",
        "codex-reviewer",
        "102",
    );
    assert!(check(&bundle_of(anchor_rev, vec![rev_link])).is_ok());

    let (split_bundle, expected_head) = build_three_child_split_bundle();
    let receipt_a = check(&split_bundle).expect("3-child split verifies");
    assert_eq!(
        receipt_a,
        check(&split_bundle).expect("repeated split matches")
    );
    assert_eq!((receipt_a.link_count, receipt_a.head), (3, expected_head));
}

fn split_child_contract(
    task: i64,
    base: BaseRef,
    goal: &str,
    lease_path: LeasePath,
    accept: Acceptance,
    parent_digest: Sha256,
    allocated_budget: u64,
) -> TaskContract {
    with_split_ref(
        make_contract(
            task,
            base,
            goal,
            BTreeSet::from([lease(lease_path, LeaseMode::Exclusive)]),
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
    let parent_digest = digest(&parent);
    let c3_path = "crates/spawn-core/src/coord/tests/chain.rs";
    let child1 = split_child_contract(
        201,
        s0.clone(),
        "Core verifier",
        LeasePath::File(path(CHAIN_RS)),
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
        LeasePath::File(path(MOD_RS)),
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
        LeasePath::Dir(path("crates/spawn-core/src/coord/tests")),
        Acceptance::Test {
            name: text("coord::tests::chain"),
        },
        parent_digest,
        30,
    );
    let child_digests = vec![digest(&child1), digest(&child2), digest(&child3)];
    let mut bundle = bundle_of(
        s0,
        vec![
            gated_code_link(child1, s1, CHAIN_RS, "resident-a", "c1"),
            gated_code_link(child2, s2, MOD_RS, "ephemeral-b", "c2"),
            gated_code_link(child3, s3.clone(), c3_path, "resident-c", "c3"),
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
    let (s0, s1, s2) = (num_ref(1, "s0"), num_ref(2, "s1"), num_ref(3, "s2"));
    let broken = bundle_of(
        s0.clone(),
        vec![
            gated_code_link(
                scoped_file(1, s0.clone(), CHAIN_RS),
                s1.clone(),
                CHAIN_RS,
                "w1",
                "1",
            ),
            gated_code_link(scoped_file(2, s0.clone(), MOD_RS), s2, MOD_RS, "w2", "2"),
        ],
    );
    expect_errs(
        &broken,
        &[ChainViolation::BrokenChainLink {
            index: 1,
            expected_base: s1,
            actual_base: s0,
        }],
    );

    let mut bad_anchor = single_leaf_bundle();
    let (expected, actual) = (
        base_ref(&"f".repeat(40), "wrong"),
        bad_anchor.anchor.clone(),
    );
    bad_anchor.anchor = expected.clone();
    expect_errs(
        &bad_anchor,
        &[ChainViolation::AnchorMismatch { expected, actual }],
    );
}

fn assert_fanout_and_depth_refused() {
    let mut s = single_leaf_bundle();
    let parent = scoped_dir(300, s.anchor.clone(), "crates/spawn-core/src");
    let parent_digest = digest(&parent);
    let children: Vec<_> = (0..=MAX_CHILDREN_PER_SPLIT)
        .map(|i| {
            let id = 301 + i64::try_from(i).expect("small index");
            scoped_file(
                id,
                s.anchor.clone(),
                &format!("crates/spawn-core/src/f_{i}.rs"),
            )
        })
        .collect();
    let child_digests = children.iter().map(digest).collect();
    s.parent_contracts.push(parent);
    s.parent_contracts.extend(children);
    s.splits
        .push(split_edge(parent_digest, 2, 50, child_digests, vec![10; 5]));
    expect_errs(
        &s,
        &[
            ChainViolation::FanOutOutOfRange {
                parent: parent_digest,
                count: 5,
                min: 1,
                max: 4,
            },
            ChainViolation::DepthLimitExceeded {
                parent: parent_digest,
                parent_depth: 2,
                max_depth: 2,
            },
        ],
    );
}

#[test]
fn adversarial_2_fanout_scope_and_sibling_conflicts_refused() {
    assert_fanout_and_depth_refused();

    let (anchor, res) = (num_ref(0x10, "a"), num_ref(0x11, "b"));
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
                contract: scoped_file(310, anchor, CHAIN_RS),
                result: res,
                result_merge: ResultMerge::Direct {},
                producer: "worker",
                merkle_changes: changes,
                sources,
            },
            GATE,
            "scope",
        )],
    );
    out_of_scope.protected_paths = vec![path(GATE_SH)];
    expect_errs(
        &out_of_scope,
        &[
            ChainViolation::TouchedOutsideScope {
                index: 0,
                path: path(GATE_SH),
            },
            ChainViolation::ProtectedPathTouched {
                index: 0,
                path: path(GATE_SH),
            },
        ],
    );

    let base = single_leaf_bundle();
    let root = scoped_dir(320, base.anchor.clone(), "crates/spawn-core/src");
    let shared_sib = |id, name| {
        make_contract(
            id,
            base.anchor.clone(),
            name,
            BTreeSet::from([lease(LeasePath::File(path(CHAIN_RS)), LeaseMode::Shared)]),
            full_invariants(),
            check_acc("tests"),
        )
    };
    let (sib_a, sib_b) = (shared_sib(321, "Sib A"), shared_sib(322, "Sib B"));
    let (root_d, d_a, d_b) = (digest(&root), digest(&sib_a), digest(&sib_b));
    let conflict = with_splits(
        &base,
        vec![root, sib_a, sib_b],
        vec![split_edge(root_d, 0, 20, vec![d_a, d_b], vec![10, 10])],
    );
    expect_errs(
        &conflict,
        &[ChainViolation::SiblingLeaseConflict {
            parent: root_d,
            left_child: d_a,
            right_child: d_b,
        }],
    );
}

#[test]
fn adversarial_3_child_drops_parent_invariant_refused() {
    let (anchor, res) = (num_ref(0x20, "a"), num_ref(0x21, "b"));
    let parent = scoped_dir(400, anchor.clone(), "crates/spawn-core/src/coord");
    let parent_d = digest(&parent);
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
    let child_d = digest(&child);
    let bundle = with_splits(
        &bundle_of(
            anchor,
            vec![gated_code_link(child, res, CHAIN_RS, "worker", "401")],
        ),
        vec![parent],
        vec![split_edge(parent_d, 0, 10, vec![child_d], vec![10])],
    );
    expect_errs(
        &bundle,
        &[ChainViolation::InvariantWeakened {
            parent: parent_d,
            child: child_d,
            missing: Invariant::NoBuildTimeCode {},
        }],
    );
}

#[test]
fn adversarial_4_self_verification_unverified_and_ungated_refused() {
    let base = single_leaf_bundle();
    let link0 = &base.links[0];

    expect_errs(
        &with_link(
            &base,
            reseal_existing_link(link0.clone(), ChainAttestation::Unverified {}),
        ),
        &[ChainViolation::MissingIndependentVerification { index: 0 }],
    );

    let self_link = seal_with_review(
        SealParams::from_link(link0, ResultMerge::Direct {}),
        link0.producer.as_str(),
        link0.producer.as_str(),
        "self",
    );
    expect_errs(
        &with_link(&base, self_link),
        &[
            ChainViolation::SelfVerification {
                index: 0,
                producer: link0.producer.clone(),
            },
            ChainViolation::MachineAcceptanceNotGated { index: 0 },
        ],
    );

    let review_link = seal_with_review(
        SealParams::from_link(link0, ResultMerge::Direct {}),
        "independent-human",
        "independent-human",
        "lgtm",
    );
    expect_errs(
        &with_link(&base, review_link),
        &[ChainViolation::MachineAcceptanceNotGated { index: 0 }],
    );
}

#[test]
fn adversarial_5_mutated_spec_reusing_old_proof_refused() {
    let original = single_leaf_bundle();
    let orig = &original.links[0];
    let old_contract_digest = digest(&orig.contract);

    let mut mutated_link = orig.clone();
    mutated_link.contract.goal = text("Silently widened goal reusing old proof");
    let new_contract_digest = digest(&mutated_link.contract);
    let expected_new_proof = proof_of(&mutated_link);

    expect_errs(
        &with_link(&original, mutated_link),
        &[
            ChainViolation::ContractDigestMismatch {
                index: 0,
                expected: new_contract_digest,
                actual: old_contract_digest,
            },
            ChainViolation::ProofDigestMismatch {
                index: 0,
                expected: expected_new_proof,
                actual: orig.proof,
            },
        ],
    );
}

fn assert_env_scan(cases: &[(&str, &str, Option<&str>)]) {
    for &(rel, src, expected) in cases {
        assert_eq!(
            find_test_env_in_production(&path(rel), src).as_deref(),
            expected,
            "path={rel} src={src}"
        );
    }
}

#[test]
fn adversarial_6_production_test_env_var_refused_while_test_code_allowed() {
    let (anchor, res) = (num_ref(0x30, "a"), num_ref(0x31, "b"));
    let prod_file = "crates/spawn-cli/src/integrate.rs";
    let contract = scoped_file(600, anchor.clone(), prod_file);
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
            GATE,
            "600",
        )],
    );
    expect_errs(
        &bad_bundle,
        &[ChainViolation::TestEnvInProduction {
            index: 0,
            path: path(prod_file),
            variable: ENV_VAR.to_string(),
        }],
    );

    let safe_cfg_test = "pub fn run() -> bool { true }\n\
// comment naming SPAWN_GATE_TEST_PG_FAIL is ignored\n\
#[cfg(test)]\n\
mod tests {\n\
    const KEY: &str = \"SPAWN_GATE_TEST_PG_FAIL\";\n\
    fn braces_in_str() { let _ = \"}\"; }\n\
}\n";
    assert_env_scan(&[
        (prod_file, safe_cfg_test, None),
        (
            "crates/spawn-cli/src/coord_cli/tests.rs",
            "#![cfg(test)]\nconst K: &str = \"SPAWN_GATE_TEST_PG_FAIL\";\n",
            None,
        ),
        (
            "crates/spawn-cli/src/coord_cli/fake_tests.rs",
            "pub const K: &str = \"SPAWN_GATE_TEST_PG_FAIL\";\n",
            Some(ENV_VAR),
        ),
    ]);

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
            GATE,
            "600-clean",
        )],
    );
    assert!(check(&clean_bundle).is_ok());
}

#[test]
fn split_graph_integrity_refuses_cycles_multi_parent_dup_edges_budgets_and_depth_lies() {
    assert_split_cycle_and_self_loop_refused();
    assert_shared_child_and_duplicate_parent_refused();
    assert_depth_lie_refused_while_two_level_tree_passes();
    assert_split_budgets_enforced();
}

fn assert_split_cycle_and_self_loop_refused() {
    let base = single_leaf_bundle();
    let p = scoped_dir(701, base.anchor.clone(), "crates/spawn-core/src");
    let c = scoped_dir(702, base.anchor.clone(), "crates/spawn-core/src");
    let (p_d, c_d) = (digest(&p), digest(&c));
    let mut bundle = with_splits(
        &base,
        vec![p, c],
        vec![
            split_edge(p_d, 0, 10, vec![c_d], vec![10]),
            split_edge(c_d, 1, 10, vec![p_d], vec![10]),
        ],
    );
    let cycle_errs = check(&bundle).expect_err("2-node split cycle fails");
    assert!(
        cycle_errs
            .iter()
            .any(|e| matches!(e, ChainViolation::SplitCycle { .. }))
    );

    bundle.splits = vec![split_edge(p_d, 0, 10, vec![p_d], vec![10])];
    expect_errs(&bundle, &[ChainViolation::SplitCycle { contract: p_d }]);
}

fn assert_shared_child_and_duplicate_parent_refused() {
    let base = single_leaf_bundle();
    let p1 = scoped_dir(710, base.anchor.clone(), "crates/spawn-core/src");
    let p2 = scoped_dir(711, base.anchor.clone(), "crates/spawn-core/src/coord");
    let (p1_d, p2_d, c_d) = (digest(&p1), digest(&p2), digest(&base.links[0].contract));

    let shared_child = with_splits(
        &base,
        vec![p1.clone(), p2],
        vec![
            split_edge(p1_d, 0, 10, vec![c_d], vec![10]),
            split_edge(p2_d, 0, 10, vec![c_d], vec![10]),
        ],
    );
    expect_errs(
        &shared_child,
        &[ChainViolation::SplitChildMultipleParents {
            child: c_d,
            first_parent: p1_d,
            second_parent: p2_d,
        }],
    );

    let children: Vec<_> = (0_i64..6)
        .map(|i| {
            scoped_file(
                720 + i,
                base.anchor.clone(),
                &format!("crates/spawn-core/src/part_{i}.rs"),
            )
        })
        .collect();
    let digests: Vec<_> = children.iter().map(digest).collect();
    let mut parents = vec![p1];
    parents.extend(children);
    let dup_parent = with_splits(
        &base,
        parents,
        vec![
            split_edge(p1_d, 0, 30, digests[..3].to_vec(), vec![10, 10, 10]),
            split_edge(p1_d, 0, 30, digests[3..].to_vec(), vec![10, 10, 10]),
        ],
    );
    expect_errs(
        &dup_parent,
        &[ChainViolation::DuplicateSplitParent { parent: p1_d }],
    );
}

fn assert_depth_lie_refused_while_two_level_tree_passes() {
    let base = single_leaf_bundle();
    let p0 = scoped_dir(730, base.anchor.clone(), "crates/spawn-core");
    let c1 = scoped_dir(731, base.anchor.clone(), "crates/spawn-core/src");
    let c2 = scoped_dir(732, base.anchor.clone(), "crates/spawn-core/src/coord");
    let c3 = base.links[0].contract.clone();
    let (p0_d, c1_d, c2_d, c3_d) = (digest(&p0), digest(&c1), digest(&c2), digest(&c3));

    let dishonest = with_splits(
        &base,
        vec![p0.clone(), c1.clone(), c2],
        vec![
            single_child_split(p0_d, 0, c1_d),
            single_child_split(c1_d, 0, c2_d),
            single_child_split(c2_d, 0, c3_d),
        ],
    );
    expect_errs(
        &dishonest,
        &[
            ChainViolation::SplitDepthMismatch {
                parent: c1_d,
                declared_depth: 0,
                derived_depth: 1,
            },
            ChainViolation::DepthLimitExceeded {
                parent: c2_d,
                parent_depth: 2,
                max_depth: 2,
            },
        ],
    );

    let honest_c1 = with_split_ref(c1, p0_d, 0, 100, 100);
    let honest_c1_d = digest(&honest_c1);
    let honest_c3 = with_split_ref(c3, honest_c1_d, 1, 100, 100);
    let honest_c3_d = digest(&honest_c3);
    let mut params = SealParams::from_link(&base.links[0], ResultMerge::Direct {});
    params.contract = honest_c3;
    let honest = with_splits(
        &with_link(&base, seal_with_gate(params, GATE, "honest-c3")),
        vec![p0, honest_c1],
        vec![
            single_child_split(p0_d, 0, honest_c1_d),
            single_child_split(honest_c1_d, 1, honest_c3_d),
        ],
    );
    assert!(check(&honest).is_ok());
}

fn assert_split_budgets_enforced() {
    let base = single_leaf_bundle();
    let p0 = scoped_dir(740, base.anchor.clone(), "crates/spawn-core");
    let c1 = scoped_dir(741, base.anchor.clone(), "crates/spawn-core/src");
    let (leaf_d, p0_d, c1_d) = (digest(&base.links[0].contract), digest(&p0), digest(&c1));

    let exceeded = with_splits(
        &base,
        vec![p0.clone(), c1.clone()],
        vec![
            split_edge(p0_d, 0, 50, vec![c1_d], vec![20]),
            split_edge(c1_d, 1, 25, vec![leaf_d], vec![30]),
        ],
    );
    expect_errs(
        &exceeded,
        &[
            ChainViolation::SplitBudgetExceeded {
                parent: c1_d,
                parent_budget: 25,
            },
            ChainViolation::SplitBudgetParentMismatch {
                parent: c1_d,
                declared_budget: 25,
                allocated_budget: 20,
            },
        ],
    );

    let overflow_zero = with_splits(
        &base,
        vec![p0, c1],
        vec![split_edge(
            p0_d,
            0,
            u64::MAX,
            vec![c1_d, leaf_d],
            vec![u64::MAX, 1],
        )],
    );
    expect_errs(
        &overflow_zero,
        &[ChainViolation::SplitBudgetExceeded {
            parent: p0_d,
            parent_budget: u64::MAX,
        }],
    );
}

#[test]
fn handoff_source_and_bundle_mutations_bind_proof_and_chain_digest() {
    let base = single_leaf_bundle();
    let base_receipt = check(&base).expect("baseline valid");
    let orig = &base.links[0];

    let mut summary_tamper = orig.clone();
    summary_tamper.handoff.summary = text("TAMPERED summary reusing old proof");
    let summary_errs = check(&with_link(&base, summary_tamper)).expect_err("tampered summary");
    assert!(
        summary_errs
            .iter()
            .any(|e| matches!(e, ChainViolation::ProofDigestMismatch { index: 0, .. }))
    );

    let mut src_tamper = orig.clone();
    src_tamper.touched_production_sources.clear();
    expect_errs(
        &with_link(&base, src_tamper),
        &[ChainViolation::MissingProductionSource {
            index: 0,
            path: path(CHAIN_RS),
        }],
    );

    let mut protected_mod = base;
    protected_mod.protected_paths.push(path("deploy/prod.sh"));
    assert_ne!(
        check(&protected_mod).expect("valid").chain_digest,
        base_receipt.chain_digest
    );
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
    let (anchor, res) = (num_ref(0x40, "id-0"), num_ref(0x41, "id-1"));
    let doc = "docs/spec.md";
    let contract = make_contract(
        800,
        anchor.clone(),
        "Verify principal identity checks",
        file_lease(doc),
        full_invariants(),
        vec![Acceptance::Review {}],
    );
    let link = seal_with_review(
        SealParams::added_non_prod(contract, res, producer, doc, "doc"),
        reviewer,
        key_label,
        "id",
    );
    verify_chain(&bundle_of(anchor, vec![link]), trust, test_verify_sig)
}

#[test]
fn merkle_deletions_protected_list_and_d6_merge_continuity() {
    let (s0, s1, s2) = (
        pref_ref("1", "m-0"),
        pref_ref("2", "m-1"),
        pref_ref("3", "m-2"),
    );
    let ch0 = vec![
        modified_change(CHAIN_RS, SAMPLE_PROD_CODE),
        MerkleFileChange::Deleted {
            path: path("crates/spawn-core/src/coord/old_dead.rs"),
            base_blob: sha("old"),
        },
    ];
    let l0 = seal_with_gate(
        SealParams {
            contract: scoped_dir(901, s0.clone(), "crates/spawn-core/src/coord"),
            result: s1.clone(),
            result_merge: merged_binding(
                s0.snapshot,
                s0.clone(),
                commit(&format!("{:0<40}", "4")),
                sha("h-snap-0"),
            ),
            producer: WORKER,
            sources: sources_for_changes(&ch0, SAMPLE_PROD_CODE),
            merkle_changes: ch0,
        },
        GATE,
        "m0",
    );
    let target1 = "docs/updated.md";
    let c1 = make_contract(
        902,
        s1,
        "Excepted docs path after D6 merge",
        file_lease(target1),
        full_invariants(),
        check_acc("docs"),
    );
    let l1 = seal_with_gate(
        SealParams::added_non_prod(c1, s2, WORKER, target1, "doc"),
        GATE,
        "m1",
    );
    let receipt =
        check(&bundle_of(s0, vec![l0, l1])).expect("D6 merge + deletion + !docs/ verifies");
    assert_eq!(receipt.link_count, 2);

    let mut missing_list = single_leaf_bundle();
    missing_list.protected_lists.clear();
    expect_errs(
        &missing_list,
        &[ChainViolation::MissingProtectedList {
            index: 0,
            list: protected_list_sha(),
        }],
    );
}

#[test]
fn adr013_decoded_rust_escapes_and_serde_empty_struct_variants() {
    let rs = "crates/spawn-core/src/lib.rs";
    assert_env_scan(&[
        (
            rs,
            "pub fn k() -> &'static str { \"SPAWN_GA\\x54E_\\u{54}EST_PG_FAIL\" }\n",
            Some(ENV_VAR),
        ),
        (
            rs,
            "pub fn k() -> &'static str { \"SPAWN_GATE_\\\n    TEST_PG_FAIL\" }\n",
            Some(ENV_VAR),
        ),
        (
            rs,
            "pub static K: &[u8] = b\"SPAWN_GA\\x54E_TEST_PG_FAIL\";\n",
            Some(ENV_VAR),
        ),
        (
            rs,
            "pub static K: &core::ffi::CStr = c\"SPAWN_GA\\x54E_\\u{54}EST_PG_FAIL\";\n",
            Some(ENV_VAR),
        ),
        (rs, "pub static JPEG: &[u8] = b\"\\xff\\xd8\";\n", None),
    ]);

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
    assert_env_scan(&[
        (
            "scripts/deploy.sh",
            "echo ${x:-#} $SPAWN_GATE_TEST_PG_FAIL\n",
            Some(ENV_VAR),
        ),
        (
            "scripts/deploy.sh",
            "# SPAWN_GATE_TEST_PG_FAIL\necho ok\n",
            None,
        ),
        (
            "web/src/app.ts",
            "const re = /^https?:\\/\\//; process.env.SPAWN_GATE_TEST_PG_FAIL = \"1\";\n",
            Some(ENV_VAR),
        ),
        (
            "cmd/agent/main.go",
            "p := `C:\\`; _ = os.Getenv(\"SPAWN_GATE_TEST_PG_FAIL\")\n",
            Some(ENV_VAR),
        ),
        (
            "scripts/check.py",
            "s = \"\"\"#\"\"\"; x = os.environ[\"SPAWN_GATE_TEST_PG_FAIL\"]\n",
            Some(ENV_VAR),
        ),
        ("docs/guide.md", "SPAWN_GATE_TEST_PG_FAIL=1", None),
        (
            "docs/helper.sh",
            "SPAWN_GATE_TEST_PG_FAIL=1\n",
            Some(ENV_VAR),
        ),
    ]);
}

#[test]
fn producer_mutation_invalidates_attestation_signature() {
    let bundle = single_leaf_bundle();
    let mut link = bundle.links[0].clone();
    link.producer = text("spoofed-worker");
    link.proof = proof_of(&link);
    expect_errs(
        &with_link(&bundle, link),
        &[ChainViolation::InvalidAttestationSignature {
            index: 0,
            role: PrincipalRole::Verifier,
            identity: text(GATE),
        }],
    );
}

#[test]
fn untrusted_gate_verifier_digest_refused() {
    let mut trust = TrustPolicy::default();
    trust.insert_gate_key(GATE, test_pubkey(GATE));
    let errs = verify_chain(&single_leaf_bundle(), &trust, test_verify_sig)
        .expect_err("unapproved verifier_digest must be rejected even with valid gate key");
    assert!(errs.contains(&ChainViolation::UntrustedVerifierDigest {
        index: 0,
        verifier: text(GATE),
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
                contract: scoped_file(task, s0, rel),
                result: s1,
                result_merge: ResultMerge::Direct {},
                producer: WORKER,
                sources: sources_for_changes(&ch, SAMPLE_PROD_CODE),
                merkle_changes: ch,
            },
            GATE,
            "mode-0",
        )],
    )
}

#[test]
fn mode_changed_merkle_checks_and_noop_refused() {
    let (s0, s1) = (num_ref(0x70, "mode-0"), num_ref(0x71, "mode-1"));
    assert!(
        check(&mode_bundle(
            771,
            s0.clone(),
            s1.clone(),
            CHAIN_RS,
            FileMode::Executable
        ))
        .is_ok()
    );
    expect_errs(
        &mode_bundle(771, s0, s1, CHAIN_RS, FileMode::Regular),
        &[ChainViolation::MerkleDiffMismatch {
            index: 0,
            path: path(CHAIN_RS),
        }],
    );
}

#[test]
fn mode_changed_protected_path_refused() {
    let (s0, s1) = (num_ref(0x72, "mode-p0"), num_ref(0x73, "mode-p1"));
    expect_errs(
        &mode_bundle(772, s0, s1, GATE_SH, FileMode::Executable),
        &[ChainViolation::ProtectedPathTouched {
            index: 0,
            path: path(GATE_SH),
        }],
    );
}

fn wave_advance_bundle(rebased: bool) -> Result<ChainReceipt, Vec<ChainViolation>> {
    let (m0, m1, m2) = (
        pref_ref("a0", "wave-m0"),
        pref_ref("a1", "wave-m1"),
        pref_ref("a2", "wave-m2"),
    );
    let l0 = gated_code_link(
        scoped_file(801, m0.clone(), MOD_RS),
        m1.clone(),
        MOD_RS,
        WORKER,
        "wave-0",
    );
    let merge_mode = if rebased {
        ResultMerge::Rebased { judged_base: m1 }
    } else {
        merged_binding(
            m0.snapshot,
            m1,
            commit(&format!("{:0<40}", "b2")),
            sha("wave-h2-snap"),
        )
    };
    let l1 = seal_with_gate(
        SealParams::code(
            scoped_file(802, m0.clone(), CHAIN_RS),
            m2,
            merge_mode,
            "worker-cli",
            CHAIN_RS,
            SAMPLE_PROD_CODE,
        ),
        GATE,
        "wave-1",
    );
    check(&bundle_of(m0, vec![l0, l1]))
}

#[test]
fn multi_wave_advance_continuity_rebased_and_merged() {
    assert_eq!(
        wave_advance_bundle(false)
            .expect("wave Merged verifies")
            .link_count,
        2
    );
    assert_eq!(
        wave_advance_bundle(true)
            .expect("wave Rebased verifies")
            .link_count,
        2
    );

    let (m0, rogue) = (pref_ref("c0", "c-m0"), pref_ref("cf", "c-rogue"));
    let bad_rebased = bundle_of(
        m0.clone(),
        vec![seal_with_gate(
            SealParams::code(
                scoped_file(803, m0.clone(), MOD_RS),
                rogue,
                ResultMerge::Rebased { judged_base: m0 },
                WORKER,
                MOD_RS,
                SAMPLE_PROD_CODE,
            ),
            GATE,
            "wave-0",
        )],
    );
    let errs = check(&bad_rebased).expect_err("Rebased with judged_base == contract.base fails");
    assert!(
        errs.iter()
            .any(|e| matches!(e, ChainViolation::InvalidMergeBinding { index: 0, .. }))
    );
}

#[test]
fn multi_wave_advance_rejects_foreign_contract_base() {
    let (m0, m1, m2, unknown_base) = (
        pref_ref("d0", "d-m0"),
        pref_ref("d1", "d-m1"),
        pref_ref("d2", "d-m2"),
        pref_ref("df", "d-unknown"),
    );
    let l0 = gated_code_link(
        scoped_file(804, m0.clone(), MOD_RS),
        m1.clone(),
        MOD_RS,
        WORKER,
        "wave-0",
    );
    let l1 = seal_with_gate(
        SealParams::code(
            scoped_file(805, unknown_base.clone(), CHAIN_RS),
            m2,
            ResultMerge::Rebased {
                judged_base: m1.clone(),
            },
            "worker-cli",
            CHAIN_RS,
            SAMPLE_PROD_CODE,
        ),
        GATE,
        "wave-1",
    );
    expect_errs(
        &bundle_of(m0, vec![l0, l1]),
        &[ChainViolation::BrokenChainLink {
            index: 1,
            expected_base: m1,
            actual_base: unknown_base,
        }],
    );
}

#[test]
fn adr013_rust_under_src_tests_requires_cfg_test() {
    assert_env_scan(&[
        (
            "crates/spawn-core/src/tests/rogue.rs",
            "pub fn leak() -> &'static str { \"SPAWN_GATE_TEST_PG_FAIL\" }\n",
            Some(ENV_VAR),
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
    ]);
}

#[test]
fn gate_and_review_mixed_contract_verification_and_refusals() {
    let (anchor, h_ref, res) = (
        base_ref("1000000000000000000000000000000000000001", "mix-0"),
        base_ref("2000000000000000000000000000000000000002", "mix-h"),
        base_ref("3000000000000000000000000000000000000003", "mix-1"),
    );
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
    let merge = merged_binding(
        anchor.snapshot,
        anchor.clone(),
        h_ref.commit,
        h_ref.snapshot,
    );
    let good_link = seal_with_gate_and_review(
        SealParams::code(
            contract,
            res,
            merge.clone(),
            WORKER,
            CHAIN_RS,
            SAMPLE_PROD_CODE,
        ),
        GATE,
        "independent-human",
        "independent-human",
        "mixed-gate",
    );
    let bundle = bundle_of(anchor, vec![good_link.clone()]);
    assert!(check(&bundle).is_ok());

    expect_errs(
        &with_link(
            &bundle,
            seal_with_gate(SealParams::from_link(&good_link, merge), GATE, "mixed-gate"),
        ),
        &[ChainViolation::ReviewAcceptanceNotReviewed { index: 0 }],
    );
    expect_errs(
        &with_link(
            &bundle,
            seal_with_review(
                SealParams::from_link(&good_link, ResultMerge::Direct {}),
                "independent-human",
                "independent-human",
                "mixed-rev",
            ),
        ),
        &[ChainViolation::MachineAcceptanceNotGated { index: 0 }],
    );
    expect_errs(
        &with_link(
            &bundle,
            seal_with_gate_and_review(
                SealParams::from_link(&good_link, good_link.result_merge.clone()),
                GATE,
                WORKER,
                WORKER,
                "mixed-gate",
            ),
        ),
        &[ChainViolation::SelfVerification {
            index: 0,
            producer: text(WORKER),
        }],
    );
}

#[test]
fn snapshot_equivocation_across_links_and_handoff_is_refused() {
    let base_commit = "a".repeat(40);
    let (anchor, equivocal) = (
        base_ref(&base_commit, "snap-a"),
        base_ref(&base_commit, "snap-b"),
    );
    let link = gated_code_link(
        scoped_file(902, anchor.clone(), CHAIN_RS),
        equivocal,
        CHAIN_RS,
        WORKER,
        "eq-1",
    );
    expect_errs(
        &bundle_of(anchor, vec![link]),
        &[ChainViolation::SnapshotEquivocation {
            index: 0,
            role: "result".to_owned(),
            commit: commit(&base_commit),
            first_snapshot: sha("snap-a"),
            second_snapshot: sha("snap-b"),
        }],
    );
}

#[test]
fn split_from_missing_proof_and_ref_mismatch_are_refused() {
    let mut bundle = single_leaf_bundle();
    let parent_digest = sha("fake-parent-contract");
    let forged_child = with_split_ref(bundle.links[0].contract.clone(), parent_digest, 0, 50, 25);
    let forged_digest = digest(&forged_child);
    let mut params = SealParams::from_link(&bundle.links[0], ResultMerge::Direct {});
    params.contract = forged_child;
    bundle.links = NonEmpty::new(vec![seal_with_gate(params, GATE, "leaf-101")]).expect("1");
    expect_errs(
        &bundle,
        &[ChainViolation::MissingSplitProof {
            contract: forged_digest,
            parent_contract: parent_digest,
        }],
    );

    let parent = scoped_dir(903, bundle.anchor.clone(), "crates/spawn-core/src/coord");
    let real_parent_d = digest(&parent);
    let mismatch = with_splits(
        &bundle,
        vec![parent],
        vec![split_edge(
            real_parent_d,
            0,
            50,
            vec![forged_digest],
            vec![25],
        )],
    );
    expect_errs(
        &mismatch,
        &[ChainViolation::SplitParentRefMismatch {
            parent: real_parent_d,
            child: forged_digest,
        }],
    );
}

#[test]
fn binary_assets_are_exempt_from_production_source_snapshots() {
    let (anchor, res) = (
        base_ref("4000000000000000000000000000000000000001", "bin-0"),
        base_ref("4000000000000000000000000000000000000002", "bin-1"),
    );
    let png = "web/public/logo.png";
    let link = seal_with_gate(
        SealParams::added_non_prod(
            scoped_file(904, anchor.clone(), png),
            res,
            WORKER,
            png,
            "png-bytes",
        ),
        GATE,
        "bin-1",
    );
    assert!(check(&bundle_of(anchor, vec![link])).is_ok());
}

fn adv(task: i64, base: &BaseRef, judged: &BaseRef, res: &BaseRef, gate: bool) -> ChainLink {
    let result_merge = if gate {
        merged_binding(
            base.snapshot,
            judged.clone(),
            commit(&format!("{task:0>40}")),
            sha(&format!("h-{task}")),
        )
    } else {
        ResultMerge::Rebased {
            judged_base: judged.clone(),
        }
    };
    let params = SealParams::code(
        scoped_file(task, base.clone(), MOD_RS),
        res.clone(),
        result_merge,
        "worker-cli",
        MOD_RS,
        SAMPLE_PROD_CODE,
    );
    if gate {
        seal_with_gate(params, GATE, "wave-0")
    } else {
        seal_with_review(params, "codex-reviewer", "codex-reviewer", "adv")
    }
}

fn verify_at(anchor: &BaseRef, links: Vec<ChainLink>) -> Result<ChainReceipt, Vec<ChainViolation>> {
    let mut bundle = single_leaf_bundle();
    (bundle.anchor, bundle.links) = (anchor.clone(), NonEmpty::new(links).expect("links"));
    check(&bundle)
}

fn ext_refs() -> [BaseRef; 4] {
    ["e0", "e1", "e2", "e3"].map(|h| pref_ref(h, h))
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

/// The two paths from mission #7 / task #1738's `blocked` seal: neither was in
/// the task's contract leases nor in `docs/feature-map/registry.json`.
fn incident_blocked_outcome() -> Outcome {
    let blocked_paths = NonEmpty::new(BTreeSet::from([
        path("clients/android/app/src/main/cpp/CMakeLists.txt"),
        path("clients/android/app/src/main/cpp/pa_cairn_jni.c"),
    ]))
    .expect("non-empty blocker paths");
    Outcome::Blocked {
        on: NonEmpty::new(vec![Blocker::Lease {
            paths: blocked_paths,
        }])
        .expect("non-empty blockers"),
    }
}

/// Like [`seal_with_gate`] but seals an arbitrary worker outcome (the default
/// helper hard-codes [`Outcome::Done`]). The gate statement is signed over the
/// exact handoff digest, outcome included.
fn seal_gate_with_outcome(
    params: SealParams<'_>,
    outcome: Outcome,
    verifier: &str,
    tag: &str,
) -> ChainLink {
    let contract_digest = digest(&params.contract);
    let handoff_commit = match &params.result_merge {
        ResultMerge::Direct {} | ResultMerge::Rebased { .. } => params.result.commit.clone(),
        ResultMerge::Merged(m) => m.handoff_commit.clone(),
    };
    let touched: BTreeSet<RepoPath> = params
        .merkle_changes
        .iter()
        .map(|c| c.path().clone())
        .collect();
    let handoff = HandoffPacket {
        task: params.contract.task,
        contract: contract_digest,
        commit: handoff_commit,
        outcome,
        summary: text("conditional CMake wiring completed inside leases"),
        facts: Vec::new(),
        artifacts: Vec::new(),
        touched,
        open: Vec::new(),
    };
    let handoff_digest = handoff.digest().expect("handoff digest");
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
    finalize_link(
        params,
        handoff,
        ChainAttestation::Gate {
            verifier: text(verifier),
            verifier_digest,
            evidence_digest,
            signature: sign_statement(verifier, &stmt),
        },
    )
}

fn blocked_gate_link() -> ChainLink {
    let anchor = num_ref(1, "snap-0");
    let result = num_ref(2, "snap-1");
    let contract = scoped_file(1738, anchor.clone(), CHAIN_RS);
    let params = SealParams::code(
        contract,
        result,
        ResultMerge::Direct {},
        WORKER,
        CHAIN_RS,
        SAMPLE_PROD_CODE,
    );
    seal_gate_with_outcome(params, incident_blocked_outcome(), GATE, "blocked-1738")
}

fn trust_for_blocked_tag() -> TrustPolicy {
    let mut trust = default_trust();
    trust.insert_gate_verifier_digest(GATE, sha("verifier:blocked-1738"));
    trust
}

#[test]
fn gate_accepted_blocked_handoff_on_unleased_paths_verifies() {
    let anchor = num_ref(1, "snap-0");
    let link = blocked_gate_link();
    let bundle = bundle_of(anchor, vec![link]);
    let receipt = verify_chain(&bundle, &trust_for_blocked_tag(), test_verify_sig)
        .expect("a gate-accepted blocked report must not be refused as link_not_done");
    assert_eq!(receipt.link_count, 1);
}

#[test]
fn gate_accepted_blocked_handoff_with_forged_signature_still_fails_closed() {
    let anchor = num_ref(1, "snap-0");
    let mut link = blocked_gate_link();
    // Replace the valid gate signature with a structurally valid signature over
    // a different message, then re-seal the proof so only the signature is bad.
    if let ChainAttestation::Gate { signature, .. } = &mut link.attestation {
        *signature = sign_bytes(GATE, b"forged statement");
    } else {
        panic!("expected gate attestation");
    }
    link.proof = proof_of(&link);
    let bundle = bundle_of(anchor, vec![link]);
    let errs = verify_chain(&bundle, &trust_for_blocked_tag(), test_verify_sig)
        .expect_err("forged gate signature must refuse the chain");
    assert!(
        errs.iter().any(|v| matches!(
            v,
            ChainViolation::InvalidAttestationSignature { index: 0, .. }
        )),
        "expected InvalidAttestationSignature, got {errs:?}"
    );
    // The outcome exemption must not mask the cryptographic failure.
    assert!(
        !errs
            .iter()
            .any(|v| matches!(v, ChainViolation::LinkNotDone { .. })),
        "LinkNotDone should be absent once a gate attestation is present: {errs:?}"
    );
}

#[test]
fn blocked_handoff_without_gate_attestation_still_refuses_link_not_done() {
    let anchor = num_ref(1, "snap-0");
    let mut link = blocked_gate_link();
    link.attestation = ChainAttestation::Unverified {};
    link.proof = proof_of(&link);
    let bundle = bundle_of(anchor, vec![link]);
    let errs = check(&bundle).expect_err("ungated blocked handoff must still be refused");
    assert!(
        errs.contains(&ChainViolation::LinkNotDone { index: 0 }),
        "expected LinkNotDone, got {errs:?}"
    );
}

#[test]
fn baseline_input_digest_round_trips_and_is_signature_bound() {
    use crate::coord::baseline::{
        BaselineAttestationStatement, BaselineCheckResult, baseline_check_digest,
    };
    let mk = |input_digest| BaselineAttestationStatement {
        commit: CommitId::new("a".repeat(40)).expect("commit"),
        registry_digest: Sha256::of(b"reg"),
        verifier_digest: Sha256::of(b"ver"),
        signer: Text::new("gate-a").expect("signer"),
        issued_at_ms: Some(1_700_000_000_000),
        results: vec![BaselineCheckResult {
            id: "cap-a".into(),
            check_digest: baseline_check_digest("test", "cargo test -p a"),
            exit: 0,
            passed: true,
            tests: 1,
            output_digest: Sha256::of(b"ok"),
            input_digest,
        }],
    };
    let legacy = mk(None);
    let legacy_bytes = legacy.encode().expect("encode legacy");
    assert!(
        !std::str::from_utf8(&legacy_bytes)
            .expect("utf8")
            .contains("input_digest")
    );
    assert_eq!(
        BaselineAttestationStatement::decode(&legacy_bytes),
        Ok(legacy)
    );
    let d1 = Sha256::of(b"closure-1");
    let d2 = Sha256::of(b"closure-2");
    let modern = mk(Some(d1));
    let modern_bytes = modern.encode().expect("encode modern");
    assert!(
        std::str::from_utf8(&modern_bytes)
            .expect("utf8")
            .contains("\"input_digest\":")
    );
    assert_eq!(
        BaselineAttestationStatement::decode(&modern_bytes),
        Ok(modern.clone())
    );
    let mut trust = TrustPolicy::default();
    trust.insert_gate_key("gate-a", [1u8; 32]);
    trust.insert_gate_verifier_digest("gate-a", Sha256::of(b"ver"));
    let sig = "A".repeat(86);
    let verify = |k: &[u8; 32], m: &[u8], _s: &[u8]| k == &[1u8; 32] && m == modern_bytes;
    assert!(modern.verify_trusted(&sig, &trust, verify));
    assert!(!mk(Some(d2)).verify_trusted(&sig, &trust, verify));
}
