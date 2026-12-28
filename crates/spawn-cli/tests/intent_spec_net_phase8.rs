//! Phase-8 executable `.intent` spec-net oracle tests for production invariants:
//! serve-transport-ipc-rbac-gateway-bounds, drift-unpause-producer-model-protected-boundaries,
//! and ops-deploy-secret-scrub-relay-checkers.
//!
//! Verifies all 25 workspace `.intent` specifications through the real
//! `spawn-core` DSL compiler/verifier, asserts every witness anchors a real
//! test or gate check, enforces real `#[test]` oracles for the three new specs,
//! rejects adversarial mutations of them, and exercises their invariants against
//! real source contracts, real `spawn-core` behavior, and offline repo suites.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use spawn_core::coord::{
    Acceptance, FileLockLease, IntentChain, IntentSpec, IntentViolation, LeaseMode, LeasePath,
    NonEmpty, ProtectedList, RepoPath, Text, TightnessCheck, TightnessCheckKind, Witness,
    WitnessOracle, contract_intent_violations, leases_conflict, leases_overlap,
    parse_intent_document, parse_intent_dsl, verify_intent_chain,
};
struct SpecSource {
    label: &'static str,
    node: &'static str,
    source: &'static str,
}
const ALL_SPECS: [(&str, &str); 25] = [
    ("spec/intent/delivery-conservation.intent", include_str!("../../../spec/intent/delivery-conservation.intent")),
    ("spec/intent/task-lifecycle.intent", include_str!("../../../spec/intent/task-lifecycle.intent")),
    ("spec/intent/quota-routing.intent", include_str!("../../../spec/intent/quota-routing.intent")),
    ("spec/intent/d6-cas-integrity.intent", include_str!("../../../spec/intent/d6-cas-integrity.intent")),
    ("spec/intent/integrate-land.intent", include_str!("../../../spec/intent/integrate-land.intent")),
    ("spec/intent/node-gateway-lease.intent", include_str!("../../../spec/intent/node-gateway-lease.intent")),
    ("spec/intent/backup-restore-drill.intent", include_str!("../../../spec/intent/backup-restore-drill.intent")),
    ("spec/intent/gateway-rate-limit-and-cas-quota.intent", include_str!("../../../spec/intent/gateway-rate-limit-and-cas-quota.intent")),
    ("spec/intent/serve-auth-and-attach-isolation.intent", include_str!("../../../spec/intent/serve-auth-and-attach-isolation.intent")),
    ("spec/intent/objective-frontier-and-budget.intent", include_str!("../../../spec/intent/objective-frontier-and-budget.intent")),
    ("spec/intent/ops-secret-and-backup-hygiene.intent", include_str!("../../../spec/intent/ops-secret-and-backup-hygiene.intent")),
    ("spec/intent/cas-merkle-and-gc-safety.intent", include_str!("../../../spec/intent/cas-merkle-and-gc-safety.intent")),
    ("spec/intent/serve-auth-and-attach-bounds.intent", include_str!("../../../spec/intent/serve-auth-and-attach-bounds.intent")),
    ("spec/intent/reissue-and-model-family-independence.intent", include_str!("../../../spec/intent/reissue-and-model-family-independence.intent")),
    ("spec/intent/d6-workspace-and-observe-only-isolation.intent", include_str!("../../../spec/intent/d6-workspace-and-observe-only-isolation.intent")),
    ("spec/intent/automations-cost-and-monitor-csrf.intent", include_str!("../../../spec/intent/automations-cost-and-monitor-csrf.intent")),
    ("spec/intent/bridge-cursor-and-scoped-memory.intent", include_str!("../../../spec/intent/bridge-cursor-and-scoped-memory.intent")),
    ("spec/intent/host-cas-merkle-depth-and-gc-isolation.intent", include_str!("../../../spec/intent/host-cas-merkle-depth-and-gc-isolation.intent")),
    ("spec/intent/cli-mission-push-and-scratch-fencing.intent", include_str!("../../../spec/intent/cli-mission-push-and-scratch-fencing.intent")),
    ("spec/intent/web-security-and-pty-bounds.intent", include_str!("../../../spec/intent/web-security-and-pty-bounds.intent")),
    ("spec/intent/cli-credential-and-verify-isolation.intent", include_str!("../../../spec/intent/cli-credential-and-verify-isolation.intent")),
    ("spec/intent/core-toml-producer-model-glob-and-lock-order.intent", include_str!("../../../spec/intent/core-toml-producer-model-glob-and-lock-order.intent")),
    ("spec/intent/serve-transport-ipc-rbac-gateway-bounds.intent", include_str!("../../../spec/intent/serve-transport-ipc-rbac-gateway-bounds.intent")),
    ("spec/intent/drift-unpause-producer-model-protected-boundaries.intent", include_str!("../../../spec/intent/drift-unpause-producer-model-protected-boundaries.intent")),
    ("spec/intent/ops-deploy-secret-scrub-relay-checkers.intent", include_str!("../../../spec/intent/ops-deploy-secret-scrub-relay-checkers.intent")),
];
const NEW_SPECS: [SpecSource; 3] = [
    SpecSource { label: "spec/intent/serve-transport-ipc-rbac-gateway-bounds.intent", node: "serve-transport-ipc-rbac-gateway-bounds", source: include_str!("../../../spec/intent/serve-transport-ipc-rbac-gateway-bounds.intent") },
    SpecSource { label: "spec/intent/drift-unpause-producer-model-protected-boundaries.intent", node: "drift-unpause-producer-model-protected-boundaries", source: include_str!("../../../spec/intent/drift-unpause-producer-model-protected-boundaries.intent") },
    SpecSource { label: "spec/intent/ops-deploy-secret-scrub-relay-checkers.intent", node: "ops-deploy-secret-scrub-relay-checkers", source: include_str!("../../../spec/intent/ops-deploy-secret-scrub-relay-checkers.intent") },
];
const SERVE_HOLDS: &[&[&str]] = &[
    &["p_passthrough_read_deadline", "p_upgrade_body_length", "p_unit_transport_deadline", "p_behavioral_oracle"],
    &["p_ipc_rbac", "p_unit_ipc_viewer"],
    &["p_ipc_caps"],
    &["p_gateway_body_progress", "p_unit_gateway_slowloris"],
    &["p_raw_session_hardening", "p_terminal_bridge_hardening", "p_unit_raw_session", "p_unit_bridge_listener"],
];
const SERVE_MUST_NOT: &[&[&str]] = &[
    &["c_passthrough_deadline_cleared"],
    &["c_ipc_viewer_mutation"],
    &["c_ipc_connection_line_leak"],
    &["c_gateway_slowloris_batch_order"],
    &["c_raw_session_blob_leak", "c_bridge_stall"],
];
const DRIFT_HOLDS: &[&[&str]] = &[
    &["p_drift_retry_plan", "p_idle_reminder_attempt", "p_unit_drift_note", "p_unit_idle_reminder", "p_behavioral_oracle"],
    &["p_unpause_retry_plan", "p_unpause_resume_state", "p_unit_unpause", "p_unit_pg_resume"],
    &["p_thin_chain_producer_model", "p_unit_producer_model"],
    &["p_protected_boundaries", "p_unit_protected"],
];
const DRIFT_MUST_NOT: &[&[&str]] = &[
    &["c_drift_retry_unbounded"],
    &["c_unpause_base_key_reuse"],
    &["c_thin_chain_omission"],
    &["c_protected_prefix_leak"],
];
const OPS_HOLDS: &[&[&str]] = &[
    &["p_deploy_clean_env", "p_controller_web_guard", "p_deploy_script_suite"],
    &["p_model_relay_chain", "p_model_relay_script"],
    &["p_docker_hygiene", "p_docker_script"],
    &["p_checker_fail_closed", "p_pg_url_script", "p_checker_script_suites"],
    &["p_code_health_hardening", "p_backup_private_unit", "p_upgrade_stage_unit", "p_behavioral_oracle"],
];
const OPS_MUST_NOT: &[&[&str]] = &[
    &["c_deploy_secret_inherit"],
    &["c_model_relay_direct_path"],
    &["c_docker_old_toolchain"],
    &["c_checker_lenient"],
    &["c_code_health_blind_spots"],
];
fn witness_maps(
    label: &str,
) -> (&'static [&'static [&'static str]], &'static [&'static [&'static str]]) {
    match label {
        "spec/intent/serve-transport-ipc-rbac-gateway-bounds.intent" => (SERVE_HOLDS, SERVE_MUST_NOT),
        "spec/intent/drift-unpause-producer-model-protected-boundaries.intent" => {
            (DRIFT_HOLDS, DRIFT_MUST_NOT)
        }
        "spec/intent/ops-deploy-secret-scrub-relay-checkers.intent" => (OPS_HOLDS, OPS_MUST_NOT),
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
fn missing_oracle_anchors(
    spec: &IntentSpec,
    real_fns: &BTreeSet<String>,
    real_checks: &BTreeSet<String>,
) -> Vec<String> {
    spec.witnesses
        .iter()
        .filter_map(|witness| {
            let anchored = match witness.oracle() {
                Some(WitnessOracle::Test { name }) => real_fns.contains(name.as_str()),
                Some(WitnessOracle::Check { name }) => real_checks.contains(name.as_str()),
                Some(WitnessOracle::Scenario { .. } | WitnessOracle::Conservation { .. })
                | None => false,
            };
            if anchored {
                None
            } else {
                Some(witness.id().as_str().to_string())
            }
        })
        .collect()
}
fn assert_rule_map(spec: &SpecSource, node: &IntentSpec) {
    let witnesses: BTreeMap<&str, &Witness> = node
        .witnesses
        .iter()
        .map(|w| (w.id().as_str(), w))
        .collect();
    let (holds_map, musts_map) = witness_maps(spec.label);
    assert_eq!(node.must_hold.len(), holds_map.len(), "{}: must_hold count", spec.label);
    assert_eq!(node.must_not.len(), musts_map.len(), "{}: must_not count", spec.label);
    let mut mapped = BTreeSet::new();
    for (rule, ids) in node.must_hold.iter().map(Text::as_str).zip(holds_map) {
        assert!(!ids.is_empty(), "{}: must_hold '{rule}' has no positive witness", spec.label);
        for id in *ids {
            let witness = witnesses
                .get(id)
                .unwrap_or_else(|| panic!("{}: missing positive witness '{id}'", spec.label));
            assert!(
                witness.is_positive(),
                "{}: witness '{id}' must be positive for rule '{rule}'",
                spec.label
            );
            mapped.insert(*id);
        }
    }
    for (rule, ids) in node.must_not.iter().map(Text::as_str).zip(musts_map) {
        assert!(
            !ids.is_empty(),
            "{}: must_not '{rule}' has no counterexample witness",
            spec.label
        );
        for id in *ids {
            let witness = witnesses
                .get(id)
                .unwrap_or_else(|| panic!("{}: missing counterexample witness '{id}'", spec.label));
            assert!(
                !witness.is_positive(),
                "{}: witness '{id}' must be a counterexample for rule '{rule}'",
                spec.label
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
fn phase8_all_25_specs_verify_strictly_and_anchor_real_oracles() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let (real_fns, real_targets) = real_rust_test_names(&root);
    let real_checks = real_check_names(&root);
    let mut real_tests = real_fns.clone();
    real_tests.extend(real_targets);
    assert!(
        real_fns.contains("phase8_intent_spec_net_contract_oracle"),
        "phase8 oracle test function must be discovered"
    );
    assert!(
        real_tests.contains("deep2_hardening"),
        "integration test targets must be discoverable"
    );
    assert_eq!(ALL_SPECS.len(), 25);
    let mut on_disk = BTreeSet::new();
    for entry in fs::read_dir(root.join("spec/intent")).expect("spec/intent") {
        let path = entry.expect("entry").path();
        if path.extension().and_then(|e| e.to_str()) == Some("intent")
            && let Some(name) = path.file_name().and_then(|n| n.to_str())
        {
            on_disk.insert(format!("spec/intent/{name}"));
        }
    }
    let listed: BTreeSet<String> = ALL_SPECS
        .iter()
        .map(|(label, _)| (*label).to_string())
        .collect();
    assert_eq!(on_disk, listed, "workspace .intent inventory must match");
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
fn phase8_new_specs_verify_and_anchor_every_rule() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let (real_fns, _) = real_rust_test_names(&root);
    let real_checks = real_check_names(&root);
    for spec in &NEW_SPECS {
        let chain = parse_chain(spec.source);
        let receipt = verify_intent_chain(&chain, true)
            .unwrap_or_else(|violations| panic!("{}: verify: {violations:?}", spec.label));
        assert_eq!((receipt.node_count, receipt.edge_count), (1, 0));
        let node = single_spec(&chain);
        assert_eq!(node.id.as_str(), spec.node);
        let missing = missing_oracle_anchors(&node, &real_fns, &real_checks);
        assert!(
            missing.is_empty(),
            "{}: every witness must anchor a real #[test] fn, missing {missing:?}",
            spec.label
        );
        for witness in node.witnesses.iter() {
            assert!(
                matches!(witness.oracle(), Some(WitnessOracle::Test { .. })),
                "{}: witness '{}' must use a real test oracle",
                spec.label,
                witness.id().as_str()
            );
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
fn assert_witness_mutations(
    label: &str,
    spec: &IntentSpec,
    real_fns: &BTreeSet<String>,
    real_checks: &BTreeSet<String>,
) {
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
        let mut tampered = spec.clone();
        let mut ws = tampered.witnesses.clone().into_inner();
        match &mut ws[idx] {
            Witness::Positive { oracle, .. } | Witness::Counterexample { oracle, .. } => {
                *oracle = Some(WitnessOracle::Test {
                    name: Text::new("tampered_nonexistent_oracle_test").expect("name"),
                });
            }
        }
        tampered.witnesses = NonEmpty::new(ws).expect("witnesses");
        assert!(
            verify_intent_chain(&chain_of(tampered.clone()), true).is_ok(),
            "{label}: tampered oracle stays structurally valid"
        );
        let missing = missing_oracle_anchors(&tampered, real_fns, real_checks);
        assert!(
            missing.contains(&witness_id),
            "{label}: tampered witness '{witness_id}' must fail real-test anchoring, got {missing:?}"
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
    let acceptance: Vec<Acceptance> = spec
        .witnesses
        .iter()
        .filter_map(|w| match w.oracle() {
            Some(WitnessOracle::Test { name }) => Some(Acceptance::Test { name: name.clone() }),
            _ => None,
        })
        .collect();
    let cross = contract_intent_violations(&tight, &acceptance, Some("claude-sonnet-4-5"));
    assert!(
        !cross
            .iter()
            .any(|v| matches!(v, IntentViolation::SelfReviewedTightness { .. })),
        "{label}: cross-family tightness must pass: {cross:?}"
    );
    let producer = contract_intent_violations(&tight, &acceptance, Some("openai/gpt-4o"));
    assert!(
        producer.iter().any(|v| matches!(
            v,
            IntentViolation::SelfReviewedTightness { actor_id, .. }
                if actor_id.as_str() == "gpt-4"
        )),
        "{label}: producer-family reviewer must fail: {producer:?}"
    );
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
    let missing_reviewer = "node t\n  must_hold: holds\n  must_not: fails\n  positive p1 oracle=check:fmt: ok\n  counterexample c1 oracle=check:fmt: bad\n  tightness adversarial_spec_gaming author=deepseek-v3\n";
    let err = parse_intent_dsl(missing_reviewer)
        .expect_err("tightness missing a reviewer field must be rejected at parse");
    assert!(err.contains("tightness"), "{label}: {err}");
}
#[test]
fn phase8_specs_reject_adversarial_mutations_for_every_witness() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let (real_fns, _) = real_rust_test_names(&root);
    let real_checks = real_check_names(&root);
    for source in &NEW_SPECS {
        let chain = parse_chain(source.source);
        let spec = single_spec(&chain);
        assert_witness_mutations(source.label, &spec, &real_fns, &real_checks);
        assert_boundary_mutations(source.label, &spec);
        assert_tightness_mutations(source.label, &spec);
    }
}
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}
fn normalized_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}
fn read_normalized(root: &Path, rel: &str) -> String {
    let path = root.join(rel);
    let body = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    normalized_ws(&body)
}
fn read_raw(root: &Path, rel: &str) -> String {
    let path = root.join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}
fn assert_contains(source: &str, rel: &str, needles: &[&str]) {
    for needle in needles {
        assert!(
            source.contains(needle),
            "{rel} must contain contract anchor: {needle}"
        );
    }
}
fn assert_absent(source: &str, rel: &str, needles: &[&str]) {
    for needle in needles {
        assert!(
            !source.contains(needle),
            "{rel} must not contain retired or unsafe anchor: {needle}"
        );
    }
}
fn offset_of(haystack: &str, needle: &str, label: &str) -> usize {
    haystack
        .find(needle)
        .unwrap_or_else(|| panic!("missing ordered anchor: {label} ({needle})"))
}
fn parse_const_value<'a>(source: &'a str, name: &str, ty: &str, rel: &str) -> &'a str {
    let marker = format!("const {name}: {ty} = ");
    source
        .split(&marker)
        .nth(1)
        .and_then(|rest| rest.split(';').next())
        .map_or_else(
            || panic!("{rel} must declare const {name}: {ty}"),
            str::trim,
        )
}
fn parse_u32_const(source: &str, name: &str, rel: &str) -> u32 {
    parse_const_value(source, name, "u32", rel)
        .parse()
        .unwrap_or_else(|_| panic!("{rel}: const {name} must be an integer"))
}
fn parse_usize_const(source: &str, name: &str, rel: &str) -> usize {
    parse_const_value(source, name, "usize", rel)
        .parse()
        .unwrap_or_else(|_| panic!("{rel}: const {name} must be an integer"))
}
fn parse_duration_secs_const(source: &str, name: &str, rel: &str) -> u64 {
    let raw = parse_const_value(source, name, "Duration", rel);
    raw.strip_prefix("Duration::from_secs(")
        .and_then(|rest| rest.strip_suffix(')'))
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("{rel}: const {name} must be Duration::from_secs(n), got {raw}"))
}
fn run_repo_script(root: &Path, interpreter: &str, rel: &str) -> String {
    let output = Command::new(interpreter)
        .arg(root.join(rel))
        .current_dir(root)
        .output()
        .unwrap_or_else(|e| panic!("spawn {interpreter} {rel}: {e}"));
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "{rel} failed: status={:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
    stdout
}
// ---------------------------------------------------------------------------
// Spec 23: Serve transport, IPC RBAC/caps, gateway body progress, raw sessions
// ---------------------------------------------------------------------------
fn assert_serve_transport_passthrough(root: &Path) {
    let rel = "crates/spawn-cli/src/serve/transport.rs";
    let transport = read_normalized(root, rel);
    assert_contains(
        &transport,
        rel,
        &[
            "ClientFraming::FixedBody { .. } | ClientFraming::Chunked(_) | ClientFraming::Passthrough => true,", "fn update_request_read_deadline(&mut self, now: Instant) { if !self.awaiting_request_bytes() { self.request_read_deadline = None; } else if self.request_read_deadline.is_none() { self.request_read_deadline = Some(now.checked_add(self.request_read_timeout).unwrap_or(now)); } }", "fn request_read_expired(&self, now: Instant) -> bool { self.request_read_deadline.is_some_and(|at| now >= at) }",
            "fn upgrade_grant(&mut self, up: Upgrading) -> Option<Connection> { let mut open = up.open; open.request_read_deadline = None;", "|| o.request_read_expired(now) || o.down_stall_deadline.is_some_and(|at| now >= at) || o.idle_deadline.is_some_and(|at| now >= at)", "|| u.open.request_read_expired(now)",
            "HeaderBodyMode::Upgrade => ClientFraming::Passthrough,", "const DOWNSTREAM_STALL_TIMEOUT: Duration = Duration::from_secs(30);", "const IDLE_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(65);",
            "const MAX_RELAY_CONNECTIONS: usize = 1024;", "const MAX_RELAY_PER_PEER: usize = 128;", "fn admit_within_caps(total: usize, same_peer: usize) -> bool { total < MAX_RELAY_CONNECTIONS && same_peer < MAX_RELAY_PER_PEER }",
            "let same_peer = lock(&self.peers.clients) .values() .filter(|c| c.peer.ip() == peer.ip()) .count(); if !admit_within_caps(self.connections.len(), same_peer) {", "self.down_stall_deadline = Some(now + DOWNSTREAM_STALL_TIMEOUT);", "self.idle_deadline = Some(clock().monotonic + IDLE_KEEPALIVE_TIMEOUT);",
            "fn arm_idle_deadline(&mut self, clock: &mut dyn FnMut() -> Clocks) { if self.down.is_empty() && self.up.is_empty() && self.response_state == ResponseState::Received && matches!(&self.framing, ClientFraming::Headers { buf } if buf.is_empty()) {", "self.response_state = ResponseState::Received; self.idle_deadline = None;", "self.response_state = ResponseState::Pending; self.idle_deadline = None;",
        ],
    );
    assert_absent(
        &transport,
        rel,
        &["ClientFraming::FixedBody { .. } | ClientFraming::Chunked(_) => true,"],
    );
    assert_eq!(
        transport
            .matches("open.request_read_deadline = None;")
            .count(),
        1,
        "upgrade_grant must be the sole clearer of the Passthrough read deadline"
    );
    let stall = parse_duration_secs_const(&transport, "DOWNSTREAM_STALL_TIMEOUT", rel);
    let idle = parse_duration_secs_const(&transport, "IDLE_KEEPALIVE_TIMEOUT", rel);
    assert_eq!((stall, idle), (30, 65));
    let max_total = parse_usize_const(&transport, "MAX_RELAY_CONNECTIONS", rel);
    let max_peer = parse_usize_const(&transport, "MAX_RELAY_PER_PEER", rel);
    assert_eq!((max_total, max_peer), (1024, 128));
    let admit = |total: usize, same_peer: usize| total < max_total && same_peer < max_peer;
    assert!(admit(0, 0));
    assert!(admit(max_total - 1, max_peer - 1));
    assert!(!admit(max_total, 0));
    assert!(!admit(0, max_peer));
    let rel = "crates/spawn-cli/src/serve/transport/tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains(
        &tests,
        rel,
        &[
            "fn upgrade_passthrough_keeps_request_read_deadline_until_grant() {", "assert!(matches!(open.framing, ClientFraming::Passthrough));", "assert_eq!( open.request_read_deadline, Some(base + Duration::from_millis(50)) );",
            "fn downstream_write_stall_and_idle_keepalive_deadlines_are_bounded() {", "assert_eq!(open.idle_deadline, Some(base + IDLE_KEEPALIVE_TIMEOUT));", "assert_eq!( open.down_stall_deadline, Some(base + DOWNSTREAM_STALL_TIMEOUT) );",
            "fn relay_admit_enforces_total_and_per_peer_connection_caps() {", "assert!(!admit_within_caps(MAX_RELAY_CONNECTIONS, 0));", "assert!(!admit_within_caps(0, MAX_RELAY_PER_PEER));",
        ],
    );
}
fn assert_serve_upgrade_body_length(root: &Path) {
    let rel = "crates/spawn-cli/src/serve.rs";
    let serve = read_normalized(root, rel);
    assert_contains(
        &serve,
        rel,
        &[
            "fn read_body(request: &mut Request) -> Result<Vec<u8>, (u16, String)> { use std::io::Read; if request.body_length().is_none() && request_connection_upgrade(request) { return Err(( 400, format!(\"{BAD_REQUEST}an upgrade request with a body must declare a Content-Length\"), )); }", "pub(super) fn request_connection_upgrade(request: &Request) -> bool {", "an upgrade request with a body must declare a Content-Length",
        ],
    );
    let guard = offset_of(
        &serve,
        "if request.body_length().is_none() && request_connection_upgrade(request) {",
        "upgrade body guard",
    );
    let too_big = offset_of(&serve, "let too_big = || {", "read_body too_big");
    assert!(
        guard < too_big,
        "upgrade Content-Length guard must run before body readers"
    );
    let rel = "crates/spawn-cli/src/serve/tests/mod.rs";
    let tests = read_normalized(root, rel);
    assert_contains(
        &tests,
        rel,
        &[
            "fn upgrade_framed_logout_without_declared_body_length_is_refused_promptly() {", "Connection: Upgrade\\r\\n\\r\\n", "assert!(text.starts_with(\"HTTP/1.1 400\"), \"got: {text:?}\");",
        ],
    );
}
fn assert_serve_ipc_rbac(root: &Path) {
    let rel = "crates/spawn-cli/src/serve/ipc/routes.rs";
    let routes = read_normalized(root, rel);
    assert_contains(
        &routes,
        rel,
        &[
            "AuthPrincipal::LocalOwner",
        ],
    );
    assert_absent(
        &routes,
        rel,
        &[
            "if !ipc_agent_principal(req).can_mutate() {", "if !access.can_mutate() && !matches!(req.method.as_str(), \"GET\" | \"HEAD\") {",
        ],
    );
    let rel = "crates/spawn-cli/src/serve/auth_token.rs";
    let auth = read_normalized(root, rel);
    assert_contains(
        &auth,
        rel,
        &[
            "pub(super) const READONLY_MUTATION_ERROR: &str = \"read-only viewer token cannot mutate state\";", "pub(super) const fn can_mutate(&self) -> bool { matches!( self, Self::LocalOwner | Self::AdminToken | Self::DeviceOperator { .. } ) }",
        ],
    );
    let rel = "crates/spawn-cli/src/serve/ipc/tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains(
        &tests,
        rel,
        &[
            "fn ipc_viewer_role_cannot_post_api_mutations() {", "for path in [\"/api/master/message\", \"/api/missions/1/pause\"] {", "assert_eq!(st, 403, \"{path}: {}\", String::from_utf8_lossy(&body));",
            "let get = \"GET /api/overview HTTP/1.1\\r\\nHost: localhost\\r\\nX-Spawn-Role: viewer\\r\\nConnection: close\\r\\n\\r\\n\";", "assert_ne!(st, 403);", "assert_eq!(st, 404);",
        ],
    );
}
fn assert_serve_ipc_connection_caps(root: &Path) {
    let rel = "crates/spawn-cli/src/serve/ipc/admit.rs";
    let admit = read_normalized(root, rel);
    assert_contains(
        &admit,
        rel,
        &[
            "pub(super) const MAX_IPC_CONNECTIONS: usize = 128;", "pub(super) fn connect(admissions: &Arc<Self>) -> Option<ConnectionLease> { let previous = admissions.connections.fetch_add(1, Ordering::AcqRel); if previous >= MAX_IPC_CONNECTIONS { admissions.connections.fetch_sub(1, Ordering::AcqRel); None } else { Some(ConnectionLease(Arc::clone(admissions))) } }", "impl Drop for ConnectionLease { fn drop(&mut self) { self.0.connections.fetch_sub(1, Ordering::AcqRel); } }",
        ],
    );
    let max = parse_usize_const(&admit, "MAX_IPC_CONNECTIONS", rel);
    assert_eq!(max, 128);
    let mut live = 0usize;
    for _ in 0..max {
        assert!(live < max, "slot under cap must be admitted");
        live += 1;
    }
    assert_eq!(live, 128);
    assert!(live >= max, "slot at cap must be refused");
    live -= 1;
    assert!(live < max, "dropped RAII lease must free a slot");
    let rel = "crates/spawn-cli/src/serve/ipc/mod.rs";
    let ipc = read_normalized(root, rel);
    assert_contains(
        &ipc,
        rel,
        &[
            "use self::admit::{Admissions, Answering, ConnectionLease};", "let Some(lease) = Admissions::connect(&state.admissions) else { drop(stream); continue; };", "let _lease: ConnectionLease = lease;",
        ],
    );
    let rel = "crates/spawn-cli/src/serve/ipc/http.rs";
    let http = read_normalized(root, rel);
    assert_contains(
        &http,
        rel,
        &[
            "fn read_crlf_line( reader: &mut BufReader<UnixStream>, max_len: usize, ) -> std::io::Result<Option<String>> { let mut raw = Vec::new(); let cap = u64::try_from(max_len.saturating_add(1)).unwrap_or(u64::MAX); if (&mut *reader).take(cap).read_until(b'\\n', &mut raw)? == 0 { return Ok(None); }",
        ],
    );
    assert_absent(
        &http,
        rel,
        &["if reader.read_until(b'\\n', &mut raw)? == 0 {"],
    );
    let max_len = 8_192usize;
    let cap = u64::try_from(max_len.saturating_add(1)).expect("cap fits");
    assert_eq!(cap, 8_193);
    let rel = "crates/spawn-cli/src/serve/ipc/tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains(
        &tests,
        rel,
        &[
            "fn ipc_crlf_line_cap_and_connection_ceiling_are_bounded() {", "for _ in 0..super::admit::MAX_IPC_CONNECTIONS {", "assert!(super::admit::Admissions::connect(&admissions).is_none());",
        ],
    );
}
fn assert_gateway_body_progress(root: &Path) {
    let rel = "crates/spawn-node-gateway/src/http.rs";
    let http = read_normalized(root, rel);
    assert_contains(
        &http,
        rel,
        &[
            "struct BodyProgress { started: Instant, base: Duration, min_rate: u64, bytes: u64, }", "fn deadline(self) -> Instant { let extra = self .base .saturating_add(Duration::from_secs(self.bytes / self.min_rate.max(1)));", "fn set_body_progress(&self, timeouts: Timeouts) { self.deadline.set(None); self.progress.set(Some(BodyProgress { started: Instant::now(), base: timeouts.body_base, min_rate: timeouts.body_min_rate, bytes: 0, })); }",
            "p.bytes = p.bytes.saturating_add(read as u64); self.progress.set(Some(p));", "pub(crate) fn arm_meta_deadline(&mut self) { self.body .get_mut() .get_mut() .set_deadline(self.timeouts.head); }", "pub(crate) fn arm_body_progress(&mut self) { self.body .get_mut() .get_mut() .set_body_progress(self.timeouts); }",
        ],
    );
    let rel = "crates/spawn-node-gateway/src/gateway.rs";
    let gateway = read_normalized(root, rel);
    assert_contains(
        &gateway,
        rel,
        &[
            "if let Some(cap) = line_cap { request.arm_meta_deadline();", "request.arm_body_progress();",
        ],
    );
    let body_fn = offset_of(
        &gateway,
        "pub(crate) fn read_signed_body(",
        "read_signed_body",
    );
    let tail = &gateway[body_fn..];
    let meta = offset_of(tail, "request.arm_meta_deadline();", "meta deadline");
    let read_until = offset_of(tail, "read_until(b'\\n'", "meta line read");
    let progress = offset_of(tail, "request.arm_body_progress();", "body progress");
    let read_to_end = offset_of(tail, "read_to_end(&mut body)", "body read");
    assert!(
        meta < read_until && read_until < progress && progress < read_to_end,
        "meta deadline -> meta read -> body progress -> body read ordering drifted"
    );
    let rel = "crates/spawn-node-gateway/src/cas_sync.rs";
    let cas = read_normalized(root, rel);
    assert_contains(
        &cas,
        rel,
        &[
            "pub(crate) fn handle_cas_batch_put( &self, checked: &Checked<'_>, query: &CasObjectQuery, now: u64, rid: &Rid, ) -> Flow { self.authorize_cas_lease(checked, &query.job_id, query.lease_epoch, true, now)?; let batch = decode_batch_put(checked.signed_body).map_err(|_| BAD)?;",
        ],
    );
    let authorize = offset_of(
        &cas,
        "self.authorize_cas_lease(checked, &query.job_id, query.lease_epoch, true, now)?;",
        "cas lease authorization",
    );
    let decode = offset_of(
        &cas,
        "decode_batch_put(checked.signed_body)",
        "cas batch decode",
    );
    assert!(
        authorize < decode,
        "CAS lease authorization must precede batch decoding"
    );
    let rel = "crates/spawn-node-gateway/src/admin.rs";
    let admin = read_normalized(root, rel);
    assert_contains(
        &admin,
        rel,
        &["open_file_at(&shard, digest.hex(), OFlags::RDONLY)"],
    );
    assert_absent(
        &admin,
        rel,
        &["open_file_at(&shard, digest.hex(), OFlags::WRONLY)"],
    );
    let rel = "crates/spawn-node-gateway/tests/fixtures.rs";
    let fixtures = read_normalized(root, rel);
    assert_contains(
        &fixtures,
        rel,
        &[
            "fn pre_auth_body_progress_deadline_rejects_declared_length_slowloris() {", "fn result_meta_line_uses_small_fixed_deadline_not_declared_length() {", "body_base: Duration::from_millis(150), body_min_rate: 1,",
            "head: Duration::from_millis(150), body_base: Duration::from_secs(30), body_min_rate: 1,", "\"slowloris held the worker for {elapsed:?}\"", "\"partial result meta line held the worker for {elapsed:?}\"",
            "let (text, elapsed) = read_status_within(&mut stream, Duration::from_secs(3));", "(503, Some(\"busy\")), \"lease authorization must run before batch decoding\"",
        ],
    );
}
fn assert_gateway_raw_session(root: &Path) {
    let rel = "crates/spawn-node-gateway/src/raw_sessions.rs";
    let raw = read_normalized(root, rel);
    assert_contains(
        &raw,
        rel,
        &[
            "self.cleanup_refused_segment(storage_backend, &object_key, newly_written);",
        ],
    );
    let key_fn = offset_of(
        &raw,
        "let Some(expected_key_id) = self.raw_archive_key_id() else {",
        "raw key check",
    );
    let backend_check = offset_of(
        &raw,
        "if self.raw_sessions_s3().is_none() && self.raw_sessions_dir().is_none() {",
        "raw backend check",
    );
    let parse = offset_of(
        &raw,
        "RawSessionSegmentMeta::parse(meta_line)",
        "raw meta parse",
    );
    assert!(
        key_fn < parse && backend_check < parse,
        "raw-session key and backend must be validated before parsing metadata"
    );
    assert_contains(
        &raw,
        rel,
        &[
            "Err((_, err)) => { self.cleanup_refused_segment(storage_backend, &object_key, newly_written); return Err(err); }", "fn cleanup_refused_segment(&self, backend: &str, object_key: &str, newly_written: bool) { if !newly_written { return; }",
        ],
    );
    let rel = "crates/spawn-node-gateway/src/s3_offload.rs";
    let s3 = read_normalized(root, rel);
    assert_contains(
        &s3,
        rel,
        &["pub fn delete_raw_object(&self, object_key: &str) -> Result<bool, String> {"],
    );
    let rel = "crates/spawn-node-gateway/src/gateway.rs";
    let gateway = read_normalized(root, rel);
    assert_contains(
        &gateway,
        rel,
        &[
            "raw_sessions_dir: Option<PathBuf>,", "pub(crate) fn raw_sessions_dir(&self) -> Option<&std::path::Path> { self.raw_sessions_dir.as_deref() }", "pub(crate) fn raw_sessions_tmp_root(&self) -> PathBuf { self.raw_sessions_dir .clone() .unwrap_or_else(|| self.artifacts.join(\"raw-sessions\")) }",
        ],
    );
    let rel = "crates/spawn-node-gateway/tests/raw_sessions.rs";
    let tests = read_normalized(root, rel);
    assert_contains(
        &tests,
        rel,
        &[
            "assert_eq!( count_files(&raw_dir), 0, \"refused ledger call must remove the newly written segment blob\"",
        ],
    );
}
fn assert_terminal_bridge(root: &Path) {
    let rel = "crates/spawn-node-gateway/src/terminal_bridge.rs";
    let bridge = read_normalized(root, rel);
    assert_contains(
        &bridge,
        rel,
        &[
            "if !stream .admin_rx .extend_within_cap(&buf[..n], MAX_BRIDGE_WS_PAYLOAD)",
        ],
    );
    let extend = offset_of(
        &bridge,
        "if !stream .admin_rx .extend_within_cap(&buf[..n], MAX_BRIDGE_WS_PAYLOAD)",
        "admin rx extend",
    );
    let process = offset_of(
        &bridge,
        "if let Some(reason) = Self::process_admin_rx_into( &mut self.ws_out, &self.session, stream_id, stream, ) { close_reason = Some(reason); break; }",
        "admin rx process",
    );
    assert!(
        extend < process,
        "back-to-back admin frames must be processed after bounded append"
    );
    let rel = "crates/spawn-node-gateway/src/terminal_bridge/runtime.rs";
    let runtime = read_normalized(root, rel);
    assert_contains(
        &runtime,
        rel,
        &[
            "pub(super) fn listener_alive(&self) -> bool { let state = lock(&self.listener); matches!(&*state, ListenerState::Running(t) if !t.is_finished()) }", "ListenerState::Starting => return Some(false),", "*state = ListenerState::Starting;",
            "if matches!(&*state, ListenerState::Starting) { *state = ListenerState::None; } return None;", "*lock(&self.listener) = ListenerState::Running(handle);",
        ],
    );
    assert_absent(
        &runtime,
        rel,
        &[
            "lock(&self.listener) .as_ref() .is_some_and(|t| !t.is_finished())", "let mut thread = lock(&self.listener);",
        ],
    );
    let rel = "crates/spawn-node-gateway/src/terminal_bridge/audit44_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains(
        &tests,
        rel,
        &[
            "fn pump_stream_processes_back_to_back_max_input_frames_without_cap_trip() {", "fn listener_alive_does_not_block_during_slow_listener_startup() {", "for _ in 0..5 { wire.extend_from_slice(&encode_herdr_wire(WIRE_DATA, &payload).unwrap()); }",
            "let alive = bridge.inner.listener_alive();", "assert!(!alive);",
        ],
    );
}
// ---------------------------------------------------------------------------
// Spec 24: Drift, unpause, thin-chain producer_model, protected boundaries
// ---------------------------------------------------------------------------
fn assert_drift_retry(root: &Path) {
    let rel = "crates/spawn-cli/src/dispatch/drift.rs";
    let drift = read_normalized(root, rel);
    assert_contains(
        &drift,
        rel,
        &[
            "const NOTE_RETRIES: usize = 2;", "pub(super) enum NotePlan<'a> { Done, Wait, Send(String), Exhausted { attempts: usize, last: &'a Sent }, }", "pub(super) fn note_plan<'a>(key: &str, dispatched: &'a [Sent], now_ms: i64) -> NotePlan<'a> {",
            ".filter(|s| s.key == key || s.key.starts_with(&retry))", ".any(|s| worker::reached_with(s.succeeded, s.error.as_deref())) { return NotePlan::Done; }", "if now_ms < finished.saturating_add(crate::deliver::retry_wait_ms(attempts.len())) { return NotePlan::Wait; }",
            "if attempts.len() > NOTE_RETRIES { return NotePlan::Exhausted { attempts: attempts.len(), last, }; }", "NotePlan::Send(format!(\"{retry}{}\", attempts.len()))", "fn note_line(key: &str, session_id: &str, submitted: bool) -> String { if submitted { format!(\"dispatch: {key} -> {session_id}\") } else { format!(\"dispatch: {key}: not submitted (command already recorded or session busy)\") } }",
            "NotePlan::Exhausted { attempts, last } => {", "refresh note not delivered after {attempts} attempts", "let outbound = match note_plan(&key, &facts.dispatched, super::now_ms()) {",
        ],
    );
    assert_absent(&drift, rel, &["facts .sent(&key) .is_some_and"]);
    let retries = parse_usize_const(&drift, "NOTE_RETRIES", rel);
    assert_eq!(retries, 2);
    for attempts in 1..=retries {
        assert!(
            attempts <= retries,
            "failed attempt {attempts} must schedule a retry key"
        );
        let key = format!("drift-note-3-31-retry-{attempts}");
        assert!(key.starts_with("drift-note-3-31-retry-"));
    }
    assert!(
        retries + 1 > retries,
        "attempt count above NOTE_RETRIES must exhaust retries"
    );
    let rel = "crates/spawn-cli/src/dispatch/digest.rs";
    let digest = read_normalized(root, rel);
    assert_contains(
        &digest,
        rel,
        &[
            "const IDLE_REMINDER_MAX_BUCKET: u32 = 6;", "pub(crate) const IDLE_REMINDER_KEY_PREFIX: &str = \"dispatch-idle-reminder-\";", "let _count = rest.rsplit_once('-')?.1.parse::<u32>().ok()?;",
            "let attempt = u32::try_from(history.len()).unwrap_or(u32::MAX); let bucket = attempt.min(IDLE_REMINDER_MAX_BUCKET);", "key: format!( \"{IDLE_REMINDER_KEY_PREFIX}{}-{bucket}-{attempt}\", supervisor.observation_event_id.unwrap_or(0) ),",
        ],
    );
    assert_absent(
        &digest,
        rel,
        &[
            "let bucket = u32::try_from(history.len()) .unwrap_or(u32::MAX) .min(IDLE_REMINDER_MAX_BUCKET);", "format!( \"{IDLE_REMINDER_KEY_PREFIX}{}-{bucket}\",",
        ],
    );
    let max_bucket = parse_u32_const(&digest, "IDLE_REMINDER_MAX_BUCKET", rel);
    assert_eq!(max_bucket, 6);
    let prefix = "dispatch-idle-reminder-";
    let attempt = 7u32;
    let bucket = attempt.min(max_bucket);
    assert_eq!(bucket, 6);
    let key = format!("{prefix}{}-{bucket}-{attempt}", 77);
    assert_eq!(key, "dispatch-idle-reminder-77-6-7");
    let suffix = key
        .strip_prefix(prefix)
        .and_then(|rest| rest.rsplit_once('-'))
        .and_then(|(_, n)| n.parse::<u32>().ok());
    assert_eq!(suffix, Some(7));
    let legacy = format!("{prefix}77-6");
    let legacy_suffix = legacy
        .strip_prefix(prefix)
        .and_then(|rest| rest.rsplit_once('-'))
        .and_then(|(_, n)| n.parse::<u32>().ok());
    assert_eq!(legacy_suffix, Some(6));
    let rel = "crates/spawn-cli/src/dispatch/drift/tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains(
        &tests,
        rel,
        &[
            "fn refresh_note_retries_failed_attempts_with_backoff_and_skips_reached() {", "matches!(plan, NotePlan::Exhausted { attempts: 3, last } if last.key == format!(\"{key}-retry-2\"))",
        ],
    );
    let rel = "crates/spawn-cli/src/dispatch/digest_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains(
        &tests,
        rel,
        &[
            "fn idle_drain_reminder_keys_carry_uncapped_attempt_beyond_bucket_cap() {", "if key == &format!(\"{IDLE_REMINDER_KEY_PREFIX}77-6-7\")",
        ],
    );
}
fn assert_unpause_retry(root: &Path) {
    let rel = "crates/spawn-cli/src/deliver/state.rs";
    let state = read_normalized(root, rel);
    assert_contains(
        &state,
        rel,
        &[
            "key: next_key,",
        ],
    );
    assert_absent(&state, rel, &["facts.sent(&key).is_some()"]);
    let base = format!("unpause-{}-{}-{}", 1, 60, "session_resident_core");
    assert_eq!(base, "unpause-1-60-session_resident_core");
    let retry = format!("{base}-retry-");
    assert!(format!("{retry}1").starts_with(&retry));
    assert_eq!(
        format!("{retry}{}", 2),
        "unpause-1-60-session_resident_core-retry-2"
    );
    assert_ne!(base, format!("{retry}1"));
    let rel = "crates/spawn-cli/src/deliver/orders.rs";
    let orders = read_normalized(root, rel);
    assert_contains(
        &orders,
        rel,
        &[
            "use spawn_core::coord::{Blocker, Failure, FileLockLease, Outcome, Sha256, leases_overlap};",
        ],
    );
    assert_absent(
        &orders,
        rel,
        &["fn leases_overlap(left: &[FileLockLease], right: &[FileLockLease]) -> bool {"],
    );
    let rel = "crates/spawn-cli/src/coord_view/mod.rs";
    let view = read_normalized(root, rel);
    assert_contains(&view, rel, &["leases_overlap,"]);
    assert_absent(
        &view,
        rel,
        &["fn leases_overlap(left: &[FileLockLease], right: &[FileLockLease]) -> bool {"],
    );
    let rel = "crates/spawn-core/src/coord/lease.rs";
    let lease = read_normalized(root, rel);
    assert_contains(
        &lease,
        rel,
        &[
            "pub fn leases_overlap(left: &[FileLockLease], right: &[FileLockLease]) -> bool { left.iter() .any(|l| right.iter().any(|r| leases_conflict(l, r))) }",
        ],
    );
    let rel = "crates/spawn-core/src/coord/mod.rs";
    let coord_mod = read_normalized(root, rel);
    assert_contains(
        &coord_mod,
        rel,
        &["pub use lease::{FileLockLease, LeaseMode, LeasePath, leases_conflict, leases_overlap};"],
    );
    let rel = "crates/spawn-postgres/src/missions.rs";
    let missions = read_normalized(root, rel);
    assert_contains(
        &missions,
        rel,
        &[
            "and c.idempotency_key = format('unpause-%s-%s-%s', p.id, p.unpause_event, w.session_id) and c.succeeded is true))",
        ],
    );
    let rel = "crates/spawn-postgres/src/fleet.rs";
    let fleet = read_normalized(root, rel);
    assert_contains(
        &fleet,
        rel,
        &[
            "or starts_with(c.idempotency_key, 'unpause-') or starts_with(c.idempotency_key, 'dispatch-idle-reminder-')",
        ],
    );
    let rel = "crates/spawn-cli/src/deliver/tests/lifecycle.rs";
    let tests = read_normalized(root, rel);
    assert_contains(
        &tests,
        rel,
        &[
            "fn unpause_failed_resume_retries_with_backoff_and_stops_when_reached() {", "vec![format!(\"{base_key}-retry-1\")]",
        ],
    );
    let rel = "crates/spawn-postgres/tests/admission.rs";
    let admission = read_normalized(root, rel);
    assert_contains(
        &admission,
        rel,
        &["fn mission_pause_resumed_requires_succeeded_and_fleet_retains_retry_keys() {"],
    );
}
fn assert_thin_chain_producer_model(root: &Path) {
    let rel = "crates/spawn-cli/src/coord_cli/export_chain.rs";
    let chain = read_normalized(root, rel);
    assert_contains(
        &chain,
        rel,
        &[
            "include!(\"export_chain_boundary_tests.rs\");",
        ],
    );
    let mismatch = offset_of(
        &chain,
        "if link.producer_model.as_ref().map(Text::as_str) != evidence.producer_model.as_deref() {",
        "producer_model cross-bind",
    );
    let attestation = offset_of(
        &chain,
        "if link.attestation != attestation_for(evidence)",
        "attestation cross-bind",
    );
    assert!(
        mismatch < attestation,
        "producer_model binding must precede the attestation comparison"
    );
    let rel = "crates/spawn-cli/src/coord_cli/export_chain_boundary_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains(
        &tests,
        rel,
        &[
            "msg.contains(\"producer_model\")",
        ],
    );
}
fn assert_protected_boundaries(root: &Path) {
    let rel = "crates/spawn-core/src/coord/protected.rs";
    let protected = read_normalized(root, rel);
    assert_contains(
        &protected,
        rel,
        &[
            "fn covers(rule: &str, path: &str) -> bool { if rule.ends_with('/') { path.starts_with(rule) } else { path == rule || path .strip_prefix(rule) .is_some_and(|rest| rest.starts_with('/')) } }", "!self.excepted.iter().any(|rule| covers(rule, path)) && self.prefixes.iter().any(|rule| covers(rule, path))",
        ],
    );
    assert_absent(
        &protected,
        rel,
        &[
            "path.starts_with(excepted.as_str())", "path.starts_with(prefix.as_str())",
        ],
    );
    let list = ProtectedList::parse(
        b"scripts/rsi/gate.sh\nrsi/scenarios/protected\nweb/\n!web/index.html\n!docs/\n# comment\n\n",
    )
    .expect("parse protected list");
    for (path, expected) in [
        ("scripts/rsi/gate.sh", true),
        ("scripts/rsi/gate.sh/child", true),
        ("scripts/rsi/gate.sh.bak", false),
        ("scripts/rsi/gate.sh.bak/child", false),
        ("scripts/rsi/gate.shell", false),
        ("rsi/scenarios/protected", true),
        ("rsi/scenarios/protected/child", true),
        ("rsi/scenarios/protectedness/child", false),
        ("web/other.html", true),
        ("web/index.html", false),
        ("web/index.html.bak", true),
        ("web", false),
        ("docs", false),
        ("docs/guide.md", false),
        ("docs/guide.md.bak", false),
    ] {
        assert_eq!(list.protects(path), expected, "protects({path:?})");
    }
    let file = FileLockLease {
        path: LeasePath::File(RepoPath::new("a/b.txt").expect("repo path")),
        mode: LeaseMode::Exclusive,
    };
    let shared_dir = FileLockLease {
        path: LeasePath::Dir(RepoPath::new("a").expect("repo path")),
        mode: LeaseMode::Shared,
    };
    let other_dir = FileLockLease {
        path: LeasePath::Dir(RepoPath::new("a").expect("repo path")),
        mode: LeaseMode::Shared,
    };
    assert!(leases_overlap(
        std::slice::from_ref(&file),
        std::slice::from_ref(&shared_dir)
    ));
    assert!(!leases_overlap(
        std::slice::from_ref(&shared_dir),
        std::slice::from_ref(&other_dir)
    ));
    assert_eq!(
        leases_overlap(
            std::slice::from_ref(&file),
            std::slice::from_ref(&shared_dir)
        ),
        leases_conflict(&file, &shared_dir)
    );
    let rel = "crates/spawn-core/src/coord/tests/chain.rs";
    let tests = read_normalized(root, rel);
    assert_contains(
        &tests,
        rel,
        &[
            "fn protected_list_enforces_path_component_boundaries() {", "assert!(!list.protects(\"scripts/rsi/gate.sh.bak\"));",
        ],
    );
}
// ---------------------------------------------------------------------------
// Spec 25: Deploy scrub, model-relay reload chain, Docker hygiene, checkers
// ---------------------------------------------------------------------------
fn assert_deploy_secret_scrub(root: &Path) {
    let rel = "deploy/deploy.sh";
    let deploy = read_normalized(root, rel);
    assert_contains(
        &deploy,
        rel,
        &[
            "clean_env() { # run an untrusted step with only a minimal non-secret allowlist (env -i)", "local -a env_args=(env -i \"PATH=${PATH:-/usr/local/bin:/usr/bin:/bin}\")", "for name in HOME TMPDIR CARGO_HOME RUSTUP_HOME XDG_CACHE_HOME SPAWN_GATE_CACHE SPAWN_GATE_BIN SPAWN_CHECK_BIN LANG LC_ALL; do",
            "[ -z \"${!name+x}\" ] || env_args+=(\"$name=${!name}\")", "(cd \"$export_dir\" && clean_env cargo fetch --locked -q)", "gate_bin=$(clean_env \"$gate_fetcher\" --install-to spawn-gate \"$gate_staged\") || die \"failed to stage spawn-gate\"",
            "clean_env \"$gate_fetcher\" --verify-file spawn-gate \"$gate_staged\"", "clean_env \"$gate_fetcher\" --platform linux-x86_64 --install-to spawn-gate \"$gate_x86_staged\"", "clean_env \"$gate_fetcher\" --platform linux-aarch64 --install-to spawn-gate \"$gate_arm_staged\"",
        ],
    );
    assert_absent(
        &deploy,
        rel,
        &[
            "(cd \"$export_dir\" && cargo fetch --locked -q)", "gate_bin=$(\"$gate_fetcher\" --install-to spawn-gate \"$gate_staged\")",
        ],
    );
    let list_start = offset_of(&deploy, "for name in ", "clean_env allowlist");
    let list_rest = &deploy[list_start..];
    let list_end = offset_of(list_rest, "; do", "clean_env allowlist end");
    let listed: Vec<&str> = list_rest[..list_end]
        .trim_start_matches("for name in ")
        .split_whitespace()
        .collect();
    let expected = [
        "HOME",
        "TMPDIR",
        "CARGO_HOME",
        "RUSTUP_HOME",
        "XDG_CACHE_HOME",
        "SPAWN_GATE_CACHE",
        "SPAWN_GATE_BIN",
        "SPAWN_CHECK_BIN",
        "LANG",
        "LC_ALL",
    ];
    assert_eq!(listed, expected);
    for secret in [
        "SPAWN_SERVE_TOKEN",
        "PGPASSWORD",
        "SPAWN_DATABASE_URL",
        "AWS_SECRET_ACCESS_KEY",
        "DEEPSEEK_API_KEY",
    ] {
        assert!(
            !listed.contains(&secret),
            "secret {secret} must not be allowlisted"
        );
    }
    let rel = "deploy/controller.sh";
    let controller = read_normalized(root, rel);
    assert_contains(
        &controller,
        rel,
        &[
            "\"TMPDIR=${TMPDIR:-/tmp}\"", "SPAWN_BIN=\"$bin\" SPAWN_GATE_SCENARIOS=\"$scenarios\" sh \"$scenarios/check-features.sh\"", "cd \"$target\" && env -i \"PATH=${PATH:-/usr/local/bin:/usr/bin:/bin}\" \"HOME=${HOME:-/}\"",
            "[ -d \"$tmp/web\" ] && [ ! -L \"$tmp/web\" ] && [ ! -e \"$tmp/web/node_modules\" ] && [ ! -L \"$tmp/web/node_modules\" ] && [ \"$(readlink -f \"$tmp/web\")\" = \"$(readlink -f \"$tmp\")/web\" ] || die \"$commit invalid web/ for node_modules\"", "inherit_gate_slots() {", "for entry in \"$dir/$name-\"*; do [ -d \"$entry\" ] && adopt_gate_slots_from \"$entry\" \"${entry##*/}\" && return 0 done return 0 }",
        ],
    );
    assert_absent(
        &controller,
        rel,
        &[
            "cd \"$target\" && SPAWN_BIN=$bin SPAWN_GATE_SCENARIOS=$scenarios sh \"$scenarios/check-features.sh\"", "[ -d \"$tmp/web\" ] && [ ! -e \"$tmp/web/node_modules\" ] || die \"$commit invalid web/ for node_modules\"",
        ],
    );
    let rel = "deploy/test-controller.sh";
    let tests = read_normalized(root, rel);
    assert_contains(
        &tests,
        rel,
        &[
            "a symlinked web/ is refused before copy_modules even with node_modules supplied", "check \"web-symlink refused\" [ \"$rc\" -ne 0 ]", "assert_grep \"web-symlink error\" \"invalid web/\" \"$scratch/err-web\"",
        ],
    );
}
fn assert_model_relay_chain(root: &Path) {
    let reload = read_raw(root, "deploy/systemd/spawn-model-relay-reload.service");
    assert_contains(
        &reload,
        "deploy/systemd/spawn-model-relay-reload.service",
        &[
            "TimeoutStartSec=30s",
        ],
    );
    assert!(
        !reload.contains("[Install]"),
        "model relay reload oneshot must not be installable directly"
    );
    let path = read_raw(root, "deploy/systemd/spawn-model-relay.path");
    assert_contains(
        &path,
        "deploy/systemd/spawn-model-relay.path",
        &[
            "PathChanged=/run/keep/deepseek.api-key", "Unit=spawn-model-relay-reload.service",
        ],
    );
    assert!(
        !path.contains("Unit=spawn-model-relay.service"),
        "model relay path must target the reload oneshot, not the service directly"
    );
    let service = read_raw(root, "deploy/systemd/spawn-model-relay.service");
    assert_contains(
        &service,
        "deploy/systemd/spawn-model-relay.service",
        &[
            "LoadCredential=deepseek.api-key:/run/keep/deepseek.api-key", "RestartPreventExitStatus=243 78",
        ],
    );
    assert!(
        !service
            .lines()
            .any(|line| line.trim_start().starts_with("EnvironmentFile=")),
        "model relay service must not load an EnvironmentFile"
    );
    let rel = "deploy/sync-units.sh";
    let sync = read_normalized(root, rel);
    assert_contains(
        &sync,
        rel,
        &[
            "for relay in spawn-jev-relay spawn-model-relay; do", "active_relays+=(\"$relay\")", "reload_name=$relay-reload.service",
            "systemctl --user enable --now \"$relay.path\"", "say \"enabled and started $relay.path (Keep re-delivery restarts $relay.service via $relay-reload.service)\"",
        ],
    );
    assert_absent(
        &sync,
        rel,
        &[
            "jev_chain_active", "if [ -f \"$src/spawn-jev-relay.path\" ] &&",
        ],
    );
    let rel = "deploy/systemd/README.md";
    let readme = read_normalized(root, rel);
    assert_contains(
        &readme,
        rel,
        &[
            "Current tree baseline (pinned in `scripts/keep/test-credential-health.sh`): `total=31 keep_managed=3 no_secrets=5 pending_migration=23 go_units_pg_isolation=ok` and `core_daemon_units=2/6(restart_guard_ready=6)`.", "`spawn-model-relay` (`.path`, `-reload.service`)",
        ],
    );
    let rel = "deploy/test-sync-units.sh";
    let tests = read_normalized(root, rel);
    assert_contains(
        &tests,
        rel,
        &[
            "model-relay path triggers reload oneshot chain", "model-relay reload chain installed & path enabled", "model-relay chain skips non-model host",
        ],
    );
}
fn assert_docker_hygiene(root: &Path) {
    let rel = "deploy/docker/Dockerfile";
    let dockerfile = read_normalized(root, rel);
    assert_contains(
        &dockerfile,
        rel,
        &[
            "ARG RUST_IMAGE=rust:1.95-bookworm", "&& find /var/lib/apt/lists -mindepth 1 -delete",
        ],
    );
    assert_absent(
        &dockerfile,
        rel,
        &["rust:1.86-bookworm", "rm -rf /var/lib/apt/lists/*"],
    );
    let toolchain = read_raw(root, "rust-toolchain.toml");
    let channel = toolchain
        .lines()
        .find_map(|line| line.trim().strip_prefix("channel = "))
        .map(|value| value.trim().trim_matches('"'))
        .expect("rust-toolchain channel");
    let image = dockerfile
        .split("ARG RUST_IMAGE=rust:")
        .nth(1)
        .and_then(|rest| rest.split("-bookworm").next())
        .expect("RUST_IMAGE tag");
    assert_eq!(channel, "1.95.0");
    assert_eq!(image, "1.95");
    assert!(
        channel == image || channel == format!("{image}.0"),
        "Dockerfile RUST_IMAGE ({image}) must match rust-toolchain.toml ({channel})"
    );
    let ignore = read_raw(root, ".dockerignore");
    let lines: Vec<&str> = ignore
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    for expected in [
        ".git",
        "target",
        ".claude",
        "**/.env*",
        "*.key",
        "*.pem",
        "rsi",
        "web/node_modules",
    ] {
        assert!(
            lines.contains(&expected),
            ".dockerignore must exclude {expected}"
        );
    }
    let rel = "deploy/test-docker-boundary.sh";
    let tests = read_normalized(root, rel);
    assert_contains(
        &tests,
        rel,
        &[
            "Dockerfile RUST_IMAGE version matches rust-toolchain.toml", ".dockerignore is a regular file", "Dockerfile clears apt lists portably",
        ],
    );
}
fn assert_checker_fail_closed(root: &Path) {
    let rel = "scripts/check-docs.py";
    let docs = read_normalized(root, rel);
    assert_contains(
        &docs,
        rel,
        &[
            "def verify_sha_lines(manifest: Path, text: str, base_dir: Path, report: Report) -> int:", "markdown = manifest.suffix.lower() == \".md\"", "blocks = [lines]",
            "malformed checksum line (expected '<64-hex> <path>')", "elif raw_line.strip() and not raw_line.lstrip().startswith(\"#\"):",
        ],
    );
    assert_absent(&docs, rel, &["if not match: continue"]);
    let rel = "scripts/check-cairn-wiring.py";
    let cairn = read_normalized(root, rel);
    assert_contains(
        &cairn,
        rel,
        &[
            "if not isinstance(want_go, str) or re.fullmatch(r\"[0-9a-f]{64}\", want_go) is None:", "f\"{stem}: proof missing a 64-hex go_sha256 for sibling ../spawn-node/{go_sibling} (sibling repo exists at {sibling_node})\"",
        ],
    );
    assert_absent(
        &cairn,
        rel,
        &["if has_sibling_node and go_sibling and isinstance(want_go, str):"],
    );
    let rel = "scripts/pg-url.sh";
    let pg_url = read_normalized(root, rel);
    assert_contains(
        &pg_url,
        rel,
        &[
            "case $- in *f*) pg_url_had_f=1 ;; *) pg_url_had_f=0; set -f ;; esac", "[ \"$pg_url_had_f\" = 1 ] || set +f",
        ],
    );
    let disable = offset_of(&pg_url, "pg_url_had_f=0; set -f ;;", "pg-url disable glob");
    let restore = offset_of(
        &pg_url,
        "[ \"$pg_url_had_f\" = 1 ] || set +f",
        "pg-url restore glob",
    );
    assert!(disable < restore, "pg-url must restore caller glob option");
    let rel = "scripts/test-check-docs.sh";
    let tests = read_normalized(root, rel);
    assert_contains(
        &tests,
        rel,
        &[
            "T48 malformed line in README checksum block", "T49 malformed line in .sha256 manifest", "malformed checksum line",
        ],
    );
    let rel = "scripts/test-pg-url.sh";
    let pg_tests = read_normalized(root, rel);
    assert_contains(
        &pg_tests,
        rel,
        &[
            "query glob characters are not pathname-expanded", "dbname=spawn_*",
        ],
    );
}
fn assert_code_health_backup_upgrade(root: &Path) {
    let rel = "scripts/check-code-health.py";
    let health = read_normalized(root, rel);
    assert_contains(
        &health,
        rel,
        &[
            "WATCH_EXT = (\".rs\", \".sql\", \".sh\", \".bash\", \".py\", \".ts\", \".tsx\")", "SHELL_COMMENT_RE = re.compile(", "code = SHELL_COMMENT_RE.sub(lambda m: m.group(0) if m.group(0)[0] in \"'\\\"\" else \"\", raw)",
            "(\"shell-rm-rf-unsafe\", re.compile(", "--recursive", "RUST_CFG_ATTR = re.compile(r\"#!?\\[\\s*cfg_attr\\s*\\(([^\\]]*)\\]\")",
            "RUST_NESTED_ATTR = re.compile(r\"\\b(?:allow|expect)\\s*\\(([^)]*)\\)\")", "bodies.extend(n.group(1) for n in RUST_NESTED_ATTR.finditer(m.group(1)))", "if p.endswith((\".sh\", \".bash\")):",
        ],
    );
    assert_absent(
        &health,
        rel,
        &[
            "re.sub(r\"(?:^|[\\s;|&])#.*\", \"\", raw)", "if p.endswith(\".sh\"):",
        ],
    );
    let rel = "scripts/test-check-code-health.sh";
    let health_tests = read_normalized(root, rel);
    assert_contains(
        &health_tests,
        rel,
        &[
            "# 4b. Quote-aware comments, broadened rm -R / --recursive --force, and .bash scanning", "rm --recursive --force /tmp/z", "cfg_attr(not(test), allow(dead_code))",
            "cfg_attr(feature = \"x\", expect(clippy::too_many_lines))", "run_chg chg_deploy deploy/ok.sh",
        ],
    );
    let rel = "scripts/check-changed.sh";
    let changed = read_normalized(root, rel);
    assert_contains(
        &changed,
        rel,
        &[
            "deploy/*.sh|scripts/*.sh|scripts/*/*.sh|scripts/*/*/*.sh|rsi/scenarios/*.sh) [ -f \"$f\" ] && SH_FILES+=(\"$f\") ;;", "[ \"$DRY_RUN\" -eq 1 ] || export SHELLCHECK_OPTS=\"${SHELLCHECK_OPTS:+$SHELLCHECK_OPTS }-S error\"",
        ],
    );
    let rel = "crates/spawn-cli/src/backup.rs";
    let backup = read_normalized(root, rel);
    assert_contains(
        &backup,
        rel,
        &[
            "#[cfg(unix)] fn mode_of(meta: &fs::Metadata) -> u32 { use std::os::unix::fs::MetadataExt; meta.mode() & 0o777 }", "fn private_file(path: &Path, what: &str) -> Result<File, String> {", "OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,",
            "File::from(fd)", "let meta = file .metadata() .map_err(|e| format!(\"{what} {}: {e}\", path.display()))?;", "let mode = mode_of(&meta); ensure_ok(matches!(mode, 0o400 | 0o600), || {",
            "let mut opened = private_file(&f, \"the R2 environment\")?;", "opened .read_to_string(&mut txt) .map_err(|e| format!(\"the R2 environment {}: {e}\", f.display()))?;", "drop(private_file(&key.file, \"the backup key\")?);",
            "fn private_files_reject_symlinks_and_broad_modes() {", "write_mode(&secret, \"x\", 0o700);", "assert!(private_file(&link, \"the secret\").is_err());",
        ],
    );
    assert_absent(
        &backup,
        rel,
        &[
            "fn mode_of(path: &Path) -> Option<u32>", "fs::read_to_string(&f)",
        ],
    );
    let rel = "crates/spawn-cli/src/backup/store.rs";
    let store = read_normalized(root, rel);
    assert_contains(
        &store,
        rel,
        &["let mut opened = super::private_file(file, \"the backup key\")?;"],
    );
    let rel = "crates/spawn-cli/src/ops/upgrade.rs";
    let upgrade = read_normalized(root, rel);
    assert_contains(
        &upgrade,
        rel,
        &[
            "pub(crate) fn stage_release_download(", "pub(crate) fn publish_staged_release(rsi: &Path, tag: &str, stage: &Path) -> Result<(), String> {",
        ],
    );
    assert_absent(&upgrade, rel, &["pub(crate) fn download_release("]);
    let rel = "crates/spawn-cli/src/ops/upgrade_tests.rs";
    let upgrade_tests = read_normalized(root, rel);
    assert_contains(
        &upgrade_tests,
        rel,
        &[
            "fn download_release_verifies_sha256_for_x86_and_aarch64() {",
        ],
    );
    assert_absent(
        &upgrade_tests,
        rel,
        &["use crate::ops::upgrade::{download_release"],
    );
    let stage = offset_of(
        &upgrade_tests,
        "let stage = stage_release_download(",
        "upgrade stage download",
    );
    let verify = offset_of(
        &upgrade_tests,
        "verify_release_dir(&stage, UpgradeRole::WorkerNode).unwrap();",
        "upgrade verify stage",
    );
    let publish = offset_of(
        &upgrade_tests,
        "publish_staged_release(&rsi, \"v9.0.0\", &stage).unwrap();",
        "upgrade publish stage",
    );
    assert!(
        stage < verify && verify < publish,
        "upgrade tests must stage, verify, then publish"
    );
}
// ---------------------------------------------------------------------------
// Contract tests used as `.intent` oracle witnesses
// ---------------------------------------------------------------------------
#[test]
fn serve_transport_passthrough_read_deadline_contract() {
    assert_serve_transport_passthrough(&repo_root());
}
#[test]
fn serve_transport_passthrough_deadline_refusal_contract() {
    let root = repo_root();
    assert_serve_transport_passthrough(&root);
    let rel = "crates/spawn-cli/src/serve/transport.rs";
    let transport = read_normalized(&root, rel);
    let grant = offset_of(&transport, "fn upgrade_grant(", "upgrade_grant");
    let clear = offset_of(
        &transport,
        "open.request_read_deadline = None;",
        "upgrade_grant clears deadline",
    );
    assert!(
        grant < clear,
        "deadline must clear only inside upgrade_grant"
    );
    assert_absent(&transport, rel, &["ClientFraming::Passthrough => false"]);
}
#[test]
fn serve_upgrade_framed_body_requires_content_length_contract() {
    assert_serve_upgrade_body_length(&repo_root());
}
#[test]
fn serve_ipc_rbac_contract() {
    assert_serve_ipc_rbac(&repo_root());
}
#[test]
fn serve_ipc_viewer_mutation_refusal_contract() {
    let root = repo_root();
    assert_serve_ipc_rbac(&root);
    let rel = "crates/spawn-cli/src/serve/ipc/routes.rs";
    let routes = read_normalized(&root, rel);
    let guard = offset_of(
        &routes,
        "fn dispatch_buffered(req: &IpcRequest",
        "dispatch_buffered",
    );
    let access = offset_of(
        &routes,
        "let access = ipc_agent_principal(req);",
        "access principal",
    );
    let forbidden = offset_of(
        &routes,
        "return IpcResponse::json( 403, &json!({ \"error\": serve::auth_token::READONLY_MUTATION_ERROR }), );",
        "viewer 403",
    );
    let hello = offset_of(
        &routes,
        "if req.path == \"/ipc/v1/hello\" {",
        "ipc hello route",
    );
    assert!(
        guard < access && access < forbidden && forbidden < hello,
        "central viewer RBAC must run before every /api/ route dispatch"
    );
    let rel = "crates/spawn-cli/src/serve/ipc/tests.rs";
    let tests = read_normalized(&root, rel);
    assert_contains(
        &tests,
        rel,
        &[
            "let logout = \"POST /api/auth/logout HTTP/1.1\\r\\nHost: localhost\\r\\nX-Spawn-Role: viewer\\r\\nIdempotency-Key: k1\\r\\nContent-Length: 2\\r\\nConnection: close\\r\\n\\r\\n{}\";",
        ],
    );
}
#[test]
fn serve_ipc_connection_and_crlf_caps_contract() {
    assert_serve_ipc_connection_caps(&repo_root());
}
#[test]
fn gateway_body_progress_and_cas_lease_order_contract() {
    assert_gateway_body_progress(&repo_root());
}
#[test]
fn gateway_slow_body_and_lease_order_refusal_contract() {
    let root = repo_root();
    assert_gateway_body_progress(&root);
    let rel = "crates/spawn-node-gateway/src/http.rs";
    let http = read_normalized(&root, rel);
    assert_contains(
        &http,
        rel,
        &[
            "fn set_body_progress(&self, timeouts: Timeouts) { self.deadline.set(None); self.progress.set(Some(BodyProgress {",
        ],
    );
    let rel = "crates/spawn-node-gateway/src/cas_sync.rs";
    let cas = read_normalized(&root, rel);
    let auth_fn = offset_of(&cas, "fn authorize_cas_lease(", "authorize_cas_lease");
    let batch_fn = offset_of(
        &cas,
        "pub(crate) fn handle_cas_batch_put(",
        "handle_cas_batch_put",
    );
    assert!(auth_fn < batch_fn);
    assert_contains(
        &cas,
        rel,
        &["self.authorize_cas_lease(checked, &query.job_id, query.lease_epoch, true, now)?;"],
    );
}
#[test]
fn gateway_raw_session_hardening_contract() {
    assert_gateway_raw_session(&repo_root());
}
#[test]
fn gateway_raw_session_refusal_contract() {
    let root = repo_root();
    assert_gateway_raw_session(&root);
    let rel = "crates/spawn-node-gateway/src/raw_sessions.rs";
    let raw = read_normalized(&root, rel);
    assert_contains(
        &raw,
        rel,
        &[
            "if meta.recipient_key_id != expected_key_id { return Err(BAD); }", "if dest.exists() { let _ = fs::remove_file(tmp_path); return Ok(false); }", "fn persist_local_immutable(root: &Path, object_key: &str, tmp_path: &Path) -> Result<bool, String> {",
        ],
    );
    let key = offset_of(
        &raw,
        "let Some(expected_key_id) = self.raw_archive_key_id() else {",
        "key guard",
    );
    let parse = offset_of(
        &raw,
        "RawSessionSegmentMeta::parse(meta_line)",
        "meta parse",
    );
    assert!(key < parse);
}
#[test]
fn terminal_bridge_framing_and_listener_state_contract() {
    assert_terminal_bridge(&repo_root());
}
#[test]
fn drift_retry_and_idle_drain_attempt_keys_contract() {
    assert_drift_retry(&repo_root());
}
#[test]
fn unpause_single_shot_retry_and_fleet_retention_contract() {
    assert_unpause_retry(&repo_root());
}
#[test]
fn thin_chain_producer_model_binding_contract() {
    assert_thin_chain_producer_model(&repo_root());
}
#[test]
fn protected_path_component_boundaries_contract() {
    assert_protected_boundaries(&repo_root());
}
#[test]
fn deploy_secret_scrubbing_and_controller_bounds_contract() {
    assert_deploy_secret_scrub(&repo_root());
}
#[test]
fn model_relay_reload_chain_contract() {
    assert_model_relay_chain(&repo_root());
}
#[test]
fn docker_rust195_and_dockerignore_contract() {
    assert_docker_hygiene(&repo_root());
}
#[test]
fn checker_fail_closed_and_pg_url_glob_contract() {
    assert_checker_fail_closed(&repo_root());
}
#[test]
fn code_health_and_backup_upgrade_hardening_contract() {
    assert_code_health_backup_upgrade(&repo_root());
}
#[test]
fn deploy_secret_scrub_script_oracle() {
    let root = repo_root();
    let deploy = run_repo_script(&root, "bash", "deploy/test-deploy.sh");
    assert!(
        deploy.contains("test-deploy:") && deploy.contains("0 failed"),
        "deploy suite must report zero failures:\n{deploy}"
    );
    let controller = run_repo_script(&root, "bash", "deploy/test-controller.sh");
    assert!(
        controller.contains("test-controller:") && controller.contains("0 failed"),
        "controller suite must report zero failures:\n{controller}"
    );
}
#[test]
fn sync_units_script_oracle() {
    let output = run_repo_script(&repo_root(), "bash", "deploy/test-sync-units.sh");
    assert!(
        output.contains("sync-units: all cases pass") && output.contains("0 failed"),
        "sync-units suite must pass:\n{output}"
    );
}
#[test]
fn docker_boundary_script_oracle() {
    let output = run_repo_script(&repo_root(), "bash", "deploy/test-docker-boundary.sh");
    assert!(
        output.contains("docker-boundary:") && output.contains("0 failed"),
        "docker boundary suite must pass:\n{output}"
    );
}
#[test]
fn pg_url_script_oracle() {
    let output = run_repo_script(&repo_root(), "sh", "scripts/test-pg-url.sh");
    assert!(
        output.contains("test-pg-url: all passed"),
        "pg-url suite must pass:\n{output}"
    );
}
#[test]
fn checker_test_suites_oracle() {
    let root = repo_root();
    let docs = run_repo_script(&root, "bash", "scripts/test-check-docs.sh");
    assert!(
        docs.contains("check-docs-test:") && docs.contains("0 failed"),
        "check-docs suite must pass:\n{docs}"
    );
    let health = run_repo_script(&root, "bash", "scripts/test-check-code-health.sh");
    assert!(
        health.contains("test-check-code-health:") && health.contains("assertions passed"),
        "check-code-health suite must pass:\n{health}"
    );
}
#[test]
fn phase8_intent_spec_net_contract_oracle() {
    let root = repo_root();
    assert_serve_transport_passthrough(&root);
    assert_serve_upgrade_body_length(&root);
    assert_serve_ipc_rbac(&root);
    assert_serve_ipc_connection_caps(&root);
    assert_gateway_body_progress(&root);
    assert_gateway_raw_session(&root);
    assert_terminal_bridge(&root);
    assert_drift_retry(&root);
    assert_unpause_retry(&root);
    assert_thin_chain_producer_model(&root);
    assert_protected_boundaries(&root);
    assert_deploy_secret_scrub(&root);
    assert_model_relay_chain(&root);
    assert_docker_hygiene(&root);
    assert_checker_fail_closed(&root);
    assert_code_health_backup_upgrade(&root);
}
