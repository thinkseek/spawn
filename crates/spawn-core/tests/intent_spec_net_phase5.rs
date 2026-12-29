//! Phase-5 executable `.intent` spec-net oracle tests for production invariants:
//! reissue-and-model-family-independence, d6-workspace-and-observe-only-isolation,
//! and automations-cost-and-monitor-csrf.
//!
//! Verifies all 16 workspace `.intent` specifications through the real
//! `spawn-core` DSL compiler/verifier, asserts every witness anchors a real
//! test or gate check, enforces real `fn` test oracles for the new specs,
//! rejects adversarial mutations of the three new specs, and exercises their
//! invariants against real `spawn-core` APIs.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use spawn_core::automation::{
    AutomationState, BoundaryVerdict, MissionAvailability, PaidUsageAuth, ProjectBoundarySnapshot,
    UsageBillingMode, evaluate_boundary_and_paid_auth, event_dedup_key, long_run_dedup_key,
    schedule_dedup_key,
};
use spawn_core::coord::{
    Acceptance, IntentChain, IntentSpec, IntentViolation, NonEmpty, Text, TightnessCheck,
    TightnessCheckKind, Witness, WitnessOracle, contract_intent_violations,
    default_delivery_conservation_chain, delivery_conservation_metrics,
    evaluate_conservation_witnesses, parse_intent_document, parse_intent_dsl, same_model_family,
    verify_intent_chain,
};

struct SpecSource {
    label: &'static str,
    node: &'static str,
    source: &'static str,
}

const ALL_SPECS: [(&str, &str); 16] = [
    (
        "spec/intent/delivery-conservation.intent",
        include_str!("../../../spec/intent/delivery-conservation.intent"),
    ),
    (
        "spec/intent/task-lifecycle.intent",
        include_str!("../../../spec/intent/task-lifecycle.intent"),
    ),
    (
        "spec/intent/quota-routing.intent",
        include_str!("../../../spec/intent/quota-routing.intent"),
    ),
    (
        "spec/intent/d6-cas-integrity.intent",
        include_str!("../../../spec/intent/d6-cas-integrity.intent"),
    ),
    (
        "spec/intent/integrate-land.intent",
        include_str!("../../../spec/intent/integrate-land.intent"),
    ),
    (
        "spec/intent/node-gateway-lease.intent",
        include_str!("../../../spec/intent/node-gateway-lease.intent"),
    ),
    (
        "spec/intent/backup-restore-drill.intent",
        include_str!("../../../spec/intent/backup-restore-drill.intent"),
    ),
    (
        "spec/intent/gateway-rate-limit-and-cas-quota.intent",
        include_str!("../../../spec/intent/gateway-rate-limit-and-cas-quota.intent"),
    ),
    (
        "spec/intent/serve-auth-and-attach-isolation.intent",
        include_str!("../../../spec/intent/serve-auth-and-attach-isolation.intent"),
    ),
    (
        "spec/intent/objective-frontier-and-budget.intent",
        include_str!("../../../spec/intent/objective-frontier-and-budget.intent"),
    ),
    (
        "spec/intent/ops-secret-and-backup-hygiene.intent",
        include_str!("../../../spec/intent/ops-secret-and-backup-hygiene.intent"),
    ),
    (
        "spec/intent/cas-merkle-and-gc-safety.intent",
        include_str!("../../../spec/intent/cas-merkle-and-gc-safety.intent"),
    ),
    (
        "spec/intent/serve-auth-and-attach-bounds.intent",
        include_str!("../../../spec/intent/serve-auth-and-attach-bounds.intent"),
    ),
    (
        "spec/intent/reissue-and-model-family-independence.intent",
        include_str!("../../../spec/intent/reissue-and-model-family-independence.intent"),
    ),
    (
        "spec/intent/d6-workspace-and-observe-only-isolation.intent",
        include_str!("../../../spec/intent/d6-workspace-and-observe-only-isolation.intent"),
    ),
    (
        "spec/intent/automations-cost-and-monitor-csrf.intent",
        include_str!("../../../spec/intent/automations-cost-and-monitor-csrf.intent"),
    ),
];

const NEW_SPECS: [SpecSource; 3] = [
    SpecSource {
        label: "spec/intent/reissue-and-model-family-independence.intent",
        node: "reissue-and-model-family-independence",
        source: include_str!("../../../spec/intent/reissue-and-model-family-independence.intent"),
    },
    SpecSource {
        label: "spec/intent/d6-workspace-and-observe-only-isolation.intent",
        node: "d6-workspace-and-observe-only-isolation",
        source: include_str!("../../../spec/intent/d6-workspace-and-observe-only-isolation.intent"),
    },
    SpecSource {
        label: "spec/intent/automations-cost-and-monitor-csrf.intent",
        node: "automations-cost-and-monitor-csrf",
        source: include_str!("../../../spec/intent/automations-cost-and-monitor-csrf.intent"),
    },
];

struct RuleMap {
    rule: &'static str,
    positive: &'static [&'static str],
    counterexample: &'static [&'static str],
}

const REISSUE_RULES: &[RuleMap] = &[
    RuleMap {
        rule: "Task reissue and reassign preserve the sealed task contract, continuation link, and direct engine/model/pin metadata at revision one, and producer model labels bind signing context, chain evidence, and exported bundles",
        positive: &[
            "p_reissue_contract_preservation",
            "p_reissue_engine_metadata",
            "p_reissue_continues",
            "p_producer_model_evidence",
            "p_bundle_producer_proof",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Mission-scoped delivery conservation counts only the mission's own unclassified events while fleet reports fold activity_window without double-counting",
        positive: &["p_mission_scope_metrics", "p_mission_outcome_isolation"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Tightness review requires an independent model family from both the author and the producer model label after normalizing provider prefixes and effort suffixes",
        positive: &[
            "p_model_family_normalization",
            "p_cross_family_tightness",
            "p_behavioral_oracle",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Drop or mutate the sealed contract, continuation link, or engine/model/pin metadata across reissue or reassign, or leak another mission's activity into mission drift",
        positive: &[],
        counterexample: &[
            "c_reissue_contract_loss",
            "c_reissue_metadata_loss",
            "c_mission_drift_cross_leak",
            "c_mission_outcome_cross_leak",
        ],
    },
    RuleMap {
        rule: "Accept same-model-family or producer-family self-reviewed tightness or ignore provider prefixes and effort suffixes when comparing model families",
        positive: &[],
        counterexample: &[
            "c_same_family_tightness",
            "c_model_family_prefix_spoof",
            "c_behavioral_guard_bypass",
        ],
    },
];

const D6_RULES: &[RuleMap] = &[
    RuleMap {
        rule: "D6 workspace path resolution confines operations to a normalized strict descendant of the workspace root while rejecting parent or curdir traversal and the root itself",
        positive: &["p_d6_containment"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Per-branch staging names isolate branches, sweeps remove only dead-owner entries for the exact branch while keeping replaced backups and prefix siblings, and atomic private writes plus merges sweep stale temps",
        positive: &[
            "p_d6_staging_isolation",
            "p_d6_atomic_temp_names",
            "p_d6_merge_temp_sweep",
            "p_git_marks_private",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Process identity requires a live, non-zombie, UID-matching and start-time-matching leader with a non-zero start before session signaling or wait guards",
        positive: &["p_process_live_start", "p_process_uid_start_signal"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Herdr observe_only terminals refuse mutating send-text, send-keys, and interrupt actions before any upstream call, and web #/agents keeps the Two-Screen Constitution with fail-closed viewer role gating",
        positive: &["p_herdr_observe_only", "p_web_two_screen_oracle"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Escape the D6 workspace root, cross-delete prefix-related or replaced branch staging, collide temp file names, or leave stale write temps across merge and set-aside",
        positive: &[],
        counterexample: &["c_d6_parent_escape", "c_d6_staging_cross_delete"],
    },
    RuleMap {
        rule: "Signal a reused or zombie PID without live UID and start-time verification, or execute mutating Herdr actions on observe_only terminals",
        positive: &[],
        counterexample: &[
            "c_process_pid_reuse",
            "c_process_uid_mismatch",
            "c_herdr_observe_only_mutation",
        ],
    },
    RuleMap {
        rule: "Render a web composer or interactive attach for viewer or observe-only carriers, mix terminal and swarm console screens, or treat unknown roles as operators",
        positive: &[],
        counterexample: &["c_web_viewer_mutation"],
    },
];

const AUTOMATION_RULES: &[RuleMap] = &[
    RuleMap {
        rule: "Automation runs reconcile authoritative task cost from the cost ledger with estimate fallbacks, enforce paid spend caps after tick reconciliation, and deduplicate events per automation so shared events fan out",
        positive: &[
            "p_paid_cap_authoritative_cost",
            "p_cost_ledger_fallback",
            "p_event_dedup_fanout",
            "p_event_index_upgrade",
            "p_behavioral_oracle",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Scheduled and long-running automation ticks advance watermark or defer due while a run is in flight and recover after cancelled tasks or paused missions instead of spinning",
        positive: &[
            "p_scheduled_catch_up_pacing",
            "p_scheduled_skip_pacing",
            "p_long_run_cancel_recovery",
            "p_long_run_paused_recovery",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Scorecard history clipping retains rolling seven-day verification tails for previous and current day windows",
        positive: &["p_scorecard_verification_tail"],
        counterexample: &[],
    },
    RuleMap {
        rule: "POST /api/graft/monitor and POST /api/features/scan require full mutation authorization including origin and expected-principal checks before ingesting or scanning",
        positive: &["p_monitor_csrf_guard", "p_feature_scan_csrf_guard"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Checkpoint journal durability fails unavailable when refs.journal cannot record the checkpoint and a dedup retry heals it idempotently, while attach tickets redeem atomically once",
        positive: &["p_checkpoint_journal_heal", "p_attach_ticket_atomic"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Ignore authoritative ledger cost, agree on a global event dedup index or in-flight tick spin, or drop the rolling seven-day verification tail",
        positive: &[],
        counterexample: &[
            "c_shared_event_suppressed",
            "c_legacy_global_index_kept",
            "c_paid_cap_bypass_after_tick",
            "c_inflight_tick_spin",
            "c_scorecard_tail_dropped",
        ],
    },
    RuleMap {
        rule: "Accept cross-origin monitor ingest or mismatched-principal feature scan, silently lose a checkpoint journal entry, or redeem one attach ticket twice",
        positive: &[],
        counterexample: &[
            "c_monitor_cross_origin_ingest",
            "c_scan_principal_mismatch",
            "c_checkpoint_journal_silent_loss",
            "c_attach_ticket_double_redeem",
        ],
    },
];

fn rule_maps(label: &str) -> &'static [RuleMap] {
    match label {
        "spec/intent/reissue-and-model-family-independence.intent" => REISSUE_RULES,
        "spec/intent/d6-workspace-and-observe-only-isolation.intent" => D6_RULES,
        "spec/intent/automations-cost-and-monitor-csrf.intent" => AUTOMATION_RULES,
        other => panic!("unexpected spec {other}"),
    }
}

fn parse_chain(source: &str) -> IntentChain {
    parse_intent_dsl(source).expect("spec must parse as .intent DSL")
}

fn single_spec(chain: &IntentChain) -> IntentSpec {
    assert_eq!(chain.nodes.len(), 1);
    chain.nodes[0].clone()
}

fn chain_of(spec: IntentSpec) -> IntentChain {
    IntentChain {
        nodes: NonEmpty::new(vec![spec]).expect("non-empty nodes"),
        edges: Vec::new(),
    }
}

fn expect_violation(chain: &IntentChain, label: &str) -> Vec<IntentViolation> {
    verify_intent_chain(chain, true)
        .err()
        .unwrap_or_else(|| panic!("{label}: mutated spec must be rejected"))
}

fn collect_rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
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

fn real_rust_test_names(root: &Path) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut sources = Vec::new();
    collect_rust_sources(&root.join("crates"), &mut sources);
    let mut fns = BTreeSet::new();
    let mut targets = BTreeSet::new();
    for path in sources {
        let rel = path.strip_prefix(root).unwrap_or(&path);
        let rel_s = rel.to_string_lossy();
        let parts: Vec<&str> = rel_s.split('/').collect();
        if parts.len() == 4
            && parts[0] == "crates"
            && parts[2] == "tests"
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            targets.insert(stem.to_string());
        }
        let Ok(source) = fs::read_to_string(&path) else {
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
                    fns.insert(name);
                }
            }
            pending_test = false;
        }
    }
    (fns, targets)
}

fn real_check_names(root: &Path) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    if let Ok(gate) = fs::read_to_string(root.join("gate.toml")) {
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
        let Ok(entries) = fs::read_dir(root.join(sub)) else {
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

fn assert_oracle_anchored(
    label: &str,
    node: &IntentSpec,
    real_tests: &BTreeSet<String>,
    real_checks: &BTreeSet<String>,
) {
    let witnesses: BTreeMap<&str, &Witness> = node
        .witnesses
        .iter()
        .map(|w| (w.id().as_str(), w))
        .collect();
    assert_eq!(witnesses.len(), node.witnesses.len());
    for witness in node.witnesses.iter() {
        match witness.oracle() {
            Some(WitnessOracle::Test { name }) => assert!(
                real_tests.contains(name.as_str()),
                "{label}: test oracle '{}' has no real Rust test or target",
                name.as_str()
            ),
            Some(WitnessOracle::Check { name }) => assert!(
                real_checks.contains(name.as_str()),
                "{label}: check oracle '{}' has no real gate stage or script",
                name.as_str()
            ),
            Some(WitnessOracle::Scenario { .. } | WitnessOracle::Conservation { .. }) | None => {
                panic!(
                    "{label}: witness '{}' must anchor a real test or check",
                    witness.id().as_str()
                );
            }
        }
    }
}

fn assert_rule_map(spec: &SpecSource, node: &IntentSpec) {
    let witnesses: BTreeMap<&str, &Witness> = node
        .witnesses
        .iter()
        .map(|w| (w.id().as_str(), w))
        .collect();
    let rules = rule_maps(spec.label);
    let holds: BTreeSet<&str> = node.must_hold.iter().map(Text::as_str).collect();
    let must_nots: BTreeSet<&str> = node.must_not.iter().map(Text::as_str).collect();
    let hold_rules: BTreeSet<&str> = rules
        .iter()
        .filter(|r| !r.positive.is_empty())
        .map(|r| r.rule)
        .collect();
    let must_not_rules: BTreeSet<&str> = rules
        .iter()
        .filter(|r| !r.counterexample.is_empty())
        .map(|r| r.rule)
        .collect();
    assert_eq!(
        holds, hold_rules,
        "{}: must_hold rule map drift",
        spec.label
    );
    assert_eq!(
        must_nots, must_not_rules,
        "{}: must_not rule map drift",
        spec.label
    );

    let mut mapped = BTreeSet::new();
    for rule in rules {
        for id in rule.positive {
            let witness = witnesses
                .get(id)
                .unwrap_or_else(|| panic!("{}: missing positive witness '{id}'", spec.label));
            assert!(
                witness.is_positive(),
                "{}: witness '{id}' must be positive for rule '{}'",
                spec.label,
                rule.rule
            );
            mapped.insert(*id);
        }
        for id in rule.counterexample {
            let witness = witnesses
                .get(id)
                .unwrap_or_else(|| panic!("{}: missing counterexample witness '{id}'", spec.label));
            assert!(
                !witness.is_positive(),
                "{}: witness '{id}' must be a counterexample for rule '{}'",
                spec.label,
                rule.rule
            );
            mapped.insert(*id);
        }
    }
    assert_eq!(
        mapped,
        witnesses.keys().copied().collect::<BTreeSet<_>>(),
        "{}: every witness must anchor at least one rule",
        spec.label
    );
}

#[test]
fn phase5_all_16_specs_verify_strictly_and_anchor_real_oracles() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let (real_fns, real_targets) = real_rust_test_names(&root);
    let real_checks = real_check_names(&root);
    let mut real_tests = real_fns.clone();
    real_tests.extend(real_targets);
    assert!(
        real_fns.contains("phase5_reissue_and_model_family_independence_oracle"),
        "phase5 oracle test functions must be discovered"
    );
    assert!(
        real_tests.contains("delivery_outcome"),
        "integration test targets must be discoverable"
    );
    assert_eq!(ALL_SPECS.len(), 16);
    for (label, source) in ALL_SPECS {
        let chain = parse_chain(source);
        let receipt = verify_intent_chain(&chain, true)
            .unwrap_or_else(|violations| panic!("{label}: verify: {violations:?}"));
        assert_eq!(receipt.node_count, chain.nodes.len(), "{label}: node count");
        assert_eq!(receipt.edge_count, chain.edges.len(), "{label}: edge count");

        let json = serde_json::to_vec(&chain).expect("intent chain json");
        assert_eq!(
            parse_intent_document(&json).expect("json decode"),
            chain,
            "{label}: JSON round-trip must preserve the chain"
        );
        for node in chain.nodes.iter() {
            for witness in node.witnesses.iter() {
                match witness.oracle() {
                    Some(WitnessOracle::Test { name }) => assert!(
                        real_tests.contains(name.as_str()),
                        "{label}: test oracle '{}' has no real Rust test or target",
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
    }
}

#[test]
fn phase5_new_specs_verify_and_anchor_every_rule() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let (real_fns, real_targets) = real_rust_test_names(&root);
    let real_checks = real_check_names(&root);
    let mut real_tests = real_fns.clone();
    real_tests.extend(real_targets);
    for spec in &NEW_SPECS {
        let chain = parse_chain(spec.source);
        let receipt = verify_intent_chain(&chain, true)
            .unwrap_or_else(|violations| panic!("{}: verify: {violations:?}", spec.label));
        assert_eq!((receipt.node_count, receipt.edge_count), (1, 0));
        let node = single_spec(&chain);
        assert_eq!(node.id.as_str(), spec.node);
        assert_oracle_anchored(spec.label, &node, &real_tests, &real_checks);
        for witness in node.witnesses.iter() {
            if let Some(WitnessOracle::Test { name }) = witness.oracle() {
                assert!(
                    real_fns.contains(name.as_str()),
                    "{}: oracle '{}' must resolve to a real #[test] fn in the workspace",
                    spec.label,
                    name.as_str()
                );
            }
        }
        assert_rule_map(spec, &node);
    }
}

fn assert_witness_mutations(label: &str, spec: &IntentSpec) {
    for idx in 0..spec.witnesses.len() {
        let witness_id = spec.witnesses[idx].id().as_str().to_string();
        let mut unanchored = spec.clone();
        let mut ws = unanchored.witnesses.clone().into_inner();
        match &mut ws[idx] {
            Witness::Positive { oracle, .. } | Witness::Counterexample { oracle, .. } => {
                *oracle = None;
            }
        }
        unanchored.witnesses = NonEmpty::new(ws).expect("witnesses");
        let errs = expect_violation(
            &chain_of(unanchored),
            &format!("{label}: unanchored {witness_id}"),
        );
        assert!(
            errs.iter().any(|v| matches!(
                v,
                IntentViolation::UnanchoredWitness { witness_id: id, .. }
                    if id.as_str() == witness_id
            )),
            "{label}: unanchored '{witness_id}' produced {errs:?}"
        );

        let mut duplicated = spec.clone();
        let mut ws = duplicated.witnesses.clone().into_inner();
        ws.push(ws[idx].clone());
        duplicated.witnesses = NonEmpty::new(ws).expect("witnesses");
        let errs = expect_violation(
            &chain_of(duplicated),
            &format!("{label}: duplicate {witness_id}"),
        );
        assert!(
            errs.iter().any(|v| matches!(
                v,
                IntentViolation::DuplicateWitnessId { witness_id: id, .. }
                    if id.as_str() == witness_id
            )),
            "{label}: duplicate '{witness_id}' produced {errs:?}"
        );
    }
}

fn filter_witnesses(spec: &IntentSpec, keep: impl Fn(&Witness) -> bool) -> IntentChain {
    let ws: Vec<Witness> = spec.witnesses.iter().filter(|w| keep(w)).cloned().collect();
    chain_of(IntentSpec {
        witnesses: NonEmpty::new(ws).expect("filtered witnesses"),
        ..spec.clone()
    })
}

fn assert_boundary_mutations(label: &str, spec: &IntentSpec) {
    let missing_ce = filter_witnesses(spec, Witness::is_positive);
    let errs = expect_violation(&missing_ce, &format!("{label}: no counterexample"));
    assert!(
        errs.iter()
            .any(|v| matches!(v, IntentViolation::MissingCounterexampleWitness { .. })),
        "{label}: missing counterexample produced {errs:?}"
    );

    let missing_pos = filter_witnesses(spec, |w| !w.is_positive());
    let errs = expect_violation(&missing_pos, &format!("{label}: no positive"));
    assert!(
        errs.iter()
            .any(|v| matches!(v, IntentViolation::MissingPositiveWitness { .. })),
        "{label}: missing positive produced {errs:?}"
    );

    let mut overlap = spec.clone();
    let mut mn = overlap.must_not.clone().into_inner();
    let first_hold = overlap.must_hold[0].as_str().to_string();
    mn.push(Text::new(format!("{first_hold}!")).expect("overlap"));
    overlap.must_not = NonEmpty::new(mn).expect("must_not");
    let errs = expect_violation(&chain_of(overlap), &format!("{label}: overlap"));
    assert!(
        errs.iter()
            .any(|v| matches!(v, IntentViolation::BoundaryOverlap { .. })),
        "{label}: overlap produced {errs:?}"
    );
}

fn assert_tightness_mutations(label: &str, spec: &IntentSpec) {
    let known_ce = spec
        .witnesses
        .iter()
        .find(|w| !w.is_positive())
        .expect("counterexample")
        .id()
        .clone();
    let mut tight = spec.clone();
    tight.tightness_checks.push(TightnessCheck {
        kind: TightnessCheckKind::AdversarialSpecGaming {},
        author_id: Text::new("claude-3").expect("author"),
        reviewer_id: Text::new("gpt-4").expect("reviewer"),
        surviving_exploits: vec![known_ce],
    });
    verify_intent_chain(&chain_of(tight.clone()), true)
        .unwrap_or_else(|e| panic!("{label}: valid tightness failed: {e:?}"));
    let mut self_review = tight.clone();
    self_review.tightness_checks[0].reviewer_id = Text::new("anthropic/claude-opus-4").expect("rv");
    let errs = expect_violation(&chain_of(self_review), &format!("{label}: self review"));
    assert!(
        errs.iter()
            .any(|v| matches!(v, IntentViolation::SelfReviewedTightness { .. })),
        "{label}: self review produced {errs:?}"
    );
    let mut unclosed = tight;
    unclosed.tightness_checks[0].surviving_exploits =
        vec![Text::new("c_unknown_exploit").expect("exploit")];
    let errs = expect_violation(&chain_of(unclosed), &format!("{label}: unclosed exploit"));
    assert!(
        errs.iter()
            .any(|v| matches!(v, IntentViolation::UnclosedExploit { .. })),
        "{label}: unclosed exploit produced {errs:?}"
    );
}

#[test]
fn phase5_specs_reject_adversarial_mutations_for_every_witness() {
    for source in &NEW_SPECS {
        let chain = parse_chain(source.source);
        let spec = single_spec(&chain);
        assert_witness_mutations(source.label, &spec);
        assert_boundary_mutations(source.label, &spec);
        assert_tightness_mutations(source.label, &spec);
    }
}

fn text<const N: usize>(raw: &str) -> Text<N> {
    Text::new(raw).expect("text")
}

fn assert_model_family_normalization() {
    assert!(same_model_family(
        "anthropic/claude-opus-4-5",
        "claude-sonnet-4-5"
    ));
    assert!(same_model_family(
        "claude-opus-4-5",
        "claude-sonnet-4-5-high"
    ));
    assert!(same_model_family("google/gemini-4-high", "gemini-4-neon"));
    assert!(same_model_family("openai/gpt-5", "gpt-5.4"));
    assert!(same_model_family("acme/model-a-v2-high", "model-a"));
    assert!(same_model_family("Claude Opus 5.5", "claude-sonnet-4-5"));
    assert!(same_model_family("deepseek-v3", "deepseek-r1"));
    assert!(!same_model_family(
        "google/gemini-4-neon",
        "anthropic/claude-opus-4-5"
    ));
    assert!(!same_model_family("deepseek-v3", "claude-sonnet-4-5"));
    assert!(!same_model_family("claude-opus-4", "gpt-5"));
}

fn tightness_spec(author: &str, reviewer: &str) -> IntentSpec {
    let oracle = || WitnessOracle::Check { name: text("fmt") };
    IntentSpec {
        id: text("model-family-guard"),
        must_hold: NonEmpty::new(vec![text("goal")]).expect("holds"),
        must_not: NonEmpty::new(vec![text("no leak")]).expect("must_not"),
        witnesses: NonEmpty::new(vec![
            Witness::Positive {
                id: text("p1"),
                claim: text("ok"),
                oracle: Some(oracle()),
            },
            Witness::Counterexample {
                id: text("c1"),
                claim: text("bad"),
                oracle: Some(oracle()),
            },
        ])
        .expect("witnesses"),
        tightness_checks: vec![TightnessCheck {
            kind: TightnessCheckKind::AdversarialSpecGaming {},
            author_id: text(author),
            reviewer_id: text(reviewer),
            surviving_exploits: Vec::new(),
        }],
    }
}

fn assert_tightness_producer_guard() {
    let acceptance = [Acceptance::Check { name: text("fmt") }];
    let cross = tightness_spec("deepseek-v3", "google/gemini-4-neon");
    let ok = contract_intent_violations(&cross, &acceptance, Some("claude-sonnet-4-5"));
    assert!(
        !ok.iter()
            .any(|v| matches!(v, IntentViolation::SelfReviewedTightness { .. })),
        "cross-family reviewer must pass: {ok:?}"
    );
    let same_author = tightness_spec("claude-opus-4-5", "anthropic/claude-sonnet-4-5");
    let same_author_vs =
        contract_intent_violations(&same_author, &acceptance, Some("google/gemini-4-neon"));
    assert!(
        same_author_vs.iter().any(|v| matches!(
            v,
            IntentViolation::SelfReviewedTightness { actor_id, .. }
                if actor_id.as_str() == "claude-opus-4-5"
        )),
        "same-family author/reviewer must fail: {same_author_vs:?}"
    );
    let producer_family = tightness_spec("deepseek-v3", "anthropic/claude-opus-4-5");
    let producer_vs =
        contract_intent_violations(&producer_family, &acceptance, Some("claude-sonnet-4-5"));
    assert!(
        producer_vs.iter().any(|v| matches!(
            v,
            IntentViolation::SelfReviewedTightness { actor_id, .. }
                if actor_id.as_str() == "anthropic/claude-opus-4-5"
        )),
        "producer-family reviewer must fail: {producer_vs:?}"
    );
}

fn assert_mission_scoped_conservation() {
    let chain = default_delivery_conservation_chain();
    let fleet = delivery_conservation_metrics(&serde_json::json!({
        "mission_id": null,
        "overall": {
            "wall_gap_ms": 0,
            "events": { "unclassified": {} },
            "actors": { "ambiguous": 0 },
            "failure_reasons": {}
        },
        "activity_window": { "events": { "unclassified": { "other.task": 3 } } }
    }));
    assert_eq!(fleet.get("unclassified_events").copied(), Some(3));
    let fleet_drifts = evaluate_conservation_witnesses(&chain, &fleet);
    assert!(
        fleet_drifts
            .iter()
            .any(|d| d.metric.as_str() == "unclassified_events"),
        "fleet activity unclassified events must drift: {fleet_drifts:?}"
    );
    let isolated = delivery_conservation_metrics(&serde_json::json!({
        "mission_id": 7,
        "overall": {
            "wall_gap_ms": 0,
            "events": { "unclassified": {} },
            "actors": { "ambiguous": 0 },
            "failure_reasons": {}
        },
        "activity_window": { "events": { "unclassified": { "other.task": 3 } } }
    }));
    assert_eq!(isolated.get("unclassified_events").copied(), Some(0));
    let isolated_drifts = evaluate_conservation_witnesses(&chain, &isolated);
    assert!(
        isolated_drifts
            .iter()
            .all(|d| d.metric.as_str() != "unclassified_events"),
        "mission scope must ignore other missions: {isolated_drifts:?}"
    );
    let own = delivery_conservation_metrics(&serde_json::json!({
        "mission_id": 7,
        "overall": {
            "wall_gap_ms": 0,
            "events": { "unclassified": { "task.own": 2 } },
            "actors": { "ambiguous": 0 },
            "failure_reasons": {}
        },
        "activity_window": { "events": { "unclassified": { "other.task": 3 } } }
    }));
    assert_eq!(own.get("unclassified_events").copied(), Some(2));
    let own_drifts = evaluate_conservation_witnesses(&chain, &own);
    assert!(
        own_drifts
            .iter()
            .any(|d| d.metric.as_str() == "unclassified_events" && d.observed == 2),
        "mission-owned unclassified events must remain visible: {own_drifts:?}"
    );
}

#[test]
fn phase5_reissue_and_model_family_independence_oracle() {
    assert_model_family_normalization();
    assert_tightness_producer_guard();
    assert_mission_scoped_conservation();
}

fn normalized_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn read_normalized(root: &Path, rel: &str) -> String {
    normalized_ws(&fs::read_to_string(root.join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}")))
}

fn assert_d6_source_contracts(root: &Path) {
    let d6 = read_normalized(root, "crates/spawn-host/src/d6_workspace.rs");
    assert!(
        d6.contains("fn normalized_strict_descendant(root: &Path, directory: &Path) -> bool"),
        "D6 checked_path must use normalized_strict_descendant"
    );
    assert!(
        d6.contains("matches!(c, Component::ParentDir | Component::CurDir)"),
        "D6 path containment must reject ParentDir and CurDir components"
    );
    assert!(
        d6.contains("entry_tag != tag || what == \"replaced\""),
        "D6 staging sweeps must isolate per branch and preserve replaced backups"
    );
    assert!(
        d6.contains("tmp_name.push(format!(\".tmp.{}.{seq}\", std::process::id()));"),
        "D6 atomic temp paths must append suffixes to the full file name"
    );
    let process = read_normalized(root, "crates/spawn-host/src/process.rs");
    assert!(
        process.contains(
            "pub(crate) fn leads_its_session(&self) -> bool { self.pid > 1 && self.alive() }"
        ),
        "session leadership must require a live PID"
    );
    assert!(
        process.contains("state_of(&stat).is_some_and(|s| s != 'Z')"),
        "process liveness must reject zombies"
    );
    let terminal_support = read_normalized(root, "crates/spawn-host/src/terminal_support.rs");
    assert!(
        terminal_support
            .contains("proc_owned_by(member.pid, uid) && crate::process::start_time(member.pid) == Some(member.start)"),
        "session signaling must verify UID and leader start time"
    );
    assert!(
        terminal_support.contains("leader.start != 0 && start >= leader.start"),
        "session membership must verify non-zero leader start"
    );
}

fn assert_herdr_observe_only_source_contracts(root: &Path) {
    let herdr = read_normalized(root, "crates/spawn-host/src/herdr_global.rs");
    assert!(
        herdr.contains(
            "if labels.get(\"spawn.control\").map(String::as_str) == Some(\"observe_only\")"
        ),
        "Herdr interactive gate must detect observe_only terminals"
    );
    assert!(
        herdr.contains(
            "TuiAction::SendText { .. } | TuiAction::SendKeys { .. } | TuiAction::Interrupt { .. }"
        ) && herdr.contains("self.check_interactive_allowed(address, DiscoveryScope::All)?;"),
        "Herdr execute must gate all mutating actions through check_interactive_allowed"
    );
}

fn assert_web_two_screen_source_contracts(root: &Path) {
    let app = read_normalized(root, "web/src/App.tsx");
    assert!(
        app.contains(
            "const isPureTerminal = route.view === \"terminal\" || (route.view === \"agents\" && route.detail !== null);"
        ) && app.contains("if (isPureTerminal) {"),
        "web #/agents detail must render as a pure terminal screen"
    );
    let terminal = read_normalized(root, "web/src/components/agents/StandaloneTerminalView.tsx");
    assert!(
        terminal.contains("const isReadOnly = role.kind === \"viewer\";")
            && terminal.contains(
                "const interactiveCapable = shouldUseInteractiveAttach(!isReadOnly, observeOnlyCarrier);"
            ),
        "terminal view must derive interactive capability from viewer and observe_only gates"
    );
    assert!(
        terminal.contains("{isT3Carrier && interactiveCapable && activeAddress && !capabilities.terminalExited ? (")
            && terminal.contains("interactive={interactiveCapable}")
            && terminal.contains("readOnly={isReadOnly}"),
        "composer and attach must be gated by interactiveCapable and readOnly"
    );
    assert!(
        terminal.contains("useElementWidth(viewportContainerRef, 28, undefined, activeAddress)"),
        "terminal width must rebind on activeAddress navigation"
    );
    let helpers = read_normalized(root, "web/src/components/agents/agentConsoleHelpers.ts");
    assert!(
        helpers.contains(
            "export const shouldUseInteractiveAttach = (roleCanMutate: boolean, observeOnly: boolean): boolean => roleCanMutate && !observeOnly;"
        ) && helpers.contains("agent?.labels?.[\"spawn.control\"] === \"observe_only\""),
        "interactive attach must require operator role and non-observe-only terminal"
    );
    let token = read_normalized(root, "web/src/token.ts");
    assert!(
        token.contains(
            "if (role) return role; if (readOnly === false) return { kind: \"operator\" }; return { kind: \"viewer\", expiresAtMs: nowMs + TEN_YEARS_MS };"
        ) && token.contains(
            "if (readOnly === true) { return role?.kind === \"viewer\" ? role : { kind: \"viewer\", expiresAtMs: nowMs + TEN_YEARS_MS }; }"
        ),
        "resolveSessionRole must fail closed to viewer for unknown or read-only roles"
    );
    let device = read_normalized(root, "web/src/deviceAuth.ts");
    assert!(
        device.contains(
            "const tokenRole = classifyTokenRole(fallbackToken); return tokenRole.kind === \"viewer\" ? tokenRole : { kind: \"viewer\", expiresAtMs: nowMs + TEN_YEARS_MS };"
        ),
        "sd1 and non-viewer device fallback tokens must resolve to viewer"
    );
    let drawer = read_normalized(root, "web/src/components/ui.tsx");
    assert!(
        drawer.contains("const onCloseRef = useRef(p.onClose); onCloseRef.current = p.onClose;")
            && drawer.contains("onCloseRef.current();"),
        "Drawer must read the latest onClose through a ref without rebinding focus"
    );
    let common = read_normalized(root, "web/src/hooks/useCommon.ts");
    assert!(
        common.contains("rebindKey?: unknown,")
            && common.contains("}, [ref, padding, after, rebindKey]);"),
        "useElementWidth must re-attach when rebindKey changes"
    );
    for banned in [
        "AgentDiscoverySidebar.tsx",
        "AgentScreenPanel.tsx",
        "AgentComposerPanel.tsx",
        "MiniMonitor.tsx",
    ] {
        assert!(
            !root.join("web/src/components/agents").join(banned).exists(),
            "banned two-screen legacy component must stay removed: {banned}"
        );
    }
}

#[test]
fn phase5_d6_workspace_and_observe_only_isolation_oracle() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    assert_d6_source_contracts(&root);
    assert_herdr_observe_only_source_contracts(&root);
    assert_web_two_screen_source_contracts(&root);
}

fn assert_automation_dedup_and_paid_cap() {
    let shared = event_dedup_key("github", "evt-1");
    assert_eq!(shared, "event:github:evt-1");
    assert_eq!(schedule_dedup_key(1, "slot-a"), "schedule:1:slot-a");
    assert_ne!(
        schedule_dedup_key(1, "slot-a"),
        schedule_dedup_key(2, "slot-a")
    );
    assert_eq!(long_run_dedup_key(7, 2), "longrun:7:round:2");
    assert_ne!(long_run_dedup_key(7, 1), long_run_dedup_key(7, 2));

    let boundary = ProjectBoundarySnapshot {
        expected_boundary: "spawn".to_string(),
        live_boundary: "spawn".to_string(),
        mission_state: "active".to_string(),
        mission_availability: MissionAvailability::Runnable,
    };
    let auth = PaidUsageAuth::Authorized {
        max_usd_micros: 100_000,
        grant_id: "grant-1".to_string(),
        expires_at_ms: None,
    };
    let allowed = evaluate_boundary_and_paid_auth(
        &AutomationState::Active {},
        &boundary,
        &auth,
        60_000,
        UsageBillingMode::Paid {
            estimated_usd_micros: 40_000,
        },
        1_000,
    );
    assert_eq!(allowed, BoundaryVerdict::Allowed {});
    let denied = evaluate_boundary_and_paid_auth(
        &AutomationState::Active {},
        &boundary,
        &auth,
        80_000,
        UsageBillingMode::Paid {
            estimated_usd_micros: 40_000,
        },
        1_000,
    );
    assert!(
        matches!(denied, BoundaryVerdict::Denied { ref code, .. } if code == "paid_cap_exceeded"),
        "projected paid spend over cap must fail closed: {denied:?}"
    );
    let expired = PaidUsageAuth::Authorized {
        max_usd_micros: 100_000,
        grant_id: "grant-1".to_string(),
        expires_at_ms: Some(1_000),
    };
    let expired_verdict = evaluate_boundary_and_paid_auth(
        &AutomationState::Active {},
        &boundary,
        &expired,
        0,
        UsageBillingMode::Paid {
            estimated_usd_micros: 1,
        },
        1_000,
    );
    assert!(
        matches!(expired_verdict, BoundaryVerdict::Denied { ref code, .. } if code == "paid_auth_expired"),
        "expired paid authorization must fail closed: {expired_verdict:?}"
    );
}

fn assert_scorecard_and_serve_source_contracts(root: &Path) {
    let history = read_normalized(root, "crates/spawn-cli/src/scorecard/history.rs");
    assert!(
        history.contains("let v_since = since.saturating_sub(7 * super::time::DAY_MS);"),
        "scorecard clip must retain the rolling seven-day verification tail"
    );
    let monitor = read_normalized(root, "crates/spawn-cli/src/serve/graft_monitor.rs");
    assert!(
        monitor.contains(
            "super::authorize_mutation_request(guarded.request(), access, shared, \"a monitor sample\")"
        ),
        "POST /api/graft/monitor must enforce full mutation authorization"
    );
    let serve = read_normalized(root, "crates/spawn-cli/src/serve.rs");
    let feature_scan = serve
        .split_once("fn feature_scan_post(")
        .expect("feature_scan_post")
        .1;
    let head: String = feature_scan.chars().take(600).collect();
    assert!(
        head.contains("authorize_mutation_request(&request, access, shared, \"a scan\")")
            && !head.contains("authorize_origin_and_role"),
        "POST /api/features/scan must use full mutation authorization: {head}"
    );
    let cas_sync = read_normalized(root, "crates/spawn-node-gateway/src/cas_sync.rs");
    assert!(
        cas_sync.contains(
            "let journal_result = append_checkpoint_journal(cas, &called.answer, &snapshot_digest, now);"
        ) && cas_sync.contains("if let Err(reason) = journal_result {")
            && cas_sync.contains("return Err(Answer::Refuse(Refusal::Unavailable));"),
        "checkpoint journal append failure must fail unavailable and heal on retry"
    );
    assert!(
        cas_sync.contains("if present { Ok(()) } else { Err(format!("),
        "checkpoint dedup journal must treat an existing seq as durable"
    );
    let attach = read_normalized(root, "crates/spawn-cli/src/serve/attach.rs");
    assert!(
        attach.contains("let ticket = lock(&TICKETS)")
            && attach.matches(".redeem(token, Instant::now())").count() == 1
            && !attach.contains("ticket_token: Option<String>")
            && !attach.contains("auth.ticket_token"),
        "attach tickets must redeem atomically once in authorize_stream"
    );
}

#[test]
fn phase5_automations_cost_and_monitor_csrf_oracle() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    assert_automation_dedup_and_paid_cap();
    assert_scorecard_and_serve_source_contracts(&root);
}

#[test]
fn same_model_family_fails_closed_on_multi_token_and_unknown_size_suffixes() {
    assert!(same_model_family("gpt-claude-opus-4", "gpt-5"));
    assert!(same_model_family("gpt-claude-opus-4", "claude-sonnet-4"));
    assert!(same_model_family(
        "anthropic/claude-opus-4/openai",
        "claude-sonnet-4"
    ));
    assert!(same_model_family("anthropic/claude-opus-4/openai", "gpt-5"));
    assert!(same_model_family("claude/gemini-3-pro", "claude-sonnet-4"));
    assert!(same_model_family("claude/gemini-3-pro", "gemini-4-neon"));
    assert!(same_model_family("nova-pro", "nova-lite"));
    assert!(!same_model_family("nova-pro", "claude-sonnet-4"));
    for variant in [
        "acme-llm-70b",
        "acme-llm-8b",
        "acme-llm-3.5b",
        "acme-llm-rev2",
    ] {
        assert!(
            same_model_family(variant, "acme-llm"),
            "{variant} must share unknown family with acme-llm"
        );
        assert!(
            same_model_family(variant, "acme-llm-70b"),
            "{variant} must share unknown family with acme-llm-70b"
        );
    }
    assert!(!same_model_family("acme-llm-70b", "other-llm-70b"));
    assert!(!same_model_family("model-a", "model-b"));
}
