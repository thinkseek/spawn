#![cfg(test)]

//! Positive idempotence checks and the 6 permanent adversarial negative
//! fixtures for [`crate::coord::verify_chain`].

use std::collections::BTreeSet;

use super::samples::{lease, path, sha, text};
use crate::coord::fission::MAX_CHILDREN_PER_SPLIT;
use crate::coord::{
    Acceptance, Artifact, BaseRef, Canonical, ChainAttestation, ChainBundle, ChainLink,
    ChainReceipt, ChainViolation, ContextRef, FileLockLease, HandoffPacket, Invariant, LeaseMode,
    LeasePath, NonEmpty, Outcome, PrincipalRole, ProductionSource, RepoPath, SplitEdge,
    TaskContract, compute_proof_digest, find_test_env_in_production, verify_chain,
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
    let handoff_digest = handoff.digest().expect("handoff digest");
    let producer = text(producer);
    let proof = compute_proof_digest(
        &contract_digest,
        &handoff_digest,
        &result,
        &producer,
        &attestation,
        &touched_production_sources,
    )
    .expect("proof digest");
    ChainLink {
        contract,
        handoff,
        result,
        producer,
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

fn reseal_link_with(mut link: ChainLink, attestation: ChainAttestation) -> ChainLink {
    let contract_digest = link.contract.digest().expect("contract digest");
    let handoff_digest = link.handoff.digest().expect("handoff digest");
    link.attestation = attestation;
    link.proof = compute_proof_digest(
        &contract_digest,
        &handoff_digest,
        &link.result,
        &link.producer,
        &link.attestation,
        &link.touched_production_sources,
    )
    .expect("proof");
    link
}

#[test]
fn adversarial_4_self_verification_unverified_and_ungated_machine_acceptance_refused() {
    let base = single_leaf_bundle();
    let link0 = &base.links[0];

    // (a) Unverified attestation.
    let unverified_link = reseal_link_with(link0.clone(), ChainAttestation::Unverified);
    let unverified_bundle = ChainBundle {
        links: NonEmpty::new(vec![unverified_link]).expect("non-empty"),
        ..base.clone()
    };
    let unv_errs = verify_chain(&unverified_bundle).expect_err("Unverified must fail");
    assert!(unv_errs.contains(&ChainViolation::MissingIndependentVerification { index: 0 }));

    // (b) Self-review (reviewer == producer).
    let self_link = reseal_link_with(
        link0.clone(),
        ChainAttestation::Review {
            reviewer: link0.producer.clone(),
            evidence_digest: sha("self-approved"),
        },
    );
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
    let review_for_test_link = reseal_link_with(
        link0.clone(),
        ChainAttestation::Review {
            reviewer: text("independent-human"),
            evidence_digest: sha("lgtm"),
        },
    );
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
    let orig = &original.links[0];
    let old_contract_digest = orig.contract.digest().expect("old digest");
    let handoff_digest = orig.handoff.digest().expect("handoff digest");
    let old_proof = orig.proof;

    let mut mutated_contract = orig.contract.clone();
    mutated_contract.goal = text("Silently widened goal reusing old proof");
    let new_contract_digest = mutated_contract.digest().expect("new digest");
    let expected_new_proof = compute_proof_digest(
        &new_contract_digest,
        &handoff_digest,
        &orig.result,
        &orig.producer,
        &orig.attestation,
        &orig.touched_production_sources,
    )
    .expect("new proof");

    let mut mutated_link = orig.clone();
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

fn scoped_contract(task: i64, base: BaseRef, lease_path: LeasePath) -> TaskContract {
    make_contract(
        task,
        base,
        &format!("Scoped task {task}"),
        BTreeSet::from([lease(lease_path, LeaseMode::Exclusive)]),
        full_invariants(),
        vec![Acceptance::Check {
            name: text("tests"),
        }],
    )
}

#[test]
fn split_graph_integrity_refuses_cycles_multi_parent_dup_edges_and_depth_lies() {
    assert_split_cycle_and_self_loop_refused();
    assert_shared_child_and_duplicate_parent_refused();
    assert_depth_lie_refused_while_two_level_tree_passes();
}

fn assert_split_cycle_and_self_loop_refused() {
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
    let p_d = p.digest().expect("p");
    let c_d = c.digest().expect("c");

    bundle.parent_contracts = vec![p, c];
    bundle.splits = vec![
        SplitEdge {
            parent_contract: p_d,
            parent_depth: 0,
            children: vec![c_d],
        },
        SplitEdge {
            parent_contract: c_d,
            parent_depth: 1,
            children: vec![p_d],
        },
    ];
    let cycle_errs = verify_chain(&bundle).expect_err("2-node split cycle must fail");
    assert!(
        cycle_errs
            .iter()
            .any(|err| matches!(err, ChainViolation::SplitCycle { .. })),
        "{cycle_errs:?}"
    );

    bundle.splits = vec![SplitEdge {
        parent_contract: p_d,
        parent_depth: 0,
        children: vec![p_d],
    }];
    let self_loop_errs = verify_chain(&bundle).expect_err("self-loop split must fail");
    assert!(self_loop_errs.contains(&ChainViolation::SplitCycle { contract: p_d }));
}

fn assert_shared_child_and_duplicate_parent_refused() {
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
    let c = base_leaf.links[0].contract.clone();
    let p1_d = p1.digest().expect("p1");
    let p2_d = p2.digest().expect("p2");
    let c_d = c.digest().expect("c");

    let shared_child = ChainBundle {
        parent_contracts: vec![p1.clone(), p2],
        splits: vec![
            SplitEdge {
                parent_contract: p1_d,
                parent_depth: 0,
                children: vec![c_d],
            },
            SplitEdge {
                parent_contract: p2_d,
                parent_depth: 0,
                children: vec![c_d],
            },
        ],
        ..base_leaf.clone()
    };
    let shared_errs = verify_chain(&shared_child).expect_err("shared child must fail");
    assert!(
        shared_errs.contains(&ChainViolation::SplitChildMultipleParents {
            child: c_d,
            first_parent: p1_d,
            second_parent: p2_d,
        })
    );

    let mut children = Vec::new();
    let mut digests = Vec::new();
    for idx in 0_i64..6 {
        let child = scoped_contract(
            720 + idx,
            base_leaf.anchor.clone(),
            LeasePath::File(path(&format!("crates/spawn-core/src/part_{idx}.rs"))),
        );
        digests.push(child.digest().expect("child"));
        children.push(child);
    }
    let mut parents = vec![p1];
    parents.extend(children);
    let dup_parent = ChainBundle {
        parent_contracts: parents,
        splits: vec![
            SplitEdge {
                parent_contract: p1_d,
                parent_depth: 0,
                children: digests[..3].to_vec(),
            },
            SplitEdge {
                parent_contract: p1_d,
                parent_depth: 0,
                children: digests[3..].to_vec(),
            },
        ],
        ..base_leaf
    };
    let dup_errs = verify_chain(&dup_parent).expect_err("duplicate parent edge must fail");
    assert!(dup_errs.contains(&ChainViolation::DuplicateSplitParent { parent: p1_d }));
}

fn assert_depth_lie_refused_while_two_level_tree_passes() {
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
    let p0_d = p0.digest().expect("p0");
    let c1_d = c1.digest().expect("c1");
    let c2_d = c2.digest().expect("c2");
    let c3_d = c3.digest().expect("c3");

    let dishonest = ChainBundle {
        parent_contracts: vec![p0.clone(), c1.clone(), c2.clone()],
        splits: vec![
            SplitEdge {
                parent_contract: p0_d,
                parent_depth: 0,
                children: vec![c1_d],
            },
            SplitEdge {
                parent_contract: c1_d,
                parent_depth: 0,
                children: vec![c2_d],
            },
            SplitEdge {
                parent_contract: c2_d,
                parent_depth: 0,
                children: vec![c3_d],
            },
        ],
        ..base_leaf.clone()
    };
    let errs = verify_chain(&dishonest).expect_err("dishonest depth chain must fail");
    assert!(errs.contains(&ChainViolation::SplitDepthMismatch {
        parent: c1_d,
        declared_depth: 0,
        derived_depth: 1,
    }));
    assert!(errs.contains(&ChainViolation::SplitDepthMismatch {
        parent: c2_d,
        declared_depth: 0,
        derived_depth: 2,
    }));
    assert!(errs.contains(&ChainViolation::DepthLimitExceeded {
        parent: c2_d,
        parent_depth: 2,
        max_depth: 2,
    }));

    // Honest 2-level tree (root depth 0 -> c1 depth 1 -> c3) passes.
    let honest = ChainBundle {
        parent_contracts: vec![p0, c1],
        splits: vec![
            SplitEdge {
                parent_contract: p0_d,
                parent_depth: 0,
                children: vec![c1_d],
            },
            SplitEdge {
                parent_contract: c1_d,
                parent_depth: 1,
                children: vec![c3_d],
            },
        ],
        ..base_leaf
    };
    assert!(verify_chain(&honest).is_ok());
}

#[test]
fn handoff_source_and_bundle_mutations_bind_proof_and_chain_digest() {
    assert_handoff_and_source_tampering_refused();
    assert_resealed_mutations_change_chain_digest();
}

fn assert_handoff_and_source_tampering_refused() {
    let base = single_leaf_bundle();
    let orig = &base.links[0];

    let mut summary_tamper = orig.clone();
    summary_tamper.handoff.summary = text("TAMPERED summary reusing old proof");
    summary_tamper.handoff.artifacts[0].blob = sha("tampered-blob");
    let summary_errs = verify_chain(&ChainBundle {
        links: NonEmpty::new(vec![summary_tamper]).expect("non-empty"),
        ..base.clone()
    })
    .expect_err("tampered handoff summary/artifact reusing old proof must fail");
    assert!(
        summary_errs
            .iter()
            .any(|err| matches!(err, ChainViolation::ProofDigestMismatch { index: 0, .. }))
    );

    let mut task_tamper = orig.clone();
    task_tamper.handoff.task = 999;
    let task_errs = verify_chain(&ChainBundle {
        links: NonEmpty::new(vec![task_tamper]).expect("non-empty"),
        ..base.clone()
    })
    .expect_err("mismatched handoff task must fail");
    assert!(task_errs.contains(&ChainViolation::HandoffTaskMismatch {
        index: 0,
        contract_task: orig.contract.task,
        handoff_task: 999,
    }));
    assert!(
        task_errs
            .iter()
            .any(|err| matches!(err, ChainViolation::ProofDigestMismatch { index: 0, .. }))
    );

    let mut source_tamper = orig.clone();
    source_tamper.touched_production_sources.clear();
    let src_errs = verify_chain(&ChainBundle {
        links: NonEmpty::new(vec![source_tamper]).expect("non-empty"),
        ..base.clone()
    })
    .expect_err("dropped touched source reusing old proof must fail");
    assert!(
        src_errs
            .iter()
            .any(|err| matches!(err, ChainViolation::ProofDigestMismatch { index: 0, .. }))
    );

    let mut producer_tamper = orig.clone();
    producer_tamper.producer = text("spoofed-producer");
    let prod_errs = verify_chain(&ChainBundle {
        links: NonEmpty::new(vec![producer_tamper]).expect("non-empty"),
        ..base
    })
    .expect_err("changed producer reusing old proof must fail");
    assert!(
        prod_errs
            .iter()
            .any(|err| matches!(err, ChainViolation::ProofDigestMismatch { index: 0, .. }))
    );
}

fn assert_resealed_mutations_change_chain_digest() {
    let base = single_leaf_bundle();
    let base_receipt = verify_chain(&base).expect("baseline valid");

    let mut link_mod = base.links[0].clone();
    link_mod.handoff.summary = text("Changed summary resealed");
    link_mod.handoff.artifacts[0].blob = sha("new-blob");
    let contract_digest = link_mod.contract.digest().expect("c");
    let handoff_digest = link_mod.handoff.digest().expect("h");
    link_mod.proof = compute_proof_digest(
        &contract_digest,
        &handoff_digest,
        &link_mod.result,
        &link_mod.producer,
        &link_mod.attestation,
        &link_mod.touched_production_sources,
    )
    .expect("proof");
    let resealed_receipt = verify_chain(&ChainBundle {
        links: NonEmpty::new(vec![link_mod]).expect("non-empty"),
        ..base.clone()
    })
    .expect("resealed handoff mutation verifies");
    assert_ne!(resealed_receipt.chain_digest, base_receipt.chain_digest);

    let mut protected_mod = base.clone();
    protected_mod.protected_paths.push(path("deploy/prod.sh"));
    let protected_receipt = verify_chain(&protected_mod).expect("updated protected paths verify");
    assert_ne!(protected_receipt.chain_digest, base_receipt.chain_digest);

    let parent = scoped_contract(
        750,
        base.anchor.clone(),
        LeasePath::Dir(path("crates/spawn-core/src/coord")),
    );
    let parent_digest = parent.digest().expect("parent");
    let split_mod = ChainBundle {
        parent_contracts: vec![parent],
        splits: vec![SplitEdge {
            parent_contract: parent_digest,
            parent_depth: 0,
            children: vec![base.links[0].contract.digest().expect("leaf")],
        }],
        ..base
    };
    let split_receipt = verify_chain(&split_mod).expect("added split verifies");
    assert_ne!(split_receipt.chain_digest, base_receipt.chain_digest);
}

fn verify_review_identity(
    producer: &str,
    reviewer: &str,
) -> Result<ChainReceipt, Vec<ChainViolation>> {
    let anchor = base_ref("0000000000000000000000000000000000000040", "id-0");
    let res = base_ref("0000000000000000000000000000000000000041", "id-1");
    let doc = "docs/spec.md";
    let contract = make_contract(
        800,
        anchor.clone(),
        "Verify principal identity checks",
        BTreeSet::from([lease(LeasePath::File(path(doc)), LeaseMode::Exclusive)]),
        full_invariants(),
        vec![Acceptance::Review],
    );
    let link = seal_link(
        contract,
        res,
        BTreeSet::from([path(doc)]),
        producer,
        ChainAttestation::Review {
            reviewer: text(reviewer),
            evidence_digest: sha("review-evidence"),
        },
        Vec::new(),
    );
    verify_chain(&ChainBundle {
        anchor,
        links: NonEmpty::new(vec![link]).expect("non-empty"),
        parent_contracts: Vec::new(),
        splits: Vec::new(),
        protected_paths: Vec::new(),
    })
}

#[test]
fn principal_identity_rejects_invisible_control_case_and_homoglyph_spoofs() {
    assert!(verify_review_identity("worker-cli", "independent-reviewer").is_ok());

    let zwsp_errs = verify_review_identity("worker-cli", "worker-cli\u{200b}")
        .expect_err("zero-width space reviewer spoof must fail");
    assert!(
        zwsp_errs.contains(&ChainViolation::InvalidPrincipalIdentity {
            index: 0,
            role: PrincipalRole::Reviewer,
            identity: text("worker-cli\u{200b}"),
        })
    );
    assert!(zwsp_errs.contains(&ChainViolation::SelfVerification {
        index: 0,
        producer: text("worker-cli"),
    }));

    let newline_errs =
        verify_review_identity("worker-cli", "worker-cli\n").expect_err("newline spoof must fail");
    assert!(
        newline_errs.contains(&ChainViolation::InvalidPrincipalIdentity {
            index: 0,
            role: PrincipalRole::Reviewer,
            identity: text("worker-cli\n"),
        })
    );
    assert!(newline_errs.contains(&ChainViolation::SelfVerification {
        index: 0,
        producer: text("worker-cli"),
    }));

    let case_errs =
        verify_review_identity("worker-cli", "WORKER-CLI").expect_err("case spoof must fail");
    assert!(case_errs.contains(&ChainViolation::SelfVerification {
        index: 0,
        producer: text("worker-cli"),
    }));

    let homoglyph_errs = verify_review_identity("worker-cli", "w\u{043e}rker-cli")
        .expect_err("Cyrillic homoglyph must fail");
    assert!(
        homoglyph_errs.contains(&ChainViolation::InvalidPrincipalIdentity {
            index: 0,
            role: PrincipalRole::Reviewer,
            identity: text("w\u{043e}rker-cli"),
        })
    );

    let bad_prod = verify_review_identity("worker-cli\u{200b}", "independent-reviewer")
        .expect_err("invalid producer identity must fail");
    assert!(
        bad_prod.contains(&ChainViolation::InvalidPrincipalIdentity {
            index: 0,
            role: PrincipalRole::Producer,
            identity: text("worker-cli\u{200b}"),
        })
    );
}

#[test]
fn adr013_scanner_blocks_lexical_evasions_and_preserves_legitimate_code() {
    assert_rust_lexical_evasions_and_safe_constructs();
    assert_shell_ts_go_py_lexical_evasions();
    assert_r2_residual_scanner_evasions_and_controls();
}

fn assert_rust_lexical_evasions_and_safe_constructs() {
    let rs = path("crates/spawn-core/src/lib.rs");

    // B01: char literal `'{'` inside #[cfg(test)] must not desync braces.
    let b01 = "#[cfg(test)]\nmod tests { fn x() { let c = '{'; } }\npub fn run() { let _ = std::env::var(\"SPAWN_GATE_TEST_PG_FAIL\"); }\n";
    assert_eq!(
        find_test_env_in_production(&rs, b01).as_deref(),
        Some("SPAWN_GATE_TEST_PG_FAIL")
    );

    // Raw string brace inside #[cfg(test)], fake #[cfg(test)] string, unclosed #[cfg(test)], bottom #![cfg(test)].
    assert_eq!(
        find_test_env_in_production(
            &rs,
            "#[cfg(test)]\nmod t { fn f() { let _ = r#\"{\"#; } }\npub fn p() { let _ = \"SPAWN_GATE_TEST_PG_FAIL\"; }\n"
        )
        .as_deref(),
        Some("SPAWN_GATE_TEST_PG_FAIL")
    );
    assert_eq!(
        find_test_env_in_production(
            &rs,
            "pub fn p() { let _ = \"#[cfg(test)]\"; let _ = \"SPAWN_GATE_TEST_PG_FAIL\"; }\n"
        )
        .as_deref(),
        Some("SPAWN_GATE_TEST_PG_FAIL")
    );
    assert_eq!(
        find_test_env_in_production(&rs, "#[cfg(test)] fn x() { SPAWN_GATE_TEST_PG_FAIL\n")
            .as_deref(),
        Some("SPAWN_GATE_TEST_PG_FAIL")
    );
    assert_eq!(
        find_test_env_in_production(
            &rs,
            "pub fn run() { let _ = \"SPAWN_GATE_TEST_PG_FAIL\"; }\n#![cfg(test)]\n"
        )
        .as_deref(),
        Some("SPAWN_GATE_TEST_PG_FAIL")
    );
    assert_eq!(
        find_test_env_in_production(&rs, "pub fn f() {} /* SPAWN_GATE_TEST_PG_FAIL").as_deref(),
        Some("SPAWN_GATE_TEST_PG_FAIL")
    );

    // S05 / S06: lifetimes + line comments + block comments + non-mod #[cfg(test)] fn remain allowed.
    assert_eq!(
        find_test_env_in_production(&rs, "pub fn f<'a>() {}\n// SPAWN_GATE_TEST_PG_FAIL\n"),
        None
    );
    assert_eq!(
        find_test_env_in_production(&rs, "pub fn f() {} /* SPAWN_GATE_TEST_PG_FAIL */\n"),
        None
    );
    assert_eq!(
        find_test_env_in_production(
            &rs,
            "#[cfg(test)]\nfn test_only() { let _ = \"SPAWN_GATE_TEST_PG_FAIL\"; }\npub fn ok() {}\n"
        ),
        None
    );
}

fn assert_shell_ts_go_py_lexical_evasions() {
    let sh = path("scripts/deploy.sh");
    // B02 + S09: `${x:-#}` and mid-word `a#` must not hide tokens, while real `#` comments do.
    assert_eq!(
        find_test_env_in_production(&sh, "echo ${x:-#} $SPAWN_GATE_TEST_PG_FAIL\n").as_deref(),
        Some("SPAWN_GATE_TEST_PG_FAIL")
    );
    assert_eq!(
        find_test_env_in_production(&sh, "echo a#SPAWN_GATE_TEST_PG_FAIL\n").as_deref(),
        Some("SPAWN_GATE_TEST_PG_FAIL")
    );
    assert_eq!(
        find_test_env_in_production(&sh, "# SPAWN_GATE_TEST_PG_FAIL\necho ok\n"),
        None
    );

    let ts = path("web/src/app.ts");
    // B03: template literal URL `//` must not truncate the line; unclosed `/*` fails closed.
    assert_eq!(
        find_test_env_in_production(
            &ts,
            "const u = `https://example.com//x`; process.env.SPAWN_GATE_TEST_PG_FAIL = \"1\";\n"
        )
        .as_deref(),
        Some("SPAWN_GATE_TEST_PG_FAIL")
    );
    assert_eq!(
        find_test_env_in_production(&ts, "/* SPAWN_GATE_TEST_PG_FAIL */ export const x = 1;\n"),
        None
    );
    assert_eq!(
        find_test_env_in_production(&ts, "export const x = 1; /* SPAWN_GATE_TEST_PG_FAIL")
            .as_deref(),
        Some("SPAWN_GATE_TEST_PG_FAIL")
    );

    let go = path("cmd/agent/main.go");
    // S14: Go backtick raw strings ignore backslash escapes and URL `//`.
    assert_eq!(
        find_test_env_in_production(
            &go,
            "u := `https://example.com//x`; _ = os.Getenv(\"SPAWN_GATE_TEST_PG_FAIL\")\n"
        )
        .as_deref(),
        Some("SPAWN_GATE_TEST_PG_FAIL")
    );
    assert_eq!(
        find_test_env_in_production(
            &go,
            "p := `C:\\`; _ = os.Getenv(\"SPAWN_GATE_TEST_PG_FAIL\")\n"
        )
        .as_deref(),
        Some("SPAWN_GATE_TEST_PG_FAIL")
    );

    let py = path("scripts/check.py");
    assert_eq!(
        find_test_env_in_production(&py, "s = \"\"\"\n#\n\"\"\"\n# SPAWN_GATE_TEST_PG_FAIL\n"),
        None
    );
    assert_eq!(
        find_test_env_in_production(
            &py,
            "s = \"\"\"#\"\"\"; x = os.environ[\"SPAWN_GATE_TEST_PG_FAIL\"]\n"
        )
        .as_deref(),
        Some("SPAWN_GATE_TEST_PG_FAIL")
    );
}

fn assert_r2_residual_scanner_evasions_and_controls() {
    let sh = path("scripts/deploy.sh");
    for heredoc in [
        "cat <<'EOF'\n# SPAWN_GATE_TEST_PG_FAIL\nEOF\n",
        "cat <<EOF\n# SPAWN_GATE_TEST_PG_FAIL\nEOF\n",
        "cat <<-EOF\n\t# SPAWN_GATE_TEST_PG_FAIL\n\tEOF\n# safe trailing\n",
    ] {
        assert_eq!(
            find_test_env_in_production(&sh, heredoc).as_deref(),
            Some("SPAWN_GATE_TEST_PG_FAIL")
        );
    }
    assert_eq!(
        find_test_env_in_production(
            &sh,
            "cat <<'EOF'\nharmless\nEOF\n# SPAWN_GATE_TEST_PG_FAIL\n"
        ),
        None
    );
    assert_eq!(
        find_test_env_in_production(&sh, "x=$(( 1 << 2 )) # SPAWN_GATE_TEST_PG_FAIL\n"),
        None
    );

    let ts = path("web/src/app.ts");
    for evasion in [
        "const s = `x${`https://e//y`}z`; process.env.SPAWN_GATE_TEST_PG_FAIL = \"1\";\n",
        "const s = `a${ { k: `https://e//y` }.k }b`; process.env.SPAWN_GATE_TEST_PG_FAIL = \"1\";\n",
        "const re = /^https?:\\/\\//; process.env.SPAWN_GATE_TEST_PG_FAIL = \"1\";\n",
        "if (ok) /^https?:\\/\\//; process.env.SPAWN_GATE_TEST_PG_FAIL = \"1\";\n",
        "const x = 1\n/^https?:\\/\\//; process.env.SPAWN_GATE_TEST_PG_FAIL = \"1\";\n",
        "const re = /https:\\/[/]\\//g; process.env.SPAWN_GATE_TEST_PG_FAIL = \"1\";\n",
    ] {
        assert_eq!(
            find_test_env_in_production(&ts, evasion).as_deref(),
            Some("SPAWN_GATE_TEST_PG_FAIL"),
            "failed on TS case: {evasion}"
        );
    }
    assert_eq!(
        find_test_env_in_production(&ts, "const x = a / b; // SPAWN_GATE_TEST_PG_FAIL\n"),
        None
    );
    assert_eq!(
        find_test_env_in_production(&ts, "const x = foo(a) / b // SPAWN_GATE_TEST_PG_FAIL\n"),
        None
    );

    let rs = path("crates/spawn-core/src/lib.rs");
    assert_eq!(
        find_test_env_in_production(
            &rs,
            "#[cfg(all(test, unix))]\nmod t { const K: &str = \"SPAWN_GATE_TEST_PG_FAIL\"; }\npub fn ok() {}\n"
        ),
        None
    );
}

#[test]
fn adr_013_documentation_files_ignored_while_scripts_under_docs_are_caught() {
    for doc_path in [
        "docs/fleet-architecture.md",
        "README.md",
        "docs/NOTES.MD",
        "docs/notes.txt",
        "docs/guide.rst",
        "docs/spec.adoc",
    ] {
        assert_eq!(
            find_test_env_in_production(
                &path(doc_path),
                "Example: `SPAWN_TEST_DATABASE_URL=postgres://...` and `SPAWN_GATE_TEST_PG_FAIL=1`"
            ),
            None,
            "doc file {doc_path} must not trigger ADR-013 false positives"
        );
    }

    assert_eq!(
        find_test_env_in_production(
            &path("docs/scripts/helper.sh"),
            "#!/usr/bin/env bash\nSPAWN_GATE_TEST_PG_FAIL=1\n"
        )
        .as_deref(),
        Some("SPAWN_GATE_TEST_PG_FAIL")
    );
    assert_eq!(
        find_test_env_in_production(
            &path("docs/tool.py"),
            "import os\nx = os.environ[\"SPAWN_TEST_DB\"]\n"
        )
        .as_deref(),
        Some("SPAWN_TEST_DB")
    );
}
