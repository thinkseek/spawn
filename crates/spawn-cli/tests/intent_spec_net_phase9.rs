//! Phase-9 executable `.intent` spec-net oracle tests for production invariants:
//! integrate-owner-and-loop-bounds, automations-outbound-cas-and-spend-cap, and
//! cli-push-ssrf-and-archive-safety.
//!
//! Verifies all 64 workspace `.intent` specifications through the real
//! `spawn-core` DSL compiler/verifier, asserts every witness anchors a real
//! test or gate check, enforces real `#[test]` oracles for the three new specs,
//! rejects adversarial mutations of them, and exercises their invariants against
//! real source contracts, real `spawn-core` behavior, and offline repo suites.
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use spawn_core::coord::{
    Acceptance, IntentChain, IntentSpec, IntentViolation, NonEmpty, Text, TightnessCheck,
    TightnessCheckKind, Witness, WitnessOracle, contract_intent_violations, parse_intent_document,
    parse_intent_dsl, verify_intent_chain,
};

const ALL_SPECS: [&str; 64] = [
    "spec/intent/delivery-conservation.intent",
    "spec/intent/task-lifecycle.intent",
    "spec/intent/quota-routing.intent",
    "spec/intent/d6-cas-integrity.intent",
    "spec/intent/integrate-land.intent",
    "spec/intent/node-gateway-lease.intent",
    "spec/intent/backup-restore-drill.intent",
    "spec/intent/gateway-rate-limit-and-cas-quota.intent",
    "spec/intent/serve-auth-and-attach-isolation.intent",
    "spec/intent/objective-frontier-and-budget.intent",
    "spec/intent/ops-secret-and-backup-hygiene.intent",
    "spec/intent/cas-merkle-and-gc-safety.intent",
    "spec/intent/serve-auth-and-attach-bounds.intent",
    "spec/intent/reissue-and-model-family-independence.intent",
    "spec/intent/d6-workspace-and-observe-only-isolation.intent",
    "spec/intent/automations-cost-and-monitor-csrf.intent",
    "spec/intent/bridge-cursor-and-scoped-memory.intent",
    "spec/intent/host-cas-merkle-depth-and-gc-isolation.intent",
    "spec/intent/cli-mission-push-and-scratch-fencing.intent",
    "spec/intent/web-security-and-pty-bounds.intent",
    "spec/intent/cli-credential-and-verify-isolation.intent",
    "spec/intent/core-toml-producer-model-glob-and-lock-order.intent",
    "spec/intent/serve-transport-ipc-rbac-gateway-bounds.intent",
    "spec/intent/drift-unpause-producer-model-protected-boundaries.intent",
    "spec/intent/ops-deploy-secret-scrub-relay-checkers.intent",
    "spec/intent/integrate-owner-and-loop-bounds.intent",
    "spec/intent/automations-outbound-cas-and-spend-cap.intent",
    "spec/intent/cli-push-ssrf-and-archive-safety.intent",
    "spec/intent/serve-upgrade-ipc-and-raw-session-lock.intent",
    "spec/intent/intent-signed-reviewer-and-env-hygiene.intent",
    "spec/intent/automations-cancel-spend-and-sending-lease.intent",
    "spec/intent/postgres-pgpass-lock-order-and-retry.intent",
    "spec/intent/ansi-dcs-bidi-protected-and-codegraph-caps.intent",
    "spec/intent/deploy-heredoc-git-config-and-push-hardening.intent",
    "spec/intent/serve-web-device-auth-upgrade-deadline-and-resize-clamp.intent",
    "spec/intent/model-family-owner-automation-and-web-guard-invariants.intent",
    "spec/intent/web-storepoll-stable-clocks-and-slim-decoders.intent",
    "spec/intent/boundary-matcher-slash-normalization-and-wildcard-precedence.intent",
    "spec/intent/discovered-terminal-metadata-redaction.intent",
    "spec/intent/pool-idle-probe-home-store-reuse-and-preflight-fsmonitor.intent",
    "spec/intent/postgres-topo-lock-guard-migrated-dml-and-session-counters.intent",
    "spec/intent/interventions-auto-recovery-exclusion-and-human-intent-index.intent",
    "spec/intent/quota-pool-aimd-recovery-and-failover-selection.intent",
    "spec/intent/checkpoint-handoff-work-evidence-preservation.intent",
    "spec/intent/ui-eval-origin-isolated-auth-and-commit-pinned-l15-ratchet.intent",
    "spec/intent/web-agents-two-screen-and-readonly-settings-contract.intent",
    "spec/intent/controller-git-askpass-upstream-config-and-receive-pack-hooks.intent",
    "spec/intent/backup-r2-curl-utf8-shard-and-sync-dir-durability.intent",
    "spec/intent/fleet-rollout-loopback-https-and-sync-node-redaction.intent",
    "spec/intent/model-family-and-probe-segment-fail-closed-matching.intent",
    "spec/intent/ipc-pool-write-probe-and-terminal-metadata-sanitization.intent",
    "spec/intent/ttl-cache-singleflight-and-closed-adt-state-contracts.intent",
    "spec/intent/redact-cow-fast-path-rules-and-policy-scopes.intent",
    "spec/intent/feature-priority-fatality-heat-blast-scoring.intent",
    "spec/intent/postgres-assign-source-prelock-and-remote-return-lock-order.intent",
    "spec/intent/web-prototype-key-guard-and-own-dictionary-invariants.intent",
    "spec/intent/feature-observe-bounded-parallel-probes-and-order-preservation.intent",
    "spec/intent/model-relay-pool-single-pass-json-and-circuit-breaker.intent",
    "spec/intent/serve-attach-tokenless-owner-uid-guard.intent",
    "spec/intent/serve-answers-canonical-query-key-and-slot-cap.intent",
    "spec/intent/handoff-checkpoint-exact-candidate-and-live-terminal-cache-budget.intent",
    "spec/intent/serve-multi-operator-control-lease-and-takeover.intent",
    "spec/intent/postgres-hotpath-lock-order-and-cost-price-atomic.intent",
    "spec/intent/scorecard-friction-parity-and-ui-eval-dom-vetos.intent",
];
const NEW_SPECS: [(&str, &str); 3] = [
    (
        "spec/intent/integrate-owner-and-loop-bounds.intent",
        "integrate-owner-and-loop-bounds",
    ),
    (
        "spec/intent/automations-outbound-cas-and-spend-cap.intent",
        "automations-outbound-cas-and-spend-cap",
    ),
    (
        "spec/intent/cli-push-ssrf-and-archive-safety.intent",
        "cli-push-ssrf-and-archive-safety",
    ),
];
#[rustfmt::skip]
const OWNER_HOLDS: &[&[&str]] = &[
    &["p_owner_symlink_containment", "p_unit_owner_symlink", "p_owner_landing_abort", "p_retained_symlink_unit", "p_behavioral_oracle"],
    &["p_yaml_tab_lockfile", "p_unit_yaml_tab"],
    &["p_loops_spin_recovery", "p_unit_disabled_step", "p_unit_recovery_signal", "p_unit_budget_reconcile"],
    &["p_handoff_ls_tree_z", "p_unit_handoff_strip", "p_remote_settlement_bounds", "p_unit_remote_settlement", "p_unit_chunked_bounds"],
    &["p_follow_up_bounds", "p_unit_follow_up"],
];
#[rustfmt::skip]
const OWNER_MUST_NOT: &[&[&str]] = &[
    &["c_owner_symlink_escape"],
    &["c_yaml_tab_bypass"],
    &["c_loops_zero_delay_watermark"],
    &["c_handoff_remote_settlement"],
    &["c_follow_up_unbounded"],
];
#[rustfmt::skip]
const AUTOMATION_HOLDS: &[&[&str]] = &[
    &["p_outbound_cas_fence", "p_unit_outbound_cas", "p_outbound_retry_limit", "p_behavioral_oracle"],
    &["p_paid_auth_spend_cap", "p_unit_paid_auth_subscription", "p_unit_paid_auth_live", "p_unit_spend_refresh"],
    &["p_cancel_gated_landing", "p_unit_cancel_tasks"],
    &["p_cron_bounded_eval", "p_unit_cron_gap", "p_unit_cron_min", "p_unit_tz_overlap"],
    &["p_scorecard_supervise", "p_unit_scorecard", "p_unit_supervise"],
    &["p_coord_preflight_repin", "p_unit_preflight", "p_unit_repin", "p_unit_show_writeback"],
];
#[rustfmt::skip]
const AUTOMATION_MUST_NOT: &[&[&str]] = &[
    &["c_outbound_duplicate_send"],
    &["c_paid_auth_subscription_bypass"],
    &["c_cancel_stale_epoch_landing"],
    &["c_cron_unbounded_oom"],
    &["c_scorecard_overflow_supervise"],
    &["c_coord_git_injection"],
];
#[rustfmt::skip]
const PUSH_HOLDS: &[&[&str]] = &[
    &["p_push_endpoint_validation", "p_push_keys_bounds", "p_unit_push_ssrf", "p_unit_bearer_token", "p_behavioral_oracle"],
    &["p_raw_archive_key_bounds", "p_unit_key_oversized", "p_unit_storage_traversal", "p_raw_archive_private_writes", "p_unit_raw_export", "p_unit_raw_key_mode"],
    &["p_utf8_boundary_safety", "p_unit_alerts_utf8", "p_unit_gc_utf8", "p_unit_redact_utf8", "p_unit_controller_utf8", "p_unit_atomic_write"],
    &["p_device_auth_fail_closed", "p_unit_device_auth"],
    &["p_swe_dataset_private", "p_unit_swe_private", "p_unit_swe_symlink"],
];
#[rustfmt::skip]
const PUSH_MUST_NOT: &[&[&str]] = &[
    &["c_push_ssrf_curl_injection"],
    &["c_raw_archive_traversal_symlink"],
    &["c_utf8_slice_panic"],
    &["c_device_auth_proto_spoof"],
    &["c_swe_dataset_symlink"],
];
#[rustfmt::skip]
fn witness_maps(label: &str) -> (&'static [&'static [&'static str]], &'static [&'static [&'static str]]) {
    match label {
        "spec/intent/integrate-owner-and-loop-bounds.intent" => (OWNER_HOLDS, OWNER_MUST_NOT),
        "spec/intent/automations-outbound-cas-and-spend-cap.intent" => (AUTOMATION_HOLDS, AUTOMATION_MUST_NOT),
        "spec/intent/cli-push-ssrf-and-archive-safety.intent" => (PUSH_HOLDS, PUSH_MUST_NOT),
        other => panic!("unexpected spec {other}"),
    }
}
#[rustfmt::skip]
fn parse_chain(source: &str) -> IntentChain { parse_intent_dsl(source).expect("spec must parse as .intent DSL") }
#[rustfmt::skip]
fn single_spec(chain: &IntentChain) -> IntentSpec { assert_eq!(chain.nodes.len(), 1); chain.nodes[0].clone() }
#[rustfmt::skip]
fn chain_of(spec: IntentSpec) -> IntentChain { IntentChain { nodes: NonEmpty::new(vec![spec]).expect("non-empty nodes"), edges: Vec::new() } }
#[rustfmt::skip]
fn expect_violation(chain: &IntentChain, label: &str) -> Vec<IntentViolation> {
    verify_intent_chain(chain, true).err().unwrap_or_else(|| panic!("{label}: mutated spec must be rejected"))
}
#[rustfmt::skip]
fn collect_rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return; };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if !matches!(name, ".git" | "target" | "node_modules") { collect_rust_sources(&path, out); }
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") { out.push(path); }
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
#[rustfmt::skip]
fn real_check_names(root: &Path) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    if let Ok(gate) = fs::read_to_string(root.join("gate.toml")) {
        for raw in gate.lines() {
            let line = raw.trim();
            for key in ["id = \"", "name = \""] {
                if let Some(rest) = line.strip_prefix(key) && let Some(value) = rest.split('"').next() && !value.is_empty() { names.insert(value.to_string()); }
            }
        }
    }
    for sub in ["scripts", "scripts/blackbox"] {
        let Ok(entries) = fs::read_dir(root.join(sub)) else { continue; };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() && let Some(stem) = path.file_stem().and_then(|s| s.to_str()) { names.insert(stem.to_string()); }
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
fn assert_rule_map(spec: &str, node: &IntentSpec) {
    let witnesses: BTreeMap<&str, &Witness> = node
        .witnesses
        .iter()
        .map(|w| (w.id().as_str(), w))
        .collect();
    let (holds_map, musts_map) = witness_maps(spec);
    assert_eq!(
        node.must_hold.len(),
        holds_map.len(),
        "{spec}: must_hold count"
    );
    assert_eq!(
        node.must_not.len(),
        musts_map.len(),
        "{spec}: must_not count"
    );
    let mut mapped = BTreeSet::new();
    for (rule, ids) in node.must_hold.iter().map(Text::as_str).zip(holds_map) {
        assert!(
            !ids.is_empty(),
            "{spec}: must_hold '{rule}' has no positive witness"
        );
        for id in *ids {
            let witness = witnesses
                .get(id)
                .unwrap_or_else(|| panic!("{spec}: missing positive witness '{id}'"));
            assert!(
                witness.is_positive(),
                "{spec}: witness '{id}' must be positive for rule '{rule}'"
            );
            mapped.insert(*id);
        }
    }
    for (rule, ids) in node.must_not.iter().map(Text::as_str).zip(musts_map) {
        assert!(
            !ids.is_empty(),
            "{spec}: must_not '{rule}' has no counterexample witness"
        );
        for id in *ids {
            let witness = witnesses
                .get(id)
                .unwrap_or_else(|| panic!("{spec}: missing counterexample witness '{id}'"));
            assert!(
                !witness.is_positive(),
                "{spec}: witness '{id}' must be a counterexample for rule '{rule}'"
            );
            mapped.insert(*id);
        }
    }
    assert_eq!(
        mapped,
        witnesses.keys().copied().collect::<BTreeSet<_>>(),
        "{spec}: every witness must anchor at least one rule"
    );
}
#[test]
fn phase9_all_28_specs_verify_strictly_and_anchor_real_oracles() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let (real_fns, real_targets) = real_rust_test_names(&root);
    let real_checks = real_check_names(&root);
    let mut real_tests = real_fns.clone();
    real_tests.extend(real_targets);
    assert!(
        real_fns.contains("phase9_intent_spec_net_contract_oracle"),
        "phase9 oracle test function must be discovered"
    );
    assert!(
        real_tests.contains("deep2_hardening"),
        "integration test targets must be discoverable"
    );
    assert_eq!(ALL_SPECS.len(), 64);
    let mut on_disk = BTreeSet::new();
    for entry in fs::read_dir(root.join("spec/intent")).expect("spec/intent") {
        let path = entry.expect("entry").path();
        if path.extension().and_then(|e| e.to_str()) == Some("intent")
            && let Some(name) = path.file_name().and_then(|n| n.to_str())
        {
            on_disk.insert(format!("spec/intent/{name}"));
        }
    }
    let listed: BTreeSet<String> = ALL_SPECS.iter().map(|label| (*label).to_string()).collect();
    assert_eq!(on_disk, listed, "workspace .intent inventory must match");
    for label in ALL_SPECS {
        let source = read_raw(&root, label);
        let chain = parse_chain(&source);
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
fn phase9_new_specs_verify_and_anchor_every_rule() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let (real_fns, _) = real_rust_test_names(&root);
    let real_checks = real_check_names(&root);
    for (label, node_name) in NEW_SPECS {
        let source = read_raw(&root, label);
        let chain = parse_chain(&source);
        let receipt = verify_intent_chain(&chain, true)
            .unwrap_or_else(|violations| panic!("{label}: verify: {violations:?}"));
        assert_eq!((receipt.node_count, receipt.edge_count), (1, 0));
        let node = single_spec(&chain);
        assert_eq!(node.id.as_str(), node_name);
        let missing = missing_oracle_anchors(&node, &real_fns, &real_checks);
        assert!(
            missing.is_empty(),
            "{label}: every witness must anchor a real #[test] fn, missing {missing:?}"
        );
        for witness in node.witnesses.iter() {
            assert!(
                matches!(witness.oracle(), Some(WitnessOracle::Test { .. })),
                "{label}: witness '{}' must use a real test oracle",
                witness.id().as_str()
            );
            if let Some(WitnessOracle::Test { name }) = witness.oracle() {
                assert!(
                    real_fns.contains(name.as_str()),
                    "{label}: oracle '{}' must resolve to a real #[test] fn in the workspace",
                    name.as_str()
                );
            }
        }
        assert_rule_map(label, &node);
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
fn phase9_specs_reject_adversarial_mutations_for_every_witness() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let (real_fns, _) = real_rust_test_names(&root);
    let real_checks = real_check_names(&root);
    for (label, _) in NEW_SPECS {
        let source = read_raw(&root, label);
        let chain = parse_chain(&source);
        let spec = single_spec(&chain);
        assert_witness_mutations(label, &spec, &real_fns, &real_checks);
        assert_boundary_mutations(label, &spec);
        assert_tightness_mutations(label, &spec);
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
const ANCHOR_SEP: char = '\u{1f}';
fn assert_contains_packed(source: &str, rel: &str, needles: &str) {
    for needle in needles.split(ANCHOR_SEP) {
        assert!(
            source.contains(needle),
            "{rel} must contain contract anchor: {needle}"
        );
    }
}
fn assert_absent_packed(source: &str, rel: &str, needles: &str) {
    for needle in needles.split(ANCHOR_SEP) {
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
fn assert_in_order(haystack: &str, anchors: &[&str]) {
    let mut at = 0;
    for needle in anchors {
        let pos = offset_of(&haystack[at..], needle, needle) + at;
        at = pos + needle.len();
    }
}
#[rustfmt::skip]
fn parse_const_value<'a>(source: &'a str, name: &str, ty: &str, rel: &str) -> &'a str {
    let marker = format!("const {name}: {ty} = ");
    source.split(&marker).nth(1).and_then(|rest| rest.split(';').next())
        .map_or_else(|| panic!("{rel} must declare const {name}: {ty}"), str::trim)
}
fn parse_usize_const(source: &str, name: &str, rel: &str) -> usize {
    parse_const_value(source, name, "usize", rel)
        .parse()
        .unwrap_or_else(|_| panic!("{rel}: const {name} must be an integer"))
}
// ===========================================================================
// Spec 26: Owner symlink containment, YAML tabs, loops, handoff, remote, follow-ups
// ===========================================================================
fn assert_owner_symlink_containment(root: &Path) {
    let rel = "crates/spawn-cli/src/integrate/owner.rs";
    let owner = read_normalized(root, rel);
    assert_contains_packed(
        &owner,
        rel,
        "let root = std::fs::canonicalize(&tree).map_err(|e| format!(\"{}: {e}\", tree.display()))?;\u{1f}let copy = std::fs::canonicalize(tree.join(inside)) .map_err(|e| format!(\"{}: {e}\", tree.join(inside).display()))?;\u{1f}if !copy.starts_with(&root) {\u{1f}\"{} is outside the candidate's tree\"\u{1f}let protected = copy.join(\"protected\"); if let Ok(meta) = std::fs::symlink_metadata(&protected) && !meta.is_file() {\u{1f}\"{} is not a regular file\"\u{1f}.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed()) .open(&protected) .map_err(|e| format!(\"empty the copy's protected list: {e}\"))?;",
    );
    assert_absent_packed(
        &owner,
        rel,
        "let copy = tree.join(inside);\u{1f}std::fs::write(copy.join(\"protected\"), \"\")",
    );
    let tree_canon = offset_of(&owner, "std::fs::canonicalize(&tree)", "tree canonicalize");
    let copy_canon = offset_of(
        &owner,
        "std::fs::canonicalize(tree.join(inside))",
        "copy canonicalize",
    );
    let containment = offset_of(&owner, "if !copy.starts_with(&root) {", "copy containment");
    let meta = offset_of(
        &owner,
        "std::fs::symlink_metadata(&protected)",
        "protected metadata",
    );
    let nofollow = offset_of(
        &owner,
        "custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())",
        "protected nofollow",
    );
    assert!(
        tree_canon < copy_canon
            && copy_canon < containment
            && containment < meta
            && meta < nofollow,
        "candidate containment order drifted"
    );
    assert_contains_packed(
        &owner,
        rel,
        "fn land_abort( store: &PostgresStore, ctx: &OwnerCandidate<'_>, graft_pushed: bool, local_moved: bool, error: String, again: bool, ) -> Judged { let verdict = |why: String| {\u{1f}if !graft_pushed || local_moved { return verdict(error); } match super::upstream::rollback_owner_to_graft( ctx.request.source.as_str(), ctx.branch, ctx.candidate, ctx.main, ) {\u{1f}\"{error}; the owner landing reached Graft but remote rollback to {} did not run\"\u{1f}\"{error}; the owner landing reached Graft at {} and remote rollback to {} failed: {rb}\"",
    );
    assert_absent(&owner, rel, &["let _ = git_in("]);
    assert_eq!(
        owner.matches("return land_abort(").count(),
        4,
        "every post-push owner landing failure must abort through land_abort"
    );
    assert_contains_packed(
        &owner,
        rel,
        "if let Err(error) = git_in( &mirror_path, &[\"update-ref\", \"refs/heads/main\", ctx.candidate], ) { return land_abort( store, ctx, graft_pushed, true, format!(\"update the mirror's main to {}: {error}\", ctx.candidate), false, ); }",
    );
    let rel = "crates/spawn-cli/src/integrate/retained.rs";
    let retained = read_normalized(root, rel);
    assert_contains_packed(
        &retained,
        rel,
        "fn nofollow() -> i32 { rustix::fs::OFlags::NOFOLLOW.bits().cast_signed() }\u{1f}Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => { let meta = std::fs::symlink_metadata(path) .map_err(|e| format!(\"stat {}: {e}\", path.display()))?; if !meta.file_type().is_dir() || meta.uid() != rustix::process::geteuid().as_raw() { return Err(format!( \"{} is not a directory owned by this user\", path.display() )); } Ok(()) }\u{1f}.create_new(true) .mode(0o600) .custom_flags(nofollow()) .open(&temporary)?;\u{1f}.create(true) .truncate(true) .mode(0o600) .custom_flags(nofollow()) .open(&path)",
    );
    assert_absent(
        &retained,
        rel,
        &["Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),"],
    );
    assert_eq!(
        retained.matches("custom_flags(nofollow())").count(),
        2,
        "keep and keep_gate must both open NOFOLLOW"
    );
    let rel = "crates/spawn-cli/src/integrate/owner_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn candidate_scenarios_refuses_a_symlinked_protected_file() {\u{1f}assert!(err.contains(\"not a regular file\"), \"{err}\");\u{1f}fn land_owner_does_not_ignore_a_mirror_update_ref_failure() {\u{1f}assert!(why.contains(\"update the mirror's main\"), \"{why}\");\u{1f}fn land_abort_never_rolls_back_graft_after_local_source_main_moved() {\u{1f}assert!(store.source_push_outcome(7).unwrap().is_none());",
    );
    let rel = "crates/spawn-cli/src/integrate/landing_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn retained_dirs_and_logs_refuse_symlinks() {\u{1f}assert!(super::super::retained::create_dir_0700(&link).is_err());\u{1f}assert!(super::super::retained::keep_gate(&root, \"0001\", &gate, 10, u64::MAX).is_err());",
    );
}
fn assert_yaml_tab_lockfile(root: &Path) {
    let rel = "crates/spawn-cli/src/integrate/owner.rs";
    let owner = read_normalized(root, rel);
    assert_contains_packed(
        &owner,
        rel,
        "b':' | b',' | b'-' if matches!(bytes.get(at + 1), Some(b' ' | b'\\t')) => { if bytes[at] == b'-' && at != 0 { continue; } at + 2 }\u{1f}while matches!(bytes.get(start), Some(b' ' | b'\\t')) { start += 1; }\u{1f}.trim_start_matches(['-', ' ', '\\t'])",
    );
    assert_absent_packed(
        &owner,
        rel,
        "b':' | b',' | b'-' if bytes.get(at + 1) == Some(&b' ') => {\u{1f}while bytes.get(start) == Some(&b' ') { start += 1; }\u{1f}.trim_start_matches(\"- \")",
    );
    let rel = "crates/spawn-cli/src/integrate/owner_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn lockfile_tab_separators_do_not_bypass_the_registry_check() {\u{1f}\"has a value that is not the registry's (version)\"\u{1f}\"has a merge key\"\u{1f}\"has an alias\"",
    );
}
fn assert_loops_bounds(root: &Path) {
    let rel = "crates/spawn-cli/src/commands/loops.rs";
    let loops = read_normalized(root, rel);
    assert_contains_packed(
        &loops,
        rel,
        "const DISABLED_STEP_RETRY_MS: i64 = 1_000;\u{1f}if !enabled { step.ran(wm, Some(now.saturating_add(DISABLED_STEP_RETRY_MS))); return; } if !step.runs(wm, now) { return; }\u{1f}let signals = Self::recovery_signal( &mut self.schedule.recovery, watermark, now, forced, errors, |mark| open.recovery_signals(mark).map_err(|e| e.to_string()), )?; if !signals { return None; }",
    );
    assert_contains_packed(
        &loops,
        rel,
        "fn recovery_signal( step: &mut Step, watermark: i64, now: i64, forced: bool, errors: &mut Vec<String>, read: impl FnOnce(i64) -> Result<bool, String>, ) -> Option<bool> { if forced { return Some(true); } match read(step.mark().unwrap_or(0)) { Ok(true) => Some(true), Ok(false) => { if step.runs(watermark, now) { step.advance(watermark); } Some(false) } Err(error) => { Fleet::fail(errors, \"recover\", &error); None } } }",
    );
    assert_contains_packed(
        &loops,
        rel,
        "fn budget_reconcile_step<T, E>( step: &mut Step, watermark: i64, now: i64, reconcile: impl FnOnce() -> Result<T, E>, ) -> Result<bool, E> { if !step.runs(watermark, now) { return Ok(false); } match reconcile() { Ok(_) => step.ran( watermark, Some(now.saturating_add(BUDGET_RECONCILE_EVERY_MS)), ), Err(error) => { step.ran(watermark, Some(now.saturating_add(COST_RETRY_MS))); return Err(error); } } Ok(true) }\u{1f}match budget_reconcile_step(&mut self.budget, watermark, now, || open.budget_reconcile()) { Ok(_) => {} Err(error) => passed.said(Err(format!(\"budget reconcile: {error}\"))), }",
    );
    assert_absent_packed(
        &loops,
        rel,
        "if !enabled || !step.runs(wm, now) {\u{1f}let _ = reconcile();\u{1f}if self.schedule.recovery.runs(watermark, now) { self.schedule.recovery.advance(watermark); }",
    );
    let rel = "crates/spawn-cli/src/commands/loops_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn disabled_step_defers_due_so_schedule_never_pins_zero_delay() {\u{1f}assert_eq!(step.due, Some(5_000 + DISABLED_STEP_RETRY_MS));\u{1f}assert!(!schedule.due(5_000 + DISABLED_STEP_RETRY_MS - 1));\u{1f}fn recovery_signal_error_keeps_watermark_for_retry() {\u{1f}assert_eq!(step.mark(), None);\u{1f}assert!(step.runs(10, 1_000), \"must retry on the next pass\");\u{1f}fn budget_reconcile_error_is_returned_and_retried_after_backoff() {\u{1f}assert_eq!(step.due, Some(1_000 + COST_RETRY_MS));",
    );
}
fn assert_handoff_strip(root: &Path) {
    let rel = "crates/spawn-cli/src/integrate/landing.rs";
    let landing = read_normalized(root, rel);
    assert_contains_packed(
        &landing,
        rel,
        "&[\"ls-tree\", \"-r\", \"-z\", \"--name-only\", tree, \"--\", path],\u{1f}let names: Vec<&str> = nested.split('\\0').filter(|s| !s.is_empty()).collect();",
    );
    assert_absent_packed(
        &landing,
        rel,
        "&[\"ls-tree\", \"-r\", \"--name-only\", tree, \"--\", path],\u{1f}let names: Vec<&str> = nested .lines() .map(str::trim) .filter(|s| !s.is_empty()) .collect();",
    );
    let rel = "crates/spawn-cli/src/integrate/landing_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn stripping_handoff_removes_non_ascii_tree_paths() {\u{1f}super::strip_handoff_from_git_tree(&mirror, &base, &cand_tree).unwrap(), base_tree",
    );
}
fn assert_remote_settlement_bounds(root: &Path) {
    let rel = "crates/spawn-cli/src/integrate.rs";
    let integrate = read_normalized(root, rel);
    assert_contains_packed(
        &integrate,
        rel,
        "pub(super) fn deadline_after(from: Instant, wait: Duration) -> Instant { const CAP: Duration = Duration::from_hours(1); from.checked_add(wait) .or_else(|| from.checked_add(CAP)) .unwrap_or(from) }",
    );
    assert_absent(
        &integrate,
        rel,
        &["since + queue_wait + limit", "deadline = since + limit;"],
    );
    let rel = "crates/spawn-cli/src/integrate/remote.rs";
    let remote = read_normalized(root, rel);
    assert_contains_packed(
        &remote,
        rel,
        "const MAX_QUEUE_WAIT_SECS: u64 = 24 * 60 * 60;\u{1f}fn queue_wait_or(text: Option<&str>, default: Duration) -> Duration { Duration::from_secs(super::parse_pos_u64(text, default.as_secs()).min(MAX_QUEUE_WAIT_SECS)) }\u{1f}fn settlement_refusal(settled: &Result<Settlement, String>) -> Option<String> { match settled { Ok(Settlement::Valid { applied: false }) => { Some(\"its valid run was not applied on the ledger\".to_string()) } Ok(Settlement::Fault(FaultOutcome::NotApplied)) => { Some(\"its fault was not applied on the ledger\".to_string()) } Err(error) => Some(format!(\"settling it failed: {error}\")), _ => None, } }\u{1f}super::deadline_after(since, queue_wait.saturating_add(limit))\u{1f}deadline = super::deadline_after(since, limit);\u{1f}let need = len.checked_add(2).ok_or(\"bad chunk len\")?; if need > raw.len() { return Err(\"truncated chunk\".to_string()); } if &raw[len..need] != b\"\\r\\n\" { return Err(\"bad chunk\".to_string()); } out.extend_from_slice(&raw[..len]); raw = &raw[need..];",
    );
    assert_eq!(
        remote
            .matches("if let Some(refusal) = settlement_refusal(")
            .count(),
        2,
        "both node verdict settlement paths must refuse unapplied settlements"
    );
    assert_contains_packed(
        &remote,
        rel,
        "\"node {node}'s verdict on {job_id} not believed: {refusal}\"\u{1f}\"node {node} on {job_id} not believed: {refusal}\"",
    );
    assert_absent_packed(
        &remote,
        rel,
        "if raw.len() < len + 2 {\u{1f}raw = &raw[len + 2..];",
    );
    let rel = "crates/spawn-cli/src/integrate/remote_unit_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn remote_settlement_not_applied_is_never_believed() {\u{1f}assert!(settlement_refusal(&Ok(Settlement::Valid { applied: false })).is_some());\u{1f}assert!(settlement_refusal(&Ok(Settlement::Fault(FaultOutcome::NotApplied))).is_some());\u{1f}fn chunked_body_and_remote_wait_bounds_reject_overflow() {\u{1f}assert_eq!( queue_wait_or(Some(&huge), Duration::from_secs(30)), Duration::from_secs(MAX_QUEUE_WAIT_SECS) );\u{1f}assert!(super::super::deadline_after(now, Duration::MAX) >= now);",
    );
}
fn assert_follow_up_bounds(root: &Path) {
    let rel = "crates/spawn-cli/src/follow_up_files.rs";
    let follow = read_normalized(root, rel);
    assert_eq!(parse_usize_const(&follow, "MAX_FILES_PER_AGENT", rel), 64);
    assert_eq!(
        parse_const_value(&follow, "MAX_BYTES_PER_AGENT", "u64", rel),
        "2 * 1024 * 1024"
    );
    assert_contains_packed(
        &follow,
        rel,
        "if names.len() > MAX_FILES_PER_AGENT { lines.push(format!( \"follow-up: {}: {} request file(s) over the per-agent limit of {MAX_FILES_PER_AGENT}; the rest stay for a later pass\", log_safe(agent), names.len() - MAX_FILES_PER_AGENT )); names.truncate(MAX_FILES_PER_AGENT); }\u{1f}let mut budget = MAX_BYTES_PER_AGENT;\u{1f}if *budget == 0 { return FileOutcome::Retained(format!( \"the agent's request files exceed {MAX_BYTES_PER_AGENT} bytes; kept for a later pass\" )); }\u{1f}let bytes = match agent_files::read_regular(workspace, path, REQUEST_LIMIT.min(*budget)) {\u{1f}if more || len > *budget { *budget = 0; return FileOutcome::Retained(format!( \"the agent's request files exceed {MAX_BYTES_PER_AGENT} bytes; kept for a later pass\" )); } *budget -= len; bytes",
    );
    assert_absent(
        &follow,
        rel,
        &["read_regular(workspace, path, REQUEST_LIMIT) {"],
    );
    let rel = "crates/spawn-cli/src/follow_up_files_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn collect_bounds_file_count_and_bytes_per_agent() {\u{1f}assert!(joined.contains(\"per-agent limit of 64\"), \"{joined}\");\u{1f}assert_eq!(processed, 64, \"{joined}\");\u{1f}assert_eq!( std::fs::read_dir(root.pane(\"agent_many\")).unwrap().count(), 36 );\u{1f}joined.contains(&format!(\"exceed {MAX_BYTES_PER_AGENT} bytes\"))",
    );
}
// ===========================================================================
// Spec 27: Automations outbound CAS, paid auth spend cap, cancel, cron, scorecard/supervise, coord
// ===========================================================================
fn assert_outbound_cas(root: &Path) {
    let rel = "crates/spawn-core/src/automation/mod.rs";
    let core = read_normalized(root, rel);
    assert_contains_packed(
        &core,
        rel,
        "const MAX_OUTBOUND_ATTEMPTS: u32 = 5;\u{1f}pub const OUTBOUND_SEND_LEASE_MS: i64 = 120_000;\u{1f}Outbound send claimed under an atomic DB fence; outcome not recorded yet. Sending {\u{1f}OutboundState::Sending { idempotency_key, channel, recipient, draft_ref, attempted_at_ms, verify_attempts, } => { if let Some(OutboundVerifyOutcome::ConfirmedDelivered { receipt_id }) = verify_outcome { return OutboundDecision::AlreadyDelivered { receipt_id: receipt_id.clone(), }; } let lease_active = now_ms >= *attempted_at_ms && now_ms .checked_sub(*attempted_at_ms) .is_some_and(|age| age < OUTBOUND_SEND_LEASE_MS); if lease_active { OutboundDecision::SendInFlight { idempotency_key: idempotency_key.clone(), channel: channel.clone(), recipient: recipient.clone(), attempted_at_ms: *attempted_at_ms, } } else { decide_unknown( outbound_auth, (channel, recipient, idempotency_key, draft_ref), verify_attempts.saturating_add(1), verify_outcome, now_ms, ) }\u{1f}Some(OutboundVerifyOutcome::ConfirmedNotDelivered {}) if verify_attempts >= MAX_OUTBOUND_ATTEMPTS => { OutboundDecision::NeedsDecision { reason: format!( \"outbound retry limit reached for {channel}:{recipient} ({idempotency_key})\" ), } }",
    );
    let rel = "crates/spawn-cli/src/automations.rs";
    let auto = read_normalized(root, rel);
    assert_contains_packed(
        &auto,
        rel,
        "let transition = |prev: &OutboundState, next: &OutboundState, note: Option<&str>| { store .update_run_outbound_state(run.id, auto.auth_epoch, auto.generation, prev, next, note) .map_err(|e| e.to_string()) };\u{1f}let verify_probe = match &run.outbound_state { OutboundState::OutcomeUnknown { idempotency_key, channel, recipient, .. } => Some(adapter.verify(channel, recipient, idempotency_key)), _ => None, };\u{1f}let mut decision = decide_outbound_step( &auto.outbound_auth, &auto.delivery_target, &run.outbound_state, verify_probe.as_ref(), now_ms, );\u{1f}if let OutboundDecision::SendInFlight { idempotency_key, channel, recipient, .. } = &decision { let probe = adapter.verify(channel, recipient, idempotency_key); if matches!(probe, OutboundVerifyOutcome::ConfirmedDelivered { .. }) { decision = decide_outbound_step( &auto.outbound_auth, &auto.delivery_target, &run.outbound_state, Some(&probe), now_ms, ); } }\u{1f}let attempts = prior_attempts(&run.outbound_state); let claim = OutboundState::Sending { idempotency_key: idempotency_key.clone(), channel: channel.clone(), recipient: recipient.clone(), draft_ref: draft_ref.clone(), attempted_at_ms: now_ms, verify_attempts: attempts, }; if !transition(&run.outbound_state, &claim, None)? { return Err(\"automation outbound send claim refused\".to_string()); }\u{1f}let (state, note) = send_outcome( adapter.send(&channel, &recipient, &idempotency_key, &draft_ref), &idempotency_key, &channel, &recipient, &draft_ref, attempts, now_ms, ); if !transition(&claim, &state, note.as_deref())? { return Err(\"automation outbound send outcome refused\".to_string()); } return Ok(state);\u{1f}fn prior_attempts(state: &OutboundState) -> u32 { match state { OutboundState::OutcomeUnknown { verify_attempts, .. } | OutboundState::Sending { verify_attempts, .. } => *verify_attempts, _ => 0, } }\u{1f}OutboundDecision::SendInFlight { .. } => (current.clone(), None),\u{1f}OutboundDecision::SendAuthorized { .. } => { unreachable!(\"SendAuthorized is claimed in step_outbound_delivery\") }\u{1f}if !transition(&run.outbound_state, &next_state, decision_note.as_deref())? { return Err(\"automation auth_epoch changed during outbound step\".to_string()); }",
    );
    let claim = offset_of(
        &auto,
        "if !transition(&run.outbound_state, &claim, None)? {",
        "outbound claim fence",
    );
    let send = offset_of(
        &auto,
        "let (state, note) = send_outcome( adapter.send(",
        "adapter send",
    );
    assert!(
        claim < send,
        "atomic Sending claim must precede adapter.send"
    );
    assert_absent_packed(
        &auto,
        rel,
        "fn apply_outbound_decision<A: OutboundChannelAdapter>(\u{1f}match adapter.send(&channel, &recipient, &idempotency_key, &draft_ref) {",
    );
    assert_contains_packed(
        &auto,
        rel,
        "fn build_dispatch_mode( auto: &AutomationRecord, billing: UsageBillingMode, task_brief: &str, ) -> RunDispatchMode {\u{1f}AdmitRunOutcome::Blocked { run_id, block_reason, } => (\"blocked\", Some(run_id), None, Some(block_reason)),",
    );
    assert_absent(
        &auto,
        rel,
        &["fn build_dispatch_mode( store: &PostgresStore,"],
    );
    let rel = "crates/spawn-postgres/src/automations.rs";
    let pg = read_normalized(root, rel);
    assert_contains_packed(
        &pg,
        rel,
        "pub fn update_run_outbound_state( &self, run_id: i64, expected_auth_epoch: i64, expected_generation: i64, expected_prev: &OutboundState, outbound_state: &OutboundState, decision_needed: Option<&str>, ) -> Result<bool, StoreError> {\u{1f}\"select state = 'active' and generation = $2 and auth_epoch = $3 from spawn_automations where id = $1 for update\"\u{1f}let prev_json = serde_json::to_value(expected_prev).map_err(corrupt)?;\u{1f}set outbound_state = $2, decision_needed = $3\u{1f}where id = $1 and status = 'completed' and outbound_state = $4\u{1f}Ok(Some(changed == 1))",
    );
    let fence = offset_of(
        &pg,
        "select state = 'active' and generation = $2 and auth_epoch = $3",
        "active/generation/epoch fence",
    );
    let prev_json = offset_of(
        &pg,
        "let prev_json = serde_json::to_value(expected_prev)",
        "prev json",
    );
    let update = offset_of(
        &pg,
        "where id = $1 and status = 'completed' and outbound_state = $4",
        "exact prev CAS",
    );
    assert!(
        fence < prev_json && prev_json < update,
        "outbound CAS must fence active state, generation, epoch, and exact previous state"
    );
    let rel = "crates/spawn-cli/src/automations/tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn outbound_delivery_claim_prevents_duplicate_send_and_pause_race() {\u{1f}assert!(step_outbound_delivery(&store, &auto, &run, &mut duplicate, t0 + 3).is_err()); assert_eq!(duplicate.sends, 0);\u{1f}assert!(matches!( second, OutboundState::OutcomeUnknown { verify_attempts: 2, .. } ));\u{1f}assert_eq!(paused[\"auth_epoch\"].as_i64(), Some(2));\u{1f}fn outbound_fresh_sending_claim_rejects_concurrent_reclaim() {\u{1f}assert_eq!(waited, sending); assert_eq!(concurrent.sends, 0);\u{1f}fn outbound_expired_sending_lease_recovers_with_incremented_attempt() {\u{1f}claimed_at + OUTBOUND_SEND_LEASE_MS,",
    );
    let rel = "crates/spawn-core/src/automation/schedule_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn outbound_retry_limit_requires_decision_after_preserved_attempts() {\u{1f}verify_attempts: MAX_OUTBOUND_ATTEMPTS,",
    );
}
fn assert_paid_auth_spend(root: &Path) {
    let rel = "crates/spawn-core/src/automation/mod.rs";
    let core = read_normalized(root, rel);
    assert_contains_packed(
        &core,
        rel,
        "if let PaidUsageAuth::Authorized { max_usd_micros, expires_at_ms, .. } = paid_auth { if expires_at_ms.is_some_and(|exp| now_ms >= exp) { return deny( \"paid_auth_expired\", \"paid usage authorization has expired\".into(), ); } let estimated = match billing { UsageBillingMode::Subscription => 0, UsageBillingMode::Paid { estimated_usd_micros, } => estimated_usd_micros.max(0), }; let projected = spent_usd_micros.saturating_add(estimated); if spent_usd_micros >= *max_usd_micros || projected > *max_usd_micros { return deny( \"paid_cap_exceeded\", format!(\"projected spend {projected} exceeds cap {max_usd_micros}\"), ); } } else if matches!(billing, UsageBillingMode::Paid { .. }) { return deny( \"paid_usage_not_authorized\", \"automation is restricted to subscription_only; paid usage is not authorized\".into(), ); } BoundaryVerdict::Allowed {}",
    );
    let rel = "crates/spawn-postgres/src/automations.rs";
    let pg = read_normalized(root, rel);
    assert_contains_packed(
        &pg,
        rel,
        "let sql = \"select state, generation, auth_epoch, trigger_kind, project_boundary, paid_auth from spawn_automations where id = $1 for update\";\u{1f}let spent = refresh_automation_spend(&mut tx, req.automation_id)?;\u{1f}let verdict = boundary.map_or_else( || BoundaryVerdict::Denied { code: \"mission_missing\".into(), reason: format!(\"mission {mid} missing\"), }, |snapshot| { evaluate_boundary_and_paid_auth( &AutomationState::Active {}, &snapshot, &paid_auth, spent, billing, req.now_ms, ) }, );\u{1f}if let Some(block_reason) = blocked { return Ok(AdmitRunOutcome::Blocked { run_id, block_reason, }); }\u{1f}const REFRESH_SPEND: &str = \"with ledger as (select r.id, r.cost_usd_micros as old_cost, coalesce(round(sum(c.usd) * 1000000), 0)::bigint as ledger_cost from spawn_automation_runs r left join spawn_cost_messages c on c.task_id = r.task_id where r.automation_id = $1 and r.task_id is not null and r.status in ('completed', 'failed', 'cancelled') group by r.id)\u{1f}set cost_usd_micros = l.ledger_cost\u{1f}set spent_usd_micros = greatest(a.spent_usd_micros + delta.d, 0)\u{1f}fn refresh_automation_spend( tx: &mut postgres::Transaction<'_>, automation_id: i64, ) -> Result<i64, StoreError> {",
    );
    let lock = offset_of(
        &pg,
        "project_boundary, paid_auth from spawn_automations where id = $1 for update",
        "admission row lock",
    );
    let refresh = offset_of(
        &pg,
        "let spent = refresh_automation_spend(&mut tx, req.automation_id)?;",
        "refresh spend",
    );
    let verdict = offset_of(
        &pg,
        "evaluate_boundary_and_paid_auth( &AutomationState::Active {},",
        "boundary verdict",
    );
    assert!(
        lock < refresh && refresh < verdict,
        "admission must lock FOR UPDATE then refresh spend before evaluation"
    );
    assert_contains(
        &pg,
        rel,
        &[
            "let spent = refresh_automation_spend(&mut tx, req.automation_id)?;",
            "refresh_automation_spend(tx, automation_id)?;",
        ],
    );
    let rel = "crates/spawn-postgres/tests/automations_redteam.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn automation_live_paid_auth_enforces_expiry_and_cap_on_subscription_triggers() {\u{1f}assert!(block_reason.contains(\"paid_auth_expired\"), \"{block_reason}\");\u{1f}assert!(block_reason.contains(\"paid_cap_exceeded\"), \"{block_reason}\");\u{1f}assert_eq!(run.status, RunStatus::Blocked);\u{1f}fn automation_refreshes_late_cost_rows_at_admission_and_completion() {\u{1f}assert_eq!(spent_usd(&store, mission_id), 231_000);",
    );
    let rel = "crates/spawn-core/src/automation/schedule_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn paid_auth_expiry_and_cap_apply_even_to_subscription_triggers() {\u{1f}max_usd_micros: 100_000, grant_id: \"g\".into(), expires_at_ms: Some(1_000),\u{1f}BoundaryVerdict::Denied { ref code, .. } if code == \"paid_auth_expired\"",
    );
}
#[rustfmt::skip]
fn assert_automation_lock_tx_contract(pg: &str) {
    let lock_def = offset_of(pg, "const LOCK_AUTO_TX: &str = ", "lock auto tx");
    let lock_end = offset_of(&pg[lock_def..], "\"; fn lock_mission_tx", "lock auto tx end") + lock_def;
    let lock_tx = &pg[lock_def..lock_end];
    assert!(lock_tx.contains("spawn_lock_migrate_shared()"), "LOCK_AUTO_TX must take shared L0 migration lock");
    assert!(lock_tx.contains("pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()))"), "LOCK_AUTO_TX must take shared TOPO lock 1399957405");
    let stop = offset_of(pg, "pub fn stop_automation_guardrail(", "stop guardrail");
    assert_in_order(&pg[stop..], &["select pg_try_advisory_xact_lock(1399957337)", "tx.batch_execute(LOCK_AUTO_TX)", "Self::lock_auto_mission(&mut tx, automation_id)?", "cancel_inflight_runs(&mut tx, automation_id, &safe_reason, now_ms, landing_free)?;"]);
    let admit = offset_of(pg, "pub fn admit_automation_run(", "admit automation run");
    assert_in_order(&pg[admit..], &["tx.batch_execute(LOCK_AUTO_TX)", "Self::lock_auto_mission(&mut tx, req.automation_id)?"]);
}
fn assert_cancel_gated_landing(root: &Path) {
    let rel = "crates/spawn-postgres/sql/automations.sql";
    let sql = read_normalized(root, rel);
    assert!(
        sql.matches("auth_epoch = auth_epoch + 1").count() >= 4,
        "pause, cancel, revoke, and stop paths must bump auth_epoch"
    );
    assert_contains_packed(
        &sql,
        rel,
        "update spawn_automations set state = 'paused', state_reason = v_reason, generation = generation + 1, auth_epoch = auth_epoch + 1, updated_at_ms = v_now\u{1f}update spawn_automations set state = 'cancelled', state_reason = v_reason, generation = generation + 1, auth_epoch = auth_epoch + 1, next_due_ms = null, updated_at_ms = v_now\u{1f}if p_op in ('pause', 'cancel', 'revoke_auth') then v_landing_free := pg_try_advisory_xact_lock(1399957337); end if; perform spawn_lock_migrate_shared();\u{1f}set status = 'cancelled', block_reason = v_reason, finished_at_ms = v_now, cost_usd_micros = 0\u{1f}select k.id, k.state into v_task_id, v_task_state from mission_tasks k join mission_missions m on m.id = k.mission_id where k.id = v_run.task_id and not exists (select 1 from spawn_remote_return_locks l where l.task_id = k.id) and (k.state in ('assigned', 'delivered', 'reported', 'revise') or (k.state = 'accepted' and m.gate is not null) or (k.state = 'landing' and v_landing_free));\u{1f}'from_landing', case when v_task_state = 'landing' then true end, 'reason', case when v_task_state = 'landing' then v_reason end)));",
    );
    assert_in_order(
        &sql,
        &[
            "v_landing_free := pg_try_advisory_xact_lock(1399957337);",
            "perform spawn_lock_migrate_shared();",
            "select * into v_auto from spawn_automations where id = v_id for update;",
            "for v_run in select * from spawn_automation_runs",
        ],
    );
    let rel = "crates/spawn-postgres/src/automations.rs";
    let pg = read_normalized(root, rel);
    assert_contains_packed(
        &pg,
        rel,
        "update spawn_automations set state = 'stopped', state_reason = $2, generation = generation + 1, auth_epoch = auth_epoch + 1, next_due_ms = null, updated_at_ms = $3 where id = $1 and state = 'active' and generation = $4\u{1f}fn cancel_inflight_runs( tx: &mut postgres::Transaction<'_>, automation_id: i64, reason: &str, now_ms: i64, landing_free: bool, ) -> Result<(), StoreError> { let rows = tx .query(\u{1f}set status = 'cancelled', block_reason = $2, finished_at_ms = $3,\u{1f}cost_usd_micros = 0\u{1f}or (k.state = 'accepted' and m.gate is not null) or (k.state = 'landing' and $2))\", &[&tid, &landing_free], )\u{1f}if state == \"landing\" { rec[\"from_landing\"] = json!(true); rec[\"reason\"] = json!(reason); }",
    );
    assert_automation_lock_tx_contract(&pg);
    let rel = "crates/spawn-postgres/tests/automations_redteam.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn automation_cancel_ops_clear_gated_accepted_and_landing_tasks() {\u{1f}assert_eq!(task_state(&mut db, pause_task), \"cancelled\");\u{1f}assert_eq!( ( cancelled[\"auth_epoch\"].as_i64(), cancelled[\"cancelled_tasks\"].as_i64() ), (Some(2), Some(1)) );\u{1f}assert_eq!(task_state(&mut db, landing_task), \"cancelled\");\u{1f}assert!(from_landing);\u{1f}fn automation_cancelled_run_does_not_subtract_uncounted_estimate_from_spent() {\u{1f}(cancelled.status, cancelled.cost_usd_micros), (RunStatus::Cancelled, 1)\u{1f}fn automation_guardrail_cancel_resets_uncounted_estimate() {\u{1f}assert_eq!((run.status, run.cost_usd_micros), (RunStatus::Cancelled, 1));",
    );
}
fn assert_cron_bounds(root: &Path) {
    let rel = "crates/spawn-core/src/automation/schedule.rs";
    let schedule = read_normalized(root, rel);
    assert_eq!(
        parse_const_value(&schedule, "SMALL_CRON_WINDOW_MS", "i64", rel),
        "17 * 3_600_000"
    );
    assert_contains_packed(
        &schedule,
        rel,
        "if now_ms.saturating_sub(watermark_ms) <= SMALL_CRON_WINDOW_MS { let due = expr.slots_in_window(tz, watermark_ms, now_ms); return apply_misfire( due, watermark_ms, now_ms, misfire, on_time_grace_ms, next_due_ms, ); }\u{1f}let mut latest = None; for bits in 0..=17 { let span = 3_600_000_i64.saturating_mul(1_i64 << bits); let mut window = expr.slots_in_window(tz, now_ms.saturating_sub(span), now_ms); if let Some(slot) = window.pop() { latest = Some(slot); break; } }\u{1f}let start_local = tz.utc_ms_to_local(after_ms.saturating_sub(86_400 * MS_PER_SEC)); let start_day = days_from_civil(start_local.year, start_local.month, start_local.day); for offset in 0..=(366 * 8) {",
    );
    assert_absent(
        &schedule,
        rel,
        &[
            "on_time_grace_ms, expr.next_after(tz, now_ms),",
            "after_ms - 86_400",
        ],
    );
    let rel = "crates/spawn-core/src/automation/tz.rs";
    let tz = read_normalized(root, rel);
    assert_contains_packed(
        &tz,
        rel,
        "(\"Pacific/Auckland\", \"NZST-12NZDT,M9.5.0,M4.1.0/3\"),\u{1f}let probes = [ self.offset_at_utc(local_secs - 15 * 3600), self.offset_at_utc(local_secs), self.offset_at_utc(local_secs + 15 * 3600), ];",
    );
    assert_absent(
        &tz,
        rel,
        &[
            "self.offset_at_utc(local_secs - 43_200),",
            "self.offset_at_utc(local_secs + 43_200),",
        ],
    );
    let rel = "crates/spawn-core/src/automation/schedule_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn evaluate_cron_multi_year_gap_is_bounded_and_fast() {\u{1f}assert!( started.elapsed() < std::time::Duration::from_secs(2), \"multi-year gap took {:?}\", started.elapsed() );\u{1f}assert!(skip.skipped_slots.len() <= 1024);\u{1f}assert_eq!(catch_up.to_fire[0].fire_ms, utc_ms(2026, 12, 28, 12, 0));\u{1f}fn next_after_handles_min_timestamp_without_overflow() {\u{1f}assert!(cron.next_after(&tz, i64::MIN).is_some());",
    );
    let rel = "crates/spawn-core/src/automation/tz_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn resolve_local_detects_fall_overlap_beyond_utc_plus_12() {\u{1f}let tz = TimeZoneSpec::resolve(\"Pacific/Auckland\", None).expect(\"Auckland\");\u{1f}assert_eq!(second_epoch_ms - first_epoch_ms, 3_600_000);",
    );
}
fn assert_scorecard_supervise(root: &Path) {
    let rel = "crates/spawn-cli/src/scorecard/fleet.rs";
    let fleet = read_normalized(root, rel);
    assert_contains_packed(
        &fleet,
        rel,
        "let interventions: i64 = counts[\"interventions\"].as_object().map_or(0, |m| { m.values().fold(0_i64, |a, v| a.saturating_add(count(v))) });\u{1f}let landings = count(&outcomes[\"landed\"]).saturating_add(count(&outcomes[\"accepted\"]));\u{1f}\"landed_per_day\": milli(landings.saturating_mul(DAY_MS), window.until.saturating_sub(window.since)),\u{1f}let span_ms = span.until.saturating_sub(span.since).max(0);\u{1f}let idle_ms = span_ms.saturating_sub(busy_ms);\u{1f}&& idle_ms.saturating_mul(2) > span_ms.saturating_sub(paused_ms),",
    );
    let rel = "crates/spawn-cli/src/scorecard/measure.rs";
    let measure = read_normalized(root, rel);
    assert_contains_packed(
        &measure,
        rel,
        "fn gate_ms(&self) -> i64 { self.gate_runs .iter() .fold(0_i64, |a, &ms| a.saturating_add(ms)) }\u{1f}total = total.saturating_add(c.saturating_sub(o));\u{1f}total.saturating_add(cur.map_or(0, |(o, c)| c.saturating_sub(o)))",
    );
    assert_eq!(
        measure
            .matches(".fold(0, |a, (k, _)| a.saturating_add(c.count(*k)))")
            .count(),
        2,
        "both scorecard dimension totals must saturate"
    );
    let rel = "crates/spawn-cli/src/scorecard/history.rs";
    let history = read_normalized(root, rel);
    assert_contains_packed(
        &history,
        rel,
        "lead_ms: at.saturating_sub(self.lead_start(t)).max(0),\u{1f}l.report_to_live_ms = Some(l.at.saturating_sub(reported).max(0));\u{1f}l.report_to_live_ms = deploys .get(first) .map(|d| d.saturating_sub(reported).max(0));",
    );
    let rel = "crates/spawn-cli/src/scorecard/interventions.rs";
    let interventions = read_normalized(root, rel);
    assert_contains_packed(
        &interventions,
        rel,
        "*entry = json!(entry.as_i64().unwrap_or(0).saturating_add(1));\u{1f}retries = retries.saturating_add( item[\"attempts\"] .as_i64() .unwrap_or(1) .saturating_sub(1) .max(0), );",
    );
    let rel = "crates/spawn-cli/src/scorecard/ab.rs";
    let ab = read_normalized(root, rel);
    assert_contains_packed(
        &ab,
        rel,
        "fn r4(v: f64) -> f64 { let scaled = v * 10_000.0; if scaled.is_finite() { scaled.round() / 10_000.0 } else { v } }\u{1f}chain = (chain * s).min(f64::MAX / 10_000.0);",
    );
    assert_absent(&ab, rel, &["chain *= s;"]);
    let rel = "crates/spawn-cli/src/supervise.rs";
    let supervise = read_normalized(root, rel);
    assert_contains_packed(
        &supervise,
        rel,
        "pub(crate) fn cluster_capacity(store: &PostgresStore) -> String { let now = store .now_ms() .unwrap_or_else(|_| spawn_core::time::Clock::now(&spawn_core::time::SystemClock).0);\u{1f}let now = store.now_ms().map_err(|e| err(&e))?;\u{1f}pub(crate) fn keep_residents(store: &PostgresStore) -> Result<(Vec<String>, Option<i64>), String> { let (mut lines, mut due, mut errors) = (Vec::new(), None::<i64>, Vec::new());\u{1f}match revive(store, &agent, &session, resume, start) { Ok((line, next)) => { lines.extend(line); due = next.map_or(due, |n| Some(due.map_or(n, |k| k.min(n)))); } Err(error) => errors.push(format!(\"resident {session}: {error}\")), }\u{1f}if errors.is_empty() { Ok((lines, due)) } else { Err(errors.join(\"; \")) }",
    );
    let rel = "crates/spawn-cli/src/scorecard/tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn scorecard_clamps_negative_durations_and_saturates_arithmetic() {\u{1f}let lead = history.landings.iter().find(|l| l.task == 1).unwrap(); assert_eq!(lead.lead_ms, 0);\u{1f}assert_eq!(live.report_to_live_ms, Some(0));\u{1f}assert_eq!(dims[\"gate_time\"][\"total_ms\"], json!(i64::MAX));\u{1f}assert_eq!(fleet[\"interventions\"][\"total\"], json!(i64::MAX));\u{1f}assert_eq!(iv[\"retries\"], json!(i64::MAX));",
    );
    let rel = "crates/spawn-cli/src/automations/tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn keep_residents_records_errors_and_continues_with_remaining_residents() {\u{1f}let error = crate::supervise::keep_residents(&store).expect_err(\"bad resident is recorded\"); assert!(error.contains(\"not-a-session\"), \"{error}\");\u{1f}\"remaining resident must still be revived after an earlier resident error: {error}\"",
    );
}
fn assert_coord_preflight(root: &Path) {
    let rel = "crates/spawn-cli/src/coord_cli/preflight.rs";
    let preflight = read_normalized(root, rel);
    assert_contains_packed(
        &preflight,
        rel,
        "if matches!(git_base.as_deref(), Some(base) if base.starts_with('-')) { return Err(format!( \"--git-base must not start with '-'\\n{PREFLIGHT_USAGE}\" )); }\u{1f}pub(super) fn parse_porcelain_z(bytes: &[u8]) -> Result<Vec<String>, String> {\u{1f}if token.len() < 4 || token[2] != b' ' { return Err(\"git status returned a malformed porcelain entry\".to_string()); }\u{1f}let path = std::str::from_utf8(&token[3..]) .map_err(|_| \"git status returned a path that is not UTF-8\".to_string())?;\u{1f}if base.starts_with('-') { return Err(format!(\"git base {base:?} must not start with '-'\")); }\u{1f}\"diff\", \"--no-ext-diff\", \"--name-only\", \"-z\", \"--diff-filter=ACMR\", \"--end-of-options\", &spec,\u{1f}fn git_capture(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> { super::git_capture_bounded(Some(root), args, MAX_REGISTRY_BYTES) }\u{1f}std::str::from_utf8(path) .map_err(|_| \"git diff returned a path that is not UTF-8\".to_string())? .to_owned(),\u{1f}let path = RepoPath::new(&candidate) .map_err(|error| format!(\"changed path {candidate:?}: {error}\"))?;",
    );
    let rel = "crates/spawn-cli/src/coord_cli/mod.rs";
    let coord = read_normalized(root, rel);
    assert_contains_packed(
        &coord,
        rel,
        "repin_held_contract(&cas, task, &held.contract)?;\u{1f}fn repin_held_contract( cas: &ContextCas, task: i64, contract: &spawn_core::coord::TaskContract, ) -> Result<(), String> { let bundle_digest = contract.context.bundle; let mut pinned = vec![cas.put(contract)?, bundle_digest];\u{1f}let bundle = ContextBundle::decode(&bytes).map_err(|e| format!(\"bundle {bundle_digest}: {e}\"))?; pinned.extend(bundle.facts.iter().chain(&bundle.decisions).copied()); cas.pin_task(task, &pinned)\u{1f}let written_back = cas.is_some_and(|cas| cas.put_bytes(&bytes).is_ok_and(|put| put == *digest));\u{1f}\"-c\", \"core.fsmonitor=false\", \"-c\", \"core.hooksPath=/dev/null\", \"-c\", \"core.attributesFile=/dev/null\"",
    );
    let rel = "crates/spawn-cli/src/coord_cli/tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn context_show_writeback_is_best_effort_on_unwritable_cas() {\u{1f}Found::Log { written_back: false }\u{1f}expect(\"verified bytes still returned\");\u{1f}fn task_contract_repin_pins_bundle_fact_and_decision_digests() {\u{1f}super::repin_held_contract(&cas, 77, &contract).expect(\"repin\");\u{1f}assert!(pinned.contains(&digest_of(&digest)), \"{digest} not pinned\");\u{1f}fn preflight_rejects_git_base_injection_and_fails_closed_on_bad_paths() {\u{1f}assert!(parse_args(&injection).is_err());\u{1f}assert!(discover_changed_paths(Path::new(\".\"), Some(\"-evil\")).is_err());\u{1f}assert!(parse_porcelain_z(b\"short\\0\").is_err());\u{1f}let non_utf8 = parse_porcelain_z(b\"?? bad\\xff\\0\").expect_err(\"non utf8\");\u{1f}assert!(non_utf8.contains(\"UTF-8\"), \"{non_utf8}\");",
    );
}
#[test]
fn automations_outbound_cas_claim_and_retry_limit_contract() {
    assert_outbound_cas(&repo_root());
}
#[test]
fn automations_paid_auth_spend_refresh_contract() {
    assert_paid_auth_spend(&repo_root());
}
#[test]
fn automations_cancel_gated_and_landing_contract() {
    assert_cancel_gated_landing(&repo_root());
}
#[test]
fn automations_cron_gap_and_tz_bounds_contract() {
    assert_cron_bounds(&repo_root());
}
#[test]
fn automations_scorecard_supervise_hardening_contract() {
    assert_scorecard_supervise(&repo_root());
}
#[test]
fn coord_preflight_and_contract_repin_contract() {
    assert_coord_preflight(&repo_root());
}
#[test]
fn automations_outbound_cas_claim_refusal_contract() {
    let root = repo_root();
    assert_outbound_cas(&root);
    let rel = "crates/spawn-cli/src/automations.rs";
    let auto = read_normalized(&root, rel);
    assert_absent_packed(
        &auto,
        rel,
        "update_run_outbound_state(run.id, auto.auth_epoch, &next_state, decision_note.as_deref())\u{1f}fn apply_outbound_decision<A: OutboundChannelAdapter>(\u{1f}match adapter.send(&channel, &recipient, &idempotency_key, &draft_ref) {",
    );
    assert_contains_packed(
        &auto,
        rel,
        "if !transition(&run.outbound_state, &claim, None)? { return Err(\"automation outbound send claim refused\".to_string()); }\u{1f}if !transition(&claim, &state, note.as_deref())? { return Err(\"automation outbound send outcome refused\".to_string()); }",
    );
}
#[test]
fn automations_paid_auth_subscription_refusal_contract() {
    let root = repo_root();
    assert_paid_auth_spend(&root);
    let rel = "crates/spawn-core/src/automation/mod.rs";
    let core = read_normalized(&root, rel);
    assert_absent(
        &core,
        rel,
        &["UsageBillingMode::Subscription => BoundaryVerdict::Allowed {},"],
    );
    assert_contains(
        &core,
        rel,
        &["if spent_usd_micros >= *max_usd_micros || projected > *max_usd_micros {"],
    );
    let rel = "crates/spawn-postgres/src/automations.rs";
    let pg = read_normalized(&root, rel);
    assert_absent(&pg, rel, &["pub fn mission_boundary_snapshot("]);
    assert_contains(
        &pg,
        rel,
        &["let spent = refresh_automation_spend(&mut tx, req.automation_id)?;"],
    );
}
#[test]
fn automations_cancel_gated_landing_refusal_contract() {
    let root = repo_root();
    assert_cancel_gated_landing(&root);
    let rel = "crates/spawn-postgres/sql/automations.sql";
    let sql = read_normalized(&root, rel);
    assert_absent_packed(
        &sql,
        rel,
        "select k.id into v_task_id from mission_tasks k where k.id = v_run.task_id and k.state in ('assigned', 'delivered', 'reported', 'revise') and not exists (select 1 from spawn_remote_return_locks l where l.task_id = k.id);\u{1f}where k.id = v_run.task_id and k.state in ('assigned', 'delivered', 'reported', 'revise') and not exists\u{1f}perform spawn_control_record(jsonb_build_object( 'type', 'task.cancelled', 'id', v_task_id,",
    );
    assert_contains_packed(
        &sql,
        rel,
        "or (k.state = 'accepted' and m.gate is not null) or (k.state = 'landing' and v_landing_free));\u{1f}'from_landing', case when v_task_state = 'landing' then true end, 'reason', case when v_task_state = 'landing' then v_reason end",
    );
    let rel = "crates/spawn-postgres/src/automations.rs";
    let pg = read_normalized(&root, rel);
    assert_absent_packed(
        &pg,
        rel,
        "select exists( select 1 from mission_tasks k where k.id = $1\u{1f}fn cancel_inflight_runs( tx: &mut postgres::Transaction<'_>, automation_id: i64, reason: &str, now_ms: i64, ) -> Result<(), StoreError> {",
    );
    assert_contains_packed(
        &pg,
        rel,
        "or (k.state = 'accepted' and m.gate is not null) or (k.state = 'landing' and $2))\u{1f}rec[\"from_landing\"] = json!(true); rec[\"reason\"] = json!(reason);\u{1f}fn cancel_inflight_runs( tx: &mut postgres::Transaction<'_>, automation_id: i64, reason: &str, now_ms: i64, landing_free: bool, ) -> Result<(), StoreError> {",
    );
    let cancel_start = offset_of(&pg, "fn cancel_inflight_runs(", "cancel fn");
    let next_fn = offset_of(
        &pg[cancel_start..],
        "fn decode_automation_row(",
        "cancel end",
    );
    assert!(
        !pg[cancel_start..cancel_start + next_fn].contains("pg_try_advisory_xact_lock"),
        "cancel_inflight_runs must receive landing_free from the outer L1 lock, not re-acquire it"
    );
}
#[test]
fn automations_cron_gap_and_tz_refusal_contract() {
    let root = repo_root();
    assert_cron_bounds(&root);
    let rel = "crates/spawn-core/src/automation/schedule.rs";
    let schedule = read_normalized(&root, rel);
    assert_contains(
        &schedule,
        rel,
        &[
            "for bits in 0..=17 {",
            "let span = 3_600_000_i64.saturating_mul(1_i64 << bits);",
            "saturating_sub(86_400 * MS_PER_SEC)",
        ],
    );
    assert_absent(
        &schedule,
        rel,
        &[
            "let start_local = tz.utc_ms_to_local(after_ms - 86_400 * MS_PER_SEC);",
            "on_time_grace_ms, expr.next_after(tz, now_ms),",
        ],
    );
    let rel = "crates/spawn-core/src/automation/tz.rs";
    let tz = read_normalized(&root, rel);
    assert_contains(&tz, rel, &["self.offset_at_utc(local_secs - 15 * 3600),"]);
    assert_absent(&tz, rel, &["self.offset_at_utc(local_secs - 43_200),"]);
}
#[test]
fn automations_scorecard_supervise_refusal_contract() {
    let root = repo_root();
    assert_scorecard_supervise(&root);
    let rel = "crates/spawn-cli/src/scorecard/measure.rs";
    let measure = read_normalized(&root, rel);
    assert_absent(
        &measure,
        rel,
        &["self.gate_runs.iter().sum()", "total += c - o;"],
    );
    let rel = "crates/spawn-cli/src/scorecard/fleet.rs";
    let fleet = read_normalized(&root, rel);
    assert_absent_packed(
        &fleet,
        rel,
        "let idle_ms = span_ms - busy_ms;\u{1f}idle_ms * 2 > span_ms - paused_ms",
    );
    let rel = "crates/spawn-cli/src/supervise.rs";
    let supervise = read_normalized(&root, rel);
    assert_absent(
        &supervise,
        rel,
        &["let now = spawn_core::time::Clock::now(&spawn_core::time::SystemClock).0;"],
    );
    assert_contains_packed(
        &supervise,
        rel,
        "let now = store.now_ms().map_err(|e| err(&e))?;\u{1f}Err(error) => errors.push(format!(\"resident {session}: {error}\")),",
    );
    let rel = "crates/spawn-cli/src/scorecard/ab.rs";
    let ab = read_normalized(&root, rel);
    assert_absent(&ab, rel, &["chain *= s;"]);
    assert_contains(&ab, rel, &["chain = (chain * s).min(f64::MAX / 10_000.0);"]);
}
#[test]
fn coord_preflight_injection_refusal_contract() {
    let root = repo_root();
    assert_coord_preflight(&root);
    let rel = "crates/spawn-cli/src/coord_cli/preflight.rs";
    let preflight = read_normalized(&root, rel);
    assert_absent_packed(
        &preflight,
        rel,
        "fn parse_porcelain_z(bytes: &[u8]) -> Vec<String> {\u{1f}filter_map(|p| std::str::from_utf8(p).ok().map(str::to_owned))\u{1f}let Ok(path) = RepoPath::new(&candidate) else { continue; };",
    );
    assert_contains_packed(
        &preflight,
        rel,
        "\"--end-of-options\", &spec,\u{1f}return Err(format!(\"git base {base:?} must not start with '-'\"));",
    );
    let rel = "crates/spawn-cli/src/coord_cli/mod.rs";
    let coord = read_normalized(&root, rel);
    assert_absent_packed(
        &coord,
        rel,
        "let mut pinned = vec![cas.put(&held.contract)?, held.contract.context.bundle];\u{1f}let written_back = match cas { Some(cas) => cas.put_bytes(&bytes)? == *digest, None => false, };",
    );
    assert_contains(
        &coord,
        rel,
        &["pinned.extend(bundle.facts.iter().chain(&bundle.decisions).copied());"],
    );
}
// ===========================================================================
// Spec 28: Push SSRF/curl args, raw archive containment, UTF-8 boundaries, device auth, dataset
// ===========================================================================
fn assert_push_ssrf(root: &Path) {
    let rel = "crates/spawn-cli/src/serve/push.rs";
    let push = read_normalized(root, rel);
    assert_eq!(parse_usize_const(&push, "MAX_ENDPOINT_LEN", rel), 2048);
    assert_eq!(parse_usize_const(&push, "MAX_P256DH_LEN", rel), 256);
    assert_eq!(parse_usize_const(&push, "MAX_AUTH_LEN", rel), 128);
    assert_contains_packed(
        &push,
        rel,
        "fn blocked_ipv4(ip: core::net::Ipv4Addr) -> bool { let [a, b, c, d] = ip.octets(); matches!(a, 0 | 10 | 127) || (a == 100 && (64..=127).contains(&b)) || (a == 169 && b == 254) || (a == 172 && (16..=31).contains(&b)) || (a == 192 && b == 0 && c == 0) || (a == 192 && b == 168) || (a == 192 && b == 88 && c == 99) || (a == 198 && matches!(b, 18 | 19)) || [168, 63, 129, 16] == [a, b, c, d] || a >= 224 }\u{1f}fn blocked_ipv6(ip: core::net::Ipv6Addr) -> bool { let s = ip.segments(); (ip.is_loopback() || ip.is_unspecified() || ip.is_unique_local() || ip.is_unicast_link_local() || ip.is_multicast()) || (s[0] & 0xffc0) == 0xfec0 || s[0] == 0x2002 || (s[0] == 0x2001 && s[1] == 0) || (s[0] == 0x64 && s[1] == 0xff9b && (s[2] == 1 || s[2..6].iter().all(|&x| x == 0))) || s[..6].iter().all(|&x| x == 0) || (s[..5].iter().all(|&x| x == 0) && s[5] == 0xffff) || (s[..4].iter().all(|&x| x == 0) && s[4] == 0xffff && s[5] == 0) }\u{1f}pub(crate) fn blocked_ip(ip: core::net::IpAddr) -> bool { match ip { core::net::IpAddr::V4(v4) => blocked_ipv4(v4), core::net::IpAddr::V6(v6) => blocked_ipv6(v6), } }\u{1f}fn blocked_host(host: &str) -> bool { let h = host.trim_end_matches('.').to_ascii_lowercase(); let is_local = |s: &str| h == s || h.ends_with(&format!(\".{s}\")); if is_local(\"localhost\") || is_local(\"local\") { return true; } if let Ok(v6) = h.parse::<core::net::Ipv6Addr>() { return blocked_ipv6(v6); } if let Ok(v4) = h.parse::<core::net::Ipv4Addr>() { return blocked_ipv4(v4); } let odd = |l: &str| !l.is_empty() && (l.bytes().all(|b| b.is_ascii_digit()) || l.starts_with(\"0x\")); h.split('.').all(odd) }",
    );
    assert_contains_packed(
        &push,
        rel,
        "fn endpoint_authority(endpoint: &str) -> Result<(&str, u16), String> { let bad = || \"invalid push endpoint\".to_owned(); if endpoint.is_empty() || endpoint.len() > MAX_ENDPOINT_LEN || !endpoint.starts_with(\"https://\") || endpoint.starts_with('-') || !endpoint .chars() .all(|c| !c.is_control() && !c.is_whitespace()) || endpoint.contains(['@', '#', '\\\\']) { return Err(bad()); }\u{1f}let auth = endpoint[8..].split(['/', '?']).next().unwrap_or(\"\");\u{1f}let port = match port { Some(p) if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) => return Err(bad()), Some(p) => p.parse::<u16>().map_err(|_| bad())?, None => 443, };\u{1f}if host.is_empty() || (!bracketed && host.contains(':')) || !host .bytes() .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':')) || blocked_host(host) { return Err(bad()); } Ok((host, port)) }\u{1f}pub(crate) fn endpoint_host_port(endpoint: &str) -> Result<(String, u16), String> { endpoint_authority(endpoint).map(|(host, port)| (host.to_owned(), port)) }\u{1f}pub(crate) fn validate_endpoint(endpoint: &str) -> Result<(), String> { endpoint_authority(endpoint).map(|_| ()) }",
    );
    assert_contains_packed(
        &push,
        rel,
        "pub(crate) fn validate_push_keys(p256dh: &str, auth: &str) -> Result<(), String> { let ok = |s: &str, max: usize| { (8..=max).contains(&s.len()) && s.bytes() .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') }; if ok(p256dh, MAX_P256DH_LEN) && ok(auth, MAX_AUTH_LEN) { Ok(()) } else { Err(\"push keys must be base64url and within length limits\".to_owned()) } }",
    );
    let validate = offset_of(
        &push,
        "validate_endpoint(endpoint).map_err(|e| (400, e))?;",
        "subscribe endpoint validation",
    );
    let human = offset_of(&push[validate..], "human_write(", "subscribe human_write");
    assert!(
        human > 0,
        "subscribe must validate endpoint and keys before writing"
    );
    let rel = "crates/spawn-cli/src/serve/push_transport.rs";
    let transport = read_normalized(root, rel);
    assert_contains_packed(
        &transport,
        rel,
        "fn origin_of(endpoint: &str) -> Result<String, String> { validate_endpoint(endpoint)?; let host = endpoint .strip_prefix(\"https://\") .and_then(|rest| rest.split(['/', '?']).next()) .filter(|h| !h.is_empty()) .ok_or_else(|| \"push endpoint has no https origin\".to_owned())?; Ok(format!(\"https://{host}\")) }\u{1f}fn resolve_arg(host: &str, port: u16, ip: core::net::IpAddr) -> String { let host = if host.contains(':') && !host.starts_with('[') { format!(\"[{host}]\") } else { host.to_owned() }; let ip = match ip { core::net::IpAddr::V4(v4) => v4.to_string(), core::net::IpAddr::V6(v6) => format!(\"[{v6}]\"), }; format!(\"{host}:{port}:{ip}\") }\u{1f}fn verify_resolved(addrs: &[core::net::IpAddr]) -> Result<core::net::IpAddr, String> { if addrs.iter().any(|ip| blocked_ip(*ip)) { return Err(\"push endpoint resolves to a blocked address\".to_owned()); } addrs .first() .copied() .ok_or_else(|| \"push endpoint resolved to no address\".to_owned()) }\u{1f}fn curl_args(endpoint: &str, resolve: &str, authorization: &str) -> Vec<String> { vec![ \"-q\".into(), \"-sS\".into(), \"--proto\".into(), \"=https\".into(), \"--proto-redir\".into(), \"=https\".into(), \"--max-redirs\".into(), \"0\".into(), \"--noproxy\".into(), \"*\".into(), \"--resolve\".into(), resolve.into(),\u{1f}\"--data-binary\".into(), \"@-\".into(), \"--\".into(), endpoint.into(), ] }\u{1f}impl PushTransport for CurlTransport { fn send(&self, request: &PushRequest) -> Result<SendStatus, String> { validate_push_keys(&request.p256dh, &request.auth)?; let (host, port) = endpoint_host_port(&request.endpoint)?; let ip = verify_resolved(&spawn_core::bridge::resolve_host_addresses(&host, port)?)?; let resolve = resolve_arg(&host, port, ip); let body = encrypt(request)?; let jwt = vapid_jwt(&self.vapid, &origin_of(&request.endpoint)?)?; let authorization = format!(\"vapid t={jwt}, k={}\", self.vapid.public_b64); let args = curl_args(&request.endpoint, &resolve, &authorization); let mut child = Command::new(\"curl\") .args(&args)",
    );
    assert_absent_packed(
        &transport,
        rel,
        "fn origin_of(endpoint: &str) -> String {\u{1f}validate_endpoint(&request.endpoint)?;\u{1f}\"-X\", \"POST\", &request.endpoint,",
    );
    let rel = "crates/spawn-cli/src/ops/credential_health.rs";
    let health = read_normalized(root, rel);
    assert_contains_packed(
        &health,
        rel,
        "pub(super) fn bearer_token(token: Option<&str>) -> Option<&str> { token .map(str::trim) .filter(|t| super::systemd::valid_serve_token(t)) }",
    );
    let rel = "crates/spawn-cli/src/serve/push_transport_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn audit60_push_endpoint_validation_blocks_ssrf_and_option_injection() {\u{1f}\"https://[2001:db8::1]:443/x\",\u{1f}let overlong = format!(\"https://push.example/{}\", \"a\".repeat(2048));\u{1f}\"https://2130706433/a\",\u{1f}\"https://0x7f000001/a\",\u{1f}assert!(validate_push_keys(&\"A\".repeat(87), &\"B\".repeat(22)).is_ok());\u{1f}assert!(validate_push_keys(&\"A\".repeat(257), &\"B\".repeat(22)).is_err());\u{1f}assert_eq!( origin_of(\"https://push.example/a/b?x=1\").unwrap(), \"https://push.example\" );\u{1f}assert!(transport.send(&request).is_err());\u{1f}fn audit87_push_blocks_extended_ipv6_ipv4_and_resolution() {\u{1f}use super::{curl_args, resolve_arg, verify_resolved};\u{1f}use crate::serve::push::{blocked_ip, validate_endpoint};\u{1f}\"https://[64:ff9b::7f00:1]/a\",\u{1f}\"https://[fec0::1]/a\",\u{1f}\"https://198.18.0.1/a\",\u{1f}assert!( verify_resolved(&[public, blocked]).is_err(), \"ANY blocked IP rejects\" );\u{1f}assert_eq!( resolve_arg(\"push.example\", 443, public), \"push.example:443:203.0.113.10\" );\u{1f}assert_eq!(pair(\"--resolve\"), Some(\"push.example:443:203.0.113.10\"));\u{1f}assert_eq!(pair(\"--noproxy\"), Some(\"*\"));\u{1f}assert_eq!( args.last().map(String::as_str), Some(\"https://push.example/a\") );",
    );
    let rel = "crates/spawn-cli/src/ops/upgrade_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn audit60_bearer_token_rejects_curl_config_escapes() {\u{1f}use crate::ops::credential_health::bearer_token;\u{1f}bearer_token(Some(bad)).is_none(), \"expected rejection: {bad:?}\"",
    );
}
fn assert_raw_archive(root: &Path) {
    let rel = "crates/spawn-cli/src/raw_archive.rs";
    let raw = read_normalized(root, rel);
    assert_eq!(
        parse_const_value(&raw, "MAX_KEY_BYTES", "u64", rel),
        "64 * 1024"
    );
    assert_contains_packed(
        &raw,
        rel,
        "fn verify_no_symlink_ancestors(path: &Path, create_missing: bool) -> Result<(), String> { let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else { return Ok(()); }; let mut cur = PathBuf::new(); for comp in parent.components() { cur.push(comp.as_os_str()); match fs::symlink_metadata(&cur) { Ok(meta) if meta.file_type().is_symlink() => { return Err(format!(\"{}: ancestor is a symlink\", cur.display())); } Ok(meta) if !meta.file_type().is_dir() => { return Err(format!(\"{}: ancestor is not a directory\", cur.display())); } Ok(_) => {} Err(e) if create_missing && e.kind() == std::io::ErrorKind::NotFound => { fs::DirBuilder::new() .mode(0o700) .create(&cur) .map_err(|e| format!(\"{}: {e}\", cur.display()))?; } Err(e) if !create_missing && e.kind() == std::io::ErrorKind::NotFound => {} Err(e) => return Err(format!(\"{}: {e}\", cur.display())), } } Ok(()) } fn ensure_parent(path: &Path) -> Result<(), String> { verify_no_symlink_ancestors(path, true) }\u{1f}fn write_private_file(dest: &Path, data: &[u8]) -> Result<(), String> { ensure_parent(dest)?;\u{1f}let flags = (OFlags::NOFOLLOW | OFlags::CLOEXEC).bits().cast_signed(); let attempt = (|| { let mut f = OpenOptions::new() .write(true) .create_new(true) .mode(0o600) .custom_flags(flags) .open(&tmp)?; f.set_permissions(fs::Permissions::from_mode(0o600))?; f.write_all(data)?; f.sync_all()?; fs::rename(&tmp, dest) })(); if let Err(e) = attempt { let _ = fs::remove_file(&tmp); return Err(format!(\"{}: {e}\", dest.display())); } Ok(()) }\u{1f}const MAX_CIPHERTEXT_BYTES: usize = spawn_node_proto::raw_archive::MAX_RAW_SESSION_CIPHERTEXT_BYTES;\u{1f}fn read_local_segment(path: &Path) -> Result<Vec<u8>, String> { verify_no_symlink_ancestors(path, false)?; let fail = |e: std::io::Error| format!(\"{}: {e}\", path.display()); let too_big = || format!(\"{}: exceeds {MAX_CIPHERTEXT_BYTES} bytes\", path.display()); let flags = (OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC) .bits() .cast_signed(); let file = OpenOptions::new() .read(true) .custom_flags(flags) .open(path) .map_err(&fail)?; let meta = file.metadata().map_err(&fail)?; if !meta.file_type().is_file() { return Err(format!(\"{}: must be a regular file\", path.display())); } if meta.len() > MAX_CIPHERTEXT_BYTES as u64 { return Err(too_big()); } let mut bytes = Vec::new(); file.take(MAX_CIPHERTEXT_BYTES as u64 + 1) .read_to_end(&mut bytes) .map_err(&fail)?; if bytes.len() > MAX_CIPHERTEXT_BYTES { return Err(too_big()); } Ok(bytes) }\u{1f}let plain = open(&sk, &read_local_segment(&in_p)?)?;\u{1f}let path = safe_local_storage_path(root, &row.storage_key)?; return read_local_segment(&path);\u{1f}let (_, mut file) = crate::config::open_credential_file(env_file.parent(), name)? .ok_or_else(|| format!(\"{}: not found\", env_file.display()))?; let bytes = crate::config::read_capped(&mut file, &format!(\"{}\", env_file.display()))?;",
    );
    assert_contains_packed(
        &raw,
        rel,
        "fn read_bounded<R: std::io::Read>(reader: R, label: &str) -> Result<Zeroizing<String>, String> { let mut buf = Zeroizing::new(String::new()); reader .take(MAX_KEY_BYTES + 1) .read_to_string(&mut buf) .map_err(|e| format!(\"{label}: {e}\"))?; if buf.len() as u64 > MAX_KEY_BYTES { return Err(format!(\"{label}: exceeds {MAX_KEY_BYTES} bytes\")); } Ok(buf) }\u{1f}fn load_secret_key(spec: &str) -> Result<ArchiveSecretKey, String> { let text = if spec == \"-\" { read_bounded(std::io::stdin(), \"stdin\")? } else { let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC; let flags = flags.bits().cast_signed(); let file = OpenOptions::new() .read(true) .custom_flags(flags) .open(Path::new(spec)) .map_err(|e| format!(\"{spec}: {e}\"))?; let meta = file.metadata().map_err(|e| format!(\"{spec}: {e}\"))?; if !meta.file_type().is_file() { return Err(format!(\"{spec}: must be a regular file\")); } if meta.permissions().mode() & 0o077 != 0 { return Err(format!(\"{spec}: insecure key permissions\")); } read_bounded(&file, spec)? };",
    );
    assert_contains_packed(
        &raw,
        rel,
        "fn safe_local_storage_path(root: &Path, key: &str) -> Result<PathBuf, String> { if key.is_empty() || Path::new(key).is_absolute() || key.contains(['\\\\', '\\0']) { return Err(\"unsafe storage_key\".into()); } let mut path = root.to_path_buf(); for seg in key.split('/') { if matches!(seg, \"\" | \".\" | \"..\") { return Err(\"unsafe storage_key\".into()); } path.push(seg); } verify_no_symlink_ancestors(&path, false)?; Ok(path) }\u{1f}write_private_file(&out_p, &plain)?;\u{1f}let path = safe_local_storage_path(root, &row.storage_key)?;",
    );
    assert_contains_packed(
        &raw,
        rel,
        "let dest = safe_export_path(out_root, row)?; ensure_parent(&dest)?; let flags = (OFlags::NOFOLLOW | OFlags::CLOEXEC).bits().cast_signed(); let mut f = OpenOptions::new() .create(true) .read(true) .write(true) .truncate(false) .mode(0o600) .custom_flags(flags) .open(&dest) .map_err(|e| format!(\"open {}: {e}\", dest.display()))?; f.set_permissions(fs::Permissions::from_mode(0o600)) .map_err(|e| format!(\"chmod {}: {e}\", dest.display()))?; if files_touched.insert(dest.clone()) { f.set_len(0) .map_err(|e| format!(\"truncate {}: {e}\", dest.display()))?; }\u{1f}f.seek(SeekFrom::Start(off)) .and_then(|_| f.write_all(&plain)) .and_then(|()| f.sync_all()) .map_err(|e| format!(\"write {}: {e}\", dest.display()))?;",
    );
    let rel = "crates/spawn-cli/src/raw_archive_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn audit60_load_secret_key_rejects_oversized_input() {\u{1f}\"x\".repeat(usize::try_from(MAX_KEY_BYTES).unwrap() + 1)\u{1f}assert!(load_secret_key(path.to_str().unwrap()).is_err());\u{1f}fn audit60_safe_local_storage_path_rejects_traversal() {\u{1f}safe_local_storage_path(root, bad).is_err()\u{1f}safe_local_storage_path(root, \"raw-sessions/v1/a.srw1\").unwrap(), root.join(\"raw-sessions/v1/a.srw1\")\u{1f}fn audit60_export_and_decrypt_are_private_and_reject_symlinks() {\u{1f}assert_eq!( fs::symlink_metadata(&dest).unwrap().permissions().mode() & 0o777, 0o600 );\u{1f}assert!(reassemble_rows(&sk, &[row], &bad_out, Some(&local_store), None).is_err());\u{1f}write_private_file(&plain, b\"decrypted\").unwrap();\u{1f}assert!( !fs::symlink_metadata(&plain) .unwrap() .file_type() .is_symlink() );\u{1f}assert_eq!( fs::symlink_metadata(&plain).unwrap().permissions().mode() & 0o777, 0o600 );",
    );
    assert_contains_packed(
        &tests,
        rel,
        "fn load_secret_key_derives_deterministically_from_existing_backup_key_file() {\u{1f}fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap(); assert!(load_secret_key(path.to_str().unwrap()).is_err());\u{1f}symlink(&path, &link).unwrap(); assert!(load_secret_key(link.to_str().unwrap()).is_err());\u{1f}fn audit87_s3_reader_env_requires_private_regular_file() {\u{1f}write(0o644); assert!(S3Reader::load(&env, None).is_err(), \"0644 must be rejected\");\u{1f}assert!( S3Reader::load(&link, None).is_err(), \"symlink must be rejected\" );\u{1f}fn audit87_export_rejects_symlinked_ancestors_and_segment_links() {\u{1f}assert!(err.contains(\"symlink\"), \"{err}\");\u{1f}fn audit87_decrypt_rejects_oversized_and_linked_inputs() {\u{1f}assert!(err.contains(\"exceeds\"), \"{err}\");\u{1f}assert!( read_local_segment(&link).is_err(), \"O_NOFOLLOW rejects symlink\" );",
    );
}
fn assert_utf8_boundaries(root: &Path) {
    let rel = "crates/spawn-cli/src/alerts/util.rs";
    let alerts = read_normalized(root, rel);
    assert_contains(
        &alerts,
        rel,
        &[
            "let start = rest[..index].rfind(sep).map_or(0, |at| { at + rest[at..].chars().next().map_or(1, char::len_utf8) });",
        ],
    );
    assert_absent(
        &alerts,
        rel,
        &["let start = rest[..index].rfind(sep).map_or(0, |at| at + 1);"],
    );
    let rel = "crates/spawn-cli/src/alerts/tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn alerts_cli_time_scrub_host_and_task_notice_contract() {\u{1f}assert_eq!(scrub(\"\\u{00A0}http://x\"), \"\\u{00A0}http://x\");\u{1f}assert_eq!(scrub(\"\\u{2003}https://u:p@h\"), \"\\u{2003}https://u:***@h\");",
    );
    let rel = "crates/spawn-cli/src/gc/releases.rs";
    let releases = read_normalized(root, rel);
    assert_contains(
        &releases,
        rel,
        &[
            "if let Some(candidate) = after.get(..64) && candidate.bytes().all(|b| b.is_ascii_hexdigit()) { out.insert(format!(\"{algo}{}\", candidate.to_ascii_lowercase())); }",
        ],
    );
    assert_absent(
        &releases,
        rel,
        &["if after.len() >= 64 && after[..64].bytes().all(|b| b.is_ascii_hexdigit()) {"],
    );
    let rel = "crates/spawn-cli/src/gc/tests/mod.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn audit60_collect_digests_handles_non_ascii_at_64_byte_boundary() {\u{1f}let boundary = format!(\"sha256:{}é trailing\", \"a\".repeat(63));\u{1f}super::releases::collect_digests_from_text(&boundary, &mut out); assert!(out.is_empty());\u{1f}assert_eq!(out, BTreeSet::from([format!(\"blake3:{hex}\")]));",
    );
    let rel = "crates/spawn-cli/src/ops/upgrade_state.rs";
    let upgrade = read_normalized(root, rel);
    assert_contains(
        &upgrade,
        rel,
        &[
            "let st = tok[..pos] .rfind(sc) .map_or(0, |i| i + tok[i..].chars().next().map_or(1, char::len_utf8));",
            "let flags = (OFlags::NOFOLLOW | OFlags::CLOEXEC).bits().cast_signed(); let result = (|| -> Result<(), String> { let mut f = OpenOptions::new() .write(true) .create_new(true) .mode(0o600) .custom_flags(flags) .open(&tmp) .map_err(err(\"open\"))?; f.write_all(body.as_bytes()).map_err(err(\"write\"))?; f.set_permissions(fs::Permissions::from_mode(0o644)) .map_err(err(\"chmod\"))?; f.sync_all().map_err(err(\"sync\"))?; fs::rename(&tmp, dest).map_err(err(\"rename\")) })(); if result.is_err() { let _ = fs::remove_file(&tmp); } result",
        ],
    );
    assert_absent(
        &upgrade,
        rel,
        &[
            "let st = tok[..pos].rfind(sc).map_or(0, |i| i + 1);",
            "fs::write(&tmp, body).map_err(err(\"write\"))?; chmod(&tmp, 0o644)?; fs::rename(&tmp, dest).map_err(err(\"rename\"))",
        ],
    );
    let rel = "crates/spawn-cli/src/ops/controller.rs";
    let controller = read_normalized(root, rel);
    assert_contains(
        &controller,
        rel,
        &[
            "pub(super) fn is_gen(name: &str, base: &str) -> bool { let Some(rest) = base.strip_prefix(&format!(\"{name}-\")) else { return false; }; if rest.len() == 40 { return is_hex40(rest); } rest.len() >= 49 && rest.get(..40).is_some_and(is_hex40) && rest.as_bytes().get(40) == Some(&b'-') }",
        ],
    );
    assert_absent(
        &controller,
        rel,
        &["rest.len() >= 49 && is_hex40(&rest[..40]) && rest.as_bytes()[40] == b'-'"],
    );
    let rel = "crates/spawn-cli/src/ops/upgrade_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn audit60_redact_line_handles_unicode_prefix_without_panic() {\u{1f}assert_eq!(redact_line(\"éhttp://example.com\"), \"é<url>\");\u{1f}assert_eq!(redact_line(\"ok éhttps://u:p@host/x tail\"), \"ok é<url> tail\");\u{1f}fn audit60_atomic_write_is_nofollow_atomic_and_synced() {\u{1f}assert_eq!( fs::symlink_metadata(&dest).unwrap().permissions().mode() & 0o777, 0o644 );\u{1f}atomic_write(&link, \"two\").unwrap(); assert_eq!(fs::read_to_string(&victim).unwrap(), \"keep\");\u{1f}assert_eq!(fs::read_to_string(&link).unwrap(), \"two\");\u{1f}fn audit60_is_gen_rejects_utf8_boundary_without_panic() {\u{1f}rest.push('é');\u{1f}assert!(!is_gen(\"spawn\", &format!(\"spawn-{rest}\")));\u{1f}assert!(is_gen(\"spawn\", &format!(\"spawn-{hex}-{rest}\")));",
    );
}
fn assert_device_auth(root: &Path) {
    let rel = "crates/spawn-cli/src/serve/device_auth.rs";
    let auth = read_normalized(root, rel);
    assert_contains_packed(
        &auth,
        rel,
        "pub(super) fn is_https_request(request: &Request) -> bool { let mut https = false; for hdr in request.headers() { let value = hdr.value.as_str(); if hdr.field.equiv(\"X-Forwarded-Proto\") { let schemes: Vec<&str> = value.split(',').map(str::trim).collect(); if schemes .iter() .any(|s| !s.eq_ignore_ascii_case(\"http\") && !s.eq_ignore_ascii_case(\"https\")) { return false; } https |= schemes.iter().any(|s| s.eq_ignore_ascii_case(\"https\")); } else if hdr.field.equiv(\"Forwarded\") { match forwarded_proto(value) { Some(true) => https = true, Some(false) => {} None => return false, } } } https }\u{1f}fn forwarded_proto(value: &str) -> Option<bool> { let mut https = false; for element in split_outside_quotes(value, ',')? { let pairs = split_outside_quotes(element, ';')?; let mut names: Vec<String> = Vec::with_capacity(pairs.len()); for pair in pairs { let (name, value) = forwarded_pair(pair)?; let name = name.to_ascii_lowercase(); if names.contains(&name) || !forwarded_value_is_valid(&name, &value) { return None; } names.push(name.clone()); if name == \"proto\" { if value.eq_ignore_ascii_case(\"https\") { https = true; } else if !value.eq_ignore_ascii_case(\"http\") { return None; } } } } Some(https) }\u{1f}let is_https = scheme.eq_ignore_ascii_case(\"https\"); let default_port = if is_https && https_request { 443_u16 } else if !https_request && scheme.eq_ignore_ascii_case(\"http\") { 80_u16 } else { return false; };",
    );
    assert_absent_packed(
        &auth,
        rel,
        "fn forwarded_element_is_plain_http(element: &str) -> bool {\u{1f}let default_port = if scheme.eq_ignore_ascii_case(\"https\") { 443_u16 }",
    );
    let rel = "crates/spawn-cli/src/serve/device_auth_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn audit60_https_detection_and_origin_scheme_fail_closed() {\u{1f}for bad in [\"ftp\", \"\", \"https, ftp\", \"unknown\"] {\u{1f}assert!( !is_https_request(&req(&[(\"X-Forwarded-Proto\", bad)])), \"invalid proto must fail closed: {bad:?}\" );\u{1f}assert!(!is_https_request(&req(&[(\"Forwarded\", \"proto=ftp\")])));\u{1f}assert!(!is_https_request(&req(&[ (\"X-Forwarded-Proto\", \"https\"), (\"Forwarded\", \"proto=ftp\") ])));\u{1f}assert!(!origin_names_host( Some(\"spawn.example\"), Some(\"https://spawn.example\"), false ));\u{1f}assert!(origin_names_host( Some(\"spawn.example\"), Some(\"https://spawn.example\"), true ));",
    );
}
fn assert_swe_dataset(root: &Path) {
    let rel = "crates/spawn-cli/src/commands/swe_dataset.rs";
    let swe = read_normalized(root, rel);
    assert_contains_packed(
        &swe,
        rel,
        "fn private_file(path: &Path, content: &[u8]) -> Result<(), String> { let flags = (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC) .bits() .cast_signed(); let mut f = fs::OpenOptions::new() .write(true) .create(true) .truncate(true) .mode(0o600) .custom_flags(flags) .open(path) .map_err(|e| format!(\"create {}: {e}\", path.display()))?; f.set_permissions(fs::Permissions::from_mode(0o600)) .map_err(|e| format!(\"chmod {}: {e}\", path.display()))?; f.write_all(content) .map_err(|e| format!(\"write {}: {e}\", path.display()))?; f.sync_all() .map_err(|e| format!(\"sync {}: {e}\", path.display())) }\u{1f}fn write_dataset(dir: &Path, records: &[Value], summary: &Value) -> Result<(), String> { match fs::symlink_metadata(dir) { Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => { return Err(format!(\"refuse non-directory or symlink {}\", dir.display())); } Ok(_) => {} Err(e) if e.kind() == std::io::ErrorKind::NotFound => { fs::DirBuilder::new() .recursive(true) .mode(0o700) .create(dir) .map_err(|e| format!(\"create {}: {e}\", dir.display()))?; let meta = fs::symlink_metadata(dir).map_err(|e| format!(\"stat {}: {e}\", dir.display()))?; if meta.file_type().is_symlink() || !meta.is_dir() { return Err(format!(\"refuse non-directory or symlink {}\", dir.display())); } } Err(e) => return Err(format!(\"stat {}: {e}\", dir.display())), } fs::set_permissions(dir, fs::Permissions::from_mode(0o700)) .map_err(|e| format!(\"chmod {}: {e}\", dir.display()))?;",
    );
    assert_absent_packed(
        &swe,
        rel,
        "fs::create_dir_all(dir).map_err(|e| format!(\"create {}: {e}\", dir.display()))?\u{1f}let mut f = fs::File::create(path).map_err(|e| format!(\"create {}: {e}\", path.display()))?;",
    );
    let rel = "crates/spawn-cli/src/commands/swe_dataset_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn audit60_write_dataset_creates_private_files_and_dir() {\u{1f}fs::symlink_metadata(&out).unwrap().permissions().mode() & 0o777, 0o700\u{1f}for name in [\"swe-trajectories.jsonl\", \"swe-summary.json\"] {\u{1f}fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777, 0o600\u{1f}fn audit60_write_dataset_refuses_symlinked_dir_and_file() {\u{1f}assert!(write_dataset(&link, &[], &json!({})).is_err()); assert!(!real.join(\"swe-trajectories.jsonl\").exists());\u{1f}assert!(write_dataset(&out, &[], &json!({})).is_err()); assert_eq!(fs::read_to_string(&victim).unwrap(), \"keep\");",
    );
}
#[test]
fn owner_candidate_symlink_and_landing_rollback_contract() {
    assert_owner_symlink_containment(&repo_root());
}
#[test]
fn lockfile_tab_separator_validation_contract() {
    assert_yaml_tab_lockfile(&repo_root());
}
#[test]
fn loops_disabled_step_recovery_and_budget_retry_contract() {
    assert_loops_bounds(&repo_root());
}
#[test]
fn handoff_ls_tree_z_strip_contract() {
    assert_handoff_strip(&repo_root());
}
#[test]
fn remote_settlement_and_chunked_wait_bounds_contract() {
    assert_remote_settlement_bounds(&repo_root());
}
#[test]
fn follow_up_per_agent_bounds_contract() {
    assert_follow_up_bounds(&repo_root());
}
#[test]
fn push_ssrf_and_curl_option_validation_contract() {
    assert_push_ssrf(&repo_root());
}
#[test]
fn raw_archive_private_files_and_traversal_contract() {
    assert_raw_archive(&repo_root());
}
#[test]
fn raw_archive_private_write_and_export_contract() {
    let root = repo_root();
    assert_raw_archive(&root);
    let rel = "crates/spawn-cli/src/raw_archive.rs";
    let raw = read_normalized(&root, rel);
    assert_contains_packed(
        &raw,
        rel,
        "write_private_file(&out_p, &plain)?;\u{1f}if files_touched.insert(dest.clone()) { f.set_len(0) .map_err(|e| format!(\"truncate {}: {e}\", dest.display()))?; }\u{1f}.and_then(|()| f.sync_all())",
    );
}
#[test]
fn utf8_boundary_truncation_and_upgrade_atomic_contract() {
    assert_utf8_boundaries(&repo_root());
}
#[test]
fn device_auth_https_and_origin_fail_closed_contract() {
    assert_device_auth(&repo_root());
}
#[test]
fn swe_dataset_private_and_symlink_contract() {
    assert_swe_dataset(&repo_root());
}
#[test]
fn owner_symlink_escape_and_landing_abort_refusal_contract() {
    let root = repo_root();
    assert_owner_symlink_containment(&root);
    let rel = "crates/spawn-cli/src/integrate/owner.rs";
    let owner = read_normalized(&root, rel);
    assert_absent_packed(
        &owner,
        rel,
        "let copy = tree.join(inside);\u{1f}std::fs::write(copy.join(\"protected\"), \"\")\u{1f}let _ = git_in( &mirror_path, &[\"update-ref\", \"refs/heads/main\", ctx.candidate], );",
    );
    assert_contains_packed(
        &owner,
        rel,
        "if !copy.starts_with(&root) {\u{1f}!meta.is_file() {\u{1f}if !graft_pushed || local_moved { return verdict(error); }",
    );
    let rel = "crates/spawn-cli/src/integrate/retained.rs";
    let retained = read_normalized(&root, rel);
    assert_absent(
        &retained,
        rel,
        &["Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),"],
    );
    assert_contains(
        &retained,
        rel,
        &["meta.uid() != rustix::process::geteuid().as_raw()"],
    );
}
#[test]
fn lockfile_tab_bypass_refusal_contract() {
    let root = repo_root();
    assert_yaml_tab_lockfile(&root);
    let rel = "crates/spawn-cli/src/integrate/owner.rs";
    let owner = read_normalized(&root, rel);
    assert_contains_packed(
        &owner,
        rel,
        "matches!(bytes.get(at + 1), Some(b' ' | b'\\t'))\u{1f}while matches!(bytes.get(start), Some(b' ' | b'\\t')) { start += 1; }\u{1f}for start in scalar_starts(body) { let rest = &body[start..]; if rest.starts_with(\"<<\") { return Some(\"a merge key\"); }",
    );
    assert_absent(
        &owner,
        rel,
        &[
            "bytes.get(at + 1) == Some(&b' ')",
            "while bytes.get(start) == Some(&b' ') { start += 1; }",
        ],
    );
}
#[test]
fn loops_spin_and_poisoned_watermark_refusal_contract() {
    let root = repo_root();
    assert_loops_bounds(&root);
    let rel = "crates/spawn-cli/src/commands/loops.rs";
    let loops = read_normalized(&root, rel);
    assert_absent_packed(
        &loops,
        rel,
        "if !enabled || !step.runs(wm, now) {\u{1f}let _ = reconcile();\u{1f}let signals = forced || match open.recovery_signals(\u{1f}if self.schedule.recovery.runs(watermark, now) { self.schedule.recovery.advance(watermark); }",
    );
    assert_contains_packed(
        &loops,
        rel,
        "if !enabled { step.ran(wm, Some(now.saturating_add(DISABLED_STEP_RETRY_MS))); return; }\u{1f}Err(error) => { step.ran(watermark, Some(now.saturating_add(COST_RETRY_MS))); return Err(error); }\u{1f}Err(error) => { Fleet::fail(errors, \"recover\", &error); None }",
    );
}
#[test]
fn handoff_ls_tree_and_remote_settlement_refusal_contract() {
    let root = repo_root();
    assert_handoff_strip(&root);
    assert_remote_settlement_bounds(&root);
    let rel = "crates/spawn-cli/src/integrate/landing.rs";
    let landing = read_normalized(&root, rel);
    assert_absent(
        &landing,
        rel,
        &["&[\"ls-tree\", \"-r\", \"--name-only\", tree, \"--\", path],"],
    );
    let rel = "crates/spawn-cli/src/integrate/remote.rs";
    let remote = read_normalized(&root, rel);
    assert_contains_packed(
        &remote,
        rel,
        "if let Some(refusal) = settlement_refusal(&settled) {\u{1f}fn decode_chunked_body(mut raw: &[u8]) -> Result<Vec<u8>, String> {",
    );
    assert_absent_packed(
        &remote,
        rel,
        "if raw.len() < len + 2 {\u{1f}raw = &raw[len + 2..];",
    );
    assert_contains(
        &remote,
        rel,
        &["let need = len.checked_add(2).ok_or(\"bad chunk len\")?;"],
    );
}
#[test]
fn follow_up_unbounded_retention_refusal_contract() {
    let root = repo_root();
    assert_follow_up_bounds(&root);
    let rel = "crates/spawn-cli/src/follow_up_files.rs";
    let follow = read_normalized(&root, rel);
    assert_contains_packed(
        &follow,
        rel,
        "names.truncate(MAX_FILES_PER_AGENT);\u{1f}if more || len > *budget { *budget = 0; return FileOutcome::Retained(",
    );
    assert_absent(
        &follow,
        rel,
        &["read_regular(workspace, path, REQUEST_LIMIT) {"],
    );
}
#[test]
fn push_ssrf_and_curl_option_refusal_contract() {
    let root = repo_root();
    assert_push_ssrf(&root);
    let rel = "crates/spawn-cli/src/serve/push.rs";
    let push = read_normalized(&root, rel);
    assert_contains_packed(
        &push,
        rel,
        "if endpoint.is_empty() || endpoint.len() > MAX_ENDPOINT_LEN || !endpoint.starts_with(\"https://\") || endpoint.starts_with('-')\u{1f}endpoint.contains(['@', '#', '\\\\'])\u{1f}|| blocked_host(host)",
    );
    let validate = offset_of(
        &push,
        "validate_endpoint(endpoint).map_err(|e| (400, e))?;",
        "subscribe endpoint validation",
    );
    let keys = offset_of(
        &push,
        "validate_push_keys(p256dh, auth).map_err(|e| (400, e))?;",
        "subscribe key validation",
    );
    let human = offset_of(&push[validate..], "human_write(", "subscribe human_write");
    assert!(validate < keys && keys < validate + human);
    let rel = "crates/spawn-cli/src/serve/push_transport.rs";
    let transport = read_normalized(&root, rel);
    assert_absent(
        &transport,
        rel,
        &["fn origin_of(endpoint: &str) -> String {"],
    );
    assert_absent(&transport, rel, &["validate_endpoint(&request.endpoint)?;"]);
    assert_in_order(
        &transport,
        &[
            "validate_push_keys(&request.p256dh, &request.auth)?;",
            "let (host, port) = endpoint_host_port(&request.endpoint)?;",
            "let ip = verify_resolved(&spawn_core::bridge::resolve_host_addresses(&host, port)?)?;",
            "let body = encrypt(request)?;",
            "let args = curl_args(&request.endpoint, &resolve, &authorization);",
        ],
    );
    assert_contains_packed(
        &transport,
        rel,
        "\"-q\".into(), \"-sS\".into(), \"--proto\".into(), \"=https\".into(), \"--proto-redir\".into(), \"=https\".into(), \"--max-redirs\".into(), \"0\".into(), \"--noproxy\".into(), \"*\".into(), \"--resolve\".into(), resolve.into(),\u{1f}\"--data-binary\".into(), \"@-\".into(), \"--\".into(), endpoint.into(),\u{1f}let mut child = Command::new(\"curl\") .args(&args)",
    );
    assert_absent(&transport, rel, &["\"-X\", \"POST\","]);
    let rel = "crates/spawn-cli/src/ops/credential_health.rs";
    let health = read_normalized(&root, rel);
    assert_absent(
        &health,
        rel,
        &["!t.is_empty() && !t.contains(['\\r', '\\n', '\"'])"],
    );
    assert_contains(&health, rel, &["super::systemd::valid_serve_token(t)"]);
}
#[test]
fn raw_archive_traversal_and_symlink_refusal_contract() {
    let root = repo_root();
    assert_raw_archive(&root);
    let rel = "crates/spawn-cli/src/raw_archive.rs";
    let raw = read_normalized(&root, rel);
    assert_absent_packed(
        &raw,
        rel,
        "fs::create_dir_all(parent).map_err(|e| format!(\"{}: {e}\", parent.display()))?\u{1f}fs::write(&out_p, &plain).map_err(|e| format!(\"{}: {e}\", out_p.display()))?\u{1f}let path = root.join(&row.storage_key);\u{1f}fs::DirBuilder::new() .recursive(true) .mode(0o700) .create(parent)\u{1f}let plain = open( &sk, &fs::read(&in_p).map_err(|e| format!(\"{}: {e}\", in_p.display()))?, )?;",
    );
    assert_contains_packed(
        &raw,
        rel,
        "if meta.permissions().mode() & 0o077 != 0 { return Err(format!(\"{spec}: insecure key permissions\")); }\u{1f}OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC\u{1f}if files_touched.insert(dest.clone()) { f.set_len(0)\u{1f}ancestor is a symlink\u{1f}ancestor is not a directory\u{1f}read_local_segment(&in_p)?",
    );
}
#[test]
fn utf8_boundary_and_archive_refusal_contract() {
    let root = repo_root();
    assert_utf8_boundaries(&root);
    let rel = "crates/spawn-cli/src/alerts/util.rs";
    let alerts = read_normalized(&root, rel);
    assert_absent(&alerts, rel, &["map_or(0, |at| at + 1)"]);
    assert_contains(
        &alerts,
        rel,
        &["rest[at..].chars().next().map_or(1, char::len_utf8)"],
    );
    let rel = "crates/spawn-cli/src/ops/upgrade_state.rs";
    let upgrade = read_normalized(&root, rel);
    assert_contains_packed(
        &upgrade,
        rel,
        "let flags = (OFlags::NOFOLLOW | OFlags::CLOEXEC).bits().cast_signed();\u{1f}f.set_permissions(fs::Permissions::from_mode(0o644)) .map_err(err(\"chmod\"))?\u{1f}f.sync_all().map_err(err(\"sync\"))?\u{1f}let _ = fs::remove_file(&tmp);",
    );
    assert_absent_packed(
        &upgrade,
        rel,
        "chmod(&tmp, 0o644)?;\u{1f}fs::write(&tmp, body).map_err(err(\"write\"))?;",
    );
    let rel = "crates/spawn-cli/src/gc/releases.rs";
    let releases = read_normalized(&root, rel);
    assert_absent(&releases, rel, &["after[..64]"]);
    assert_contains(&releases, rel, &["after.get(..64)"]);
    let rel = "crates/spawn-cli/src/ops/controller.rs";
    let controller = read_normalized(&root, rel);
    assert_absent(&controller, rel, &["&rest[..40]", "rest.as_bytes()[40]"]);
    assert_contains(&controller, rel, &["rest.get(..40).is_some_and(is_hex40)"]);
    let rel = "crates/spawn-cli/src/ops/upgrade_state.rs";
    assert_contains(
        &upgrade,
        rel,
        &["tok[i..].chars().next().map_or(1, char::len_utf8)"],
    );
}
#[test]
fn device_auth_https_and_origin_refusal_contract() {
    let root = repo_root();
    assert_device_auth(&root);
    let rel = "crates/spawn-cli/src/serve/device_auth.rs";
    let auth = read_normalized(&root, rel);
    assert_absent_packed(
        &auth,
        rel,
        "fn forwarded_element_is_plain_http(element: &str) -> bool {\u{1f}fn forwarded_is_plain_http(value: &str) -> bool { split_outside_quotes(value, ',')\u{1f}let default_port = if scheme.eq_ignore_ascii_case(\"https\") { 443_u16 }",
    );
    assert_contains_packed(
        &auth,
        rel,
        "None => return false,\u{1f}if names.contains(&name) || !forwarded_value_is_valid(&name, &value) { return None; }\u{1f}let default_port = if is_https && https_request { 443_u16 } else if !https_request && scheme.eq_ignore_ascii_case(\"http\") { 80_u16 } else { return false; };",
    );
}
#[test]
fn swe_dataset_symlink_refusal_contract() {
    let root = repo_root();
    assert_swe_dataset(&root);
    let rel = "crates/spawn-cli/src/commands/swe_dataset.rs";
    let swe = read_normalized(&root, rel);
    assert_eq!(
        swe.matches("meta.file_type().is_symlink() || !meta.is_dir()")
            .count(),
        2,
        "dataset must refuse symlink or non-directory output before and after creation"
    );
    assert_contains_packed(
        &swe,
        rel,
        "rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC\u{1f}.mode(0o600)\u{1f}f.sync_all()\u{1f}fs::DirBuilder::new() .recursive(true) .mode(0o700)",
    );
}
#[test]
fn phase9_intent_spec_net_contract_oracle() {
    let root = repo_root();
    assert_owner_symlink_containment(&root);
    assert_yaml_tab_lockfile(&root);
    assert_loops_bounds(&root);
    assert_handoff_strip(&root);
    assert_remote_settlement_bounds(&root);
    assert_follow_up_bounds(&root);
    assert_outbound_cas(&root);
    assert_paid_auth_spend(&root);
    assert_cancel_gated_landing(&root);
    assert_cron_bounds(&root);
    assert_scorecard_supervise(&root);
    assert_coord_preflight(&root);
    assert_push_ssrf(&root);
    assert_raw_archive(&root);
    assert_utf8_boundaries(&root);
    assert_device_auth(&root);
    assert_swe_dataset(&root);
}
