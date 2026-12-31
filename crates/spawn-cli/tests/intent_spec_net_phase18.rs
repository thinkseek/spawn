//! Phase-18 executable `.intent` spec-net oracle tests for production invariants:
//! redact-cow-fast-path-rules-and-policy-scopes,
//! feature-priority-fatality-heat-blast-scoring, and
//! postgres-assign-source-prelock-and-remote-return-lock-order.
//!
//! Verifies all 64 workspace `.intent` specifications through the real
//! `spawn-core` DSL compiler/verifier, asserts every witness anchors a real
//! test oracle, enforces real `#[test]` oracles for the three new specs,
//! rejects adversarial mutations of them, and exercises their invariants against
//! real `spawn-core` redaction and priority behavior, source contracts, and the
//! `spawn-postgres` assignment/automation/remote-return lock ordering.

use serde_json::json;
use spawn_core::coord::{
    Acceptance, IntentChain, IntentSpec, IntentViolation, NonEmpty, Text, TightnessCheck,
    TightnessCheckKind, Witness, WitnessOracle, contract_intent_violations, parse_intent_document,
    parse_intent_dsl, verify_intent_chain,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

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
        "spec/intent/redact-cow-fast-path-rules-and-policy-scopes.intent",
        "redact-cow-fast-path-rules-and-policy-scopes",
    ),
    (
        "spec/intent/feature-priority-fatality-heat-blast-scoring.intent",
        "feature-priority-fatality-heat-blast-scoring",
    ),
    (
        "spec/intent/postgres-assign-source-prelock-and-remote-return-lock-order.intent",
        "postgres-assign-source-prelock-and-remote-return-lock-order",
    ),
];
#[rustfmt::skip]
const REDACT_HOLDS: &[&[&str]] = &[
    &["p_redact_cow_unit", "p_redact_behavior", "p_redact_source", "p_behavioral_oracle"],
    &["p_redact_case_unit", "p_redact_json_unit", "p_redact_behavior", "p_redact_source"],
    &["p_redact_flags_unit", "p_redact_behavior", "p_redact_source", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const REDACT_MUST_NOT: &[&[&str]] = &[
    &["c_redact_cow_bypass"],
    &["c_redact_rule_bypass"],
    &["c_redact_flags_quadratic"],
];
#[rustfmt::skip]
const PRIORITY_HOLDS: &[&[&str]] = &[
    &["p_priority_aging_unit", "p_priority_behavior", "p_priority_source", "p_behavioral_oracle"],
    &["p_priority_aging_unit", "p_priority_gitlog_unit", "p_priority_behavior", "p_priority_source"],
    &["p_priority_registry_unit", "p_priority_xrepo_unit", "p_priority_effect_unit", "p_priority_behavior", "p_priority_source", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const PRIORITY_MUST_NOT: &[&[&str]] = &[
    &["c_priority_band_bypass"],
    &["c_priority_churn_bypass"],
    &["c_priority_scoring_bypass"],
];
#[rustfmt::skip]
const POSTGRES_HOLDS: &[&[&str]] = &[
    &["p_assign_source_unit", "p_rust_tx_lock_unit", "p_lock_behavior", "p_lock_source"],
    &["p_rust_tx_lock_unit", "p_lock_behavior", "p_lock_source"],
    &["p_rust_tx_lock_unit", "p_lock_behavior", "p_lock_source"],
    &["p_guard_bypass_unit", "p_rust_tx_lock_unit", "p_assign_source_unit", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const POSTGRES_MUST_NOT: &[&[&str]] = &[
    &["c_assign_prelock_bypass"],
    &["c_automation_topo_bypass"],
    &["c_remote_return_order_bypass"],
    &["c_guard_bypass"],
];
#[rustfmt::skip]
fn witness_maps(label: &str) -> (&'static [&'static [&'static str]], &'static [&'static [&'static str]]) {
    match label {
        "spec/intent/redact-cow-fast-path-rules-and-policy-scopes.intent" => (REDACT_HOLDS, REDACT_MUST_NOT),
        "spec/intent/feature-priority-fatality-heat-blast-scoring.intent" => (PRIORITY_HOLDS, PRIORITY_MUST_NOT),
        "spec/intent/postgres-assign-source-prelock-and-remote-return-lock-order.intent" => (POSTGRES_HOLDS, POSTGRES_MUST_NOT),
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
#[rustfmt::skip]
fn strip_block_comments(src: &str) -> String {
    let (b, mut out, mut i) = (src.as_bytes(), Vec::with_capacity(src.len()), 0usize);
    while i < b.len() {
        if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'/' { while i < b.len() && b[i] != b'\n' { out.push(b[i]); i += 1; } continue; }
        if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'*' {
            let mut depth = 1usize; out.extend_from_slice(b"  "); i += 2;
            while i < b.len() && depth > 0 {
                if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'*' { depth += 1; out.extend_from_slice(b"  "); i += 2; }
                else if b[i] == b'*' && i + 1 < b.len() && b[i + 1] == b'/' { depth -= 1; out.extend_from_slice(b"  "); i += 2; }
                else { out.push(if b[i] == b'\n' { b'\n' } else { b' ' }); i += 1; }
            }
            continue;
        }
        let boundary = i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
        let raw_prefix = if !boundary { None } else if b[i] == b'r' { Some(i + 1) } else if matches!(b[i], b'b' | b'c') && i + 1 < b.len() && b[i + 1] == b'r' { Some(i + 2) } else { None };
        if let Some(mut j) = raw_prefix {
            let mut hashes = 0usize;
            while j < b.len() && b[j] == b'#' { hashes += 1; j += 1; }
            if j < b.len() && b[j] == b'"' {
                let start = i; j += 1;
                while j < b.len() {
                    if b[j] == b'"' && j + hashes < b.len() && b[j + 1..=j + hashes].iter().all(|&c| c == b'#') { j += 1 + hashes; break; }
                    j += 1;
                }
                out.extend_from_slice(&b[start..j]); i = j; continue;
            }
        }
        if b[i] == b'"' {
            let start = i; i += 1;
            while i < b.len() {
                if b[i] == b'\\' { i += 2; } else if b[i] == b'"' { i += 1; break; } else { i += 1; }
            }
            let end = i.min(b.len()); out.extend_from_slice(&b[start..end]); i = end; continue;
        }
        if b[i] == b'\'' && i + 1 < b.len() {
            let close = if b[i + 1] == b'\\' { (i + 2..b.len().min(i + 12)).find(|&k| b[k] == b'\'') } else if i + 2 < b.len() && b[i + 2] == b'\'' { Some(i + 2) } else { None };
            if let Some(c) = close { out.extend_from_slice(&b[i..=c]); i = c + 1; continue; }
        }
        out.push(b[i]); i += 1;
    }
    String::from_utf8(out).unwrap_or_default()
}
#[rustfmt::skip]
fn is_attribute_line(line: &str) -> bool {
    let b = line.as_bytes();
    if b.first() != Some(&b'#') { return false; }
    let mut j = 1;
    if b.get(j) == Some(&b'!') { j += 1; }
    while b.get(j).is_some_and(u8::is_ascii_whitespace) { j += 1; }
    b.get(j) == Some(&b'[')
}
#[rustfmt::skip]
fn attr_open_brackets(attr: &str) -> i32 {
    attr.bytes().fold(0, |d, b| d + if b == b'[' { 1 } else if b == b']' { -1 } else { 0 })
}
#[rustfmt::skip]
fn scan_rust_test_fns(src: &str, fns: &mut BTreeSet<String>) {
    let lines: Vec<&str> = src.lines().collect();
    let (mut i, mut pending_test, mut disabled) = (0usize, false, false);
    while i < lines.len() {
        let line = lines[i].trim();
        i += 1;
        if line.is_empty() || line.starts_with("//") { continue; }
        if is_attribute_line(line) {
            let mut attr = line.to_string();
            while attr_open_brackets(&attr) > 0 && i < lines.len() { attr.push(' '); attr.push_str(lines[i].trim()); i += 1; }
            let normalized: String = attr.chars().filter(|c| !c.is_whitespace()).collect();
            if normalized.contains("ignore") || normalized.contains("cfg(any())") || normalized.contains("cfg(not(") { disabled = true; }
            if !normalized.contains("cfg(") && (normalized.starts_with("#[test]") || normalized.contains("::test]")) { pending_test = true; }
            continue;
        }
        if pending_test && !disabled && let Some(after) = line.split("fn ").nth(1) {
            let name: String = after.chars().take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_').collect();
            if !name.is_empty() { fns.insert(name); }
        }
        pending_test = false; disabled = false;
    }
}
#[rustfmt::skip]
fn real_rust_test_names(root: &Path) -> (BTreeSet<String>, BTreeSet<String>) {
    let (mut sources, mut fns, mut targets) = (Vec::new(), BTreeSet::new(), BTreeSet::new());
    collect_rust_sources(&root.join("crates"), &mut sources);
    for path in sources {
        let rel_s = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().into_owned();
        let parts: Vec<&str> = rel_s.split('/').collect();
        if parts.len() == 4 && parts[0] == "crates" && parts[2] == "tests" && let Some(stem) = path.file_stem().and_then(|s| s.to_str()) { targets.insert(stem.to_string()); }
        let Ok(source) = fs::read_to_string(&path) else { continue; };
        scan_rust_test_fns(&strip_block_comments(&source), &mut fns);
    }
    (fns, targets)
}
#[rustfmt::skip]
fn assert_rule_map(spec: &str, node: &IntentSpec) {
    let witnesses: BTreeMap<&str, &Witness> = node.witnesses.iter().map(|w| (w.id().as_str(), w)).collect();
    let (holds_map, musts_map) = witness_maps(spec);
    assert_eq!(node.must_hold.len(), holds_map.len(), "{spec}: must_hold count");
    assert_eq!(node.must_not.len(), musts_map.len(), "{spec}: must_not count");
    let mut mapped = BTreeSet::new();
    for (rule, ids) in node.must_hold.iter().map(Text::as_str).zip(holds_map) {
        assert!(!ids.is_empty(), "{spec}: must_hold '{rule}' has no positive witness");
        for id in *ids {
            let witness = witnesses.get(id).unwrap_or_else(|| panic!("{spec}: missing positive witness '{id}'"));
            assert!(witness.is_positive(), "{spec}: witness '{id}' must be positive for rule '{rule}'");
            mapped.insert(*id);
        }
    }
    for (rule, ids) in node.must_not.iter().map(Text::as_str).zip(musts_map) {
        assert!(!ids.is_empty(), "{spec}: must_not '{rule}' has no counterexample witness");
        for id in *ids {
            let witness = witnesses.get(id).unwrap_or_else(|| panic!("{spec}: missing counterexample witness '{id}'"));
            assert!(!witness.is_positive(), "{spec}: witness '{id}' must be a counterexample for rule '{rule}'");
            mapped.insert(*id);
        }
    }
    assert_eq!(mapped, witnesses.keys().copied().collect::<BTreeSet<_>>(), "{spec}: every witness must anchor at least one rule");
}
#[rustfmt::skip]
fn filter_witnesses(spec: &IntentSpec, keep: impl Fn(&Witness) -> bool) -> IntentChain {
    let ws: Vec<Witness> = spec.witnesses.iter().filter(|w| keep(w)).cloned().collect();
    chain_of(IntentSpec { witnesses: NonEmpty::new(ws).expect("filtered witnesses"), ..spec.clone() })
}
#[rustfmt::skip]
fn assert_witness_mutations(label: &str, spec: &IntentSpec, real_fns: &BTreeSet<String>) {
    for idx in 0..spec.witnesses.len() {
        let witness_id = spec.witnesses[idx].id().as_str().to_string();
        let mut unanchored = spec.clone();
        let mut ws = unanchored.witnesses.clone().into_inner();
        match &mut ws[idx] { Witness::Positive { oracle, .. } | Witness::Counterexample { oracle, .. } => *oracle = None }
        unanchored.witnesses = NonEmpty::new(ws).expect("witnesses");
        let errs = expect_violation(&chain_of(unanchored), &format!("{label}: unanchored {witness_id}"));
        assert!(errs.iter().any(|v| matches!(v, IntentViolation::UnanchoredWitness { witness_id: id, .. } if id.as_str() == witness_id)), "{label}: unanchored '{witness_id}' produced {errs:?}");
        let mut duplicated = spec.clone();
        let mut ws = duplicated.witnesses.clone().into_inner();
        ws.push(ws[idx].clone());
        duplicated.witnesses = NonEmpty::new(ws).expect("witnesses");
        let errs = expect_violation(&chain_of(duplicated), &format!("{label}: duplicate {witness_id}"));
        assert!(errs.iter().any(|v| matches!(v, IntentViolation::DuplicateWitnessId { witness_id: id, .. } if id.as_str() == witness_id)), "{label}: duplicate '{witness_id}' produced {errs:?}");
        let mut tampered = spec.clone();
        let mut ws = tampered.witnesses.clone().into_inner();
        match &mut ws[idx] { Witness::Positive { oracle, .. } | Witness::Counterexample { oracle, .. } => *oracle = Some(WitnessOracle::Test { name: Text::new("tampered_nonexistent_oracle_test").expect("name") }) }
        tampered.witnesses = NonEmpty::new(ws).expect("witnesses");
        assert!(verify_intent_chain(&chain_of(tampered.clone()), true).is_ok(), "{label}: tampered oracle stays structurally valid");
        let missing: Vec<String> = tampered.witnesses.iter().filter_map(|witness| match witness.oracle() {
            Some(WitnessOracle::Test { name }) if real_fns.contains(name.as_str()) => None,
            Some(WitnessOracle::Test { .. }) => Some(witness.id().as_str().to_string()),
            _ => None,
        }).collect();
        assert!(missing.contains(&witness_id), "{label}: tampered witness '{witness_id}' must fail real-test anchoring, got {missing:?}");
    }
}
#[rustfmt::skip]
fn assert_boundary_mutations(label: &str, spec: &IntentSpec) {
    let errs = expect_violation(&filter_witnesses(spec, Witness::is_positive), &format!("{label}: no counterexample"));
    assert!(errs.iter().any(|v| matches!(v, IntentViolation::MissingCounterexampleWitness { .. })), "{label}: missing counterexample produced {errs:?}");
    let errs = expect_violation(&filter_witnesses(spec, |w| !w.is_positive()), &format!("{label}: no positive"));
    assert!(errs.iter().any(|v| matches!(v, IntentViolation::MissingPositiveWitness { .. })), "{label}: missing positive produced {errs:?}");
    let mut overlap = spec.clone();
    let mut mn = overlap.must_not.clone().into_inner();
    let first_hold = overlap.must_hold[0].as_str().to_string();
    mn.push(Text::new(format!("{first_hold}!")).expect("overlap"));
    overlap.must_not = NonEmpty::new(mn).expect("must_not");
    let errs = expect_violation(&chain_of(overlap), &format!("{label}: overlap"));
    assert!(errs.iter().any(|v| matches!(v, IntentViolation::BoundaryOverlap { .. })), "{label}: overlap produced {errs:?}");
}
#[rustfmt::skip]
fn assert_tightness_mutations(label: &str, spec: &IntentSpec) {
    let known_ce = spec.witnesses.iter().find(|w| !w.is_positive()).expect("counterexample").id().clone();
    let mut tight = spec.clone();
    tight.tightness_checks.push(TightnessCheck { kind: TightnessCheckKind::AdversarialSpecGaming {}, author_id: Text::new("claude-3").expect("author"), reviewer_id: Text::new("gpt-4").expect("reviewer"), surviving_exploits: vec![known_ce] });
    verify_intent_chain(&chain_of(tight.clone()), true).unwrap_or_else(|e| panic!("{label}: valid tightness failed: {e:?}"));
    let acceptance: Vec<Acceptance> = spec.witnesses.iter().filter_map(|w| match w.oracle() { Some(WitnessOracle::Test { name }) => Some(Acceptance::Test { name: name.clone() }), _ => None }).collect();
    let cross = contract_intent_violations(&tight, &acceptance, Some("claude-sonnet-4-5"));
    assert!(!cross.iter().any(|v| matches!(v, IntentViolation::SelfReviewedTightness { .. })), "{label}: cross-family tightness must pass: {cross:?}");
    let producer = contract_intent_violations(&tight, &acceptance, Some("openai/gpt-4o"));
    assert!(producer.iter().any(|v| matches!(v, IntentViolation::SelfReviewedTightness { actor_id, .. } if actor_id.as_str() == "gpt-4")), "{label}: producer-family reviewer must fail: {producer:?}");
    let mut self_review = tight.clone();
    self_review.tightness_checks[0].reviewer_id = Text::new("anthropic/claude-opus-4").expect("rv");
    let errs = expect_violation(&chain_of(self_review), &format!("{label}: self review"));
    assert!(errs.iter().any(|v| matches!(v, IntentViolation::SelfReviewedTightness { .. })), "{label}: self review produced {errs:?}");
    let mut unclosed = tight;
    unclosed.tightness_checks[0].surviving_exploits = vec![Text::new("c_unknown_exploit").expect("exploit")];
    let errs = expect_violation(&chain_of(unclosed), &format!("{label}: unclosed exploit"));
    assert!(errs.iter().any(|v| matches!(v, IntentViolation::UnclosedExploit { .. })), "{label}: unclosed exploit produced {errs:?}");
}
#[rustfmt::skip]
#[test]
fn phase18_all_55_specs_verify_strictly_and_anchor_real_oracles() {
    let root = repo_root();
    let (real_fns, real_targets) = real_rust_test_names(&root);
    let mut real_tests = real_fns.clone();
    real_tests.extend(real_targets);
    assert!(real_fns.contains("phase18_intent_spec_net_contract_oracle"), "phase18 oracle test function must be discovered");
    assert!(real_tests.contains("deep2_hardening"), "integration test targets must be discoverable");
    assert_eq!(ALL_SPECS.len(), 64);
    let mut on_disk = BTreeSet::new();
    for entry in fs::read_dir(root.join("spec/intent")).expect("spec/intent") {
        let path = entry.expect("entry").path();
        if path.extension().and_then(|e| e.to_str()) == Some("intent") && let Some(name) = path.file_name().and_then(|n| n.to_str()) { on_disk.insert(format!("spec/intent/{name}")); }
    }
    let listed: BTreeSet<String> = ALL_SPECS.iter().map(|label| (*label).to_string()).collect();
    assert_eq!(on_disk, listed, "workspace .intent inventory must match");
    for label in ALL_SPECS {
        let source = read_raw(&root, label);
        let chain = parse_chain(&source);
        let receipt = verify_intent_chain(&chain, true).unwrap_or_else(|violations| panic!("{label}: verify: {violations:?}"));
        assert_eq!(receipt.node_count, chain.nodes.len(), "{label}: node count");
        assert_eq!(receipt.edge_count, chain.edges.len(), "{label}: edge count");
        let json = serde_json::to_vec(&chain).expect("intent chain json");
        assert_eq!(parse_intent_document(&json).expect("json decode"), chain, "{label}: JSON round-trip must preserve the chain");
        for node in chain.nodes.iter() {
            for witness in node.witnesses.iter() {
                if let Some(WitnessOracle::Test { name }) = witness.oracle() {
                    assert!(real_tests.contains(name.as_str()), "{label}: test oracle '{}' has no real Rust test or target", name.as_str());
                }
            }
        }
    }
}
#[rustfmt::skip]
#[test]
fn phase18_new_specs_verify_and_anchor_every_rule() {
    let root = repo_root();
    let (real_fns, _) = real_rust_test_names(&root);
    for (label, node_name) in NEW_SPECS {
        let source = read_raw(&root, label);
        let chain = parse_chain(&source);
        let receipt = verify_intent_chain(&chain, true).unwrap_or_else(|violations| panic!("{label}: verify: {violations:?}"));
        assert_eq!((receipt.node_count, receipt.edge_count), (1, 0));
        let node = single_spec(&chain);
        assert_eq!(node.id.as_str(), node_name);
        for witness in node.witnesses.iter() {
            assert!(matches!(witness.oracle(), Some(WitnessOracle::Test { .. })), "{label}: witness '{}' must use a real test oracle", witness.id().as_str());
            if let Some(WitnessOracle::Test { name }) = witness.oracle() {
                assert!(real_fns.contains(name.as_str()), "{label}: oracle '{}' must resolve to a real #[test] fn in the workspace", name.as_str());
            }
        }
        assert_rule_map(label, &node);
    }
}
#[rustfmt::skip]
#[test]
fn phase18_specs_reject_adversarial_mutations_for_every_witness() {
    let root = repo_root();
    let (real_fns, _) = real_rust_test_names(&root);
    for (label, _) in NEW_SPECS {
        let source = read_raw(&root, label);
        let chain = parse_chain(&source);
        let spec = single_spec(&chain);
        assert_witness_mutations(label, &spec, &real_fns);
        assert_boundary_mutations(label, &spec);
        assert_tightness_mutations(label, &spec);
    }
}
#[rustfmt::skip]
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}
#[rustfmt::skip]
fn read_normalized(root: &Path, rel: &str) -> String {
    let path = root.join(rel);
    let body = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    body.split_whitespace().collect::<Vec<_>>().join(" ")
}
#[rustfmt::skip]
fn read_raw(root: &Path, rel: &str) -> String {
    let path = root.join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}
#[rustfmt::skip]
fn assert_contains_all(source: &str, rel: &str, needles: &[&str]) {
    for needle in needles {
        assert!(source.contains(needle), "{rel} must contain contract anchor: {needle}");
    }
}
#[rustfmt::skip]
fn assert_absent_all(source: &str, rel: &str, needles: &[&str]) {
    for needle in needles {
        assert!(!source.contains(needle), "{rel} must not contain retired or unsafe anchor: {needle}");
    }
}
// ===========================================================================
// Spec 53: Redaction single-pass Cow fast paths, rule families, and policies
// ===========================================================================
#[rustfmt::skip]
fn assert_redact_source(root: &Path) {
    let rel = "crates/spawn-core/src/redact.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &[
        r"fn run_cow<'a>(text: &'a str, policy: Policy, mut trace: Option<&mut Trace>) -> Cow<'a, str> { let mut text = Cow::Borrowed(text); text = apply(text, |s| private_keys(s, policy, trace.as_deref_mut())); text = apply(text, |s| prefixed_keys(s, trace.as_deref_mut())); text = apply(text, |s| bearer(s, trace.as_deref_mut())); text = apply(text, |s| headers(s, trace.as_deref_mut())); text = apply(text, |s| userinfo(s, trace.as_deref_mut())); text = apply(text, |s| json_keys(s, trace.as_deref_mut())); text = apply(text, |s| flags(s, trace.as_deref_mut())); apply(text, |s| assignments(s, trace)) }",
        r"fn apply(input: Cow<'_, str>, step: impl FnOnce(&str) -> Cow<'_, str>) -> Cow<'_, str> { if let Cow::Owned(out) = step(&input) { return Cow::Owned(out); } input }",
        r"fn redact_in_place(text: &mut String) -> bool { if let Cow::Owned(out) = run_cow(text, Policy::Log, None) { *text = out; return true; } false }",
        r"fn rewrite_bytes<'a>( text: &'a str, rule: &'static str, mut trace: Option<&mut Trace>, trigger: impl Fn(u8) -> bool, mut step: impl FnMut(&[u8], usize) -> Result<(usize, usize), usize>, ) -> Cow<'a, str> { let bytes = text.as_bytes(); let mut out: Option<String> = None; let mut copied = 0usize; let mut at = 0usize; while let Some(offset) = bytes[at..].iter().position(|&b| trigger(b)) { at += offset;",
        r"match out { Some(mut buf) => { buf.push_str(&text[copied..]); Cow::Owned(buf) } None => Cow::Borrowed(text), }",
        r#"const PREFIXES: [(&str, usize); 7] = [ ("github_pat_", 20), ("ghp_", 20), ("gho_", 20), ("ghu_", 20), ("ghs_", 20), ("ghr_", 20), ("sk-", 16), ];"#,
        r"const STRAY_KEY_ROW: usize = 60;",
        r"let stray = row.len() >= STRAY_KEY_ROW && key_row(row).is_some_and(|token| { token.len() >= STRAY_KEY_ROW && token.bytes().any(|byte| byte.is_ascii_uppercase()) && token.bytes().any(|byte| byte.is_ascii_lowercase())",
        r"&& (policy == Policy::Log || token.bytes().any(|byte| !byte.is_ascii_alphabetic())) });",
        r"pub fn redact_strings(value: &mut Value) { match value { Value::String(text) => { redact_in_place(text); } Value::Array(items) => items.iter_mut().for_each(redact_strings), Value::Object(fields) => { if fields .keys() .all(|key| matches!(run_cow(key, Policy::Log, None), Cow::Borrowed(_))) { fields.values_mut().for_each(redact_strings); return; }",
        r#"pub(crate) fn safe_key(text: &str) -> String { if matches!(run_cow(text, Policy::Log, None), Cow::Owned(_)) { redacted_key(text) } else if text .strip_prefix(REDACTED) .is_some_and(|rest| rest.starts_with(':')) || text.starts_with("literal:") { format!("literal:sha256:{}", key_digest(text)) } else { text.to_string() } }"#,
        r"EventKind::ToolStarted { summary: Some(summary), summary_whole, .. } => *summary_whole &= !redact_in_place(summary),",
        r"EventKind::ModelUsage { message_id, model, .. } => { *message_id = safe_key(message_id); redact_in_place(model); }",
        r"pub fn redact_traced(text: &str) -> (String, Vec<RedactionHit>) { let mut trace = Trace::default(); let out = run_cow(text, Policy::Log, Some(&mut trace)).into_owned(); (out, trace.hits) }",
        r#"fn flags<'a>(text: &'a str, trace: Option<&mut Trace>) -> Cow<'a, str> { let trigger = |b| b == b'-'; let mut scanned = 0usize; let mut line_start = 0usize; let mut seen_mysql = false; let mut seen_mariadb = false; rewrite_bytes(text, "credential-flag", trace, trigger, |bytes, at| { if at < scanned { scanned = 0; line_start = 0; seen_mysql = false; seen_mariadb = false; } let mut from = scanned; while from < at { let seg_end = bytes[from..at] .iter() .position(|&b| b == b'\n') .map_or(at, |offset| from + offset); let overlap = from.saturating_sub(6).max(line_start); let segment = &bytes[overlap..seg_end]; if !seen_mysql && contains_ignore_ascii_case(segment, b"mysql") { seen_mysql = true; } if !seen_mariadb && contains_ignore_ascii_case(segment, b"mariadb") { seen_mariadb = true; } if seg_end == at { break; } line_start = seg_end + 1; seen_mysql = false; seen_mariadb = false; from = seg_end + 1; } scanned = at;"#,
    ]);
}
#[rustfmt::skip]
#[test]
fn redact_engine_cow_policies_and_traces_behavior() {
    assert_redact_clean_and_clean_json();
    assert_redact_rule_families();
    assert_redact_policy_and_traces();
    assert_redact_secret_json_and_tool_events();
    assert_redact_model_usage_keys();
}
#[rustfmt::skip]
fn assert_redact_clean_and_clean_json() {
    use spawn_core::event::EventKind;
    use spawn_core::redact::{redact, redact_event, redact_record, redact_strings, redact_traced};
    for sample in [
        "engine failed: exit status 1 while reading /tmp/session.log",
        "{\"event\":\"turn_completed\",\"session\":\"s-1\",\"duration_ms\":42}",
        "no credentials here — unicode ünïcödé stays as it is",
        "",
    ] {
        assert_eq!(redact(sample), sample);
        assert_eq!(redact_record(sample), sample);
        let (out, hits) = redact_traced(sample);
        assert_eq!(out, sample);
        assert!(hits.is_empty(), "clean sample must not trace hits: {hits:?}");
    }
    let mut clean_json = json!({"event": "turn_completed", "nested": {"k": "v"}});
    let original = clean_json.clone();
    redact_strings(&mut clean_json);
    assert_eq!(clean_json, original);
    let mut clean_event = EventKind::ToolStarted { tool_name: "bash".into(), tool_use_id: "t1".into(), summary: Some("ls -la".into()), summary_whole: true };
    redact_event(&mut clean_event);
    match &clean_event {
        EventKind::ToolStarted { summary, summary_whole, .. } => {
            assert_eq!(summary.as_deref(), Some("ls -la"));
            assert!(*summary_whole);
        }
        _ => panic!("unexpected event"),
    }
}
#[rustfmt::skip]
fn assert_redact_rule_families() {
    use spawn_core::redact::{REDACTED, elided_sk_key_len, redact};
    let block = concat!(
        "-----BEGIN ",
        "RSA PRIVATE ",
        "KEY-----\nMIIEowIBAAKCAQEA\n-----END ",
        "RSA PRIVATE ",
        "KEY-----"
    );
    assert_eq!(redact(block), REDACTED);
    let prefixed = concat!("ghp_", "abcdefghijklmnopqrstuvwxyz012345");
    assert_eq!(redact(&format!("token {prefixed} end")), "token [redacted] end");
    assert_eq!(elided_sk_key_len(concat!("sk-", "proj-...abcd1234").as_bytes()), Some(19));
    assert_eq!(redact(concat!("sk-", "proj-...abcd1234")), REDACTED);
    assert_eq!(redact(concat!("key AKIA", "IOSFODNN7EXAMPLE done")), "key [redacted] done");
    assert_eq!(redact("Authorization: Bearer abcdefgh12345678"), "Authorization: Bearer [redacted]");
    assert_eq!(redact("X-Api-Key: abc123def"), "X-Api-Key: [redacted]");
    assert_eq!(redact("https://alice:s3cr3t@example.com/repo"), "https://alice:[redacted]@example.com/repo");
    assert_eq!(redact(r#"{"PassWord": "hunter2"}"#), r#"{"PassWord": "[redacted]"}"#);
    assert_eq!(redact("sshpass -p s3cr3t host"), "sshpass -p [redacted] host");
    assert_eq!(redact("mysql -uroot -psecret db"), "mysql -uroot -p[redacted] db");
    assert_eq!(redact("curl -u user:secret"), "curl -u user:[redacted]");
    assert_eq!(redact("api_TOKEN=abc123"), "api_TOKEN=[redacted]");
}
#[rustfmt::skip]
fn assert_redact_policy_and_traces() {
    use spawn_core::redact::{REDACTED, redact, redact_record, redact_record_traced, redact_traced};
    let prefixed = concat!("ghp_", "abcdefghijklmnopqrstuvwxyz012345");
    let block = concat!(
        "-----BEGIN ",
        "RSA PRIVATE ",
        "KEY-----\nMIIEowIBAAKCAQEA\n-----END ",
        "RSA PRIVATE ",
        "KEY-----"
    );
    let pure_alpha = "AbCdEfGhIjKlMnOpQrStUvWxYzAbCdEfGhIjKlMnOpQrStUvWxYzAbCdEfGh";
    assert_eq!(pure_alpha.len(), 60);
    let with_digits = "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789AbCdEfGhIjKlMnOpQrStUvWxYz";
    assert_eq!(with_digits.len(), 62);
    assert_eq!(redact(pure_alpha), REDACTED);
    assert_eq!(redact_record(pure_alpha), pure_alpha);
    let (record_out, record_hits) = redact_record_traced(pure_alpha);
    assert_eq!(record_out, pure_alpha);
    assert!(record_hits.is_empty());
    assert_eq!(redact(with_digits), REDACTED);
    assert_eq!(redact_record(with_digits), REDACTED);
    let (prefixed_out, prefixed_hits) = redact_traced(&format!("token {prefixed} end"));
    assert_eq!(prefixed_out, "token [redacted] end");
    assert!(prefixed_hits.iter().any(|hit| hit.rule == "prefixed-key" && hit.matched == prefixed));
    let (bearer_out, bearer_hits) = redact_traced("bearer abcdefgh12345678");
    assert_eq!(bearer_out, "bearer [redacted]");
    assert!(bearer_hits.iter().any(|hit| hit.rule == "bearer-token" && hit.matched == "abcdefgh12345678"));
    let (_, header_hits) = redact_traced("X-Api-Key: abc123def");
    assert!(header_hits.iter().any(|hit| hit.rule == "credential-header" && hit.matched == "abc123def"));
    let (userinfo_out, userinfo_hits) = redact_traced("https://alice:s3cr3t@example.com/repo");
    assert_eq!(userinfo_out, "https://alice:[redacted]@example.com/repo");
    assert!(userinfo_hits.iter().any(|hit| hit.rule == "url-userinfo" && hit.matched == "s3cr3t"));
    let (_, json_hits) = redact_traced(r#"{"api_key":"secretval"}"#);
    assert!(json_hits.iter().any(|hit| hit.rule == "json-secret-key" && hit.matched == "secretval"));
    let (flag_out, flag_hits) = redact_traced("curl -u user:secret");
    assert_eq!(flag_out, "curl -u user:[redacted]");
    assert!(flag_hits.iter().any(|hit| hit.rule == "credential-flag" && hit.matched == "secret"));
    let (assign_out, assign_hits) = redact_traced("api_TOKEN=abc123");
    assert_eq!(assign_out, "api_TOKEN=[redacted]");
    assert!(assign_hits.iter().any(|hit| hit.rule == "secret-assignment" && hit.matched == "abc123"));
    let (block_out, block_hits) = redact_traced(block);
    assert_eq!(block_out, REDACTED);
    assert!(block_hits.iter().any(|hit| hit.rule == "private-key-block" && hit.matched == block));
    let (_, stray_hits) = redact_traced(with_digits);
    assert!(stray_hits.iter().any(|hit| hit.rule == "stray-key-row" && hit.matched == with_digits));
}
#[rustfmt::skip]
fn assert_redact_secret_json_and_tool_events() {
    use spawn_core::event::EventKind;
    use spawn_core::redact::{redact_event, redact_strings};
    let mut secret_map = serde_json::Map::new();
    secret_map.insert(concat!("sk-", "ant-0123456789abcdef").to_string(), json!(1));
    secret_map.insert(concat!("sk-", "ant-fedcba9876543210").to_string(), json!(2));
    secret_map.insert("flags".to_string(), json!(["--password=hunter2"]));
    let mut secret_json = serde_json::Value::Object(secret_map);
    redact_strings(&mut secret_json);
    assert_eq!(secret_json["[redacted]"], json!(1));
    assert_eq!(secret_json["[redacted]#1"], json!(2));
    assert_eq!(secret_json["flags"][0], json!("--password=[redacted]"));
    let mut dirty_event = EventKind::ToolStarted { tool_name: "bash".into(), tool_use_id: "t2".into(), summary: Some("curl -u user:secret".into()), summary_whole: true };
    redact_event(&mut dirty_event);
    match &dirty_event {
        EventKind::ToolStarted { summary, summary_whole, .. } => {
            assert_eq!(summary.as_deref(), Some("curl -u user:[redacted]"));
            assert!(!*summary_whole);
        }
        _ => panic!("unexpected event"),
    }
}
#[rustfmt::skip]
fn assert_redact_model_usage_keys() {
    use spawn_core::event::EventKind;
    use spawn_core::redact::redact_event;
    let prefixed = concat!("ghp_", "abcdefghijklmnopqrstuvwxyz012345");
    let mut usage = EventKind::ModelUsage { message_id: prefixed.to_string(), model: "claude-sonnet-4".into(), at_ms: 0, input_tokens: 0, output_tokens: 0, cache_write_tokens: 0, cache_read_tokens: 0 };
    redact_event(&mut usage);
    match &usage {
        EventKind::ModelUsage { message_id, model, .. } => {
            assert!(message_id.starts_with("[redacted]:sha256:"), "{message_id}");
            assert_eq!(model, "claude-sonnet-4");
        }
        _ => panic!("unexpected event"),
    }
    let mut literal = EventKind::ModelUsage { message_id: "literal:abc".into(), model: "m".into(), at_ms: 0, input_tokens: 0, output_tokens: 0, cache_write_tokens: 0, cache_read_tokens: 0 };
    redact_event(&mut literal);
    match &literal {
        EventKind::ModelUsage { message_id, .. } => assert!(message_id.starts_with("literal:sha256:"), "{message_id}"),
        _ => panic!("unexpected event"),
    }
}
#[rustfmt::skip]
#[test]
fn redact_engine_source_contract() { assert_redact_source(&repo_root()); }
#[rustfmt::skip]
#[test]
fn redact_engine_refusal_contract() {
    use spawn_core::redact::{REDACTED, redact, redact_record, redact_strings};
    let root = repo_root();
    assert_redact_source(&root);
    let rel = "crates/spawn-core/src/redact.rs";
    assert_absent_all(&read_normalized(&root, rel), rel, &[
        r"fn text_of(bytes: Vec<u8>) -> String",
        r"fn rewrite_bytes( text: &'a str, rule: &'static str, mut trace: Option<&mut Trace>, mut step: impl FnMut(&[u8], usize) -> Result<(usize, usize), usize>, ) -> String",
        r"let line_start = bytes[..at] .iter() .rposition(|&b| b == b'\n')",
        r"let clean = |text: &mut String| *text = redact(text);",
    ]);
    assert_eq!(redact(concat!("ghp_", "abcdefghijklmnopqrstuvwxyz012345")), REDACTED);
    assert_eq!(redact("Authorization: Bearer abcdefgh12345678"), "Authorization: Bearer [redacted]");
    assert_eq!(redact("X-Api-Key: abc123def"), "X-Api-Key: [redacted]");
    assert_eq!(redact("https://alice:s3cr3t@example.com/repo"), "https://alice:[redacted]@example.com/repo");
    assert_eq!(redact(r#"{"PassWord": "hunter2"}"#), r#"{"PassWord": "[redacted]"}"#);
    assert_eq!(redact("curl -u user:secret"), "curl -u user:[redacted]");
    assert_eq!(redact("api_TOKEN=abc123"), "api_TOKEN=[redacted]");
    let pure_alpha = "AbCdEfGhIjKlMnOpQrStUvWxYzAbCdEfGhIjKlMnOpQrStUvWxYzAbCdEfGh";
    assert_eq!(redact(pure_alpha), REDACTED);
    assert_eq!(redact_record(pure_alpha), pure_alpha);
    assert_eq!(redact_record("AbCdEfGhIjKlMnOpQrStUvWxYz0123456789AbCdEfGhIjKlMnOpQrStUvWxYz"), REDACTED);
    let mut clean = json!({"event": "turn_completed"});
    redact_strings(&mut clean);
    assert_eq!(clean, json!({"event": "turn_completed"}));
}
// ===========================================================================
// Spec 54: Feature priority fatality, heat, blast scoring and task bands
// ===========================================================================
#[rustfmt::skip]
fn assert_feature_priority_source(root: &Path) {
    let rel = "crates/spawn-core/src/feature_priority.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &[
        r"pub const AGING_STEP_MS: i64 = 30 * 60 * 1_000;",
        r#"pub fn parse(raw: &str) -> Option<Self> { match raw.trim() { "main" | "main_chain" => Some(Self::Main), "core" | "core_chain" => Some(Self::Core), "support" | "support_chain" => Some(Self::Support), _ => None, } }"#,
        r"pub fn fatality_base(self) -> u32 { to_u32(spawn_feature_priority_fatality_base(to_cairn_tier(self))) }",
        r"pub fn from_score(score: u32) -> Self { from_cairn_band(spawn_feature_priority_band_from_score(i64::from(score))) }",
        r"pub fn gate_job_priority(self, is_main_green_repair: bool) -> i32 { i32::try_from(spawn_feature_priority_gate_job_priority( to_cairn_band(self), is_main_green_repair, )) .unwrap_or(0) }",
        r"pub fn queue_rank(self) -> u8 { u8::try_from(spawn_feature_priority_queue_rank(to_cairn_band(self))).unwrap_or(2) }",
        r"pub fn aged(self, wait_ms: i64) -> Self { from_cairn_band(spawn_feature_priority_aged_band( to_cairn_band(self), wait_ms, )) }",
        r"pub fn aged_gate_job_priority(self, is_main_green_repair: bool, wait_ms: i64) -> i32 { i32::try_from(spawn_feature_priority_aged_gate_job_priority( to_cairn_band(self), is_main_green_repair, wait_ms, )) .unwrap_or(0) }",
        r"pub fn wsjf_priority_key(score: u32, wait_ms: i64, est_effort_min: u32) -> (u8, u32) { let eff_band = PriorityBand::from_score(score).aged(wait_ms); let eff_min = u64::from(est_effort_min.max(1)); let denom = (eff_min * 10_000).isqrt().max(1); let wsjf_x100 = (u64::from(score) * 10_000) / denom; let clamped = u32::try_from(wsjf_x100).unwrap_or(u32::MAX); (eff_band.queue_rank(), u32::MAX - clamped) }",
        r"pub enum EffectProbeState {",
        r"impl Default for EffectProbeState { fn default() -> Self { Self::NotDeclared {} } }",
        r#"pub fn is_code_hotspot(path: &str) -> bool { let p = path.trim_start_matches("./"); if p.is_empty() || p.starts_with("docs/") || matches!( p, "Cargo.lock" | "pnpm-lock.yaml" | "web/pnpm-lock.yaml" | "package-lock.json" ) { return false; } !p.rsplit('.') .next() .filter(|_| p.contains('.')) .is_some_and(|e| e.eq_ignore_ascii_case("md") || e.eq_ignore_ascii_case("txt")) }"#,
        r#"fn has_cross_repo_surface(files: &[String], tags: &[String]) -> bool { tags.iter().any(|t| { matches!( t.as_str(), "cross-repo" | "wire-protocol" | "protocol" | "cairn" ) }) || files.iter().map(|s| s.trim_start_matches("./")).any(|p| { p.starts_with("crates/spawn-node-proto/") || p.starts_with("spec/cairn/") || p == "docs/node-protocol-v1.md" }) }"#,
        r#"fn unproven_penalty_for(cap: &CapabilityInput<'_>, signals: &LiveSignals<'_>) -> u32 { let live_truth = match signals.truth_kinds.get(cap.id).copied() { Some("live") => SpawnFeaturePriorityLiveTruth::Live, Some("verified") => SpawnFeaturePriorityLiveTruth::Verified, Some(_) => SpawnFeaturePriorityLiveTruth::Other, None => SpawnFeaturePriorityLiveTruth::Absent, }; to_u32(spawn_feature_priority_unproven_penalty( to_cairn_effect(cap.effect_state), live_truth, cap.has_verification_spec, )) }"#,
        r#"pub fn from_git_log_output(stdout: &str) -> Self { let (mut churn, mut cid, mut seen) = (Self::default(), 0u32, BTreeSet::new()); for line in stdout.lines().map(str::trim).filter(|s| !s.is_empty()) { if line.starts_with("COMMIT:") { cid = cid.saturating_add(1); seen.clear(); } else if cid > 0 && is_code_hotspot(line) && seen.insert(line) { churn.file_commits.entry(line.into()).or_default().push(cid); } } churn }"#,
        r"pub fn top_hotspots(&self, limit: usize) -> Vec<HotspotRow> { let mut rows: Vec<_> = self .file_commits .iter() .filter(|(p, _)| is_code_hotspot(p)) .map(|(path, c)| HotspotRow { path: path.clone(), commits: c.len(), }) .collect(); rows.sort_by(|a, b| b.commits.cmp(&a.commits).then_with(|| a.path.cmp(&b.path))); rows.truncate(limit); rows }",
        r"let share = (100 / owners.get(p).copied().unwrap_or(1).max(1) as u64).max(1); for &cid in churn.file_commits.get(p).into_iter().flatten() { let e = credit.entry(cid).or_insert(0); *e = (*e).max(share); } }",
        r"let cross = has_cross_repo_surface(cap.files, cap.tags); let eff_fan = usize::try_from(spawn_feature_priority_cross_repo_effective_fan( sat_i64(cap.fan_in as u64), cross, )) .unwrap_or(usize::MAX);",
        r"let heat_score = to_u32(spawn_feature_priority_normalize_pct( sat_i64(centi), sat_i64(max_centi), )); let blast_score = to_u32(spawn_feature_priority_normalize_pct( sat_i64(eff_fan as u64), sat_i64(max_fan as u64), )); let fatality_score = to_u32(spawn_feature_priority_fatality_score( to_cairn_tier(cap.chain_tier), i64::from(unproven_penalty), sat_i64(friction_hits as u64), )); let priority_score = to_u32(spawn_feature_priority_weighted_priority_score( i64::from(fatality_score), i64::from(heat_score), i64::from(blast_score), to_cairn_effect(cap.effect_state), ));",
        r"caps.sort_by(|a, b| { b.priority_score .cmp(&a.priority_score) .then_with(|| b.heat_score.cmp(&a.heat_score)) .then_with(|| a.id.cmp(&b.id)) });",
        r"fn chain_rollups(caps: &[CapabilityPriority]) -> Vec<ChainRollup> { let mut m: BTreeMap<ChainTier, [usize; 6]> = BTreeMap::new();",
        r"pub fn task_priority_band<S1: BuildHasher, S2: BuildHasher>( task_objective: Option<u32>, task_brief: &str, objective_features: &HashMap<u32, String, S1>, priorities: &HashMap<String, CapabilityPriority, S2>, ) -> PriorityBand { let mut best = task_objective .and_then(|o| objective_features.get(&o)) .and_then(|f| priorities.get(f)) .map_or(PriorityBand::P2, |c| c.band); for (id, cap) in priorities { if task_brief.contains(id.as_str()) { best = best.min(cap.band); } } best }",
    ]);
}
#[rustfmt::skip]
#[test]
fn feature_priority_engine_behavior_oracle() {
    assert_priority_tiers_bands_and_aging();
    assert_priority_churn_and_hotspots();
    assert_priority_shared_and_scoring();
    assert_priority_task_bands();
}
#[rustfmt::skip]
fn assert_priority_tiers_bands_and_aging() {
    use spawn_core::feature_priority::{AGING_STEP_MS, ChainTier, PriorityBand, wsjf_priority_key};
    assert_eq!(ChainTier::parse(" main "), Some(ChainTier::Main));
    assert_eq!(ChainTier::parse("main_chain"), Some(ChainTier::Main));
    assert_eq!(ChainTier::parse("core"), Some(ChainTier::Core));
    assert_eq!(ChainTier::parse("core_chain"), Some(ChainTier::Core));
    assert_eq!(ChainTier::parse("support"), Some(ChainTier::Support));
    assert_eq!(ChainTier::parse("support_chain"), Some(ChainTier::Support));
    assert_eq!(ChainTier::parse("other"), None);
    assert_eq!(ChainTier::Main.fatality_base(), 85);
    assert_eq!(ChainTier::Core.fatality_base(), 60);
    assert_eq!(ChainTier::Support.fatality_base(), 30);
    assert_eq!(ChainTier::Main.chain_name(), "main_chain");
    assert_eq!(ChainTier::Core.chain_name(), "core_chain");
    assert_eq!(ChainTier::Support.chain_name(), "support_chain");
    assert_eq!(PriorityBand::from_score(75), PriorityBand::P0);
    assert_eq!(PriorityBand::from_score(74), PriorityBand::P1);
    assert_eq!(PriorityBand::from_score(50), PriorityBand::P1);
    assert_eq!(PriorityBand::from_score(49), PriorityBand::P2);
    assert_eq!(PriorityBand::from_score(0), PriorityBand::P2);
    assert_eq!(PriorityBand::from_score(100), PriorityBand::P0);
    assert_eq!(PriorityBand::P0.as_str(), "P0");
    assert_eq!(PriorityBand::P1.as_str(), "P1");
    assert_eq!(PriorityBand::P2.as_str(), "P2");
    assert_eq!(PriorityBand::P0.gate_job_priority(false), 6);
    assert_eq!(PriorityBand::P1.gate_job_priority(false), 3);
    assert_eq!(PriorityBand::P2.gate_job_priority(false), 0);
    assert_eq!(PriorityBand::P0.gate_job_priority(true), 8);
    assert_eq!(PriorityBand::P2.gate_job_priority(true), 8);
    assert_eq!(PriorityBand::P0.queue_rank(), 0);
    assert_eq!(PriorityBand::P1.queue_rank(), 1);
    assert_eq!(PriorityBand::P2.queue_rank(), 2);
    assert_eq!(PriorityBand::P2.aged(i64::MIN), PriorityBand::P2);
    assert_eq!(PriorityBand::P2.aged(0), PriorityBand::P2);
    assert_eq!(PriorityBand::P2.aged(AGING_STEP_MS - 1), PriorityBand::P2);
    assert_eq!(PriorityBand::P2.aged(AGING_STEP_MS), PriorityBand::P1);
    assert_eq!(PriorityBand::P2.aged(2 * AGING_STEP_MS - 1), PriorityBand::P1);
    assert_eq!(PriorityBand::P2.aged(2 * AGING_STEP_MS), PriorityBand::P0);
    assert_eq!(PriorityBand::P2.aged(i64::MAX), PriorityBand::P0);
    assert_eq!(PriorityBand::P1.aged(0), PriorityBand::P1);
    assert_eq!(PriorityBand::P1.aged(AGING_STEP_MS), PriorityBand::P0);
    assert_eq!(PriorityBand::P0.aged(-5), PriorityBand::P0);
    let day = 24 * 60 * 60 * 1_000;
    assert_eq!(PriorityBand::P2.aged_gate_job_priority(false, day), 6);
    assert_eq!(PriorityBand::P2.aged_gate_job_priority(true, 0), 8);
    assert!(PriorityBand::P0.aged_gate_job_priority(true, 0) > PriorityBand::P2.aged_gate_job_priority(false, day));
    assert!(wsjf_priority_key(80, 0, 2) < wsjf_priority_key(85, 0, 20));
    assert_eq!(wsjf_priority_key(80, 0, 0), wsjf_priority_key(80, 0, 1));
    assert!(wsjf_priority_key(30, 2 * AGING_STEP_MS, 5) < wsjf_priority_key(70, 0, 1));
    assert!(wsjf_priority_key(75, 0, 100) < wsjf_priority_key(74, 0, 1));
}
#[rustfmt::skip]
fn assert_priority_churn_and_hotspots() {
    use spawn_core::feature_priority::{GitChurn, is_code_hotspot};
    assert!(is_code_hotspot("crates/a.rs"));
    assert!(is_code_hotspot("./crates/a.rs"));
    assert!(!is_code_hotspot("docs/feature-map/registry.json"));
    assert!(!is_code_hotspot("Cargo.lock"));
    assert!(!is_code_hotspot("web/pnpm-lock.yaml"));
    assert!(!is_code_hotspot("README.md"));
    assert!(!is_code_hotspot("notes.TXT"));
    assert!(!is_code_hotspot(""));
    let log = "COMMIT:aaa\ndocs/feature-map/registry.json\ncrates/a.rs\ncrates/a.rs\nCargo.lock\nCOMMIT:bbb\ncrates/a.rs\ncrates/b.rs\n";
    let churn = GitChurn::from_git_log_output(log);
    assert_eq!(churn.file_commits.len(), 2);
    assert_eq!(churn.file_commits["crates/a.rs"], vec![1, 2]);
    let hotspots = churn.top_hotspots(1);
    assert_eq!(hotspots.len(), 1);
    assert_eq!(hotspots[0].path, "crates/a.rs");
    assert_eq!(hotspots[0].commits, 2);
}
#[rustfmt::skip]
fn assert_priority_shared_and_scoring() {
    use spawn_core::feature_priority::{CapabilityInput, CapabilityPriority, ChainTier, EffectProbeState, GitChurn, LiveSignals, PriorityBand, compute_priority, score_capabilities};
    let shared_files = vec!["crates/shared.rs".to_string()];
    let shared_inputs = [
        CapabilityInput { id: "a", domain: "d", chain_tier: ChainTier::Main, has_verification_spec: true, effect_state: EffectProbeState::NotDeclared {}, files: &shared_files, tags: &[], fan_in: 0 },
        CapabilityInput { id: "b", domain: "d", chain_tier: ChainTier::Main, has_verification_spec: true, effect_state: EffectProbeState::NotDeclared {}, files: &shared_files, tags: &[], fan_in: 0 },
    ];
    let shared_churn = GitChurn { file_commits: HashMap::from([("crates/shared.rs".into(), vec![1, 2, 3])]) };
    let shared_report = score_capabilities(&shared_inputs, &shared_churn, &LiveSignals::default());
    assert_eq!(shared_report.capabilities.len(), 2);
    for cap in &shared_report.capabilities {
        assert_eq!(cap.churn_commits, 2);
        assert_eq!(cap.heat_score, 100);
    }
    assert_eq!(shared_report.capabilities[0].id, "a");
    assert_eq!(shared_report.capabilities[1].id, "b");
    let reg = json!({"features": [
        {"id": "cap-solo", "kind": "capability", "parent": "dom", "chain_tier": "main", "files": ["crates/a.rs"], "verification": {}},
        {"id": "cap-active", "kind": "capability", "parent": "dom", "chain_tier": "core", "files": ["crates/b.rs"], "verification": {}, "effect_probe": {"kind": "http_health"}},
        {"id": "cap-live", "kind": "capability", "parent": "dom", "chain_tier": "core", "files": ["crates/c.rs"], "verification": {}},
        {"id": "cap-parked", "kind": "capability", "parent": "dom", "chain_tier": "main", "files": ["crates/d.rs"], "verification": {}, "effect_probe": {"kind": "parked_until_consumer", "consumer": "x", "reason": "y"}},
        {"id": "cap-xrepo", "kind": "capability", "parent": "dom", "chain_tier": "main", "files": ["crates/spawn-node-proto/src/lib.rs"], "verification": {}},
        {"id": "cap-friction", "kind": "capability", "parent": "dom", "chain_tier": "support", "files": ["crates/e.rs"], "verification": {}, "relations": [{"kind": "depends_on", "target": "cap-solo"}]},
        {"id": "dom", "kind": "domain", "parent": "", "files": []}
    ]});
    let churn = GitChurn { file_commits: HashMap::from([("crates/a.rs".into(), vec![1, 2, 3])]) };
    let mut signals = LiveSignals::default();
    signals.truth_kinds.insert("cap-solo", "live");
    signals.truth_kinds.insert("cap-active", "verified");
    signals.truth_kinds.insert("cap-live", "live");
    signals.truth_kinds.insert("cap-parked", "unproven");
    signals.truth_kinds.insert("cap-xrepo", "live");
    signals.truth_kinds.insert("cap-friction", "live");
    signals.friction_hits.insert("cap-friction".into(), 5);
    let report = compute_priority(&reg, &churn, &signals);
    let by_id: HashMap<&str, &CapabilityPriority> = report.capabilities.iter().map(|c| (c.id.as_str(), c)).collect();
    assert_eq!(report.capabilities[0].id, "cap-solo");
    let solo = by_id["cap-solo"];
    assert_eq!((solo.fatality_score, solo.heat_score, solo.blast_score, solo.priority_score, solo.churn_commits, solo.fan_in), (85, 100, 25, 80, 3, 1));
    assert_eq!(solo.band, PriorityBand::P0);
    assert!(!solo.cross_repo);
    assert!(solo.verified);
    let active = by_id["cap-active"];
    assert_eq!((active.unproven_penalty, active.fatality_score, active.priority_score), (10, 70, 38));
    assert!(!active.verified);
    let live = by_id["cap-live"];
    assert_eq!((live.unproven_penalty, live.fatality_score, live.priority_score), (0, 60, 33));
    assert!(live.verified);
    let parked = by_id["cap-parked"];
    assert_eq!((parked.unproven_penalty, parked.priority_score), (0, 25));
    assert_eq!(parked.band, PriorityBand::P2);
    assert!(parked.verified);
    let xrepo = by_id["cap-xrepo"];
    assert_eq!((xrepo.priority_score, xrepo.blast_score), (61, 100));
    assert_eq!(xrepo.band, PriorityBand::P1);
    assert!(xrepo.cross_repo);
    let friction = by_id["cap-friction"];
    assert_eq!((friction.friction_hits, friction.fatality_score, friction.priority_score), (5, 45, 24));
    assert_eq!(friction.band, PriorityBand::P2);
    assert_eq!(report.chains.len(), 3);
    assert_eq!(report.chains[0].chain, "main_chain");
    assert_eq!((report.chains[0].capabilities, report.chains[0].p0_count, report.chains[0].p1_count, report.chains[0].p2_count, report.chains[0].total_churn, report.chains[0].avg_priority), (3, 1, 1, 1, 3, 55));
    assert_eq!((report.chains[1].chain, report.chains[1].avg_priority), ("core_chain", 35));
    assert_eq!((report.chains[2].chain, report.chains[2].capabilities, report.chains[2].avg_priority), ("support_chain", 1, 24));
    assert_eq!(report.capabilities.len(), 6);
}
#[rustfmt::skip]
fn assert_priority_task_bands() {
    use spawn_core::feature_priority::{CapabilityPriority, GitChurn, LiveSignals, PriorityBand, compute_priority, task_priority_band};
    let reg = json!({"features": [
        {"id": "cap-solo", "kind": "capability", "parent": "dom", "chain_tier": "main", "files": ["crates/a.rs"], "verification": {}},
        {"id": "cap-xrepo", "kind": "capability", "parent": "dom", "chain_tier": "main", "files": ["crates/spawn-node-proto/src/lib.rs"], "verification": {}}
    ]});
    let mut signals = LiveSignals::default();
    signals.truth_kinds.insert("cap-solo", "live");
    signals.truth_kinds.insert("cap-xrepo", "live");
    let churn = GitChurn { file_commits: HashMap::from([("crates/a.rs".into(), vec![1, 2, 3])]) };
    let report = compute_priority(&reg, &churn, &signals);
    let priorities: HashMap<String, CapabilityPriority> = report.capabilities.into_iter().map(|c| (c.id.clone(), c)).collect();
    let obj_feats = HashMap::from([(7, "cap-xrepo".to_string())]);
    assert_eq!(task_priority_band(Some(7), "unrelated brief", &obj_feats, &priorities), PriorityBand::P1);
    assert_eq!(task_priority_band(None, "fix cap-solo regression", &obj_feats, &priorities), PriorityBand::P0);
    assert_eq!(task_priority_band(Some(7), "also cap-solo", &obj_feats, &priorities), PriorityBand::P0);
    assert_eq!(task_priority_band(Some(7), "misc cleanup", &obj_feats, &priorities), PriorityBand::P1);
    assert_eq!(task_priority_band(None, "misc cleanup", &obj_feats, &priorities), PriorityBand::P2);
    assert_eq!(task_priority_band(Some(99), "misc cleanup", &obj_feats, &priorities), PriorityBand::P2);
}
#[rustfmt::skip]
#[test]
fn feature_priority_source_contract() { assert_feature_priority_source(&repo_root()); }
#[rustfmt::skip]
#[test]
fn feature_priority_refusal_contract() {
    use spawn_core::feature_priority::{ChainTier, GitChurn, LiveSignals, PriorityBand, compute_priority, is_code_hotspot, task_priority_band};
    let root = repo_root();
    assert_feature_priority_source(&root);
    let rel = "crates/spawn-core/src/feature_priority.rs";
    assert_absent_all(&read_normalized(&root, rel), rel, &[
        r"const CROSS_REPO_FAN_BONUS: usize = 0;",
        r"EffectProbeState::Parked {} => raw_priority,",
        r"if is_main_green_repair { 6 }",
    ]);
    assert_eq!(ChainTier::parse("Main"), None);
    assert_eq!(ChainTier::parse(""), None);
    assert_eq!(PriorityBand::from_score(74), PriorityBand::P1);
    assert_eq!(PriorityBand::from_score(49), PriorityBand::P2);
    assert!(PriorityBand::P2.aged_gate_job_priority(false, 30 * 24 * 60 * 60 * 1_000) < PriorityBand::P2.aged_gate_job_priority(true, 0));
    assert_eq!(PriorityBand::P2.aged(i64::MIN), PriorityBand::P2);
    assert!(!is_code_hotspot("docs/x.rs"));
    assert!(!is_code_hotspot("Cargo.lock"));
    let parked_reg = json!({"features": [{"id": "cap-parked", "kind": "capability", "parent": "d", "chain_tier": "main", "files": ["crates/c.rs"], "effect_probe": {"kind": "parked_until_consumer", "consumer": "c", "reason": "r"}}]});
    let mut signals = LiveSignals::default();
    signals.truth_kinds.insert("cap-parked", "unproven");
    let report = compute_priority(&parked_reg, &GitChurn::default(), &signals);
    assert_eq!(report.capabilities[0].unproven_penalty, 0);
    assert_eq!(report.capabilities[0].band, PriorityBand::P2);
    assert!(report.capabilities[0].priority_score <= 25);
    let map: HashMap<String, spawn_core::feature_priority::CapabilityPriority> = report.capabilities.into_iter().map(|c| (c.id.clone(), c)).collect();
    assert_eq!(task_priority_band(None, "no mention", &HashMap::<u32, String>::new(), &map), PriorityBand::P2);
}
// ===========================================================================
// Spec 55: Postgres assign source prelock, automation TOPO hoist, remote return order
// ===========================================================================
#[rustfmt::skip]
fn assert_postgres_lock_order_source(root: &Path) {
    let rel = "crates/spawn-postgres/src/coord_assign.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &[
        r#"const LOCK_ASSIGN_AND_CONTRACT: &str = "\ select pg_advisory_xact_lock_shared(1399957400, \ ((quote_ident(current_schema())::regnamespace)::oid::bigint \ - case when (quote_ident(current_schema())::regnamespace)::oid::bigint >= 2147483648 \ then 4294967296 else 0 end)::integer), \ pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema())), \ pg_advisory_xact_lock(1399957402, \ case when $1::bigint is null or $1 <= 0 then 0 \ when $1 <= 2147483647 then $1::integer \ else ((hashtext($1::text) & 2147483647) | 1) end)";"#,
        r#"const LOCK_CONTRACT_SOURCES: &str = "\ with sources as ( \ select coalesce(m.sources ->> 0, 'default') as src \ from mission_missions m where m.id = $1 \ union \ select coalesce( \ (select m2.sources ->> 0 \ from mission_tasks k join mission_missions m2 on m2.id = k.mission_id \ where k.agent_id = r.agent_id \ and not exists (select 1 from spawn_events e \ where e.agent_id = k.agent_id and e.event_name = 'execution.started' \ and e.recorded_at_ms < coalesce(k.stolen_at_ms, k.created_at_ms)) \ order by coalesce(k.stolen_at_ms, k.created_at_ms), k.id limit 1), 'default') as src \ from mission_missions m \ join mission_residents r \ on r.name = coalesce($2::text, case when $3::boolean then m.objectives ->> 'resident' end) \ and r.state = 'approved' \ where m.id = $1 \ ), ordered as ( \ select src, (-1 - (hashtext(src) & 2147483647)) as lock_key \ from sources order by lock_key asc \ ) \ select src, pg_advisory_xact_lock(1399957402, lock_key) from ordered";"#,
        r"tx.execute(LOCK_ASSIGN_AND_CONTRACT, &[&mission]) .map_err(|e| backend(&e))?; let locked_sources: Vec<String> = tx .query(LOCK_CONTRACT_SOURCES, &[&mission, &resident, &objective])",
        r#"let task: i64 = tx.query_one(sql, params).map_err(|e| backend(&e))?.get(0); let contract = contract(task).map_err(StoreError::Rejected)?; if !locked_sources.iter().any(|s| s == contract.source.as_str()) { return Err(StoreError::Rejected(format!( "contract source '{}' does not match mission {mission} locked source(s) {locked_sources:?}", contract.source.as_str() ))); } let text = canonical_text("contract", &contract)?;"#,
        r#"let event: i64 = tx .query_one("select spawn_task_contract($1)", &[&text])"#,
    ]);
    let rel = "crates/spawn-postgres/src/automations.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &[
        r#"const LOCK_AUTO_TX: &str = "select spawn_lock_migrate_shared(); \ select pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()))";"#,
        r"fn in_automation_tx<T>( &self, run: impl FnOnce(&mut postgres::Transaction<'_>) -> Result<Option<T>, StoreError>, on_abort: impl FnOnce() -> T, ) -> Result<T, StoreError> { let mut client = self.lock(); let mut tx = client.transaction().map_err(|e| backend(&e))?; tx.batch_execute(LOCK_AUTO_TX).map_err(|e| backend(&e))?; match run(&mut tx)? { Some(val) => { tx.commit().map_err(|e| backend(&e))?; Ok(val) } None => Ok(on_abort()), } }",
        r"pub fn admit_automation_run( &self, req: &AdmitRunRequest, ) -> Result<AdmitRunOutcome, StoreError> { let mut client = self.lock(); let mut tx = client.transaction().map_err(|e| backend(&e))?; tx.batch_execute(LOCK_AUTO_TX).map_err(|e| backend(&e))?; let Some(mid) = Self::lock_auto_mission(&mut tx, req.automation_id)?",
        r#"let landing_free: bool = row::get( &tx.query_one("select pg_try_advisory_xact_lock(1399957337)", &[]) .map_err(|e| backend(&e))?, 0, )?; tx.batch_execute(LOCK_AUTO_TX).map_err(|e| backend(&e))?; if Self::lock_auto_mission(&mut tx, automation_id)?.is_none() { return Ok(false); }"#,
    ]);
    let rel = "crates/spawn-postgres/src/remote_jobs.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &[
        r"// Lock order: L3(session_control) via `spawn_task_reported_remote` before L3(agent) via `APPEND`.",
        r#"let reserved: bool = tx .query_one( "select spawn_task_remote_return_held($1, $2, $3, $4, $5)", &[&task, &job_id, &lease_epoch, &head, &fence], ) .map_err(|e| backend(&e))? .get(0); if !reserved { return unheld(tx, task, job_id, lease_epoch, fence); }"#,
        r#"match sp.query_one( "select spawn_task_reported_remote($1, $2, $3, $4, $5, $6)", &[&task, &job_id, &text, &head, &packet, &digest], )"#,
        r"tx.query_one( crate::event_log::APPEND, &[ &event.agent_id.as_str(), &event.session_id.as_str(), &event .execution_id .as_ref() .map(spawn_core::id::ExecutionId::as_str), &event.source.as_str(), &event.source_event_id, &kind, ], ) .map_err(|e| backend(&e))?;",
        r#"tx.execute( "select spawn_task_remote_return_settled($1, $2, $3, $4)", &[&task, &job_id, &lease_epoch, &fence], ) .map_err(|e| backend(&e))?;"#,
    ]);
    let rel = "crates/spawn-postgres/tests/lock_order_guard.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &[
        r"let numeric_key = match first_arg { [ Token { kind: TokenKind::Number(num), .. }, ] => Some(num.as_str()), _ => None, };",
        r"BodyEvent::Lock(acq) => { let excl = is_exclusive_strength(acq.strength); st.check_acquire(scope, acq.tier, excl, acq.line, violations); record_held(&mut st.may_held, acq.tier, excl, acq.line);",
        r"} else if let Some(word) = tokens[i].as_word() && matches!(tokens.get(i + 1).map(|t| &t.kind), Some(TokenKind::LParen)) { state.scan.events.push(BodyEvent::Call {",
        r"fn mutation_closes_cross_fn_direct_lock_schema_call_and_expr_arg_bypasses() {",
        r"fn rust_multi_statement_tx_lock_orders_match_sql_hierarchy() {",
    ]);
    let rel = "crates/spawn-postgres/tests/coord_reads.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &[r"fn contracted_assign_prelocks_source_and_works_for_supervisor() {"]);
}
#[rustfmt::skip]
#[test]
fn postgres_assign_and_remote_return_lock_order_source_contract() { assert_postgres_lock_order_source(&repo_root()); }
#[rustfmt::skip]
#[test]
fn postgres_lock_order_behavior_oracle() {
    let root = repo_root();
    assert_postgres_lock_order_source(&root);
    let assign_src = read_normalized(&root, "crates/spawn-postgres/src/coord_assign.rs");
    let body = assign_src.split("fn assign_and_contract(").nth(1).expect("assign_and_contract");
    let p_lock = body.find("LOCK_ASSIGN_AND_CONTRACT").expect("L0/TOPO/L2m");
    let p_src = body.find("LOCK_CONTRACT_SOURCES").expect("L2(source)");
    let p_assign = body.find("tx.query_one(sql, params)").expect("assign");
    let p_contract = body.find("contract(task)").expect("contract closure");
    let p_check = body.find("if !locked_sources.iter().any(|s| s == contract.source.as_str())").expect("source check");
    let p_register = body.find("select spawn_task_contract($1)").expect("contract register");
    assert!(p_lock < p_src && p_src < p_assign && p_assign < p_contract && p_contract < p_check && p_check < p_register, "assign_and_contract order");
    assert!(body.contains("return Err(StoreError::Rejected(format!("));
    assert!(body.contains("does not match mission {mission} locked source(s)"));
    let auto_src = read_normalized(&root, "crates/spawn-postgres/src/automations.rs");
    for (fn_name, tail) in [
        ("fn in_automation_tx", "match run(&mut tx)?"),
        ("pub fn admit_automation_run", "lock_auto_mission(&mut tx, req.automation_id)"),
        ("pub fn stop_automation_guardrail", "lock_auto_mission(&mut tx, automation_id)"),
    ] {
        let slice = auto_src.split(fn_name).nth(1).unwrap_or_else(|| panic!("missing {fn_name}"));
        let p_lock = slice.find("tx.batch_execute(LOCK_AUTO_TX)").expect("LOCK_AUTO_TX");
        let p_l2 = slice.find("lock_auto_mission").expect("lock_auto_mission");
        assert!(p_lock < p_l2, "{fn_name}: TOPO must precede L2 mission lock");
        if fn_name == "fn in_automation_tx" {
            assert!(p_lock < slice.find(tail).expect("run"));
        }
        if fn_name == "pub fn stop_automation_guardrail" {
            let p_l1 = slice.find("select pg_try_advisory_xact_lock(1399957337)").expect("L1");
            assert!(p_l1 < p_lock, "stop_automation_guardrail: L1 must precede L0/TOPO/L2");
        }
    }
    assert_eq!(auto_src.matches("tx.batch_execute(LOCK_AUTO_TX)").count(), 3);
    let rj_src = read_normalized(&root, "crates/spawn-postgres/src/remote_jobs.rs");
    let commit = rj_src.split("pub fn remote_return_commit(").nth(1).expect("remote_return_commit");
    let commit = commit.split("/// All v1 nodes by name").next().expect("commit end");
    let p_held = commit.find("spawn_task_remote_return_held").expect("held");
    let p_unheld = commit.find("return unheld(tx, task, job_id, lease_epoch, fence)").expect("unheld");
    let p_rep = commit.find("select spawn_task_reported_remote(").expect("reported");
    let p_app = commit.find("crate::event_log::APPEND").expect("append");
    let p_settled = commit.find("select spawn_task_remote_return_settled(").expect("settled");
    assert!(p_held < p_unheld && p_unheld < p_rep && p_rep < p_app && p_app < p_settled, "remote_return_commit order");
}
#[rustfmt::skip]
#[test]
fn postgres_assign_and_return_lock_order_refusal_contract() {
    let root = repo_root();
    assert_postgres_lock_order_source(&root);
    let assign = read_normalized(&root, "crates/spawn-postgres/src/coord_assign.rs");
    assert_absent_all(&assign, "crates/spawn-postgres/src/coord_assign.rs", &[
        r#"let contract = contract(task).map_err(StoreError::Rejected)?; let text = canonical_text("contract", &contract)?;"#,
    ]);
    let auto = read_normalized(&root, "crates/spawn-postgres/src/automations.rs");
    assert_absent_all(&auto, "crates/spawn-postgres/src/automations.rs", &[
        r#"let mut tx = client.transaction().map_err(|e| backend(&e))?; tx.batch_execute("select spawn_lock_migrate_shared()")"#,
        r#"LOCK_AUTO_TX: &str = "select spawn_lock_migrate_shared();";"#,
    ]);
    let rj = read_normalized(&root, "crates/spawn-postgres/src/remote_jobs.rs");
    let commit = rj.split("pub fn remote_return_commit(").nth(1).expect("remote_return_commit");
    let commit = commit.split("/// All v1 nodes by name").next().expect("commit end");
    let p_rep = commit.find("select spawn_task_reported_remote(").expect("reported");
    let p_app = commit.find("crate::event_log::APPEND").expect("append");
    assert!(p_rep < p_app, "APPEND must follow spawn_task_reported_remote");
    let guard = read_normalized(&root, "crates/spawn-postgres/tests/lock_order_guard.rs");
    assert_absent_all(&guard, "crates/spawn-postgres/tests/lock_order_guard.rs", &[
        r"!after_dot && let Some(word) = tokens[i].as_word()",
        r"let numeric_key = first_arg.iter().find_map(|tok| match &tok.kind { TokenKind::Number(num) => Some(num.as_str()), _ => None, });",
        r"BodyEvent::Lock(acq) => { let excl = is_exclusive_strength(acq.strength); record_held(&mut st.may_held, acq.tier, excl, acq.line);",
    ]);
    let coord_reads = read_normalized(&root, "crates/spawn-postgres/tests/coord_reads.rs");
    assert!(coord_reads.contains("fn contracted_assign_prelocks_source_and_works_for_supervisor() {"));
}
// ===========================================================================
// Witness contract oracle
// ===========================================================================
#[rustfmt::skip]
#[test]
fn phase18_intent_spec_net_contract_oracle() {
    let root = repo_root();
    assert_redact_source(&root);
    assert_feature_priority_source(&root);
    assert_postgres_lock_order_source(&root);
    redact_engine_cow_policies_and_traces_behavior();
    feature_priority_engine_behavior_oracle();
    postgres_lock_order_behavior_oracle();
    assert_eq!(spawn_core::redact::redact(concat!("ghp_", "abcdefghijklmnopqrstuvwxyz012345")), spawn_core::redact::REDACTED);
    assert_eq!(spawn_core::feature_priority::PriorityBand::P2.aged(2 * spawn_core::feature_priority::AGING_STEP_MS), spawn_core::feature_priority::PriorityBand::P0);
    assert!(read_normalized(&root, "crates/spawn-postgres/src/coord_assign.rs").contains("LOCK_CONTRACT_SOURCES"));
}
