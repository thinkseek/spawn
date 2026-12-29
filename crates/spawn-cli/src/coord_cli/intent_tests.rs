//! Unit tests for `spawn context intent`, `ContractInput.intent`, and `witnesses_from_report`.

use std::collections::BTreeSet;

use serde_json::json;
use spawn_core::coord::{
    Canonical, IntentSpec, NonEmpty, TaskContract, Text, TightnessCheck, TightnessCheckKind,
    Witness, WitnessOracle, parse_intent_dsl, verify_intent_chain,
};

use super::intent_cmd::{
    adversarial_brief_bytes, check_bytes, contract_intent_violations, format_witness_dsl,
    witnesses_from_report,
};
use super::revision::{Binding, ContractInput};

const GOLDEN_CONTRACT: &[u8] =
    include_bytes!("../../../spawn-core/testdata/context-v1/task-contract.ctx");

const WORKSPACE_INTENT_SPECS: [(&str, &str); 19] = [
    (
        "spec/intent/delivery-conservation.intent",
        include_str!("../../../../spec/intent/delivery-conservation.intent"),
    ),
    (
        "spec/intent/task-lifecycle.intent",
        include_str!("../../../../spec/intent/task-lifecycle.intent"),
    ),
    (
        "spec/intent/quota-routing.intent",
        include_str!("../../../../spec/intent/quota-routing.intent"),
    ),
    (
        "spec/intent/d6-cas-integrity.intent",
        include_str!("../../../../spec/intent/d6-cas-integrity.intent"),
    ),
    (
        "spec/intent/integrate-land.intent",
        include_str!("../../../../spec/intent/integrate-land.intent"),
    ),
    (
        "spec/intent/node-gateway-lease.intent",
        include_str!("../../../../spec/intent/node-gateway-lease.intent"),
    ),
    (
        "spec/intent/backup-restore-drill.intent",
        include_str!("../../../../spec/intent/backup-restore-drill.intent"),
    ),
    (
        "spec/intent/gateway-rate-limit-and-cas-quota.intent",
        include_str!("../../../../spec/intent/gateway-rate-limit-and-cas-quota.intent"),
    ),
    (
        "spec/intent/serve-auth-and-attach-isolation.intent",
        include_str!("../../../../spec/intent/serve-auth-and-attach-isolation.intent"),
    ),
    (
        "spec/intent/objective-frontier-and-budget.intent",
        include_str!("../../../../spec/intent/objective-frontier-and-budget.intent"),
    ),
    (
        "spec/intent/ops-secret-and-backup-hygiene.intent",
        include_str!("../../../../spec/intent/ops-secret-and-backup-hygiene.intent"),
    ),
    (
        "spec/intent/cas-merkle-and-gc-safety.intent",
        include_str!("../../../../spec/intent/cas-merkle-and-gc-safety.intent"),
    ),
    (
        "spec/intent/serve-auth-and-attach-bounds.intent",
        include_str!("../../../../spec/intent/serve-auth-and-attach-bounds.intent"),
    ),
    (
        "spec/intent/reissue-and-model-family-independence.intent",
        include_str!("../../../../spec/intent/reissue-and-model-family-independence.intent"),
    ),
    (
        "spec/intent/d6-workspace-and-observe-only-isolation.intent",
        include_str!("../../../../spec/intent/d6-workspace-and-observe-only-isolation.intent"),
    ),
    (
        "spec/intent/automations-cost-and-monitor-csrf.intent",
        include_str!("../../../../spec/intent/automations-cost-and-monitor-csrf.intent"),
    ),
    (
        "spec/intent/bridge-cursor-and-scoped-memory.intent",
        include_str!("../../../../spec/intent/bridge-cursor-and-scoped-memory.intent"),
    ),
    (
        "spec/intent/host-cas-merkle-depth-and-gc-isolation.intent",
        include_str!("../../../../spec/intent/host-cas-merkle-depth-and-gc-isolation.intent"),
    ),
    (
        "spec/intent/cli-mission-push-and-scratch-fencing.intent",
        include_str!("../../../../spec/intent/cli-mission-push-and-scratch-fencing.intent"),
    ),
];

const SAMPLE_CHAIN_DSL: &str = r"
node root-secret-parent
  must_hold: PARENT_SECRET_GOAL_TEXT_9911
  must_not: silently drop unclassified events
  positive p_cov oracle=conservation:wall_gap_ms:0: zero wall gap
  counterexample c_cov oracle=check:cargo-test: unclosed gap fails
  tightness adversarial_spec_gaming author=SECRET_AUTHOR_ALPHA reviewer=SECRET_REVIEWER_BETA

node leaf-a
  must_hold: phase accounting sums to total_ms
  must_not: silently drop unclassified events
  positive p_cov oracle=conservation:wall_gap_ms:0: zero wall gap
  counterexample c_cov oracle=check:cargo-test: unclosed gap fails
  tightness blind_round_trip author=LEAF_PRIOR_AUTHOR reviewer=LEAF_PRIOR_REVIEWER

node leaf-b
  must_hold: SIBLING_SECRET_TEXT_7744
  must_not: silently drop unclassified events
  positive p_b oracle=test:coord::b: sibling positive
  counterexample c_b oracle=check:clippy: sibling negative

refine root-secret-parent -> leaf-a, leaf-b
  cover p_cov -> leaf-a
  cover c_cov -> leaf-a
";

fn sample_spec(with_counterexample: bool, self_review: bool, overlap: bool) -> IntentSpec {
    let mut witnesses = vec![Witness::Positive {
        id: Text::new("p1").expect("id"),
        claim: Text::new("keeps contract wire stable").expect("c"),
        oracle: Some(WitnessOracle::Check {
            name: Text::new("clippy").expect("n"),
        }),
    }];
    if with_counterexample {
        witnesses.push(Witness::Counterexample {
            id: Text::new("c1").expect("id"),
            claim: Text::new("rejects drift").expect("c"),
            oracle: Some(WitnessOracle::Conservation {
                metric: Text::new("wall_gap_ms").expect("m"),
                max_violation: 0,
            }),
        });
    }
    let must_not = if overlap {
        vec![Text::new("preserve wire bytes").expect("mn")]
    } else {
        vec![Text::new("never break legacy contracts").expect("mn")]
    };
    let tightness_checks = if self_review {
        vec![TightnessCheck {
            kind: TightnessCheckKind::AdversarialSpecGaming {},
            author_id: Text::new("model-a").expect("a"),
            reviewer_id: Text::new("model-a").expect("r"),
            surviving_exploits: Vec::new(),
        }]
    } else {
        Vec::new()
    };
    IntentSpec {
        id: Text::new("intent-task-1").expect("id"),
        must_hold: NonEmpty::new(vec![Text::new("preserve wire bytes").expect("mh")]).expect("ne"),
        must_not: NonEmpty::new(must_not).expect("ne"),
        witnesses: NonEmpty::new(witnesses).expect("ne"),
        tightness_checks,
    }
}

#[test]
fn intent_check_handles_dsl_json_and_leaf_oracle_violations() {
    let valid_dsl = r"
node root
  must_hold: keep accounting exact
  must_not: hide unclassified events
  positive p1 oracle=conservation:wall_gap_ms:0: wall gap stays 0
  counterexample c1 oracle=check:cargo-test: unclosed gap rejected
";
    let (code, ok) = check_bytes(valid_dsl.as_bytes(), true).expect("check");
    assert_eq!((code, &ok["ok"]), (0, &json!(true)));
    assert_eq!(ok["receipt"]["node_count"], json!(1));

    let chain = parse_intent_dsl(valid_dsl).expect("parse");
    let as_json = serde_json::to_vec(&chain).expect("json");
    let (jcode, jok) = check_bytes(&as_json, true).expect("json check");
    assert_eq!((jcode, &jok["receipt"]), (0, &ok["receipt"]));

    let unanchored = r"
node leaf
  must_hold: keep accounting exact
  must_not: hide unclassified events
  positive p1: unanchored positive
  counterexample c1: unanchored negative
";
    let (c_loose, _) = check_bytes(unanchored.as_bytes(), false).expect("loose");
    let (c_strict, strict_body) = check_bytes(unanchored.as_bytes(), true).expect("strict");
    assert_eq!((c_loose, c_strict), (0, 1));
    assert!(
        strict_body["violations"]
            .as_array()
            .expect("arr")
            .iter()
            .any(|v| v["type"] == "unanchored_witness")
    );
    assert!(check_bytes(b"not valid intent syntax", false).is_err());
}

#[test]
fn adversarial_brief_strips_parent_siblings_and_prior_tightness() {
    let brief = adversarial_brief_bytes(SAMPLE_CHAIN_DSL.as_bytes(), "leaf-a").expect("brief");
    assert_eq!(brief["node"]["id"], json!("leaf-a"));
    assert!(brief["node"].get("tightness_checks").is_none());
    let serialized = serde_json::to_string(&brief).expect("ser");
    for forbidden in [
        "root-secret-parent",
        "PARENT_SECRET_GOAL_TEXT_9911",
        "SECRET_AUTHOR_ALPHA",
        "SECRET_REVIEWER_BETA",
        "leaf-b",
        "SIBLING_SECRET_TEXT_7744",
        "LEAF_PRIOR_AUTHOR",
        "LEAF_PRIOR_REVIEWER",
    ] {
        assert!(
            !serialized.contains(forbidden),
            "brief leaked forbidden context '{forbidden}': {serialized}"
        );
    }
    assert!(
        brief["blind_round_trip_prompt"]
            .as_str()
            .expect("blind")
            .contains("phase accounting sums to total_ms")
    );
    assert!(
        brief["adversarial_spec_gaming_prompt"]
            .as_str()
            .expect("gaming")
            .contains("adversarial_spec_gaming")
    );
    assert_eq!(
        brief["expected_tightness_receipt_schema"]["required"],
        json!(["kind", "author_id", "reviewer_id"])
    );
    assert!(
        adversarial_brief_bytes(SAMPLE_CHAIN_DSL.as_bytes(), "missing-node")
            .expect_err("missing")
            .contains("missing-node")
    );
}

#[test]
fn witnesses_from_report_maps_anomalies_and_roundtrips_through_dsl() {
    let clean = json!({
        "overall": {
            "wall_gap_ms": 0,
            "events": { "unclassified": {} },
            "actors": { "ambiguous": 0 },
            "failure_reasons": { "manual_cancel": 5, "mission_dropped": 2 }
        },
        "activity_window": { "events": { "unclassified": {} } }
    });
    assert!(witnesses_from_report(&clean).is_empty());

    let leaky = json!({
        "overall": {
            "wall_gap_ms": 1450,
            "events": { "unclassified": { "task.weird": 2 } },
            "actors": { "ambiguous": 3 },
            "failure_reasons": {
                "manual_cancel": 99,
                "already_solved_on_base": 40,
                "infra_friction": 7,
                "quality_rejected": 4,
                "gate_aborted": 2
            }
        },
        "activity_window": { "events": { "unclassified": { "task.extra": 1 } } }
    });
    let ws = witnesses_from_report(&leaky);
    let ids: Vec<&str> = ws.iter().map(|w| w.id().as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "wall_gap_zero",
            "zero_unclassified_events",
            "zero_ambiguous_actors",
            "fail_infra_friction",
            "fail_quality_rejected",
        ]
    );

    // Every emitted DSL line must parse cleanly when pasted into a `.intent` node.
    let mut doc = String::from(
        "node delivery-loop\n  must_hold: delivery invariants conserve\n  must_not: drop anomalies\n  positive p_ok oracle=check:delivery: delivery report clean\n",
    );
    for w in &ws {
        let line = format_witness_dsl(w);
        assert!(line.starts_with("counterexample "), "{line}");
        doc.push_str("  ");
        doc.push_str(&line);
        doc.push('\n');
    }
    let parsed = parse_intent_dsl(&doc).expect("emitted DSL must parse");
    assert!(verify_intent_chain(&parsed, true).is_ok());

    // Activity-only unclassified events also trigger `zero_unclassified_events`.
    let act_only = json!({
        "overall": {
            "wall_gap_ms": 0,
            "events": { "unclassified": {} },
            "actors": { "ambiguous": 0 },
            "failure_reasons": {}
        },
        "activity_window": { "events": { "unclassified": { "task.mystery": 1 } } }
    });
    assert_eq!(
        witnesses_from_report(&act_only)
            .iter()
            .map(|w| w.id().as_str())
            .collect::<Vec<_>>(),
        vec!["zero_unclassified_events"]
    );

    // Overlapping cohort + activity_window unclassified events must not be double-counted.
    let overlap = json!({
        "overall": {
            "wall_gap_ms": 0,
            "events": { "unclassified": { "task.x": 3 } },
            "actors": { "ambiguous": 0 },
            "failure_reasons": {}
        },
        "activity_window": { "events": { "unclassified": { "task.x": 3 } } }
    });
    let overlap_ws = witnesses_from_report(&overlap);
    assert_eq!(overlap_ws.len(), 1);
    assert!(
        overlap_ws[0]
            .claim()
            .as_str()
            .contains("3 unclassified event(s)")
            && !overlap_ws[0].claim().as_str().contains("6 unclassified"),
        "{}",
        overlap_ws[0].claim().as_str()
    );
}

#[test]
fn long_failure_reasons_keep_distinct_witnesses_and_matching_metrics() {
    let prefix = "long_failure_reason_".repeat(20);
    let report = json!({
        "mission_id": 1,
        "overall": {
            "wall_gap_ms": 0,
            "events": { "unclassified": {} },
            "actors": { "ambiguous": 0 },
            "failure_reasons": { format!("{prefix}a"): 3, format!("{prefix}b"): 2 }
        },
        "activity_window": { "events": { "unclassified": {} } }
    });
    let metrics = spawn_core::coord::delivery_conservation_metrics(&report);
    let witnesses = witnesses_from_report(&report);
    assert_eq!(witnesses.len(), 2);
    assert_ne!(witnesses[0].id(), witnesses[1].id());
    for (w, n) in witnesses.iter().zip([3, 2]) {
        let Some(WitnessOracle::Conservation { metric, .. }) = w.oracle() else {
            panic!("missing conservation oracle")
        };
        assert_eq!(metrics[metric.as_str()], n);
    }
}

#[test]
fn witnesses_from_report_bounds_long_failure_slug_fields() {
    let long_slug = "x".repeat(300);
    let long_report = json!({
        "mission_id": 1,
        "overall": {
            "wall_gap_ms": 0,
            "events": { "unclassified": {} },
            "actors": { "ambiguous": 0 },
            "failure_reasons": { (long_slug): 2 }
        },
        "activity_window": { "events": { "unclassified": {} } }
    });
    let long_ws = witnesses_from_report(&long_report);
    assert_eq!(long_ws.len(), 1);
    assert!(long_ws[0].id().as_str().len() <= 64);
    assert!(long_ws[0].claim().as_str().len() <= 400);
    assert!(matches!(
        long_ws[0].oracle(),
        Some(WitnessOracle::Conservation { metric, .. }) if metric.as_str().len() <= 120
    ));
}

#[test]
fn contract_input_intent_passthrough_and_source_gate() {
    let golden = TaskContract::decode(GOLDEN_CONTRACT).expect("golden");
    let binding = || Binding {
        task: 42,
        revision: 1,
        mission: 7,
        source: golden.source.clone(),
        base: golden.base.clone(),
        context: golden.context.clone(),
    };

    // intent = None preserves exact legacy behavior.
    let plain = ContractInput::parse(br#"{"goal":"keep compat"}"#).expect("plain");
    assert!(plain.intent.is_none());
    let built_plain = plain.contract(binding(), BTreeSet::new()).expect("ok");
    assert!(built_plain.intent.is_none());

    // Valid intent passes through.
    let valid_spec = sample_spec(true, false, false);
    let body = serde_json::to_vec(&json!({
        "goal": "wire intent",
        "acceptance": [{"type": "check", "name": "clippy"}],
        "intent": valid_spec,
    }))
    .expect("json");
    let with_intent = ContractInput::parse(&body).expect("parse");
    let built = with_intent
        .contract(binding(), BTreeSet::new())
        .expect("ok");
    assert_eq!(built.intent, Some(valid_spec.clone()));
    assert!(contract_intent_violations(&valid_spec, &with_intent.acceptance).is_empty());
    assert!(
        contract_intent_violations(&valid_spec, &[])
            .iter()
            .any(|(code, _, _)| code == "witness_acceptance_unmatched")
    );

    // Invalid intents are refused at the source (including unanchored or unmatched witnesses).
    for (spec, expected_code) in [
        (
            sample_spec(false, false, false),
            "missing_counterexample_witness",
        ),
        (sample_spec(true, true, false), "self_reviewed_tightness"),
        (sample_spec(true, false, true), "boundary_overlap"),
        (
            sample_spec(true, false, false),
            "witness_acceptance_unmatched",
        ),
    ] {
        let raw = serde_json::to_vec(&json!({ "goal": "bad", "intent": spec })).expect("j");
        let inp = ContractInput::parse(&raw).expect("parse");
        let err = inp
            .contract(binding(), BTreeSet::new())
            .expect_err(expected_code);
        assert!(err.contains(expected_code), "{expected_code} not in: {err}");
    }
}

#[test]
fn dogfood_delivery_conservation_intent_verifies_and_detects_drift() {
    let chain = parse_intent_dsl(crate::scorecard::delivery::DELIVERY_CONSERVATION_INTENT)
        .expect("dogfood spec must parse");
    let receipt = verify_intent_chain(&chain, true).expect("dogfood spec must verify strictly");
    assert_eq!(receipt.node_count, 1);
    let builtin = spawn_core::coord::default_delivery_conservation_chain();
    assert!(verify_intent_chain(&builtin, true).is_ok());
    assert_eq!(chain.nodes[0].witnesses, builtin.nodes[0].witnesses);
    assert_eq!(chain.nodes[0].must_hold, builtin.nodes[0].must_hold);
    assert_eq!(chain.nodes[0].must_not, builtin.nodes[0].must_not);
    assert_eq!(chain.nodes[0].id, builtin.nodes[0].id);

    let clean = json!({
        "since_ms": 0, "until_ms": 1000, "coverage": {},
        "overall": {
            "wall_gap_ms": 0, "unclassified_events": 0,
            "events": { "unclassified": {} },
            "actors": { "ambiguous": 0 },
            "failure_reasons": { "manual_cancel": 3 }
        },
        "activity_window": { "events": { "unclassified": {} } }
    });
    assert!(crate::scorecard::delivery::evaluate_delivery_intent_drift(&clean).is_empty());
    assert!(crate::scorecard::delivery::format_report(&clean).contains("intent_drift: clean"));

    let leaky = json!({
        "since_ms": 0, "until_ms": 1000, "coverage": {},
        "overall": {
            "wall_gap_ms": 250, "unclassified_events": 2,
            "events": { "unclassified": { "task.odd": 1 } },
            "actors": { "ambiguous": 2 },
            "failure_reasons": { "infra_friction": 4, "gate_aborted": 1 }
        },
        "activity_window": { "events": { "unclassified": { "task.act": 1 } } }
    });
    let drifts = crate::scorecard::delivery::evaluate_delivery_intent_drift(&leaky);
    let metrics: Vec<&str> = drifts.iter().map(|d| d.metric.as_str()).collect();
    assert_eq!(
        metrics,
        vec![
            "wall_gap_ms",
            "unclassified_events",
            "ambiguous_actors",
            "failure_infra_friction",
            "failure_gate_aborted",
        ]
    );
    let rendered = crate::scorecard::delivery::format_report(&leaky);
    assert!(rendered.contains("intent_drift: 5 violation(s)"));
    assert!(
        spawn_core::coord::format_intent_drift_summary(&drifts, 80).len() <= 80
            && spawn_core::coord::render_worker_intent_brief(&sample_spec(true, false, false), 60)
                .len()
                <= 60
    );
}

fn collect_rust_sources(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if !matches!(name, ".git" | "target" | "node_modules") {
                collect_rust_sources(&path, out);
            }
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn real_rust_test_names(root: &std::path::Path) -> BTreeSet<String> {
    let mut sources = Vec::new();
    collect_rust_sources(&root.join("crates"), &mut sources);
    let mut names = BTreeSet::new();
    for path in sources {
        let rel = path.strip_prefix(root).unwrap_or(&path);
        let rel = rel.to_string_lossy();
        let parts: Vec<&str> = rel.split('/').collect();
        if parts.len() == 4
            && parts[0] == "crates"
            && parts[2] == "tests"
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            names.insert(stem.to_string());
        }
        let Ok(source) = std::fs::read_to_string(&path) else {
            continue;
        };
        let mut pending_test = false;
        for raw in source.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with("//") {
                continue;
            }
            if line.starts_with("#[") {
                if !line.contains("cfg(")
                    && (line.starts_with("#[test]") || line.contains("::test]"))
                {
                    pending_test = true;
                }
                continue;
            }
            if pending_test && let Some(after) = line.split("fn ").nth(1) {
                let name: String = after
                    .chars()
                    .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
                    .collect();
                if !name.is_empty() {
                    names.insert(name);
                }
            }
            pending_test = false;
        }
    }
    names
}

fn real_check_names(root: &std::path::Path) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    if let Ok(gate) = std::fs::read_to_string(root.join("gate.toml")) {
        for raw in gate.lines() {
            let line = raw.trim();
            for key in ["id = \"", "name = \""] {
                if let Some(rest) = line.strip_prefix(key)
                    && let Some(value) = rest.split('"').next()
                    && !value.is_empty()
                {
                    names.insert(value.to_string());
                }
            }
        }
    }
    for sub in ["scripts", "scripts/blackbox"] {
        let Ok(entries) = std::fs::read_dir(root.join(sub)) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file()
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            {
                names.insert(stem.to_string());
            }
        }
    }
    names
}

#[test]
fn intent_check_reports_semantic_ambiguity_violations() {
    let dsl = r"
node ambiguous
  must_hold: Keep Ledger Clean.
  must_hold: keep ledger clean!
  must_not: ---
  positive p1 oracle=conservation:wall_gap_ms:0: Same claim
  counterexample c1 oracle=conservation:wall_gap_ms:0: same claim.
";
    let (code, body) = check_bytes(dsl.as_bytes(), false).expect("check");
    assert_eq!(code, 1);
    let types: Vec<&str> = body["violations"]
        .as_array()
        .expect("violations")
        .iter()
        .filter_map(|v| v["type"].as_str())
        .collect();
    for expected in [
        "empty_normalized_clause",
        "duplicate_clause",
        "contradictory_witness_claim",
        "duplicate_conservation_metric",
    ] {
        assert!(
            types.contains(&expected),
            "missing {expected} in {types:?}: {body}"
        );
    }
}

#[test]
fn workspace_intent_specs_verify_and_anchor_real_tests() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let real_tests = real_rust_test_names(&root);
    let real_checks = real_check_names(&root);
    assert!(real_tests.contains("delivery_outcome"));
    assert!(
        real_tests.contains("task_state_transition_helpers_enforce_gate_and_terminal_invariants")
    );

    let mut parsed = 0usize;
    for (label, source) in WORKSPACE_INTENT_SPECS {
        let chain = parse_intent_dsl(source).unwrap_or_else(|err| panic!("{label}: parse: {err}"));
        verify_intent_chain(&chain, true)
            .unwrap_or_else(|violations| panic!("{label}: verify: {violations:?}"));
        for node in chain.nodes.iter() {
            assert!(
                node.witnesses.iter().any(|w| !w.is_positive()),
                "{label}: node {} has no counterexample witness",
                node.id.as_str()
            );
            for witness in node.witnesses.iter() {
                match witness.oracle() {
                    Some(WitnessOracle::Test { name }) => assert!(
                        real_tests.contains(name.as_str()),
                        "{label}: test oracle '{}' has no real Rust test or test target",
                        name.as_str()
                    ),
                    Some(WitnessOracle::Check { name }) => assert!(
                        real_checks.contains(name.as_str()),
                        "{label}: check oracle '{}' has no real gate stage or script",
                        name.as_str()
                    ),
                    Some(WitnessOracle::Scenario { .. } | WitnessOracle::Conservation { .. })
                    | None => {}
                }
            }
        }
        parsed += 1;
    }
    assert_eq!(parsed, WORKSPACE_INTENT_SPECS.len());

    let task = parse_intent_dsl(WORKSPACE_INTENT_SPECS[1].1).expect("task lifecycle spec");
    let ids: Vec<&str> = task.nodes.iter().map(|n| n.id.as_str()).collect();
    assert_eq!(ids, vec!["task-lifecycle", "task-landing-safety"]);
    assert_eq!(task.edges.len(), 1);
    assert_eq!(task.edges[0].parent_id.as_str(), "task-lifecycle");
    assert_eq!(
        task.edges[0]
            .child_ids
            .iter()
            .map(Text::as_str)
            .collect::<Vec<_>>(),
        vec!["task-landing-safety"]
    );
}
