//! Semantic clarity and normalization regression tests for the `.intent` DSL.

use std::collections::BTreeMap;

use super::super::intent::norm_text;
use crate::coord::{
    IntentChain, IntentSpec, IntentViolation, NonEmpty, RefinementEdge, Text, Witness,
    WitnessOracle, parse_intent_dsl, verify_intent_chain, verify_intent_node,
    verify_refinement_edge,
};

fn t<const N: usize>(s: &str) -> Text<N> {
    Text::new(s).expect("valid text")
}

fn pos(id: &str, claim: &str, oracle: Option<WitnessOracle>) -> Witness {
    Witness::Positive {
        id: t(id),
        claim: t(claim),
        oracle,
    }
}

fn ce(id: &str, claim: &str, oracle: Option<WitnessOracle>) -> Witness {
    Witness::Counterexample {
        id: t(id),
        claim: t(claim),
        oracle,
    }
}

fn check(name: &str) -> WitnessOracle {
    WitnessOracle::Check { name: t(name) }
}

fn test(name: &str) -> WitnessOracle {
    WitnessOracle::Test { name: t(name) }
}

fn conservation(metric: &str, max_violation: u64) -> WitnessOracle {
    WitnessOracle::Conservation {
        metric: t(metric),
        max_violation,
    }
}

fn spec(id: &str, must_hold: &[&str], must_not: &[&str], witnesses: Vec<Witness>) -> IntentSpec {
    IntentSpec {
        id: t(id),
        must_hold: NonEmpty::new(must_hold.iter().map(|s| t(s)).collect()).expect("holds"),
        must_not: NonEmpty::new(must_not.iter().map(|s| t(s)).collect()).expect("nots"),
        witnesses: NonEmpty::new(witnesses).expect("witnesses"),
        tightness_checks: Vec::new(),
    }
}

fn valid_pair() -> Vec<Witness> {
    vec![
        pos("p1", "check stays green", Some(check("fmt"))),
        ce("c1", "regression rejected", Some(check("clippy"))),
    ]
}

#[test]
fn norm_text_matches_legacy_reference_across_ascii_and_unicode() {
    fn legacy(raw: &str) -> String {
        raw.chars()
            .filter(|ch| !matches!(ch, '.' | ',' | ';' | ':' | '!' | '?'))
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    }
    let samples = [
        "",
        "  Keep, Ledger: Clean!  ",
        "A\tB\nC\u{000b}D\u{000c}E\rF",
        "a\u{2003}b\u{00a0}c",
        "...!!!,;:???",
        "---",
        "ΣΟΦΟΣ",
        "ΟΣ Σ",
        "Σ...",
        "αΣ",
        "Σ Α",
        "İstanbul",
        "Straße",
        "東京 語!",
        "emoji ✓ —",
        "a!b?c.d,e;f:g",
    ];
    for sample in samples {
        assert_eq!(norm_text(sample), legacy(sample), "mismatch for {sample:?}");
    }
    assert_eq!(norm_text("  Keep, Ledger: Clean!  "), "keep ledger clean");
    assert_eq!(norm_text("...!!!,;:???"), "");
    assert_eq!(norm_text("---"), "---");
    assert_eq!(norm_text("ΣΟΦΟΣ"), "σοφο\u{03c2}");
}

#[test]
fn verify_node_rejects_vacuous_punctuation_and_symbol_only_clauses() {
    let node = spec(
        "vacuous",
        &["!!!"],
        &["---"],
        vec![
            pos("p1", "...", Some(check("fmt"))),
            ce("c1", "***", Some(check("clippy"))),
        ],
    );
    let vs = verify_intent_node(&node, false);
    for expected in [
        IntentViolation::EmptyNormalizedClause {
            node_id: t("vacuous"),
            field: t("must_hold"),
            raw: t("!!!"),
        },
        IntentViolation::EmptyNormalizedClause {
            node_id: t("vacuous"),
            field: t("must_not"),
            raw: t("---"),
        },
        IntentViolation::EmptyNormalizedClause {
            node_id: t("vacuous"),
            field: t("claim"),
            raw: t("..."),
        },
        IntentViolation::EmptyNormalizedClause {
            node_id: t("vacuous"),
            field: t("claim"),
            raw: t("***"),
        },
    ] {
        assert!(vs.contains(&expected), "missing {expected:?} in {vs:?}");
    }
    assert_eq!(
        vs.iter()
            .filter(|v| matches!(v, IntentViolation::EmptyNormalizedClause { .. }))
            .count(),
        4,
        "{vs:?}"
    );

    let valid = spec(
        "meaningful",
        &["keep ledger clean"],
        &["never drop events"],
        valid_pair(),
    );
    assert!(verify_intent_node(&valid, false).is_empty());
}

#[test]
fn verify_node_rejects_duplicate_clauses_within_each_field() {
    let node = spec(
        "dup-clauses",
        &["Keep ledger clean.", "keep ledger clean", "second goal"],
        &[
            "Never drop events!",
            "never drop events",
            "separate boundary",
        ],
        valid_pair(),
    );
    let vs = verify_intent_node(&node, false);
    assert!(vs.contains(&IntentViolation::DuplicateClause {
        node_id: t("dup-clauses"),
        field: t("must_hold"),
        clause: t("keep ledger clean"),
    }));
    assert!(vs.contains(&IntentViolation::DuplicateClause {
        node_id: t("dup-clauses"),
        field: t("must_not"),
        clause: t("never drop events"),
    }));
    assert_eq!(
        vs.iter()
            .filter(|v| matches!(v, IntentViolation::DuplicateClause { .. }))
            .count(),
        2,
        "{vs:?}"
    );
    // First occurrences are not reported as duplicates.
    assert!(!vs.contains(&IntentViolation::DuplicateClause {
        node_id: t("dup-clauses"),
        field: t("must_hold"),
        clause: t("Keep ledger clean."),
    }));

    let valid = spec(
        "unique-clauses",
        &["goal a", "goal b"],
        &["no a", "no b"],
        valid_pair(),
    );
    assert!(verify_intent_node(&valid, false).is_empty());
}

#[test]
fn verify_node_rejects_contradictory_positive_and_counterexample_claims() {
    let node = spec(
        "contradict",
        &["keep ledger clean"],
        &["never drop events"],
        vec![
            pos("p_ok", "Wall gap stays zero!", Some(check("fmt"))),
            ce("c_bad", "wall gap stays zero", Some(check("clippy"))),
        ],
    );
    let vs = verify_intent_node(&node, false);
    assert!(vs.contains(&IntentViolation::ContradictoryWitnessClaim {
        node_id: t("contradict"),
        positive_id: t("p_ok"),
        counterexample_id: t("c_bad"),
        claim: t("wall gap stays zero"),
    }));
    assert_eq!(
        vs.iter()
            .filter(|v| matches!(v, IntentViolation::ContradictoryWitnessClaim { .. }))
            .count(),
        1,
        "{vs:?}"
    );

    // Order-independent: a counterexample declared first still conflicts with a positive.
    let reversed = spec(
        "contradict",
        &["keep ledger clean"],
        &["never drop events"],
        vec![
            ce("c_bad", "wall gap stays zero", Some(check("clippy"))),
            pos("p_ok", "WALL GAP STAYS ZERO.", Some(check("fmt"))),
        ],
    );
    assert!(verify_intent_node(&reversed, false).contains(
        &IntentViolation::ContradictoryWitnessClaim {
            node_id: t("contradict"),
            positive_id: t("p_ok"),
            counterexample_id: t("c_bad"),
            claim: t("WALL GAP STAYS ZERO."),
        }
    ));

    // Same-polarity shared claims and cross-polarity different claims are not contradictions.
    let distinct = spec(
        "distinct",
        &["keep ledger clean"],
        &["never drop events"],
        vec![
            pos("p1", "first claim", Some(check("fmt"))),
            pos("p2", "first claim", Some(check("fmt"))),
            ce("c1", "second claim", Some(check("clippy"))),
        ],
    );
    assert!(verify_intent_node(&distinct, false).is_empty());
}

#[test]
fn verify_node_rejects_duplicate_conservation_metrics() {
    let node = spec(
        "dup-metric",
        &["keep ledger clean"],
        &["never drop events"],
        vec![
            pos("p1", "wall gap zero", Some(conservation("wall_gap_ms", 0))),
            ce(
                "c1",
                "unclassified zero",
                Some(conservation("unclassified_events", 0)),
            ),
            ce(
                "c2",
                "wall gap tighter",
                Some(conservation("wall_gap_ms", 5)),
            ),
            pos("p2", "wall gap again", Some(conservation("wall_gap_ms", 0))),
        ],
    );
    let vs = verify_intent_node(&node, false);
    assert!(vs.contains(&IntentViolation::DuplicateConservationMetric {
        node_id: t("dup-metric"),
        metric: t("wall_gap_ms"),
    }));
    assert_eq!(
        vs.iter()
            .filter(|v| matches!(v, IntentViolation::DuplicateConservationMetric { .. }))
            .count(),
        2,
        "{vs:?}"
    );

    let distinct = spec(
        "distinct-metrics",
        &["keep ledger clean"],
        &["never drop events"],
        vec![
            pos("p1", "wall gap zero", Some(conservation("wall_gap_ms", 0))),
            ce(
                "c1",
                "unclassified zero",
                Some(conservation("unclassified_events", 0)),
            ),
        ],
    );
    assert!(verify_intent_node(&distinct, false).is_empty());
}

#[test]
fn verification_semantics_surface_through_chain_and_refinement_edge() {
    let valid_dsl = r"
node root
  must_hold: phase accounting sums to total_ms
  must_not: silently drop unclassified events
  positive p_root oracle=test:coord::root: root holds
  counterexample c_root oracle=check:clippy: root gaming fails

node leaf
  must_hold: phase accounting sums to total_ms
  must_not: silently drop unclassified events
  positive p_root oracle=test:coord::root: root holds
  counterexample c_root oracle=check:clippy: root gaming fails

refine root -> leaf
  cover p_root -> leaf
  cover c_root -> leaf
";
    let chain = parse_intent_dsl(valid_dsl).expect("valid DSL");
    let receipt = verify_intent_chain(&chain, true).expect("valid chain verifies");
    assert_eq!((receipt.node_count, receipt.edge_count), (2, 1));

    let bad_dsl = r"
node root
  must_hold: keep ledger clean
  must_hold: Keep Ledger Clean!
  must_not: silently drop events
  positive p1 oracle=check:fmt: check stays green
  counterexample c1 oracle=check:clippy: check stays green
";
    let chain = parse_intent_dsl(bad_dsl).expect("parse preserves violations for verification");
    let errs = verify_intent_chain(&chain, false).expect_err("semantic violations must fail chain");
    assert!(
        errs.contains(&IntentViolation::DuplicateClause {
            node_id: t("root"),
            field: t("must_hold"),
            clause: t("Keep Ledger Clean!"),
        }),
        "{errs:?}"
    );
    assert!(
        errs.contains(&IntentViolation::ContradictoryWitnessClaim {
            node_id: t("root"),
            positive_id: t("p1"),
            counterexample_id: t("c1"),
            claim: t("check stays green"),
        }),
        "{errs:?}"
    );

    let parent = spec(
        "parent",
        &["Keep Ledger Clean."],
        &["no silent drop"],
        vec![
            pos("w1", "Every phase accounted.", Some(test("t1"))),
            ce("w2", "gaming rejected!", Some(check("c1"))),
        ],
    );
    let child = spec(
        "child",
        &["keep ledger clean"],
        &["No Silent Drop!"],
        vec![
            pos("w1", "every phase accounted", Some(test("t1"))),
            ce("w2", "gaming rejected", Some(check("c1"))),
        ],
    );
    let nodes = BTreeMap::from([("parent", &parent), ("child", &child)]);
    let edge = RefinementEdge {
        parent_id: t("parent"),
        child_ids: NonEmpty::new(vec![t("child")]).expect("children"),
        witness_map: BTreeMap::from([
            (t("w1"), NonEmpty::new(vec![t("child")]).expect("targets")),
            (t("w2"), NonEmpty::new(vec![t("child")]).expect("targets")),
        ]),
    };
    assert!(verify_refinement_edge(&edge, &nodes).is_empty());

    let drifted = spec(
        "child",
        &["keep ledger clean"],
        &["No Silent Drop!"],
        vec![
            pos("w1", "only some phases accounted", Some(test("t1"))),
            ce("w2", "gaming rejected", Some(check("c1"))),
        ],
    );
    let dnodes = BTreeMap::from([("parent", &parent), ("child", &drifted)]);
    let vs = verify_refinement_edge(&edge, &dnodes);
    assert!(vs.contains(&IntentViolation::WitnessClaimDrifted {
        parent_id: t("parent"),
        child_id: t("child"),
        witness_id: t("w1"),
    }));
    assert!(!vs.contains(&IntentViolation::WitnessClaimDrifted {
        parent_id: t("parent"),
        child_id: t("child"),
        witness_id: t("w2"),
    }));
}

#[test]
fn new_violation_variants_serialize_with_closed_snake_case_tags() {
    let cases = [
        (
            IntentViolation::EmptyNormalizedClause {
                node_id: t("n"),
                field: t("must_hold"),
                raw: t("!!!"),
            },
            "empty_normalized_clause",
        ),
        (
            IntentViolation::DuplicateClause {
                node_id: t("n"),
                field: t("must_not"),
                clause: t("no drop"),
            },
            "duplicate_clause",
        ),
        (
            IntentViolation::ContradictoryWitnessClaim {
                node_id: t("n"),
                positive_id: t("p1"),
                counterexample_id: t("c1"),
                claim: t("claim"),
            },
            "contradictory_witness_claim",
        ),
        (
            IntentViolation::DuplicateConservationMetric {
                node_id: t("n"),
                metric: t("wall_gap_ms"),
            },
            "duplicate_conservation_metric",
        ),
    ];
    for (violation, expected_tag) in cases {
        let value = serde_json::to_value(&violation).expect("serialize violation");
        assert_eq!(value["type"], serde_json::json!(expected_tag));
        let roundtrip: IntentViolation = serde_json::from_value(value).expect("round-trip");
        assert_eq!(roundtrip, violation);
    }
    let chain = IntentChain {
        nodes: NonEmpty::new(vec![spec(
            "serialized",
            &["goal"],
            &["boundary"],
            valid_pair(),
        )])
        .expect("nodes"),
        edges: Vec::new(),
    };
    assert!(verify_intent_chain(&chain, true).is_ok());
}
