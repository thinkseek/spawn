#![cfg(test)]

//! Positive, negative, and adversarial tests for the unified `.intent` DSL,
//! node clarity rules, refinement proofs, and `verify_chain` integration.

use std::collections::{BTreeMap, BTreeSet};

use super::chain::{sign_statement, test_pubkey, test_verify_sig};
use super::samples::{lease, path, sha, text};
use crate::coord::{
    Acceptance, Artifact, AttestationKind, AttestationStatement, BaseRef, Canonical,
    ChainAttestation, ChainBundle, ChainLink, ChainViolation, ContextRef, HandoffPacket,
    IntentChain, IntentSpec, IntentViolation, Invariant, LeaseMode, LeasePath, MerkleFileChange,
    NonEmpty, Outcome, PrincipalRole, ProductionSource, ProofInputs, RefinementEdge, ResultMerge,
    ReviewAttestationStatement, Sha256, TaskContract, Text, TightnessCheck, TightnessCheckKind,
    TrustPolicy, Witness, WitnessOracle, compute_proof_digest, format_witness_dsl,
    merkle_changes_digest, parse_intent_document, parse_intent_dsl, render_adversarial_brief,
    review_attestation_statement_bytes, verify_chain, verify_intent_chain, verify_intent_node,
    verify_refinement_edge,
};
use crate::id::CommitId;

const PROTECTED_LIST_TEXT: &str = "scripts/rsi/gate.sh\n!docs/\n";
const GATE: &str = "gate-intent";
const WORKER: &str = "worker-intent";
const SAMPLE_DSL: &str = r"
# Unified intent chain covering DSL, conservation oracle, and cross-model tightness
node root-delivery
  must_hold: delivery scorecard accounts for all wall-clock phases
  must_not: silently drop unclassified events
  positive p_budget oracle=conservation:unaccounted_ms: zero unaccounted phase drift
  positive p_test oracle=test:coord::intent_roundtrip: canonical bytes stay deterministic
  counterexample c_gaming oracle=check:cargo-test: literal pass without phase sum fails
  tightness adversarial_spec_gaming author=model-family-a reviewer=model-family-b exploits=c_gaming
  tightness blind_round_trip author=model-family-a reviewer=model-family-c

node leaf-accounting
  must_hold: delivery scorecard accounts for all wall-clock phases
  must_hold: phase accounting sums to total_ms
  must_not: silently drop unclassified events
  must_not: fabricate synthetic phase durations
  positive p_budget oracle=conservation:unaccounted_ms:0: zero unaccounted phase drift
  counterexample c_gaming oracle=check:cargo-test: literal pass without phase sum fails

node leaf-canonical
  must_hold: canonical wire bytes stay stable across intent=None contracts
  must_not: silently drop unclassified events
  positive p_test oracle=test:coord::intent_roundtrip: canonical bytes stay deterministic
  counterexample c_extra oracle=scenario:golden-compat: golden context fixture byte mismatch rejected

refine root-delivery -> leaf-accounting, leaf-canonical
  cover p_budget -> leaf-accounting
  cover p_test -> leaf-canonical
  cover c_gaming -> leaf-accounting
";

fn t64(s: &str) -> Text<64> {
    Text::new(s).expect("valid Text<64>")
}

fn t120(s: &str) -> Text<120> {
    Text::new(s).expect("valid Text<120>")
}

fn t200(s: &str) -> Text<200> {
    Text::new(s).expect("valid Text<200>")
}

fn t400(s: &str) -> Text<400> {
    Text::new(s).expect("valid Text<400>")
}

fn pos(id: &str, claim: &str, oracle: Option<WitnessOracle>) -> Witness {
    Witness::Positive {
        id: t64(id),
        claim: t400(claim),
        oracle,
    }
}

fn ce(id: &str, claim: &str, oracle: Option<WitnessOracle>) -> Witness {
    Witness::Counterexample {
        id: t64(id),
        claim: t400(claim),
        oracle,
    }
}

fn spec(
    id: &str,
    must_hold: &[&str],
    must_not: &[&str],
    witnesses: Vec<Witness>,
    tightness_checks: Vec<TightnessCheck>,
) -> IntentSpec {
    IntentSpec {
        id: t120(id),
        must_hold: NonEmpty::new(must_hold.iter().map(|s| t400(s)).collect()).expect("must_hold"),
        must_not: NonEmpty::new(must_not.iter().map(|s| t400(s)).collect()).expect("must_not"),
        witnesses: NonEmpty::new(witnesses).expect("witnesses"),
        tightness_checks,
    }
}

fn check_oracle(name: &str) -> WitnessOracle {
    WitnessOracle::Check { name: t200(name) }
}

fn test_oracle(name: &str) -> WitnessOracle {
    WitnessOracle::Test { name: t200(name) }
}

fn scenario_oracle(name: &str) -> WitnessOracle {
    WitnessOracle::Scenario { name: t200(name) }
}

fn conservation_oracle(metric: &str, max_violation: u64) -> WitnessOracle {
    WitnessOracle::Conservation {
        metric: t120(metric),
        max_violation,
    }
}

fn base_ref(n: u64, snap: &str) -> BaseRef {
    BaseRef {
        commit: CommitId::new(format!("{n:0>40x}")).expect("commit"),
        snapshot: sha(snap),
    }
}

fn trust_policy() -> TrustPolicy {
    let mut trust = TrustPolicy::default();
    trust.insert_gate_key(GATE, test_pubkey(GATE));
    for tag in ["t1", "t2", "t3"] {
        trust.insert_gate_verifier_digest(GATE, sha(&format!("verifier:{tag}")));
    }
    trust.insert_producer_key(WORKER, test_pubkey(WORKER));
    trust
}

fn protected_sha() -> Sha256 {
    Sha256::of(PROTECTED_LIST_TEXT.as_bytes())
}

fn base_invariants() -> BTreeSet<Invariant> {
    BTreeSet::from([
        Invariant::ProtectedPathsUntouched {
            list: protected_sha(),
        },
        Invariant::RegistryCoversFiles {},
        Invariant::BaseTestsKept {},
        Invariant::NoBuildTimeCode {},
        Invariant::LeasesRespected {},
    ])
}

fn contract_with_intent(
    task: i64,
    base: BaseRef,
    rel: &str,
    acceptance: Vec<Acceptance>,
    intent: Option<IntentSpec>,
) -> TaskContract {
    TaskContract {
        task,
        revision: 1,
        mission: 19,
        source: text("spawn"),
        base,
        goal: text(&format!("intent task {task}")),
        non_goals: vec![text("no unrelated edits")],
        leases: BTreeSet::from([lease(LeasePath::File(path(rel)), LeaseMode::Exclusive)]),
        invariants: base_invariants(),
        acceptance: NonEmpty::new(acceptance).expect("acceptance"),
        context: ContextRef {
            bundle: sha("bundle-intent"),
            through_event: 7,
        },
        split_from: None,
        intent,
    }
}

fn seal_link(contract: TaskContract, result: BaseRef, rel: &str, tag: &str) -> ChainLink {
    seal_link_with_producer(contract, result, rel, tag, WORKER, None)
}

fn seal_link_with_producer(
    contract: TaskContract,
    result: BaseRef,
    rel: &str,
    tag: &str,
    producer_id: &str,
    producer_model: Option<&str>,
) -> ChainLink {
    let code = "pub fn intent_ok() -> bool { true }\n";
    let contract_digest = contract.digest().expect("contract digest");
    let merkle_changes = vec![MerkleFileChange::Modified {
        path: path(rel),
        base_blob: sha(&format!("base:{rel}")),
        result_blob: Sha256::of(code.as_bytes()),
    }];
    let handoff = HandoffPacket {
        task: contract.task,
        contract: contract_digest,
        commit: result.commit.clone(),
        outcome: Outcome::Done {},
        summary: text("completed intent slice"),
        facts: Vec::new(),
        artifacts: vec![Artifact {
            blob: sha(&format!("art:{rel}")),
            path: path(rel),
        }],
        touched: BTreeSet::from([path(rel)]),
        open: Vec::new(),
    };
    let handoff_digest = handoff.digest().expect("handoff digest");
    let (verifier_digest, evidence_digest) = (
        sha(&format!("verifier:{tag}")),
        sha(&format!("evidence:{tag}")),
    );
    let producer = text(producer_id);
    let producer_model = producer_model.map(t200);
    let stmt = AttestationStatement {
        contract: contract_digest,
        handoff: handoff_digest,
        producer: producer.clone(),
        producer_model: producer_model.clone(),
        result: result.clone(),
        result_merge: ResultMerge::Direct {},
        acceptance: contract.acceptance.clone(),
        merkle_changes_digest: merkle_changes_digest(&merkle_changes),
        signer: text(GATE),
        kind: AttestationKind::Gate {
            verifier_digest,
            evidence_digest,
        },
    };
    let sources = vec![ProductionSource {
        path: path(rel),
        content: code.to_string(),
    }];
    let attestation = ChainAttestation::Gate {
        verifier: text(GATE),
        verifier_digest,
        evidence_digest,
        signature: sign_statement(GATE, &stmt),
    };
    let result_merge = ResultMerge::Direct {};
    let proof = compute_proof_digest(&ProofInputs {
        contract: &contract_digest,
        handoff: &handoff_digest,
        result: &result,
        result_merge: &result_merge,
        producer: &producer,
        producer_model: producer_model.as_ref(),
        attestation: &attestation,
        merkle_changes: &merkle_changes,
        sources: &sources,
    })
    .expect("proof");
    ChainLink {
        contract,
        handoff,
        producer,
        producer_model,
        result,
        result_merge,
        merkle_changes,
        touched_production_sources: sources,
        attestation,
        proof,
    }
}

fn bundle_of(anchor: BaseRef, links: Vec<ChainLink>) -> ChainBundle {
    ChainBundle {
        anchor,
        links: NonEmpty::new(links).expect("links"),
        protected_paths: Vec::new(),
        protected_lists: BTreeMap::from([(protected_sha(), PROTECTED_LIST_TEXT.to_string())]),
    }
}

#[test]
fn dsl_and_json_parse_identically_and_verify_with_deterministic_receipt() {
    let from_dsl = parse_intent_dsl(SAMPLE_DSL).expect("DSL must parse");
    let from_doc_dsl = parse_intent_document(SAMPLE_DSL.as_bytes()).expect("auto DSL");
    assert_eq!(from_dsl, from_doc_dsl);

    let json = serde_json::to_string_pretty(&from_dsl).expect("serialize JSON");
    let from_doc_json = parse_intent_document(json.as_bytes()).expect("auto JSON");
    assert_eq!(from_dsl, from_doc_json);

    let r1 = verify_intent_chain(&from_dsl, true).expect("chain must verify");
    let r2 = verify_intent_chain(&from_doc_json, true).expect("JSON chain must verify");
    assert_eq!(r1, r2);
    assert_eq!(r1.node_count, 3);
    assert_eq!(r1.edge_count, 1);

    // Canonical round-trip of IntentSpec
    let root = &from_dsl.nodes.as_slice()[0];
    let bytes = root.encode().expect("encode canonical");
    let decoded = IntentSpec::decode(&bytes).expect("decode canonical");
    assert_eq!(root, &decoded);

    // Witness oracle parsing: conservation default 0 vs explicit :0 and Rust :: test path
    let p_budget = &root.witnesses.as_slice()[0];
    assert_eq!(
        p_budget.oracle(),
        Some(&conservation_oracle("unaccounted_ms", 0))
    );
    let p_test = &root.witnesses.as_slice()[1];
    assert_eq!(
        p_test.oracle(),
        Some(&test_oracle("coord::intent_roundtrip"))
    );
}

#[test]
fn dsl_parser_handles_colons_in_claims_and_rejects_malformed_inputs() {
    let dsl = r"
node colon-node
  must_hold: status: ok (ratio 1:1)
  must_not: silent drop: never
  positive p1: claim mentions oracle=not_an_oracle and 2:3
  counterexample c1 oracle=conservation:latency_ms:5 : exceeds 5ms: fail
  tightness blind_round_trip author=a reviewer=b exploits=
";
    let chain = parse_intent_dsl(dsl).expect("valid colon DSL");
    let n = &chain.nodes.as_slice()[0];
    assert_eq!(n.witnesses.as_slice()[0].oracle(), None);
    assert_eq!(
        n.witnesses.as_slice()[1].oracle(),
        Some(&conservation_oracle("latency_ms", 5))
    );
    assert!(n.tightness_checks[0].surviving_exploits.is_empty());

    for bad in [
        "",
        "must_hold: outside node",
        "cover w1 -> c1",
        "node bad id\n  must_hold: x\n  must_not: y\n  positive p1: ok",
        "node n1\n  must_hold: x\n  must_not: y",
        "node n1\n  must_hold: x\n  must_not: y\n  positive p1 bad_tok oracle=check:a: claim",
        "node n1\n  must_hold: x\n  must_not: y\n  positive p1 oracle=bogus:a: claim",
        "node n1\n  must_hold: x\n  must_not: y\n  positive p1 oracle=conservation:m:nan: claim",
        "node n1\n  must_hold: x\n  must_not: y\n  positive p1: ok\n  tightness unknown author=a reviewer=b",
        "node n1\n  must_hold: x\n  must_not: y\n  positive p1: ok\n  tightness blind_round_trip author=a author=c reviewer=b",
        "node n1\n  must_hold: x\n  must_not: y\n  positive p1: ok\n  counterexample c1: bad\n  tightness blind_round_trip author=a reviewer=b exploits=c1 exploits=c1",
        "node a\n  must_hold: x\n  must_not: y\n  positive p1: ok\nrefine a -> b\n  cover p1 -> b\n  cover p1 -> b",
    ] {
        assert!(parse_intent_dsl(bad).is_err(), "expected error for: {bad}");
    }
}

#[test]
fn verify_intent_node_rejects_clarity_oracle_and_tightness_violations() {
    let missing_ce = spec(
        "n-no-ce",
        &["goal"],
        &["forbid"],
        vec![pos("p1", "ok", None)],
        vec![],
    );
    let vs = verify_intent_node(&missing_ce, true);
    assert!(vs.contains(&IntentViolation::MissingCounterexampleWitness {
        node_id: t120("n-no-ce"),
    }));
    assert!(vs.contains(&IntentViolation::UnanchoredWitness {
        node_id: t120("n-no-ce"),
        witness_id: t64("p1"),
    }));

    let missing_pos = spec(
        "n-no-pos",
        &["goal"],
        &["forbid"],
        vec![ce("c1", "fail", Some(check_oracle("lint")))],
        vec![],
    );
    assert!(verify_intent_node(&missing_pos, true).contains(
        &IntentViolation::MissingPositiveWitness {
            node_id: t120("n-no-pos"),
        }
    ));

    let bad_node = spec(
        "n-bad",
        &["Keep Ledger Clean"],
        &["  keep ledger clean  "],
        vec![
            pos("dup", "ok", Some(check_oracle("c"))),
            ce("dup", "also bad", Some(check_oracle("c"))),
        ],
        vec![
            TightnessCheck {
                kind: TightnessCheckKind::AdversarialSpecGaming {},
                author_id: t120("Model-A"),
                reviewer_id: t120(" model-a\u{200b} "),
                surviving_exploits: vec![t64("unclosed-x")],
            },
            TightnessCheck {
                kind: TightnessCheckKind::BlindRoundTrip {},
                author_id: t120("model-a"),
                reviewer_id: t120("model-b"),
                surviving_exploits: vec![t64("dup")],
            },
        ],
    );
    let vs = verify_intent_node(&bad_node, false);
    assert!(vs.contains(&IntentViolation::DuplicateWitnessId {
        node_id: t120("n-bad"),
        witness_id: t64("dup"),
    }));
    assert!(vs.contains(&IntentViolation::BoundaryOverlap {
        node_id: t120("n-bad"),
        claim: t400("  keep ledger clean  "),
    }));
    assert!(vs.contains(&IntentViolation::SelfReviewedTightness {
        node_id: t120("n-bad"),
        actor_id: t120("Model-A"),
    }));
    assert!(vs.contains(&IntentViolation::UnclosedExploit {
        node_id: t120("n-bad"),
        exploit_id: t64("unclosed-x"),
    }));
    // "dup" IS closed by the Counterexample witness "dup", so it must NOT trigger UnclosedExploit.
    assert!(!vs.contains(&IntentViolation::UnclosedExploit {
        node_id: t120("n-bad"),
        exploit_id: t64("dup"),
    }));
}

#[test]
fn verify_refinement_edge_enforces_monotonicity_sufficiency_necessity_and_distinctness() {
    let parent = spec(
        "p",
        &["root goal"],
        &["no secret leak", "no silent drop"],
        vec![
            pos("w-pos", "holds", Some(test_oracle("t1"))),
            ce("w-ce", "rejects gaming", Some(check_oracle("c1"))),
            pos("w-unmapped", "must be mapped", None),
        ],
        vec![],
    );
    // Child 1: drops "no silent drop", downgrades w-pos oracle to None, swaps w-ce polarity!
    let c1 = spec(
        "c1",
        &["same goal"],
        &["no secret leak"],
        vec![
            pos("w-pos", "holds", None),
            pos("w-ce", "wrong polarity", Some(check_oracle("c1"))),
            ce("c1-ce", "local ce", Some(check_oracle("c1"))),
        ],
        vec![],
    );
    // Child 2: orphan (no mapped witness), AND identical must_hold as c1 (SiblingSemanticDuplicate)
    let c2 = spec(
        "c2",
        &["  SAME GOAL "],
        &["no secret leak", "no silent drop"],
        vec![
            pos("c2-p", "ok", Some(test_oracle("t2"))),
            ce("c2-ce", "bad", Some(check_oracle("c2"))),
        ],
        vec![],
    );

    let nodes = BTreeMap::from([("p", &parent), ("c1", &c1), ("c2", &c2)]);
    let edge = RefinementEdge {
        parent_id: t120("p"),
        child_ids: NonEmpty::new(vec![
            t120("c1"),
            t120("c2"),
            t120("c1"),
            t120("p"),
            t120("ghost"),
        ])
        .expect("children"),
        witness_map: BTreeMap::from([
            (t64("w-pos"), NonEmpty::new(vec![t120("c1")]).expect("m")),
            (
                t64("w-ce"),
                NonEmpty::new(vec![t120("c1"), t120("undeclared")]).expect("m"),
            ),
        ]),
    };

    let vs = verify_refinement_edge(&edge, &nodes);
    for expected in [
        IntentViolation::DuplicateChild {
            parent_id: t120("p"),
            child_id: t120("c1"),
        },
        IntentViolation::SelfRefinement { node_id: t120("p") },
        IntentViolation::MissingNode {
            node_id: t120("ghost"),
        },
        IntentViolation::MissingNode {
            node_id: t120("undeclared"),
        },
        IntentViolation::ParentWitnessUncovered {
            parent_id: t120("p"),
            witness_id: t64("w-unmapped"),
        },
        IntentViolation::WitnessOracleDowngraded {
            parent_id: t120("p"),
            child_id: t120("c1"),
            witness_id: t64("w-pos"),
        },
        IntentViolation::ChildMissingMappedWitness {
            parent_id: t120("p"),
            child_id: t120("c1"),
            witness_id: t64("w-ce"),
        },
        IntentViolation::OrphanChildNode {
            parent_id: t120("p"),
            child_id: t120("c2"),
        },
        IntentViolation::ParentMustNotDropped {
            parent_id: t120("p"),
            child_id: t120("c1"),
            must_not: t400("no silent drop"),
        },
        IntentViolation::SiblingSemanticDuplicate {
            parent_id: t120("p"),
            left_child: t120("c1"),
            right_child: t120("c2"),
        },
    ] {
        assert!(vs.contains(&expected), "missing {expected:?} in {vs:?}");
    }
}

#[test]
fn verify_refinement_edge_rejects_swapped_oracle() {
    let parent = spec(
        "p",
        &["root goal"],
        &["no secret leak", "no silent drop"],
        vec![
            pos("w-pos", "holds", Some(test_oracle("t1"))),
            ce("w-ce", "rejects gaming", Some(check_oracle("c1"))),
            pos("w-unmapped", "must be mapped", None),
        ],
        vec![],
    );
    let c_swapped = spec(
        "c-swap",
        &["root goal"],
        &["no secret leak", "no silent drop"],
        vec![
            pos("w-pos", "holds", Some(test_oracle("different-test"))),
            ce("w-ce", "rejects gaming", Some(check_oracle("c1"))),
            pos("w-unmapped", "must be mapped", None),
        ],
        vec![],
    );
    let nodes2 = BTreeMap::from([("p", &parent), ("c-swap", &c_swapped)]);
    let edge2 = RefinementEdge {
        parent_id: t120("p"),
        child_ids: NonEmpty::new(vec![t120("c-swap")]).expect("c"),
        witness_map: BTreeMap::from([
            (
                t64("w-pos"),
                NonEmpty::new(vec![t120("c-swap")]).expect("m"),
            ),
            (t64("w-ce"), NonEmpty::new(vec![t120("c-swap")]).expect("m")),
            (
                t64("w-unmapped"),
                NonEmpty::new(vec![t120("c-swap")]).expect("m"),
            ),
        ]),
    };
    assert_eq!(
        verify_refinement_edge(&edge2, &nodes2),
        vec![IntentViolation::WitnessOracleDowngraded {
            parent_id: t120("p"),
            child_id: t120("c-swap"),
            witness_id: t64("w-pos"),
        }]
    );
}

#[test]
fn verify_intent_chain_detects_cycles_duplicates_and_leaf_oracle_requirement() {
    let a = spec(
        "a",
        &["goal a"],
        &["no a"],
        vec![pos("w1", "ok", None), ce("w2", "bad", None)],
        vec![],
    );
    let b = spec(
        "b",
        &["goal b"],
        &["no a"],
        vec![pos("w1", "ok", None), ce("w2", "bad", None)],
        vec![],
    );
    let cyclic = IntentChain {
        nodes: NonEmpty::new(vec![a.clone(), b.clone()]).expect("nodes"),
        edges: vec![
            RefinementEdge {
                parent_id: t120("a"),
                child_ids: NonEmpty::new(vec![t120("b")]).expect("c"),
                witness_map: BTreeMap::from([
                    (t64("w1"), NonEmpty::new(vec![t120("b")]).expect("m")),
                    (t64("w2"), NonEmpty::new(vec![t120("b")]).expect("m")),
                ]),
            },
            RefinementEdge {
                parent_id: t120("b"),
                child_ids: NonEmpty::new(vec![t120("a")]).expect("c"),
                witness_map: BTreeMap::from([
                    (t64("w1"), NonEmpty::new(vec![t120("a")]).expect("m")),
                    (t64("w2"), NonEmpty::new(vec![t120("a")]).expect("m")),
                ]),
            },
        ],
    };
    let errs = verify_intent_chain(&cyclic, false).expect_err("must reject cycle");
    assert!(
        errs.iter()
            .any(|v| matches!(v, IntentViolation::RefinementCycle { .. })),
        "expected RefinementCycle in {errs:?}"
    );

    // Non-leaf node may omit oracles when leaf_oracles == true; leaf node may NOT.
    let parent_unanchored = spec(
        "parent",
        &["root"],
        &["no-drop"],
        vec![pos("w1", "ok", None), ce("w2", "bad", None)],
        vec![],
    );
    let leaf_anchored = spec(
        "leaf",
        &["root", "leaf goal"],
        &["no-drop"],
        vec![
            pos("w1", "ok", Some(check_oracle("chk"))),
            ce("w2", "bad", Some(test_oracle("tst"))),
        ],
        vec![],
    );
    let valid = IntentChain {
        nodes: NonEmpty::new(vec![parent_unanchored.clone(), leaf_anchored]).expect("nodes"),
        edges: vec![RefinementEdge {
            parent_id: t120("parent"),
            child_ids: NonEmpty::new(vec![t120("leaf")]).expect("c"),
            witness_map: BTreeMap::from([
                (t64("w1"), NonEmpty::new(vec![t120("leaf")]).expect("m")),
                (t64("w2"), NonEmpty::new(vec![t120("leaf")]).expect("m")),
            ]),
        }],
    };
    assert!(verify_intent_chain(&valid, true).is_ok());

    // Duplicate node IDs are rejected
    let dup = IntentChain {
        nodes: NonEmpty::new(vec![parent_unanchored.clone(), parent_unanchored]).expect("nodes"),
        edges: vec![],
    };
    let dup_errs = verify_intent_chain(&dup, false).expect_err("dup");
    assert!(dup_errs.contains(&IntentViolation::DuplicateNodeId {
        node_id: t120("parent"),
    }));
}

#[test]
fn golden_task_contract_without_intent_stays_byte_identical() {
    let golden = include_bytes!("../../../testdata/context-v1/task-contract.ctx");
    let decoded = TaskContract::decode(golden).expect("decode golden task contract");
    assert!(decoded.intent.is_none());
    let reencoded = decoded.encode().expect("re-encode golden task contract");
    assert_eq!(reencoded.as_slice(), golden.as_slice());
}

#[test]
fn verify_chain_enforces_single_link_intent_and_acceptance_anchoring() {
    let anchor = base_ref(1, "s0");
    let r1 = base_ref(2, "s1");
    let rel = "crates/spawn-core/src/coord/intent.rs";

    let valid_intent = spec(
        "link-node",
        &["link goal"],
        &["no leak"],
        vec![
            pos("p-check", "check passes", Some(check_oracle("fmt"))),
            pos("p-test", "test passes", Some(test_oracle("intent_ok"))),
            pos(
                "p-cons",
                "zero unaccounted",
                Some(conservation_oracle("unaccounted_ms", 0)),
            ),
            ce("c-scen", "gaming rejected", Some(scenario_oracle("adv-1"))),
        ],
        vec![TightnessCheck {
            kind: TightnessCheckKind::AdversarialSpecGaming {},
            author_id: t120("claude"),
            reviewer_id: t120("codex"),
            surviving_exploits: vec![t64("c-scen")],
        }],
    );

    let full_acceptance = vec![
        Acceptance::Check { name: text("fmt") },
        Acceptance::Test {
            name: text("intent_ok"),
        },
        Acceptance::Scenario {
            name: text("adv-1"),
        },
    ];

    let ok_contract = contract_with_intent(
        10,
        anchor.clone(),
        rel,
        full_acceptance,
        Some(valid_intent.clone()),
    );
    let ok_bundle = bundle_of(
        anchor.clone(),
        vec![seal_link_with_producer(
            ok_contract,
            r1.clone(),
            rel,
            "t1",
            WORKER,
            Some("claude-opus-4-5"),
        )],
    );
    verify_chain(&ok_bundle, &trust_policy(), test_verify_sig).expect("valid intent link passes");

    // Missing `Acceptance::Scenario { name: "adv-1" }` must fail with WitnessAcceptanceUnmatched.
    let missing_acc_contract = contract_with_intent(
        10,
        anchor.clone(),
        rel,
        vec![
            Acceptance::Check { name: text("fmt") },
            Acceptance::Test {
                name: text("intent_ok"),
            },
        ],
        Some(valid_intent),
    );
    let missing_acc_bundle = bundle_of(
        anchor.clone(),
        vec![seal_link_with_producer(
            missing_acc_contract,
            r1.clone(),
            rel,
            "t1",
            WORKER,
            Some("claude-opus-4-5"),
        )],
    );
    let errs = verify_chain(&missing_acc_bundle, &trust_policy(), test_verify_sig)
        .expect_err("unmatched oracle must fail");
    assert!(
        errs.contains(&ChainViolation::IntentViolation {
            index: 0,
            violation: IntentViolation::WitnessAcceptanceUnmatched {
                node_id: t120("link-node"),
                witness_id: t64("c-scen"),
                oracle: scenario_oracle("adv-1"),
            },
        }),
        "got {errs:?}"
    );
}

#[test]
fn verify_chain_rejects_self_reviewed_tightness_in_link() {
    let anchor = base_ref(1, "s0");
    let r1 = base_ref(2, "s1");
    let rel = "crates/spawn-core/src/coord/intent.rs";
    let self_rev = spec(
        "self-rev-node",
        &["goal"],
        &["no leak"],
        vec![
            pos("p1", "ok", Some(check_oracle("fmt"))),
            ce("c1", "bad", Some(check_oracle("fmt"))),
        ],
        vec![TightnessCheck {
            kind: TightnessCheckKind::BlindRoundTrip {},
            author_id: t120("same-model"),
            reviewer_id: t120("SAME-MODEL"),
            surviving_exploits: vec![],
        }],
    );
    let bad_contract = contract_with_intent(
        11,
        anchor.clone(),
        rel,
        vec![Acceptance::Check { name: text("fmt") }],
        Some(self_rev),
    );
    let bad_bundle = bundle_of(
        anchor,
        vec![seal_link_with_producer(
            bad_contract,
            r1,
            rel,
            "t1",
            WORKER,
            Some("claude-opus-4-5"),
        )],
    );
    let errs = verify_chain(&bad_bundle, &trust_policy(), test_verify_sig)
        .expect_err("self-reviewed intent must fail");
    assert!(errs.contains(&ChainViolation::IntentViolation {
        index: 0,
        violation: IntentViolation::SelfReviewedTightness {
            node_id: t120("self-rev-node"),
            actor_id: t120("same-model"),
        },
    }));
}

#[test]
fn refinement_blocks_claim_drift_must_hold_uncovered_and_punctuation_bypass() {
    let parent = spec(
        "root",
        &["Keep Ledger Clean.", "Deliver every phase"],
        &["No Silent Drop!"],
        vec![
            pos("w1", "Every phase accounted.", Some(check_oracle("c1"))),
            ce("w2", "gaming rejected!", Some(check_oracle("c1"))),
        ],
        vec![],
    );
    let child = spec(
        "child",
        &["keep ledger clean"],
        &["no silent drop"],
        vec![
            pos(
                "w1",
                "Only some phases accounted.",
                Some(check_oracle("c1")),
            ),
            ce("w2", "gaming rejected", Some(check_oracle("c1"))),
        ],
        vec![],
    );
    let nodes = BTreeMap::from([("root", &parent), ("child", &child)]);
    let edge = RefinementEdge {
        parent_id: t120("root"),
        child_ids: NonEmpty::new(vec![t120("child")]).expect("children"),
        witness_map: BTreeMap::from([
            (t64("w1"), NonEmpty::new(vec![t120("child")]).expect("m")),
            (t64("w2"), NonEmpty::new(vec![t120("child")]).expect("m")),
        ]),
    };
    let vs = verify_refinement_edge(&edge, &nodes);
    assert!(vs.contains(&IntentViolation::WitnessClaimDrifted {
        parent_id: t120("root"),
        child_id: t120("child"),
        witness_id: t64("w1"),
    }));
    assert!(vs.contains(&IntentViolation::ParentMustHoldUncovered {
        parent_id: t120("root"),
        must_hold: t400("Deliver every phase"),
    }));
    assert!(!vs.contains(&IntentViolation::WitnessClaimDrifted {
        parent_id: t120("root"),
        child_id: t120("child"),
        witness_id: t64("w2"),
    }));
    assert!(!vs.contains(&IntentViolation::ParentMustNotDropped {
        parent_id: t120("root"),
        child_id: t120("child"),
        must_not: t400("No Silent Drop!"),
    }));
}

#[test]
fn norm_text_punctuation_blocks_boundary_overlap_and_sibling_duplicate() {
    let overlap = spec(
        "punct",
        &["Keep Ledger Clean."],
        &["keep, ledger: clean!"],
        vec![
            pos("p", "ok", Some(check_oracle("c"))),
            ce("c", "bad", Some(check_oracle("c"))),
        ],
        vec![],
    );
    assert!(
        verify_intent_node(&overlap, true).contains(&IntentViolation::BoundaryOverlap {
            node_id: t120("punct"),
            claim: t400("keep, ledger: clean!"),
        })
    );
    let dup_parent = spec(
        "dp",
        &["g"],
        &["n"],
        vec![
            pos("w1", "ok", Some(check_oracle("c"))),
            ce("w2", "bad", Some(check_oracle("c"))),
        ],
        vec![],
    );
    let mk_child = |id: &str, hold: &str| {
        spec(
            id,
            &[hold],
            &["n"],
            vec![
                pos("w1", "ok", Some(check_oracle("c"))),
                ce("w2", "bad", Some(check_oracle("c"))),
            ],
            vec![],
        )
    };
    let c1 = mk_child("d1", "g");
    let c2 = mk_child("d2", " G. ");
    let dnodes = BTreeMap::from([("dp", &dup_parent), ("d1", &c1), ("d2", &c2)]);
    let dedge = RefinementEdge {
        parent_id: t120("dp"),
        child_ids: NonEmpty::new(vec![t120("d1"), t120("d2")]).expect("c"),
        witness_map: BTreeMap::from([
            (
                t64("w1"),
                NonEmpty::new(vec![t120("d1"), t120("d2")]).expect("m"),
            ),
            (
                t64("w2"),
                NonEmpty::new(vec![t120("d1"), t120("d2")]).expect("m"),
            ),
        ]),
    };
    assert!(verify_refinement_edge(&dedge, &dnodes).contains(
        &IntentViolation::SiblingSemanticDuplicate {
            parent_id: t120("dp"),
            left_child: t120("d1"),
            right_child: t120("d2"),
        }
    ));
}

#[test]
fn conservation_allows_tightening_and_enforces_metric_oracles_and_machine_acceptance() {
    let cons = |v: u64| {
        vec![
            pos(
                "w1",
                "ok",
                Some(WitnessOracle::Conservation {
                    metric: t120("unaccounted_ms"),
                    max_violation: v,
                }),
            ),
            ce(
                "w2",
                "bad",
                Some(WitnessOracle::Conservation {
                    metric: t120("unaccounted_ms"),
                    max_violation: v,
                }),
            ),
        ]
    };
    let parent = spec("con", &["g"], &["n"], cons(5), vec![]);
    let tight = spec("tight", &["g"], &["n"], cons(0), vec![]);
    let nodes = BTreeMap::from([("con", &parent), ("tight", &tight)]);
    let edge = |cid: &str| RefinementEdge {
        parent_id: t120("con"),
        child_ids: NonEmpty::new(vec![t120(cid)]).expect("c"),
        witness_map: BTreeMap::from([
            (t64("w1"), NonEmpty::new(vec![t120(cid)]).expect("m")),
            (t64("w2"), NonEmpty::new(vec![t120(cid)]).expect("m")),
        ]),
    };
    assert!(verify_refinement_edge(&edge("tight"), &nodes).is_empty());
    let loose = spec("loose", &["g"], &["n"], cons(6), vec![]);
    let lnodes = BTreeMap::from([("con", &parent), ("loose", &loose)]);
    let vs = verify_refinement_edge(&edge("loose"), &lnodes);
    assert!(vs.contains(&IntentViolation::WitnessOracleDowngraded {
        parent_id: t120("con"),
        child_id: t120("loose"),
        witness_id: t64("w1"),
    }));
    let other = spec(
        "other",
        &["g"],
        &["n"],
        vec![
            pos("w1", "ok", Some(conservation_oracle("wall_clock_ms", 0))),
            ce("w2", "bad", Some(conservation_oracle("wall_clock_ms", 0))),
        ],
        vec![],
    );
    let onodes = BTreeMap::from([("con", &parent), ("other", &other)]);
    assert!(verify_refinement_edge(&edge("other"), &onodes).contains(
        &IntentViolation::WitnessOracleDowngraded {
            parent_id: t120("con"),
            child_id: t120("other"),
            witness_id: t64("w1"),
        }
    ));
    let bad_metric = spec(
        "bad-metric",
        &["g"],
        &["n"],
        vec![
            pos("w1", "ok", Some(conservation_oracle("Bad Metric!", 0))),
            ce("w2", "bad", Some(conservation_oracle("unaccounted_ms", 0))),
        ],
        vec![],
    );
    assert!(verify_intent_node(&bad_metric, true).contains(
        &IntentViolation::InvalidConservationMetric {
            node_id: t120("bad-metric"),
            witness_id: t64("w1"),
            metric: t120("Bad Metric!"),
        }
    ));
}

#[test]
fn verify_link_enforces_oracles_and_conservation_machine_acceptance() {
    let anchor = base_ref(1, "s0");
    let r1 = base_ref(2, "s1");
    let rel = "crates/spawn-core/src/coord/intent.rs";
    let unanchored = spec(
        "link-unanchored",
        &["goal"],
        &["no"],
        vec![
            pos("p", "ok", None),
            ce("c", "bad", Some(check_oracle("fmt"))),
        ],
        vec![],
    );
    let contract = contract_with_intent(
        20,
        anchor.clone(),
        rel,
        vec![Acceptance::Check { name: text("fmt") }],
        Some(unanchored),
    );
    let bundle = bundle_of(
        anchor.clone(),
        vec![seal_link(contract, r1.clone(), rel, "t1")],
    );
    let errs = verify_chain(&bundle, &trust_policy(), test_verify_sig)
        .expect_err("unanchored link witness must fail");
    assert!(errs.contains(&ChainViolation::IntentViolation {
        index: 0,
        violation: IntentViolation::UnanchoredWitness {
            node_id: t120("link-unanchored"),
            witness_id: t64("p"),
        },
    }));

    let review_only = spec(
        "link-cons-review",
        &["goal"],
        &["no"],
        vec![
            pos("p", "ok", Some(conservation_oracle("unaccounted_ms", 0))),
            ce("c", "bad", Some(conservation_oracle("unaccounted_ms", 0))),
        ],
        vec![],
    );
    let contract = contract_with_intent(
        21,
        anchor.clone(),
        rel,
        vec![Acceptance::Review {}],
        Some(review_only),
    );
    let bundle = bundle_of(anchor, vec![seal_link(contract, r1, rel, "t1")]);
    let errs = verify_chain(&bundle, &trust_policy(), test_verify_sig)
        .expect_err("conservation oracle needs machine acceptance");
    assert!(errs.contains(&ChainViolation::IntentViolation {
        index: 0,
        violation: IntentViolation::WitnessAcceptanceUnmatched {
            node_id: t120("link-cons-review"),
            witness_id: t64("p"),
            oracle: conservation_oracle("unaccounted_ms", 0),
        },
    }));
}

#[test]
fn refinement_blocks_ghost_cover_witness_and_disconnected_shadow_nodes() {
    let parent = spec(
        "p",
        &["g"],
        &["n"],
        vec![
            pos("w1", "ok", Some(check_oracle("c"))),
            ce("w2", "bad", Some(check_oracle("c"))),
        ],
        vec![],
    );
    let child = spec(
        "c",
        &["g"],
        &["n"],
        vec![
            pos("w1", "ok", Some(check_oracle("c"))),
            ce("w2", "bad", Some(check_oracle("c"))),
        ],
        vec![],
    );
    let nodes = BTreeMap::from([("p", &parent), ("c", &child)]);
    let edge = RefinementEdge {
        parent_id: t120("p"),
        child_ids: NonEmpty::new(vec![t120("c")]).expect("c"),
        witness_map: BTreeMap::from([
            (t64("w1"), NonEmpty::new(vec![t120("c")]).expect("m")),
            (t64("w2"), NonEmpty::new(vec![t120("c")]).expect("m")),
            (t64("ghost"), NonEmpty::new(vec![t120("c")]).expect("m")),
        ]),
    };
    assert_eq!(
        verify_refinement_edge(&edge, &nodes),
        vec![IntentViolation::UnknownCoverWitness {
            parent_id: t120("p"),
            witness_id: t64("ghost"),
        }]
    );
    let shadow = spec(
        "shadow",
        &["g"],
        &["n"],
        vec![
            pos("w1", "ok", Some(check_oracle("c"))),
            ce("w2", "bad", Some(check_oracle("c"))),
        ],
        vec![],
    );
    let chain = IntentChain {
        nodes: NonEmpty::new(vec![
            spec(
                "a",
                &["g"],
                &["n"],
                vec![
                    pos("w1", "ok", Some(check_oracle("c"))),
                    ce("w2", "bad", Some(check_oracle("c"))),
                ],
                vec![],
            ),
            child.clone(),
            shadow,
        ])
        .expect("nodes"),
        edges: vec![RefinementEdge {
            parent_id: t120("a"),
            child_ids: NonEmpty::new(vec![t120("c")]).expect("c"),
            witness_map: BTreeMap::from([
                (t64("w1"), NonEmpty::new(vec![t120("c")]).expect("m")),
                (t64("w2"), NonEmpty::new(vec![t120("c")]).expect("m")),
            ]),
        }],
    };
    let errs = verify_intent_chain(&chain, false).expect_err("shadow node must fail");
    assert!(errs.contains(&IntentViolation::DisconnectedNode {
        node_id: t120("shadow"),
    }));
}

#[test]
fn tightness_blocks_same_model_family_and_producer_family_self_review() {
    let node = spec(
        "family-node",
        &["goal"],
        &["no leak"],
        vec![
            pos("p1", "ok", Some(check_oracle("fmt"))),
            ce("c1", "bad", Some(check_oracle("fmt"))),
        ],
        vec![
            TightnessCheck {
                kind: TightnessCheckKind::AdversarialSpecGaming {},
                author_id: t120("claude-opus-4"),
                reviewer_id: t120("claude-sonnet-4"),
                surviving_exploits: vec![],
            },
            TightnessCheck {
                kind: TightnessCheckKind::BlindRoundTrip {},
                author_id: t120("model-a"),
                reviewer_id: t120("model-a-v2"),
                surviving_exploits: vec![],
            },
        ],
    );
    let vs = verify_intent_node(&node, true);
    assert!(vs.contains(&IntentViolation::SelfReviewedTightness {
        node_id: t120("family-node"),
        actor_id: t120("claude-opus-4"),
    }));
    assert!(vs.contains(&IntentViolation::SelfReviewedTightness {
        node_id: t120("family-node"),
        actor_id: t120("model-a"),
    }));
    assert_eq!(
        crate::coord::intent::model_family("Claude Opus 5.5"),
        "claude"
    );
    assert_eq!(crate::coord::intent::model_family("model-a-v2"), "model-a");
    assert!(crate::coord::same_model_family(
        "claude-opus-4",
        "claude-sonnet-4"
    ));
    assert!(!crate::coord::same_model_family("claude-opus-4", "gpt-5"));

    let overlap_metrics = crate::coord::delivery_conservation_metrics(&serde_json::json!({
        "overall": { "events": { "unclassified": { "x": 3 } } },
        "activity_window": { "events": { "unclassified": { "x": 3 } } }
    }));
    assert_eq!(overlap_metrics.get("unclassified_events").copied(), Some(3));

    let anchor = base_ref(1, "s0");
    let r1 = base_ref(2, "s1");
    let rel = "crates/spawn-core/src/coord/intent.rs";
    let producer_self = spec(
        "producer-self",
        &["goal"],
        &["no leak"],
        vec![
            pos("p1", "ok", Some(check_oracle("fmt"))),
            ce("c1", "bad", Some(check_oracle("fmt"))),
        ],
        vec![TightnessCheck {
            kind: TightnessCheckKind::BlindRoundTrip {},
            author_id: t120("claude-opus-5-5"),
            reviewer_id: t120("worker-intent-v2"),
            surviving_exploits: vec![],
        }],
    );
    let contract = contract_with_intent(
        40,
        anchor.clone(),
        rel,
        vec![Acceptance::Check { name: text("fmt") }],
        Some(producer_self),
    );
    let bundle = bundle_of(
        anchor,
        vec![seal_link_with_producer(
            contract,
            r1,
            rel,
            "t1",
            WORKER,
            Some("worker-intent-v3"),
        )],
    );
    let errs = verify_chain(&bundle, &trust_policy(), test_verify_sig)
        .expect_err("producer family reviewer must fail");
    assert!(errs.contains(&ChainViolation::IntentViolation {
        index: 0,
        violation: IntentViolation::SelfReviewedTightness {
            node_id: t120("producer-self"),
            actor_id: t120("worker-intent-v2"),
        },
    }));
}

#[test]
fn model_family_normalizes_provider_prefixes_and_effort_suffixes() {
    assert_eq!(
        crate::coord::intent::model_family("anthropic/claude-sonnet-4-5"),
        "claude"
    );
    assert_eq!(
        crate::coord::intent::model_family("google/gemini-4-high"),
        "gemini"
    );
    assert_eq!(crate::coord::intent::model_family("openai/gpt-5"), "gpt");
    assert_eq!(
        crate::coord::intent::model_family("acme/model-a-v2-high"),
        "model-a"
    );
    for qwen in [
        "qwen2.5-72b-instruct",
        "qwen3-235b",
        "qwen-max",
        "alibaba/qwen2.5-coder-32b",
    ] {
        assert_eq!(
            crate::coord::intent::model_family(qwen),
            "qwen",
            "{qwen} must normalize to the qwen family"
        );
    }
    for mistral in [
        "mistral-large-latest",
        "mixtral-8x22b-instruct",
        "codestral-latest",
        "mistralai/mistral-small",
    ] {
        assert_eq!(
            crate::coord::intent::model_family(mistral),
            "mistral",
            "{mistral} must normalize to the mistral family"
        );
    }
    assert!(crate::coord::same_model_family(
        "qwen2.5-72b-instruct",
        "qwen3-235b-a22b"
    ));
    assert!(crate::coord::same_model_family(
        "mistral-large-latest",
        "mixtral-8x7b"
    ));
    assert!(crate::coord::same_model_family(
        "codestral-latest",
        "mistral-small"
    ));
    assert!(!crate::coord::same_model_family(
        "qwen2.5-72b",
        "mistral-large"
    ));
    assert!(crate::coord::same_model_family(
        "anthropic/claude-opus-4-5",
        "claude-sonnet-4-5"
    ));
    for (a, b) in [
        ("anthropic/claude-opus-4", "claude-sonnet-4"),
        ("openai/gpt-5", "gpt-5"),
        ("google/gemini-4-pro", "gemini-3"),
        ("openai/o3", "o3"),
        ("deepseek/deepseek-r1", "deepseek-v3"),
        ("aws-claude-opus-4", "claude-sonnet-4"),
    ] {
        assert!(
            crate::coord::same_model_family(a, b),
            "vendor-prefixed {a} vs {b} must share a family"
        );
    }
    assert!(!crate::coord::same_model_family(
        "google/gemini-4-neon",
        "anthropic/claude-opus-4-5"
    ));
    assert!(!crate::coord::same_model_family("o3", "gpt-5"));
    assert!(crate::coord::same_model_family("openai/o3", "openai/gpt-5"));
    assert!(!crate::coord::same_model_family(
        "deepseek/deepseek-r1",
        "anthropic/claude-opus-4"
    ));
}

#[test]
fn model_family_blocks_delimited_and_nested_self_review_bypasses() {
    for (a, b) in [
        ("claude-sonnet-4", "anthropic:claude-opus-4"),
        ("claude-sonnet-4", "anthropic-claude-opus-4"),
        (
            "claude-sonnet-4",
            "us.anthropic.claude-sonnet-4-20250514-v1:0",
        ),
        ("anthropic/claude-sonnet-4", "reviewer-claude-opus-4"),
        ("claude-sonnet-4", "opus-4"),
        ("claude-sonnet-4", "anthropic/claude-opus-4/latest"),
        ("gpt-5", "openai:gpt-4o"),
        ("gemini-4-neon", "google:gemini-3-pro"),
        ("gemini-4-neon", "claude/gemini-3-pro"),
        ("kimi-k2", "ark/kimi-k3.1-pro"),
        ("glm-5", "passthrough/glm-5.4"),
        ("claude-opus-4", "claude@opus-4"),
        ("claude-opus-4", "claude+sonnet-4"),
        ("gpt-5", "gpt=5"),
    ] {
        assert!(
            crate::coord::same_model_family(a, b),
            "expected same family: {a} vs {b}"
        );
    }
    assert!(crate::coord::same_model_family(
        "claude-sonnet-4",
        "claude/gemini-3-pro"
    ));
}

#[test]
fn delivery_conservation_metrics_scopes_unclassified_events_by_mission() {
    // Fleet-wide reports still fold activity_window; mission-scoped reports stay
    // strictly on that mission's own event accounting.
    let fleet_unclassified = crate::coord::delivery_conservation_metrics(&serde_json::json!({
        "mission_id": null,
        "overall": { "events": { "unclassified": {} } },
        "activity_window": { "events": { "unclassified": { "other.task": 3 } } }
    }));
    assert_eq!(
        fleet_unclassified.get("unclassified_events").copied(),
        Some(3)
    );
    let mission_unclassified = crate::coord::delivery_conservation_metrics(&serde_json::json!({
        "mission_id": 7,
        "overall": { "events": { "unclassified": {} } },
        "activity_window": { "events": { "unclassified": { "other.task": 3 } } }
    }));
    assert_eq!(
        mission_unclassified.get("unclassified_events").copied(),
        Some(0)
    );
    let own_unclassified = crate::coord::delivery_conservation_metrics(&serde_json::json!({
        "mission_id": 7,
        "overall": { "events": { "unclassified": { "task.own": 2 } } },
        "activity_window": { "events": { "unclassified": { "other.task": 3 } } }
    }));
    assert_eq!(
        own_unclassified.get("unclassified_events").copied(),
        Some(2)
    );
}

#[test]
fn producer_model_guards_chain_tightness_review_with_production_agent_ids() {
    let anchor = base_ref(1, "s0");
    let r1 = base_ref(2, "s1");
    let rel = "crates/spawn-core/src/coord/intent.rs";
    let tightness = |reviewer: &str| {
        vec![TightnessCheck {
            kind: TightnessCheckKind::BlindRoundTrip {},
            author_id: t120("deepseek-v3"),
            reviewer_id: t120(reviewer),
            surviving_exploits: vec![],
        }]
    };
    let witnesses = || {
        vec![
            pos("p1", "ok", Some(check_oracle("fmt"))),
            ce("c1", "bad", Some(check_oracle("fmt"))),
        ]
    };
    let cross_intent = spec(
        "producer-model-cross",
        &["goal"],
        &["no leak"],
        witnesses(),
        tightness("google/gemini-4-neon"),
    );
    let cross_contract = contract_with_intent(
        50,
        anchor.clone(),
        rel,
        vec![Acceptance::Check { name: text("fmt") }],
        Some(cross_intent),
    );
    let cross_bundle = bundle_of(
        anchor.clone(),
        vec![seal_link_with_producer(
            cross_contract,
            r1.clone(),
            rel,
            "t1",
            "agent_worker_objective_7",
            Some("claude-sonnet-4-5"),
        )],
    );
    verify_chain(&cross_bundle, &trust_policy(), test_verify_sig)
        .expect("cross-family reviewer passes against the producer model label");

    for same in ["claude-opus-4-5", "anthropic/claude-opus-4-5"] {
        let same_intent = spec(
            "producer-model-same",
            &["goal"],
            &["no leak"],
            witnesses(),
            tightness(same),
        );
        let same_contract = contract_with_intent(
            51,
            anchor.clone(),
            rel,
            vec![Acceptance::Check { name: text("fmt") }],
            Some(same_intent),
        );
        let same_bundle = bundle_of(
            anchor.clone(),
            vec![seal_link_with_producer(
                same_contract,
                r1.clone(),
                rel,
                "t1",
                "agent_worker_objective_7",
                Some("claude-sonnet-4-5"),
            )],
        );
        let errs = verify_chain(&same_bundle, &trust_policy(), test_verify_sig)
            .expect_err("same-family reviewer must be refused by producer model label");
        assert!(
            errs.contains(&ChainViolation::IntentViolation {
                index: 0,
                violation: IntentViolation::SelfReviewedTightness {
                    node_id: t120("producer-model-same"),
                    actor_id: t120(same),
                },
            }),
            "got {errs:?}"
        );
    }

    // Older links without `producer_model` still deserialize and serialize byte-clean.
    let old_link = seal_link(
        cross_contract_without_intent(52, anchor.clone(), rel),
        r1,
        rel,
        "t1",
    );
    let old_json = serde_json::to_value(&old_link).expect("json");
    assert!(old_json.get("producer_model").is_none());
    let decoded: ChainLink = serde_json::from_value(old_json).expect("old link decodes");
    assert!(decoded.producer_model.is_none());
}

fn cross_contract_without_intent(task: i64, base: BaseRef, rel: &str) -> TaskContract {
    contract_with_intent(
        task,
        base,
        rel,
        vec![Acceptance::Check { name: text("fmt") }],
        None,
    )
}

#[test]
fn producer_model_mutation_breaks_signature_even_with_recomputed_proof() {
    let anchor = base_ref(1, "s0");
    let r1 = base_ref(2, "s1");
    let rel = "crates/spawn-core/src/coord/intent.rs";
    let contract = cross_contract_without_intent(53, anchor.clone(), rel);
    let link = seal_link_with_producer(
        contract,
        r1.clone(),
        rel,
        "t1",
        WORKER,
        Some("claude-sonnet-4-5"),
    );
    verify_chain(
        &bundle_of(anchor.clone(), vec![link.clone()]),
        &trust_policy(),
        test_verify_sig,
    )
    .expect("baseline producer model verifies");
    let mut tampered = link;
    tampered.producer_model = Some(t200("gpt-5"));
    let contract_digest = tampered.contract.digest().expect("contract digest");
    let handoff_digest = tampered.handoff.digest().expect("handoff digest");
    tampered.proof = compute_proof_digest(&ProofInputs {
        contract: &contract_digest,
        handoff: &handoff_digest,
        result: &tampered.result,
        result_merge: &tampered.result_merge,
        producer: &tampered.producer,
        producer_model: tampered.producer_model.as_ref(),
        attestation: &tampered.attestation,
        merkle_changes: &tampered.merkle_changes,
        sources: &tampered.touched_production_sources,
    })
    .expect("recomputed proof");
    let errs = verify_chain(
        &bundle_of(anchor.clone(), vec![tampered]),
        &trust_policy(),
        test_verify_sig,
    )
    .expect_err("mutated producer_model must fail attestation signature");
    assert!(
        errs.iter().any(|v| matches!(
            v,
            ChainViolation::InvalidAttestationSignature { index: 0, .. }
        )),
        "got {errs:?}"
    );
    assert!(
        !errs
            .iter()
            .any(|v| matches!(v, ChainViolation::ProofDigestMismatch { .. })),
        "proof matches but signature must fail: {errs:?}"
    );
}

#[test]
fn producer_model_rejects_blank_and_requires_signed_model_for_tightness() {
    let anchor = base_ref(1, "s0");
    let r1 = base_ref(2, "s1");
    let rel = "crates/spawn-core/src/coord/intent.rs";
    let blank = seal_link_with_producer(
        cross_contract_without_intent(54, anchor.clone(), rel),
        r1.clone(),
        rel,
        "t2",
        WORKER,
        Some("   "),
    );
    let errs = verify_chain(
        &bundle_of(anchor.clone(), vec![blank]),
        &trust_policy(),
        test_verify_sig,
    )
    .expect_err("blank producer_model must be rejected");
    assert!(
        errs.iter()
            .any(|v| matches!(v, ChainViolation::InvalidProducerModel { index: 0, .. })),
        "got {errs:?}"
    );

    let tightness = spec(
        "missing-producer-model",
        &["goal"],
        &["no leak"],
        vec![
            pos("p1", "ok", Some(check_oracle("fmt"))),
            ce("c1", "bad", Some(check_oracle("fmt"))),
        ],
        vec![TightnessCheck {
            kind: TightnessCheckKind::BlindRoundTrip {},
            author_id: t120("claude-opus-4"),
            reviewer_id: t120("gpt-5"),
            surviving_exploits: vec![],
        }],
    );
    let missing = seal_link_with_producer(
        contract_with_intent(
            55,
            anchor.clone(),
            rel,
            vec![Acceptance::Check { name: text("fmt") }],
            Some(tightness),
        ),
        r1,
        rel,
        "t3",
        WORKER,
        None,
    );
    let errs = verify_chain(
        &bundle_of(anchor, vec![missing]),
        &trust_policy(),
        test_verify_sig,
    )
    .expect_err("tightness_checks require signed producer_model");
    assert!(
        errs.iter()
            .any(|v| matches!(v, ChainViolation::InvalidProducerModel { index: 0, .. })),
        "got {errs:?}"
    );
}

#[test]
fn dsl_inherit_must_not_and_quoted_tightness_principals_verify() {
    let dsl = r#"
node root
  must_hold: delivery is exact
  must_not: never drop boundary
  must_not: never skip witness
  positive w1 oracle=check:chk: holds
  counterexample w2 oracle=check:chk: gaming fails
  tightness blind_round_trip author="Claude Opus 5.5" reviewer="DeepSeek V4.1"

node child
  must_hold: delivery is exact
  must_not: Never Drop Boundary.
  inherit root
  positive w1 oracle=check:chk: holds
  counterexample w2 oracle=check:chk: gaming fails

refine root -> child
  cover w1 -> child
  cover w2 -> child
"#;
    let chain = parse_intent_dsl(dsl).expect("inherit DSL parses");
    let root = &chain.nodes.as_slice()[0];
    let child = &chain.nodes.as_slice()[1];
    assert_eq!(
        root.tightness_checks[0].author_id.as_str(),
        "Claude Opus 5.5"
    );
    assert_eq!(
        root.tightness_checks[0].reviewer_id.as_str(),
        "DeepSeek V4.1"
    );
    assert_eq!(child.must_not.as_slice().len(), 2);
    assert_eq!(
        child.must_not.as_slice()[0].as_str(),
        "Never Drop Boundary."
    );
    assert_eq!(child.must_not.as_slice()[1].as_str(), "never skip witness");
    verify_intent_chain(&chain, true).expect("inherited chain verifies");

    for bad in [
        "node n1\n  must_hold: x\n  must_not: y\n  inherit missing\n  positive p1: ok",
        "node n1\n  must_hold: x\n  must_not: y\n  positive p1: ok\n  tightness blind_round_trip author=\"Claude reviewer=b",
    ] {
        assert!(parse_intent_dsl(bad).is_err(), "expected error for: {bad}");
    }
}

#[test]
fn multi_node_zero_edge_chain_and_structural_limits_fail_closed() {
    let a = spec(
        "a",
        &["goal a"],
        &["no a"],
        vec![pos("w1", "ok", None), ce("w2", "bad", None)],
        vec![],
    );
    let b = spec(
        "b",
        &["goal b"],
        &["no b"],
        vec![pos("w1", "ok", None), ce("w2", "bad", None)],
        vec![],
    );
    let disconnected = IntentChain {
        nodes: NonEmpty::new(vec![a.clone(), b]).expect("nodes"),
        edges: vec![],
    };
    let errs = verify_intent_chain(&disconnected, false).expect_err("disconnected");
    for id in ["a", "b"] {
        assert!(
            errs.contains(&IntentViolation::DisconnectedNode { node_id: t120(id) }),
            "missing DisconnectedNode({id}) in {errs:?}"
        );
    }

    let oversized = IntentChain {
        nodes: NonEmpty::new(vec![a.clone(); 1025]).expect("nodes"),
        edges: vec![],
    };
    assert_eq!(
        verify_intent_chain(&oversized, false),
        Err(vec![IntentViolation::StructuralLimit {
            scope: "nodes".into(),
            count: 1025,
            limit: 1024,
        }])
    );
    let nodes = BTreeMap::from([("a", &a)]);
    let edge = RefinementEdge {
        parent_id: t120("a"),
        child_ids: NonEmpty::new(vec![t120("child"); 1025]).expect("children"),
        witness_map: BTreeMap::new(),
    };
    assert_eq!(
        verify_refinement_edge(&edge, &nodes),
        vec![IntentViolation::StructuralLimit {
            scope: "children".into(),
            count: 1025,
            limit: 1024,
        }]
    );
}

#[test]
fn witness_dsl_and_adversarial_brief_flatten_control_whitespace() {
    let witness = Witness::Counterexample {
        id: Text::new("c1").unwrap(),
        claim: Text::new("line1\nline2\tend").unwrap(),
        oracle: Some(check_oracle("chk\nname")),
    };
    assert_eq!(
        format_witness_dsl(&witness),
        "counterexample c1 oracle=check:chk name: line1 line2 end"
    );
    let node = spec(
        "id\tnode",
        &["hold\nline"],
        &["not\tnow"],
        vec![
            pos("p1", "ok", None),
            ce("w1", "bad", Some(check_oracle("chk"))),
        ],
        vec![],
    );
    let (blind, gaming) = render_adversarial_brief(&node);
    assert!(
        blind.contains("node id node")
            && blind.contains("must_hold: hold line")
            && blind.contains("must_not: not now"),
        "{blind}"
    );
    assert!(!blind.contains("hold\nline") && !gaming.contains("not\tnow"));
    let node = spec(
        "n",
        &["hold"],
        &["not"],
        vec![
            pos("p1", "ok", None),
            Witness::Counterexample {
                id: Text::new("c1").unwrap(),
                claim: Text::new("bad\nclaim").unwrap(),
                oracle: Some(check_oracle("chk")),
            },
        ],
        vec![],
    );
    let (blind, _) = render_adversarial_brief(&node);
    assert!(
        blind.contains("counterexample c1 oracle=check:chk: bad claim"),
        "{blind}"
    );
}

#[test]
fn delivery_conservation_metrics_rejects_missing_negative_and_saturates() {
    let missing = crate::coord::delivery_conservation_metrics(&serde_json::json!({
        "mission_id": 1,
        "overall": { "events": { "unclassified": {} }, "actors": { "ambiguous": 0 } }
    }));
    assert_eq!(missing.get("wall_gap_ms").copied(), Some(u64::MAX));
    let negative = crate::coord::delivery_conservation_metrics(&serde_json::json!({
        "mission_id": 1,
        "overall": { "wall_gap_ms": -7, "events": { "unclassified": {} }, "actors": { "ambiguous": -1 } }
    }));
    assert_eq!(negative.get("wall_gap_ms").copied(), Some(u64::MAX));
    assert_eq!(negative.get("ambiguous_actors").copied(), Some(u64::MAX));
    let huge = crate::coord::delivery_conservation_metrics(&serde_json::json!({
        "mission_id": 1,
        "overall": {
            "wall_gap_ms": 0,
            "events": { "unclassified": { "a": u64::MAX, "b": 5 } },
            "actors": { "ambiguous": 0 }
        },
        "activity_window": { "events": { "unclassified": {} } }
    }));
    assert_eq!(huge.get("unclassified_events").copied(), Some(u64::MAX));
    let absent = crate::coord::delivery_conservation_metrics(&serde_json::json!({}));
    assert_eq!(absent.get("wall_gap_ms").copied(), Some(u64::MAX));
    assert_eq!(absent.get("unclassified_events").copied(), Some(u64::MAX));
    assert_eq!(absent.get("ambiguous_actors").copied(), Some(u64::MAX));
}

#[rustfmt::skip]
fn sign_review_statement(label: &str, stmt: &ReviewAttestationStatement) -> Text<128> {
    let bytes = review_attestation_statement_bytes(stmt).expect("review statement bytes");
    text(&super::chain::b64u_encode_64(&super::chain::keyed_tag(&test_pubkey(label), &bytes)))
}
#[rustfmt::skip]
fn with_gate_and_review(mut link: ChainLink, tag: &str, reviewer: &str) -> ChainLink {
    let contract = link.contract.digest().expect("contract digest"); let handoff = link.handoff.digest().expect("handoff digest");
    let (verifier_digest, gate_evidence_digest) = (sha(&format!("verifier:{tag}")), sha(&format!("evidence:{tag}")));
    let (verifier, gate_signature) = match &link.attestation { ChainAttestation::Gate { verifier, signature, .. } => (verifier.clone(), signature.clone()), _ => panic!("expected gate attestation") };
    let review_evidence_digest = sha(&format!("review:{tag}"));
    let stmt = ReviewAttestationStatement { contract, handoff, producer: link.producer.clone(), producer_model: link.producer_model.clone(), handoff_ref: link.result.clone(), acceptance: link.contract.acceptance.clone(), reviewer: t200(reviewer), evidence_digest: review_evidence_digest };
    link.attestation = ChainAttestation::GateAndReview { verifier, verifier_digest, gate_evidence_digest, gate_signature, reviewer: t200(reviewer), review_evidence_digest, review_signature: sign_review_statement(reviewer, &stmt) };
    link.proof = compute_proof_digest(&ProofInputs { contract: &contract, handoff: &handoff, result: &link.result, result_merge: &link.result_merge, producer: &link.producer, producer_model: link.producer_model.as_ref(), attestation: &link.attestation, merkle_changes: &link.merkle_changes, sources: &link.touched_production_sources }).expect("proof");
    link
}
#[test]
#[rustfmt::skip]
fn signed_reviewer_independence_binds_producer_and_tightness_author_families() {
    let (anchor, r1) = (base_ref(1, "s0"), base_ref(2, "s1")); let rel = "crates/spawn-core/src/coord/intent.rs";
    let make = |task: i64, reviewer: &str, producer_model: Option<&str>| {
        let intent = spec("signed-reviewer", &["goal"], &["no leak"], vec![pos("p1", "ok", Some(check_oracle("fmt"))), ce("c1", "bad", Some(check_oracle("fmt")))], vec![TightnessCheck { kind: TightnessCheckKind::BlindRoundTrip {}, author_id: t120("deepseek-v3"), reviewer_id: t120("google/gemini-4-neon"), surviving_exploits: vec![] }]);
        let contract = contract_with_intent(task, anchor.clone(), rel, vec![Acceptance::Check { name: text("fmt") }], Some(intent));
        let link = with_gate_and_review(seal_link_with_producer(contract, r1.clone(), rel, "t1", WORKER, producer_model), "t1", reviewer);
        let mut trust = trust_policy(); trust.insert_review_key(reviewer, test_pubkey(reviewer));
        (bundle_of(anchor.clone(), vec![link]), trust)
    };
    let (bundle, trust) = make(70, "google/gemini-4-neon", Some("claude-sonnet-4-5"));
    verify_chain(&bundle, &trust, test_verify_sig).expect("cross-family signed reviewer passes");
    let (bundle, trust) = make(71, "claude-opus-4-5", Some("claude-sonnet-4-5"));
    let errs = verify_chain(&bundle, &trust, test_verify_sig).expect_err("producer-family signed reviewer refused");
    assert!(errs.iter().any(|v| matches!(v, ChainViolation::SelfVerification { index: 0, .. })), "got {errs:?}");
    let (bundle, trust) = make(72, "deepseek-r1", Some("claude-sonnet-4-5"));
    let errs = verify_chain(&bundle, &trust, test_verify_sig).expect_err("author-family signed reviewer refused");
    assert!(errs.contains(&ChainViolation::IntentViolation { index: 0, violation: IntentViolation::SelfReviewedTightness { node_id: t120("signed-reviewer"), actor_id: t120("deepseek-r1") } }), "got {errs:?}");
    let (bundle, trust) = make(73, "---", Some("claude-sonnet-4-5"));
    let errs = verify_chain(&bundle, &trust, test_verify_sig).expect_err("unparseable reviewer refused");
    assert!(errs.iter().any(|v| matches!(v, ChainViolation::InvalidPrincipalIdentity { index: 0, role: PrincipalRole::Reviewer, .. })), "got {errs:?}");
    let (bundle, trust) = make(74, "google/gemini-4-neon", None);
    let errs = verify_chain(&bundle, &trust, test_verify_sig).expect_err("missing producer_model refused");
    assert!(errs.iter().any(|v| matches!(v, ChainViolation::InvalidProducerModel { index: 0, .. })), "got {errs:?}");
    let (bundle, trust) = make(75, "google/gemini-4-neon", Some("---"));
    let errs = verify_chain(&bundle, &trust, test_verify_sig).expect_err("unparseable producer_model refused");
    assert!(errs.iter().any(|v| matches!(v, ChainViolation::InvalidProducerModel { index: 0, .. })), "got {errs:?}");
}
#[test]
#[rustfmt::skip]
fn refinement_budget_clause_caps_and_duplicate_edges_fail_closed() {
    let parent = spec("p", &["g"], &["no drop", "No Drop."], vec![pos("w1", "ok", Some(check_oracle("c"))), ce("w2", "bad", Some(check_oracle("c")))], vec![]);
    let child = spec("c", &["g"], &["other"], vec![pos("w1", "ok", Some(check_oracle("c"))), ce("w2", "bad", Some(check_oracle("c")))], vec![]);
    let edge = RefinementEdge { parent_id: t120("p"), child_ids: NonEmpty::new(vec![t120("c")]).unwrap(), witness_map: BTreeMap::from([(t64("w1"), NonEmpty::new(vec![t120("c")]).unwrap()), (t64("w2"), NonEmpty::new(vec![t120("c")]).unwrap())]) };
    let nodes = BTreeMap::from([("p", &parent), ("c", &child)]);
    let vs = verify_refinement_edge(&edge, &nodes);
    assert_eq!(vs.iter().filter(|v| matches!(v, IntentViolation::ParentMustNotDropped { .. })).count(), 1, "normalized duplicate parent clause must emit once: {vs:?}");
    let clauses: Vec<String> = (0..257).map(|i| format!("clause {i}")).collect(); let refs: Vec<&str> = clauses.iter().map(String::as_str).collect();
    let huge = spec("huge-clauses", &["g"], &refs, vec![pos("w1", "ok", Some(check_oracle("c"))), ce("w2", "bad", Some(check_oracle("c")))], vec![]);
    assert_eq!(verify_intent_node(&huge, false).first(), Some(&IntentViolation::StructuralLimit { scope: "must_not".into(), count: 257, limit: 256 }));
    let pc: Vec<String> = (0..256).map(|i| format!("rule {i}")).collect(); let pr: Vec<&str> = pc.iter().map(String::as_str).collect();
    let parent_many = spec("p", &["g"], &pr, vec![pos("w1", "ok", Some(check_oracle("c"))), ce("w2", "bad", Some(check_oracle("c")))], vec![]);
    let children: Vec<IntentSpec> = (0..1024).map(|i| spec(&format!("c{i}"), &["g"], &["other"], vec![pos("w1", "ok", Some(check_oracle("c"))), ce("w2", "bad", Some(check_oracle("c")))], vec![])).collect();
    let mut nodes = BTreeMap::new(); nodes.insert("p", &parent_many); for c in &children { nodes.insert(c.id.as_str(), c); }
    let ids: Vec<Text<120>> = children.iter().map(|c| c.id.clone()).collect(); let targets = NonEmpty::new(ids).unwrap();
    let edge = RefinementEdge { parent_id: t120("p"), child_ids: NonEmpty::new(children.iter().map(|c| c.id.clone()).collect()).unwrap(), witness_map: BTreeMap::from([(t64("w1"), targets.clone()), (t64("w2"), targets)]) };
    let vs = verify_refinement_edge(&edge, &nodes);
    assert!(vs.len() <= 1025, "violation output must be bounded, got {}", vs.len());
    assert!(vs.iter().any(|v| matches!(v, IntentViolation::StructuralLimit { scope, .. } if scope == "violations")), "missing violation budget limit: {vs:?}");
    let node = |id: &str| spec(id, &["g"], &["n"], vec![pos("w1", "ok", Some(check_oracle("c"))), ce("w2", "bad", Some(check_oracle("c")))], vec![]);
    let dup_edge = RefinementEdge { parent_id: t120("a"), child_ids: NonEmpty::new(vec![t120("b")]).unwrap(), witness_map: BTreeMap::new() };
    let chain = IntentChain { nodes: NonEmpty::new(vec![node("a"), node("b")]).unwrap(), edges: vec![dup_edge.clone(), dup_edge] };
    let errs = verify_intent_chain(&chain, true).expect_err("duplicate refine edges refused");
    assert!(errs.contains(&IntentViolation::DuplicateRefinementEdge { parent_id: t120("a") }), "got {errs:?}");
}
#[test]
#[rustfmt::skip]
fn cover_targets_are_capped_deduplicated_and_indexed_by_polarity() {
    let dsl = "node p\n  must_hold: g\n  must_not: n\n  positive w1 oracle=check:c: ok\n  counterexample w2 oracle=check:c: bad\n\nnode c\n  must_hold: g\n  must_not: n\n  positive w1 oracle=check:c: ok\n  counterexample w2 oracle=check:c: bad\n\nrefine p -> c\n  cover w1 -> c, c, c\n  cover w2 -> c\n";
    let chain = parse_intent_dsl(dsl).expect("dedup cover targets");
    assert_eq!(chain.edges[0].witness_map.get(&t64("w1")).unwrap().len(), 1);
    verify_intent_chain(&chain, true).expect("deduplicated cover verifies");
    let (parent, child) = (chain.nodes.as_slice()[0].clone(), chain.nodes.as_slice()[1].clone());
    let nodes = BTreeMap::from([("p", &parent), ("c", &child)]);
    let edge = RefinementEdge { parent_id: t120("p"), child_ids: NonEmpty::new(vec![t120("c")]).unwrap(), witness_map: BTreeMap::from([(t64("w1"), NonEmpty::new(vec![t120("c"); 1025]).unwrap())]) };
    assert_eq!(verify_refinement_edge(&edge, &nodes).first(), Some(&IntentViolation::StructuralLimit { scope: "cover_targets".into(), count: 1025, limit: 1024 }));
    let keys: BTreeMap<Text<64>, NonEmpty<Vec<Text<120>>>> = (0..1025).map(|i| (t64(&format!("w{i}")), NonEmpty::new(vec![t120("c")]).unwrap())).collect();
    let edge = RefinementEdge { parent_id: t120("p"), child_ids: NonEmpty::new(vec![t120("c")]).unwrap(), witness_map: keys };
    assert_eq!(verify_refinement_edge(&edge, &nodes).first(), Some(&IntentViolation::StructuralLimit { scope: "cover_witnesses".into(), count: 1025, limit: 1024 }));
    let p1 = spec("p1", &["g"], &["n"], vec![pos("w1", "ok", Some(check_oracle("c")))], vec![]);
    let wrong_polarity = spec("c1", &["g"], &["n"], vec![ce("w1", "bad", Some(check_oracle("c")))], vec![]);
    let targets = NonEmpty::new(vec![t120("c1"), t120("c1"), t120("ghost"), t120("ghost")]).unwrap();
    let edge = RefinementEdge { parent_id: t120("p1"), child_ids: NonEmpty::new(vec![t120("c1")]).unwrap(), witness_map: BTreeMap::from([(t64("w1"), targets)]) };
    let nodes = BTreeMap::from([("p1", &p1), ("c1", &wrong_polarity)]);
    let vs = verify_refinement_edge(&edge, &nodes);
    assert!(vs.iter().any(|v| matches!(v, IntentViolation::ChildMissingMappedWitness { .. })), "polarity mismatch must miss the indexed witness: {vs:?}");
    assert_eq!(vs.iter().filter(|v| matches!(v, IntentViolation::MissingNode { node_id } if node_id.as_str() == "ghost")).count(), 1, "duplicate cover targets must be deduplicated: {vs:?}");
}
#[test]
#[rustfmt::skip]
fn dsl_parser_enforces_structural_limits_early_and_indexes_inherit() {
    use std::fmt::Write as _;
    assert!(parse_intent_dsl(&"x".repeat((1 << 20) + 1)).unwrap_err().contains("bytes"));
    assert!(parse_intent_dsl(&format!("node {}\n", "a".repeat(9000))).unwrap_err().contains("bytes"));
    assert!(parse_intent_dsl(&"# x\n".repeat(20_000)).unwrap_err().contains("lines"));
    assert!(parse_intent_dsl(&"# a b c d e f g h i j\n".repeat(8_000)).unwrap_err().contains("tokens"));
    let nodes = (0..1025).fold(String::new(), |mut s, i| { let _ = writeln!(s, "node n{i}"); s });
    assert!(parse_intent_dsl(&nodes).unwrap_err().contains("node limit"));
    let suffixed = "  must_not: n\n  positive p1: ok\n  counterexample c1: bad\n";
    let mut s = String::from("node n\n"); for i in 0..257 { let _ = writeln!(s, "  must_hold: h{i}"); } s.push_str(suffixed);
    assert!(parse_intent_dsl(&s).unwrap_err().contains("must_hold limit"));
    let mut s = String::from("node n\n  must_hold: g\n"); for i in 0..257 { let _ = writeln!(s, "  must_not: n{i}"); } s.push_str("  positive p1: ok\n  counterexample c1: bad\n");
    assert!(parse_intent_dsl(&s).unwrap_err().contains("must_not limit"));
    let mut s = String::from("node n\n  must_hold: g\n  must_not: n\n"); for i in 0..513 { let _ = writeln!(s, "  positive p{i}: ok"); }
    assert!(parse_intent_dsl(&s).unwrap_err().contains("witness limit"));
    let mut s = String::from("node n\n  must_hold: g\n  must_not: n\n"); for _ in 0..65 { s.push_str("  tightness blind_round_trip author=a reviewer=b\n"); }
    assert!(parse_intent_dsl(&s).unwrap_err().contains("tightness limit"));
    let edges = (0..1025).fold(String::new(), |mut s, i| { let _ = writeln!(s, "refine p{i} -> c"); s });
    assert!(parse_intent_dsl(&edges).unwrap_err().contains("refine edge limit"));
    let dup = "node a\n  must_hold: g\n  must_not: n\n  positive p1: ok\n  counterexample c1: bad\nnode b\n  must_hold: g\n  must_not: n\n  positive p1: ok\n  counterexample c1: bad\nrefine a -> b\nrefine a -> b\n";
    assert!(parse_intent_dsl(dup).unwrap_err().contains("duplicate refine"));
    let inherited = parse_intent_dsl("node root\n  must_hold: g\n  must_not: Never Drop Boundary.\n  positive p1: ok\n  counterexample c1: bad\nnode child\n  must_hold: g\n  must_not: never drop boundary!\n  inherit root\n  must_not: keep separate\n  positive p1: ok\n  counterexample c1: bad\n").expect("inherit indexed");
    assert_eq!(inherited.nodes.as_slice()[1].must_not.as_slice().len(), 2);
    assert!(parse_intent_dsl("node n\n  must_hold: g\n  must_not: n\n  inherit missing\n  positive p1: ok\n  counterexample c1: bad\n").is_err());
}
