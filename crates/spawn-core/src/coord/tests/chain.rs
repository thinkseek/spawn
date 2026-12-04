#![cfg(test)]

//! Positive idempotence checks and the 6 permanent adversarial negative
//! fixtures for [`crate::coord::verify_chain`].

use std::collections::BTreeSet;

use super::samples::{lease, path, sha, text};
use crate::coord::fission::MAX_CHILDREN_PER_SPLIT;
use crate::coord::{
    Acceptance, Artifact, BaseRef, Canonical, ChainAttestation, ChainBundle, ChainLink,
    ChainViolation, ContextRef, FileLockLease, HandoffPacket, Invariant, LeaseMode, LeasePath,
    NonEmpty, Outcome, ProductionSource, RepoPath, SplitEdge, TaskContract, compute_proof_digest,
    find_test_env_in_production, verify_chain,
};
use crate::id::CommitId;

fn commit(id: &str) -> CommitId {
    CommitId::new(id).expect("valid commit")
}

fn base_ref(commit_hex: &str, snap_label: &str) -> BaseRef {
    BaseRef {
        commit: commit(commit_hex),
        snapshot: sha(snap_label),
    }
}

fn full_invariants() -> BTreeSet<Invariant> {
    BTreeSet::from([
        Invariant::ProtectedPathsUntouched {
            list: sha("rsi/scenarios/protected"),
        },
        Invariant::RegistryCoversFiles,
        Invariant::BaseTestsKept,
        Invariant::NoBuildTimeCode,
        Invariant::LeasesRespected,
    ])
}

fn gate_attestation(tag: &str) -> ChainAttestation {
    ChainAttestation::Gate {
        verifier_digest: sha(&format!("verifier:{tag}")),
        evidence_digest: sha(&format!("evidence:{tag}")),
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
    }
}

fn seal_link(
    contract: TaskContract,
    result: BaseRef,
    touched: BTreeSet<RepoPath>,
    producer: &str,
    attestation: ChainAttestation,
    touched_production_sources: Vec<ProductionSource>,
) -> ChainLink {
    let contract_digest = contract.digest().expect("contract digest");
    let first_touched = touched
        .iter()
        .next()
        .cloned()
        .unwrap_or_else(|| path("crates/spawn-core/src/coord/chain.rs"));
    let handoff = HandoffPacket {
        task: contract.task,
        contract: contract_digest,
        commit: result.commit.clone(),
        outcome: Outcome::Done,
        summary: text("completed scoped slice"),
        facts: Vec::new(),
        artifacts: vec![Artifact {
            path: first_touched.clone(),
            blob: sha(&format!("blob:{first_touched}")),
        }],
        touched,
        open: Vec::new(),
    };
    let proof = compute_proof_digest(&contract.base, &contract_digest, &result, &attestation)
        .expect("proof digest");
    ChainLink {
        contract,
        handoff,
        result,
        producer: text(producer),
        attestation,
        proof,
        touched_production_sources,
    }
}

fn single_leaf_bundle() -> ChainBundle {
    let anchor = base_ref("0000000000000000000000000000000000000001", "snap-0");
    let result = base_ref("0000000000000000000000000000000000000002", "snap-1");
    let target = "crates/spawn-core/src/coord/chain.rs";
    let contract = make_contract(
        101,
        anchor.clone(),
        "Add stateless verify-chain pure check",
        BTreeSet::from([lease(LeasePath::File(path(target)), LeaseMode::Exclusive)]),
        full_invariants(),
        vec![Acceptance::Test {
            name: text("coord::tests::chain"),
        }],
    );
    let link = seal_link(
        contract,
        result,
        BTreeSet::from([path(target)]),
        "worker-alpha",
        gate_attestation("leaf-101"),
        vec![ProductionSource {
            path: path(target),
            content: "pub fn verify_chain() -> bool { true }\n".to_string(),
        }],
    );
    ChainBundle {
        anchor,
        links: NonEmpty::new(vec![link]).expect("non-empty links"),
        parent_contracts: Vec::new(),
        splits: Vec::new(),
        protected_paths: vec![path("scripts/rsi/gate.sh"), path("rsi/scenarios/protected")],
    }
}

#[test]
fn valid_single_leaf_and_split_chain_verify_and_are_idempotent() {
    let leaf = single_leaf_bundle();
    let receipt_first = verify_chain(&leaf).expect("valid single leaf verifies");
    let receipt_second = verify_chain(&leaf).expect("repeated check is idempotent");
    assert_eq!(receipt_first, receipt_second);
    assert_eq!(receipt_first.link_count, 1);

    // Review-only contract with an independent reviewer passes.
    let anchor_rev = base_ref("1111111111111111111111111111111111111111", "rev-0");
    let res_rev = base_ref("2222222222222222222222222222222222222222", "rev-1");
    let doc_path = "docs/provenance.md";
    let rev_contract = make_contract(
        102,
        anchor_rev.clone(),
        "Document chain invariants",
        BTreeSet::from([lease(LeasePath::File(path(doc_path)), LeaseMode::Exclusive)]),
        full_invariants(),
        vec![Acceptance::Review],
    );
    let rev_bundle = ChainBundle {
        anchor: anchor_rev,
        links: NonEmpty::new(vec![seal_link(
            rev_contract,
            res_rev,
            BTreeSet::from([path(doc_path)]),
            "author-agent",
            ChainAttestation::Review {
                reviewer: text("codex-reviewer"),
                evidence_digest: sha("review-102"),
            },
            Vec::new(),
        )])
        .expect("non-empty"),
        parent_contracts: Vec::new(),
        splits: Vec::new(),
        protected_paths: Vec::new(),
    };
    assert!(verify_chain(&rev_bundle).is_ok());

    let (split_bundle, expected_head) = build_three_child_split_bundle();
    let receipt_a = verify_chain(&split_bundle).expect("3-child split chain verifies");
    let receipt_b = verify_chain(&split_bundle).expect("repeated check matches");
    assert_eq!(receipt_a, receipt_b);
    assert_eq!(receipt_a.link_count, 3);
    assert_eq!(receipt_a.head, expected_head);
}

fn build_three_child_split_bundle() -> (ChainBundle, BaseRef) {
    let s0 = base_ref("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "s0");
    let s1 = base_ref("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "s1");
    let s2 = base_ref("cccccccccccccccccccccccccccccccccccccccc", "s2");
    let s3 = base_ref("dddddddddddddddddddddddddddddddddddddddd", "s3");

    let parent = make_contract(
        200,
        s0.clone(),
        "Implement verify-chain end to end",
        BTreeSet::from([lease(
            LeasePath::Dir(path("crates/spawn-core/src/coord")),
            LeaseMode::Exclusive,
        )]),
        full_invariants(),
        vec![Acceptance::Scenario {
            name: text("check-tests"),
        }],
    );
    let parent_digest = parent.digest().expect("parent digest");

    let child1 = make_contract(
        201,
        s0.clone(),
        "Core verifier",
        BTreeSet::from([lease(
            LeasePath::File(path("crates/spawn-core/src/coord/chain.rs")),
            LeaseMode::Exclusive,
        )]),
        full_invariants(),
        vec![Acceptance::Check {
            name: text("clippy"),
        }],
    );
    let child2 = make_contract(
        202,
        s1.clone(),
        "Wire exports",
        BTreeSet::from([lease(
            LeasePath::File(path("crates/spawn-core/src/coord/mod.rs")),
            LeaseMode::Exclusive,
        )]),
        full_invariants(),
        vec![Acceptance::Check {
            name: text("clippy"),
        }],
    );
    let child3 = make_contract(
        203,
        s2.clone(),
        "Unit tests",
        BTreeSet::from([lease(
            LeasePath::Dir(path("crates/spawn-core/src/coord/tests")),
            LeaseMode::Exclusive,
        )]),
        full_invariants(),
        vec![Acceptance::Test {
            name: text("coord::tests::chain"),
        }],
    );
    let child_digests = vec![
        child1.digest().expect("c1"),
        child2.digest().expect("c2"),
        child3.digest().expect("c3"),
    ];
    let links = vec![
        seal_link(
            child1,
            s1.clone(),
            BTreeSet::from([path("crates/spawn-core/src/coord/chain.rs")]),
            "resident-a",
            gate_attestation("c1"),
            Vec::new(),
        ),
        seal_link(
            child2,
            s2.clone(),
            BTreeSet::from([path("crates/spawn-core/src/coord/mod.rs")]),
            "ephemeral-b",
            gate_attestation("c2"),
            Vec::new(),
        ),
        seal_link(
            child3,
            s3.clone(),
            BTreeSet::from([path("crates/spawn-core/src/coord/tests/chain.rs")]),
            "resident-c",
            gate_attestation("c3"),
            Vec::new(),
        ),
    ];
    let bundle = ChainBundle {
        anchor: s0,
        links: NonEmpty::new(links).expect("3 links"),
        parent_contracts: vec![parent],
        splits: vec![SplitEdge {
            parent_contract: parent_digest,
            parent_depth: 0,
            children: child_digests,
        }],
        protected_paths: vec![path("scripts/rsi/gate.sh")],
    };
    (bundle, s3)
}

#[test]
fn adversarial_1_broken_chain_and_skipped_base_refused() {
    let s0 = base_ref("0000000000000000000000000000000000000001", "s0");
    let s1 = base_ref("0000000000000000000000000000000000000002", "s1");
    let s2 = base_ref("0000000000000000000000000000000000000003", "s2");

    let c0 = make_contract(
        1,
        s0.clone(),
        "First link",
        BTreeSet::from([lease(
            LeasePath::File(path("crates/spawn-core/src/coord/chain.rs")),
            LeaseMode::Exclusive,
        )]),
        full_invariants(),
        vec![Acceptance::Check {
            name: text("tests"),
        }],
    );
    // Second link illegally starts from `s0` instead of `s1` (skipped rebase).
    let c1_skipped = make_contract(
        2,
        s0.clone(),
        "Second link skipping s1",
        BTreeSet::from([lease(
            LeasePath::File(path("crates/spawn-core/src/coord/mod.rs")),
            LeaseMode::Exclusive,
        )]),
        full_invariants(),
        vec![Acceptance::Check {
            name: text("tests"),
        }],
    );

    let broken = ChainBundle {
        anchor: s0.clone(),
        links: NonEmpty::new(vec![
            seal_link(
                c0,
                s1.clone(),
                BTreeSet::from([path("crates/spawn-core/src/coord/chain.rs")]),
                "w1",
                gate_attestation("1"),
                Vec::new(),
            ),
            seal_link(
                c1_skipped,
                s2,
                BTreeSet::from([path("crates/spawn-core/src/coord/mod.rs")]),
                "w2",
                gate_attestation("2"),
                Vec::new(),
            ),
        ])
        .expect("non-empty"),
        parent_contracts: Vec::new(),
        splits: Vec::new(),
        protected_paths: Vec::new(),
    };
    let violations = verify_chain(&broken).expect_err("broken chain must fail");
    assert!(violations.contains(&ChainViolation::BrokenChainLink {
        index: 1,
        expected_base: s1,
        actual_base: s0,
    }));

    let mut bad_anchor = single_leaf_bundle();
    let expected_anchor = base_ref("ffffffffffffffffffffffffffffffffffffffff", "wrong");
    let actual_anchor = bad_anchor.anchor.clone();
    bad_anchor.anchor = expected_anchor.clone();
    let anchor_violations = verify_chain(&bad_anchor).expect_err("anchor mismatch must fail");
    assert!(anchor_violations.contains(&ChainViolation::AnchorMismatch {
        expected: expected_anchor,
        actual: actual_anchor,
    }));
}

#[test]
fn adversarial_2_fanout_over_four_and_touched_outside_scope_refused() {
    assert_fanout_over_four_refused();
    assert_out_of_scope_and_protected_refused();
    assert_sibling_lease_conflict_refused();
}

fn assert_fanout_over_four_refused() {
    let mut s = single_leaf_bundle();
    let parent = make_contract(
        300,
        s.anchor.clone(),
        "Oversized split",
        BTreeSet::from([lease(
            LeasePath::Dir(path("crates/spawn-core/src")),
            LeaseMode::Exclusive,
        )]),
        full_invariants(),
        vec![Acceptance::Check {
            name: text("tests"),
        }],
    );
    let parent_digest = parent.digest().expect("parent");
    let mut children_contracts = Vec::new();
    let mut child_digests = Vec::new();
    for idx in 0..=MAX_CHILDREN_PER_SPLIT {
        let c = make_contract(
            301 + i64::try_from(idx).expect("small index"),
            s.anchor.clone(),
            &format!("Child {idx}"),
            BTreeSet::from([lease(
                LeasePath::File(path(&format!("crates/spawn-core/src/f_{idx}.rs"))),
                LeaseMode::Exclusive,
            )]),
            full_invariants(),
            vec![Acceptance::Check {
                name: text("tests"),
            }],
        );
        child_digests.push(c.digest().expect("child"));
        children_contracts.push(c);
    }
    s.parent_contracts.push(parent);
    s.parent_contracts.extend(children_contracts);
    s.splits.push(SplitEdge {
        parent_contract: parent_digest,
        parent_depth: 2,
        children: child_digests,
    });
    let fanout_errs = verify_chain(&s).expect_err("fan-out > 4 must fail");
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

fn assert_out_of_scope_and_protected_refused() {
    let anchor = base_ref("0000000000000000000000000000000000000010", "a");
    let res = base_ref("0000000000000000000000000000000000000011", "b");
    let leased_file = "crates/spawn-core/src/coord/chain.rs";
    let outside_file = "scripts/rsi/gate.sh";
    let scope_contract = make_contract(
        310,
        anchor.clone(),
        "Scoped work",
        BTreeSet::from([lease(
            LeasePath::File(path(leased_file)),
            LeaseMode::Exclusive,
        )]),
        full_invariants(),
        vec![Acceptance::Check {
            name: text("tests"),
        }],
    );
    let out_of_scope = ChainBundle {
        anchor,
        links: NonEmpty::new(vec![seal_link(
            scope_contract,
            res,
            BTreeSet::from([path(leased_file), path(outside_file)]),
            "worker",
            gate_attestation("scope"),
            Vec::new(),
        )])
        .expect("non-empty"),
        parent_contracts: Vec::new(),
        splits: Vec::new(),
        protected_paths: vec![path("scripts/rsi/gate.sh")],
    };
    let scope_errs = verify_chain(&out_of_scope).expect_err("out-of-scope must fail");
    assert!(scope_errs.contains(&ChainViolation::TouchedOutsideScope {
        index: 0,
        path: path(outside_file),
    }));
    assert!(scope_errs.contains(&ChainViolation::ProtectedPathTouched {
        index: 0,
        path: path(outside_file),
    }));
}

fn assert_sibling_lease_conflict_refused() {
    let mut conflict_bundle = single_leaf_bundle();
    let root = make_contract(
        320,
        conflict_bundle.anchor.clone(),
        "Conflicting siblings",
        BTreeSet::from([lease(
            LeasePath::Dir(path("crates/spawn-core/src")),
            LeaseMode::Exclusive,
        )]),
        full_invariants(),
        vec![Acceptance::Check {
            name: text("tests"),
        }],
    );
    let root_digest = root.digest().expect("root");
    let sib_a = make_contract(
        321,
        conflict_bundle.anchor.clone(),
        "Sib A",
        BTreeSet::from([lease(
            LeasePath::Dir(path("crates/spawn-core/src/coord")),
            LeaseMode::Exclusive,
        )]),
        full_invariants(),
        vec![Acceptance::Check {
            name: text("tests"),
        }],
    );
    let sib_b = make_contract(
        322,
        conflict_bundle.anchor.clone(),
        "Sib B",
        BTreeSet::from([lease(
            LeasePath::File(path("crates/spawn-core/src/coord/chain.rs")),
            LeaseMode::Exclusive,
        )]),
        full_invariants(),
        vec![Acceptance::Check {
            name: text("tests"),
        }],
    );
    let d_a = sib_a.digest().expect("a");
    let d_b = sib_b.digest().expect("b");
    conflict_bundle.parent_contracts = vec![root, sib_a, sib_b];
    conflict_bundle.splits = vec![SplitEdge {
        parent_contract: root_digest,
        parent_depth: 0,
        children: vec![d_a, d_b],
    }];
    let sib_errs = verify_chain(&conflict_bundle).expect_err("sibling conflict must fail");
    assert!(sib_errs.contains(&ChainViolation::SiblingLeaseConflict {
        parent: root_digest,
        left_child: d_a,
        right_child: d_b,
    }));
}

#[test]
fn adversarial_3_child_drops_parent_invariant_refused() {
    let anchor = base_ref("0000000000000000000000000000000000000020", "a");
    let res = base_ref("0000000000000000000000000000000000000021", "b");
    let target = "crates/spawn-core/src/coord/chain.rs";

    let parent = make_contract(
        400,
        anchor.clone(),
        "Parent with full invariants",
        BTreeSet::from([lease(
            LeasePath::Dir(path("crates/spawn-core/src/coord")),
            LeaseMode::Exclusive,
        )]),
        full_invariants(),
        vec![Acceptance::Check {
            name: text("tests"),
        }],
    );
    let parent_digest = parent.digest().expect("parent");

    let mut weakened_invariants = full_invariants();
    weakened_invariants.remove(&Invariant::NoBuildTimeCode);
    let child = make_contract(
        401,
        anchor.clone(),
        "Child drops NoBuildTimeCode",
        BTreeSet::from([lease(LeasePath::File(path(target)), LeaseMode::Exclusive)]),
        weakened_invariants,
        vec![Acceptance::Check {
            name: text("tests"),
        }],
    );
    let child_digest = child.digest().expect("child");

    let bundle = ChainBundle {
        anchor,
        links: NonEmpty::new(vec![seal_link(
            child,
            res,
            BTreeSet::from([path(target)]),
            "worker",
            gate_attestation("401"),
            Vec::new(),
        )])
        .expect("non-empty"),
        parent_contracts: vec![parent],
        splits: vec![SplitEdge {
            parent_contract: parent_digest,
            parent_depth: 0,
            children: vec![child_digest],
        }],
        protected_paths: Vec::new(),
    };
    let errs = verify_chain(&bundle).expect_err("dropped invariant must fail");
    assert!(errs.contains(&ChainViolation::InvariantWeakened {
        parent: parent_digest,
        child: child_digest,
        missing: Invariant::NoBuildTimeCode,
    }));
}

#[test]
fn adversarial_4_self_verification_unverified_and_ungated_machine_acceptance_refused() {
    let base = single_leaf_bundle();
    let link0 = &base.links[0];
    let contract_digest = link0.contract.digest().expect("contract digest");

    // (a) Unverified attestation.
    let mut unverified_link = link0.clone();
    unverified_link.attestation = ChainAttestation::Unverified;
    unverified_link.proof = compute_proof_digest(
        &unverified_link.contract.base,
        &contract_digest,
        &unverified_link.result,
        &unverified_link.attestation,
    )
    .expect("proof");
    let unverified_bundle = ChainBundle {
        links: NonEmpty::new(vec![unverified_link]).expect("non-empty"),
        ..base.clone()
    };
    let unv_errs = verify_chain(&unverified_bundle).expect_err("Unverified must fail");
    assert!(unv_errs.contains(&ChainViolation::MissingIndependentVerification { index: 0 }));

    // (b) Self-review (reviewer == producer).
    let mut self_link = link0.clone();
    self_link.attestation = ChainAttestation::Review {
        reviewer: self_link.producer.clone(),
        evidence_digest: sha("self-approved"),
    };
    self_link.proof = compute_proof_digest(
        &self_link.contract.base,
        &contract_digest,
        &self_link.result,
        &self_link.attestation,
    )
    .expect("proof");
    let self_bundle = ChainBundle {
        links: NonEmpty::new(vec![self_link]).expect("non-empty"),
        ..base.clone()
    };
    let self_errs = verify_chain(&self_bundle).expect_err("self verification must fail");
    assert!(self_errs.contains(&ChainViolation::SelfVerification {
        index: 0,
        producer: link0.producer.clone(),
    }));
    // And since single_leaf_bundle requires Acceptance::Test, Review also violates gating:
    assert!(self_errs.contains(&ChainViolation::MachineAcceptanceNotGated { index: 0 }));

    // (c) Distinct reviewer, but contract requires machine Acceptance::Test.
    let mut review_for_test_link = link0.clone();
    review_for_test_link.attestation = ChainAttestation::Review {
        reviewer: text("independent-human"),
        evidence_digest: sha("lgtm"),
    };
    review_for_test_link.proof = compute_proof_digest(
        &review_for_test_link.contract.base,
        &contract_digest,
        &review_for_test_link.result,
        &review_for_test_link.attestation,
    )
    .expect("proof");
    let ungated_bundle = ChainBundle {
        links: NonEmpty::new(vec![review_for_test_link]).expect("non-empty"),
        ..base
    };
    let ungated_errs = verify_chain(&ungated_bundle).expect_err("review-only for Test must fail");
    assert!(ungated_errs.contains(&ChainViolation::MachineAcceptanceNotGated { index: 0 }));
}

#[test]
fn adversarial_5_mutated_spec_reusing_old_proof_refused() {
    let original = single_leaf_bundle();
    let old_contract_digest = original.links[0].contract.digest().expect("old digest");
    let old_proof = original.links[0].proof;

    let mut mutated_contract = original.links[0].contract.clone();
    mutated_contract.goal = text("Silently widened goal reusing old proof");
    let new_contract_digest = mutated_contract.digest().expect("new digest");
    let expected_new_proof = compute_proof_digest(
        &mutated_contract.base,
        &new_contract_digest,
        &original.links[0].result,
        &original.links[0].attestation,
    )
    .expect("new proof");

    let mut mutated_link = original.links[0].clone();
    mutated_link.contract = mutated_contract;
    let tampered = ChainBundle {
        links: NonEmpty::new(vec![mutated_link]).expect("non-empty"),
        ..original
    };
    let errs = verify_chain(&tampered).expect_err("mutated spec with old proof must fail");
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
    let anchor = base_ref("0000000000000000000000000000000000000030", "a");
    let res = base_ref("0000000000000000000000000000000000000031", "b");
    let prod_file = "crates/spawn-cli/src/integrate.rs";
    let contract = make_contract(
        600,
        anchor.clone(),
        "Update integrator",
        BTreeSet::from([lease(
            LeasePath::File(path(prod_file)),
            LeaseMode::Exclusive,
        )]),
        full_invariants(),
        vec![Acceptance::Check {
            name: text("tests"),
        }],
    );

    // Production source reading a test-only env var is rejected.
    let bad_bundle = ChainBundle {
        anchor: anchor.clone(),
        links: NonEmpty::new(vec![seal_link(
            contract.clone(),
            res.clone(),
            BTreeSet::from([path(prod_file)]),
            "worker",
            gate_attestation("600"),
            vec![ProductionSource {
                path: path(prod_file),
                content: "pub fn run() { if let Ok(_) = std::env::var(\"SPAWN_GATE_TEST_PG_FAIL\") {} }\n".to_string(),
            }],
        )])
        .expect("non-empty"),
        parent_contracts: Vec::new(),
        splits: Vec::new(),
        protected_paths: Vec::new(),
    };
    let errs = verify_chain(&bad_bundle).expect_err("test env in prod must fail");
    assert!(errs.contains(&ChainViolation::TestEnvInProduction {
        index: 0,
        path: path(prod_file),
        variable: "SPAWN_GATE_TEST_PG_FAIL".to_string(),
    }));

    // Same token inside #[cfg(test)] mod tests or comments is allowed.
    let safe_cfg_test = "\
pub fn run() -> bool { true }\n\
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

    // Whole test-only files are ignored.
    assert_eq!(
        find_test_env_in_production(
            &path("crates/spawn-cli/src/coord_cli/tests.rs"),
            "const K: &str = \"SPAWN_GATE_TEST_PG_FAIL\";\n"
        ),
        None
    );

    let clean_bundle = ChainBundle {
        anchor,
        links: NonEmpty::new(vec![seal_link(
            contract,
            res,
            BTreeSet::from([path(prod_file)]),
            "worker",
            gate_attestation("600-clean"),
            vec![ProductionSource {
                path: path(prod_file),
                content: safe_cfg_test.to_string(),
            }],
        )])
        .expect("non-empty"),
        parent_contracts: Vec::new(),
        splits: Vec::new(),
        protected_paths: Vec::new(),
    };
    assert!(verify_chain(&clean_bundle).is_ok());
}
