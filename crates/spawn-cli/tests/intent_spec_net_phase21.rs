//! Phase-21 executable `.intent` spec-net oracle tests for production invariants:
//! serve-multi-operator-control-lease-and-takeover,
//! postgres-hotpath-lock-order-and-cost-price-atomic, and
//! scorecard-friction-parity-and-ui-eval-dom-vetos.
//!
//! Verifies all 64 workspace `.intent` specifications through the real
//! `spawn-core` DSL compiler/verifier, asserts every witness anchors a real
//! test oracle, enforces real `#[test]` oracles for the three new specs,
//! rejects adversarial mutations of them, and exercises their invariants against
//! the real production agent lease store module, Postgres hot-path lock/index
//! and atomic cost_price source contracts, and scorecard friction parity and
//! UI-eval DOM veto source contracts.

use spawn_core::coord::{
    Acceptance, IntentChain, IntentSpec, IntentViolation, NonEmpty, Text, TightnessCheck,
    TightnessCheckKind, Witness, WitnessOracle, contract_intent_violations, parse_intent_document,
    parse_intent_dsl, verify_intent_chain,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::json;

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
        "spec/intent/serve-multi-operator-control-lease-and-takeover.intent",
        "serve-multi-operator-control-lease-and-takeover",
    ),
    (
        "spec/intent/postgres-hotpath-lock-order-and-cost-price-atomic.intent",
        "postgres-hotpath-lock-order-and-cost-price-atomic",
    ),
    (
        "spec/intent/scorecard-friction-parity-and-ui-eval-dom-vetos.intent",
        "scorecard-friction-parity-and-ui-eval-dom-vetos",
    ),
];
#[rustfmt::skip]
const LEASE_HOLDS: &[&[&str]] = &[
    &["p_lease_source", "p_lease_behavior", "p_lease_viewer_unit", "p_behavioral_oracle"],
    &["p_lease_source", "p_lease_behavior", "p_lease_rust_unit", "p_lease_http_unit", "p_behavioral_oracle"],
    &["p_lease_source", "p_lease_behavior", "p_lease_cap_unit", "p_behavioral_oracle"],
    &["p_lease_source", "p_lease_http_unit", "p_lease_behavior", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const LEASE_MUST_NOT: &[&[&str]] = &[
    &["c_lease_readonly_bypass"],
    &["c_lease_takeover_bypass"],
];
#[rustfmt::skip]
const PG_HOLDS: &[&[&str]] = &[
    &["p_pg_hotpath_source", "p_pg_hotpath_behavior", "p_pg_hotpath_lock_unit", "p_pg_hotpath_plan_unit", "p_behavioral_oracle"],
    &["p_pg_hotpath_source", "p_pg_hotpath_behavior", "p_pg_cost_unit", "p_behavioral_oracle"],
    &["p_pg_hotpath_source", "p_pg_hotpath_behavior", "p_pg_handoff_unit", "p_behavioral_oracle"],
    &["p_pg_hotpath_source", "p_pg_hotpath_behavior", "p_pg_hotpath_plan_unit", "p_pg_gate_helper_unit", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const PG_MUST_NOT: &[&[&str]] = &[
    &["c_pg_lock_bypass"],
    &["c_pg_atomicity_bypass"],
];
#[rustfmt::skip]
const SCORE_HOLDS: &[&[&str]] = &[
    &["p_score_source", "p_score_behavior", "p_score_cli_unit", "p_behavioral_oracle"],
    &["p_score_source", "p_score_behavior", "p_score_pg_unit", "p_behavioral_oracle"],
    &["p_score_source", "p_score_behavior", "p_behavioral_oracle"],
    &["p_score_source", "p_score_behavior", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const SCORE_MUST_NOT: &[&[&str]] = &[
    &["c_score_parity_bypass"],
    &["c_ui_veto_bypass"],
];
#[rustfmt::skip]
fn witness_maps(label: &str) -> (&'static [&'static [&'static str]], &'static [&'static [&'static str]]) {
    match label {
        "spec/intent/serve-multi-operator-control-lease-and-takeover.intent" => (LEASE_HOLDS, LEASE_MUST_NOT),
        "spec/intent/postgres-hotpath-lock-order-and-cost-price-atomic.intent" => (PG_HOLDS, PG_MUST_NOT),
        "spec/intent/scorecard-friction-parity-and-ui-eval-dom-vetos.intent" => (SCORE_HOLDS, SCORE_MUST_NOT),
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
fn phase21_all_64_specs_verify_strictly_and_anchor_real_oracles() {
    let root = repo_root();
    let (real_fns, real_targets) = real_rust_test_names(&root);
    let mut real_tests = real_fns.clone();
    real_tests.extend(real_targets);
    assert!(real_fns.contains("phase21_intent_spec_net_contract_oracle"), "phase21 oracle test function must be discovered");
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
fn phase21_new_specs_verify_and_anchor_every_rule() {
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
fn phase21_specs_reject_adversarial_mutations_for_every_witness() {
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
#[rustfmt::skip]
fn assert_anchors(root: &Path, anchors: &[(&str, &[&str])]) {
    for (rel, needles) in anchors {
        assert_contains_all(&read_normalized(root, rel), rel, needles);
    }
}
#[rustfmt::skip]
fn assert_absences(root: &Path, anchors: &[(&str, &[&str])]) {
    for (rel, needles) in anchors {
        assert_absent_all(&read_normalized(root, rel), rel, needles);
    }
}

// ===========================================================================
// Production agent lease modules for real behavior
// ===========================================================================
mod lock {
    use std::sync::{Mutex, MutexGuard, PoisonError};

    pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
        m.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

mod auth_token {
    pub(crate) const READONLY_MUTATION_ERROR: &str = "read-only viewer token cannot mutate state";

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) enum AuthPrincipal {
        LocalOwner,
        AdminToken,
        DeviceOperator {
            device_id: String,
            label: String,
            via_cookie: bool,
        },
        DeviceViewer {
            device_id: String,
            label: String,
            via_cookie: bool,
        },
        ReadOnlyViewer {
            expires_at_ms: i64,
        },
    }

    impl AuthPrincipal {
        pub(crate) const fn can_mutate(&self) -> bool {
            matches!(
                self,
                Self::LocalOwner | Self::AdminToken | Self::DeviceOperator { .. }
            )
        }

        pub(crate) const fn is_cookie_auth(&self) -> bool {
            matches!(
                self,
                Self::DeviceOperator {
                    via_cookie: true,
                    ..
                } | Self::DeviceViewer {
                    via_cookie: true,
                    ..
                }
            )
        }

        pub(crate) const fn credential_expires_at_ms(&self) -> Option<i64> {
            match self {
                Self::ReadOnlyViewer { expires_at_ms } => Some(*expires_at_ms),
                _ => None,
            }
        }
    }

    pub(crate) fn current_epoch_ms() -> Option<i64> {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
    }
}

#[path = "../src/serve/agent_lease.rs"]
mod agent_lease;

#[rustfmt::skip]
#[path = "../src/serve/agent_lease_verified.rs"]
mod agent_lease_verified;

// ===========================================================================
// Spec 62: Serve multi-operator presence, control lease, 409 conflicts, takeover
// ===========================================================================
#[rustfmt::skip]
fn assert_serve_lease_core_source(root: &Path) {
    assert_anchors(root, &[
        ("crates/spawn-cli/src/serve/agent_lease.rs", &[
            r"pub(super) const LEASE_TTL: Duration = Duration::from_mins(1);",
            r"pub(super) const PRESENCE_TTL: Duration = Duration::from_secs(45);",
            r"pub(super) const MAX_TRACKED_AGENTS: usize = 512;",
            r"pub(super) const MAX_VIEWERS_PER_AGENT: usize = 32;",
            r"use super::agent_lease_verified::{ SpawnAgentControlLeaseControlAction as ControlAction, SpawnAgentControlLeaseHolderRelation as HolderRelation, SpawnAgentControlLeaseLeaseDecision as LeaseDecision, spawn_agent_control_lease_compute_expiry_ms, spawn_agent_control_lease_decide_control_lease, };",
            r"let (action, reason) = match act { LeaseAction::Acquire {} => (ControlAction::Acquire, None), LeaseAction::Renew {} => (ControlAction::Renew, None), LeaseAction::Release {} => (ControlAction::Release, None), LeaseAction::Takeover { reason } => (ControlAction::Takeover, reason), LeaseAction::Heartbeat {} => (ControlAction::Heartbeat, None), };",
            r#"// Read-only denial is independent of holder state and must precede presence tracking. if matches!( spawn_agent_control_lease_decide_control_lease( action, p.can_mutate(), HolderRelation::NoHolder ), LeaseDecision::DenyReadOnly403 ) { return Err((403, json!({ "error": auth_token::READONLY_MUTATION_ERROR }))); }"#,
            r"let (exp, exp_ms) = ( now.checked_add(LEASE_TTL).unwrap_or(now), spawn_agent_control_lease_compute_expiry_ms(wall, 60_000), );",
            r"let holder = match s.0.as_ref() { None => HolderRelation::NoHolder, Some(h) if h.0.0 == a.0 => HolderRelation::SameActor, Some(_) => HolderRelation::OtherActor, };",
            r#"match spawn_agent_control_lease_decide_control_lease(action, p.can_mutate(), holder) { LeaseDecision::AllowHeartbeat => {} LeaseDecision::AllowRelease => { if s.0.take().is_some() { record_event(&mut s.3, "released", &a, None, None, wall); } } LeaseDecision::AllowAcquire => { record_event(&mut s.3, "acquired", &a, None, None, wall); s.0 = Some(Holder(a.clone(), wall, exp_ms, exp, None)); } LeaseDecision::AllowRenew => { if let Some(h) = s.0.as_mut() { h.0.1.clone_from(&a.1); (h.2, h.3) = (exp_ms, exp); } } LeaseDecision::AllowTakeover => { let prev = s.0.take(); let clean = clean_reason(reason.as_deref()); eprintln!( "serve: agent_lease takeover addr={} actor={} prev={} reason={}", sanitize_text(addr, 120), sanitize_text(&a.0, 120), sanitize_text(prev.as_ref().map_or("none", |h| h.0.0.as_str()), 120), clean.as_deref().unwrap_or("-"), ); record_event( &mut s.3, "taken_over", &a, prev.as_ref(), clean.clone(), wall, ); s.0 = Some(Holder(a.clone(), wall, exp_ms, exp, clean)); } LeaseDecision::DenyReadOnly403 => { return Err((403, json!({ "error": auth_token::READONLY_MUTATION_ERROR }))); } LeaseDecision::DenyConflict409 => { if let Some(h) = s.0.as_ref().filter(|h| h.0.0 != a.0) { return Err(( 409, json!({ "error": format!("control lease is held by {}; take over control before sending actions", h.0.1), "code": "lease_held", "holder": holder_json(h), "control_lease": view_json(s.0.as_ref(), &s.1, &s.3, p, &a), }), )); } } }"#,
            r"fn sanitize_text(raw: &str, max_chars: usize) -> String { raw.trim() .chars() .map(|c| if c.is_control() { ' ' } else { c }) .take(max_chars) .collect::<String>() .trim() .to_string() }",
            r"fn clean_reason(raw: Option<&str>) -> Option<String> { let t = sanitize_text(raw?, 120); (!t.is_empty()).then_some(t) }",
            r#"fn prune(s: &mut State, now: Instant, wall: i64) -> bool { if s.0.as_ref().is_some_and(|h| h.3 <= now) && let Some(expired) = s.0.take() { record_event(&mut s.3, "expired", &expired.0, None, None, wall); } s.1.retain(|_, v| now.saturating_duration_since(v.2) < PRESENCE_TTL); s.0.is_some() || !s.1.is_empty() }"#,
            r"if !map.contains_key(addr) && map.len() >= MAX_TRACKED_AGENTS { map.retain(|_, s| prune(s, now, wall)); if map.len() >= MAX_TRACKED_AGENTS { evict_oldest(&mut map, |s| s.2); } }",
            r"if !s.1.contains_key(&a.0) && s.1.len() >= MAX_VIEWERS_PER_AGENT { evict_oldest(&mut s.1, |v| v.2); }",
            r"s.1.insert(a.0.clone(), (a.clone(), wall, now));",
        ]),
        ("crates/spawn-cli/src/serve/agent_lease_verified.rs", &[
            r"pub fn spawn_agent_control_lease_decide_control_lease(action: SpawnAgentControlLeaseControlAction, can_mutate: bool, holder: SpawnAgentControlLeaseHolderRelation) -> SpawnAgentControlLeaseLeaseDecision {",
            r"if action != SpawnAgentControlLeaseControlAction::Heartbeat && !can_mutate { return SpawnAgentControlLeaseLeaseDecision::DenyReadOnly403; }",
            r"if action == SpawnAgentControlLeaseControlAction::Heartbeat { return SpawnAgentControlLeaseLeaseDecision::AllowHeartbeat; }",
            r"if action == SpawnAgentControlLeaseControlAction::Takeover { return SpawnAgentControlLeaseLeaseDecision::AllowTakeover; }",
            r"if holder == SpawnAgentControlLeaseHolderRelation::OtherActor { return SpawnAgentControlLeaseLeaseDecision::DenyConflict409; }",
            r"if action == SpawnAgentControlLeaseControlAction::Release { return SpawnAgentControlLeaseLeaseDecision::AllowRelease; }",
            r"if holder == SpawnAgentControlLeaseHolderRelation::SameActor { return SpawnAgentControlLeaseLeaseDecision::AllowRenew; }",
            r"SpawnAgentControlLeaseLeaseDecision::AllowAcquire }",
            r"pub fn spawn_agent_control_lease_compute_expiry_ms(wall_ms: i64, ttl_ms: i64) -> i64 {",
            r"if ttl_ms > 0i64 && wall_ms > 9_223_372_036_854_775_807_i64.wrapping_sub(ttl_ms) { return 9_223_372_036_854_775_807_i64; }",
            r"if ttl_ms < 0i64 && wall_ms < 9_223_372_036_854_775_807_i64.wrapping_neg().wrapping_sub(1i64).wrapping_sub(ttl_ms) { return 9_223_372_036_854_775_807_i64.wrapping_neg().wrapping_sub(1i64); }",
            r"wall_ms.wrapping_add(ttl_ms) }",
            r"Acquire = 0, Renew = 1, Release = 2, Takeover = 3, Heartbeat = 4,",
            r"NoHolder = 0, SameActor = 1, OtherActor = 2,",
            r"AllowHeartbeat = 0, AllowAcquire = 1, AllowRenew = 2, AllowRelease = 3, AllowTakeover = 4, DenyReadOnly403 = 5, DenyConflict409 = 6,",
        ]),
        ("crates/spawn-cli/src/serve.rs", &[
            r"pub mod agent_lease_verified;",
            r"agent_leases: Arc<agent_lease::AgentLeaseStore>,",
            r"let is_agent_lease_post = *guarded.request().method() == Method::Post && matches!(parse_agent_route(path), Some(AgentRoute::Lease { .. }));",
            r"if !access.can_mutate() && !is_read_method(guarded.request()) && !is_agent_lease_post { return finish(guarded, refuse_readonly_mutation); }",
            r"Lease { address: TerminalAddress },",
            r#"("/lease", |address| AgentRoute::Lease { address }),"#,
            r"AgentRoute::Lease { address } => respond_agent_lease(request, &address, access, shared),",
            r#"if matches!(act, agent_lease::LeaseAction::Heartbeat {}) { if access.is_cookie_auth() && !device_auth::cookie_request_is_same_origin(req) { return Err((403, "forbidden: cookie heartbeat needs same Origin".into())); } } else { authorize_mutation_request(req, access, shared, "an agent control lease")?; }"#,
            r"Ok(leases .apply(addr, access, act) .map_or_else(|e| e, |v| (200, v)))",
            r#"_ => respond_not_allowed(request, "GET, HEAD, POST"),"#,
            r"if !matches!(action, TuiAction::WaitSettled { .. }) && let Some((l, p)) = lease_guard && let Err(c) = l.guard(address.as_str(), p) { return Ok(c); }",
            r"agent_action_checked_bytes_with_bridge( &raw, &address, sock, env, bridge, Some((leases, access)), )",
            r#"leases.attach_to_agent_list(&mut payload["agents"], access);"#,
            r"leases.heartbeat(address.as_str(), access);",
        ]),
        ("crates/spawn-cli/src/serve/ipc/routes.rs", &[
            r#"serve::AgentRoute::Lease { .. } => IpcResponse::json( 405, &json!({ "error": "control leases require HTTP serve" }), ),"#,
            r"let e = &discovery_env; serve::agent_list_answer_with_bridge(&req.query, access, sock, e, bridge, None)",
            r"serve::agent_action_checked_bytes_with_bridge( &req.body, &address, sock, &discovery_env, bridge, None, )",
        ]),
    ]);
}
#[rustfmt::skip]
fn assert_serve_lease_web_source(root: &Path) {
    assert_anchors(root, &[
        ("web/src/components/agents/StandaloneTerminalView.tsx", &[
            r#"useVisiblePoll(activeAddress !== null && !isReadOnly, 20_000, async (signal) => { if (!activeAddress || isReadOnly) return; const res = await postAgentLease(activeAddress, "heartbeat", undefined, signal).catch(() => null); if (!signal.aborted && res?.ok) setLiveLease(res.data); }, [activeAddress, isReadOnly, role, refreshSeq]);"#,
            r"const lease = liveLease ?? selectedSummary?.control_lease ?? null; const canControl = !isReadOnly && (lease?.you.can_control ?? true);",
            r#"const syncLease = useCallback((target: string, epoch: number) => { void postAgentLease(target, "heartbeat").then((r) => { if (r.ok && mountedRef.current && selectionEpochRef.current === epoch) setLiveLease(r.data); }).catch(() => undefined); }, []);"#,
            r#"const handleLease = useCallback(async (action: "takeover" | "release") => { if (!activeAddress || leaseBusy) return; const epoch = selectionEpochRef.current; setLeaseBusy(true); const res = await postAgentLease(activeAddress, action).catch(() => null); if (!mountedRef.current || selectionEpochRef.current !== epoch) return; setLeaseBusy(false); if (res?.ok) { setLiveLease(res.data); if (action === "takeover") { setComposerError(null); setRefreshSeq((s) => s + 1); } } }, [activeAddress, leaseBusy]);"#,
            r#"if (res.error.kind === "state_conflict") syncLease(targetAddress, epoch);"#,
            r#"data-lease-state="held_other""#,
            r#"data-lease-takeover="""#,
            r#"data-lease-state="held_self""#,
            r#"data-lease-release="""#,
            r"data-lease-viewers={lease.viewers.length}",
        ]),
        ("web/src/globalAgents.ts", &[
            r#"export async function postAgentLease( address: string, action: "acquire" | "renew" | "release" | "takeover" | "heartbeat", reason?: string, signal?: AbortSignal, ): Promise<AgentResult<AgentControlLease>> {"#,
            r"const res = await postAgentJson(`/api/agents/${encodeURIComponent(trimmed)}/lease`, reason ? { action, reason } : { action }, signal);",
            r#"const parsed = parseControlLease(res.data); return parsed ? { ok: true, data: parsed } : { ok: false, error: { kind: "unavailable", message: "invalid lease payload" } };"#,
            r#"if (res.status === 409) return { ok: false, error: { kind: "state_conflict", message: errMsg } };"#,
            r"async function postAgentJson(",
            r"warmAgentsFreshUntilMs = 0; return { ok: true, data: body };",
        ]),
        ("web/src/agent-runtime/validators.ts", &[
            r"export function parseControlLease(v: unknown): AgentControlLease | undefined {",
            r"const controlLease = parseControlLease(r.o.control_lease);",
            r"...(controlLease ? { control_lease: controlLease } : {}),",
        ]),
    ]);
}
#[rustfmt::skip]
fn assert_serve_lease_behavior(root: &Path) {
    let lease = read_normalized(root, "crates/spawn-cli/src/serve/agent_lease.rs");
    let p_action = lease.find("let (action, reason) = match act { LeaseAction::Acquire {} => (ControlAction::Acquire, None),").expect("action mapping");
    let p_readonly = lease.find("if matches!( spawn_agent_control_lease_decide_control_lease( action, p.can_mutate(), HolderRelation::NoHolder ), LeaseDecision::DenyReadOnly403 )").expect("readonly guard");
    let p_actor = lease.find("let (a, mut map) = (actor_of(p), lock(&self.agents)); if !map.contains_key").expect("actor");
    assert!(p_action < p_readonly && p_readonly < p_actor, "verified readonly guard must precede state mutation");
    let p_decide = lease.find("match spawn_agent_control_lease_decide_control_lease(action, p.can_mutate(), holder) {").expect("decision match");
    let p_409 = lease.find("LeaseDecision::DenyConflict409 => { if let Some(h) = s.0.as_ref().filter(|h| h.0.0 != a.0) { return Err(( 409,").expect("409 guard");
    let p_release = lease.find("LeaseDecision::AllowRelease => {").expect("release arm");
    let p_takeover = lease.find("LeaseDecision::AllowTakeover => {").expect("takeover arm");
    assert!(p_decide < p_release && p_decide < p_takeover && p_decide < p_409, "verified decision arms must all be matched by the decision call");
    let p_expiry = lease.find("let (exp, exp_ms) = ( now.checked_add(LEASE_TTL).unwrap_or(now), spawn_agent_control_lease_compute_expiry_ms(wall, 60_000), );").expect("verified expiry");
    let p_holder = lease.find("let holder = match s.0.as_ref() { None => HolderRelation::NoHolder, Some(h) if h.0.0 == a.0 => HolderRelation::SameActor, Some(_) => HolderRelation::OtherActor, };").expect("holder relation");
    assert!(p_expiry < p_holder && p_holder < p_decide, "expiry and holder relation feed verified decision");
    for arm in ["LeaseDecision::AllowHeartbeat => {}", "LeaseDecision::AllowRelease => {", "LeaseDecision::AllowAcquire => {", "LeaseDecision::AllowRenew => {", "LeaseDecision::AllowTakeover => {", "LeaseDecision::DenyReadOnly403 => {", "LeaseDecision::DenyConflict409 => {"] {
        let found = lease.find(arm).unwrap_or_else(|| panic!("agent_lease missing decision arm {arm}"));
        assert!(found > p_decide, "decision arm {arm} must be inside the verified match");
    }
    let verified = read_normalized(root, "crates/spawn-cli/src/serve/agent_lease_verified.rs");
    let p_deny_readonly = verified.find("if action != SpawnAgentControlLeaseControlAction::Heartbeat && !can_mutate { return SpawnAgentControlLeaseLeaseDecision::DenyReadOnly403; }").expect("verified readonly branch");
    let p_allow_heartbeat = verified.find("if action == SpawnAgentControlLeaseControlAction::Heartbeat { return SpawnAgentControlLeaseLeaseDecision::AllowHeartbeat; }").expect("verified heartbeat branch");
    let p_allow_takeover = verified.find("if action == SpawnAgentControlLeaseControlAction::Takeover { return SpawnAgentControlLeaseLeaseDecision::AllowTakeover; }").expect("verified takeover branch");
    let p_deny_conflict = verified.find("if holder == SpawnAgentControlLeaseHolderRelation::OtherActor { return SpawnAgentControlLeaseLeaseDecision::DenyConflict409; }").expect("verified conflict branch");
    let p_allow_release = verified.find("if action == SpawnAgentControlLeaseControlAction::Release { return SpawnAgentControlLeaseLeaseDecision::AllowRelease; }").expect("verified release branch");
    let p_allow_renew = verified.find("if holder == SpawnAgentControlLeaseHolderRelation::SameActor { return SpawnAgentControlLeaseLeaseDecision::AllowRenew; }").expect("verified renew branch");
    let p_allow_acquire = verified.find("SpawnAgentControlLeaseLeaseDecision::AllowAcquire }").expect("verified acquire fallback");
    assert!(p_deny_readonly < p_allow_heartbeat && p_allow_heartbeat < p_allow_takeover && p_allow_takeover < p_deny_conflict && p_deny_conflict < p_allow_release && p_allow_release < p_allow_renew && p_allow_renew < p_allow_acquire, "verified LeaseDecision branch order");
    let p_expiry_upper = verified.find("if ttl_ms > 0i64 && wall_ms >").expect("expiry upper saturation");
    let p_expiry_lower = verified.find("if ttl_ms < 0i64 && wall_ms <").expect("expiry lower saturation");
    let p_expiry_wrap = verified.find("wall_ms.wrapping_add(ttl_ms) }").expect("expiry wrapping add");
    assert!(p_expiry_upper < p_expiry_lower && p_expiry_lower < p_expiry_wrap, "verified compute_expiry_ms saturation order");
    let p_san = lease.find("fn sanitize_text(raw: &str, max_chars: usize) -> String").expect("sanitize_text");
    let p_ctrl = lease.find("if c.is_control() { ' ' } else { c }").expect("control strip");
    let p_clean = lease.find("fn clean_reason(raw: Option<&str>) -> Option<String>").expect("clean_reason");
    let p_take = lease.find("sanitize_text(raw?, 120)").expect("reason cap");
    assert!(p_san < p_ctrl && p_ctrl < p_clean && p_clean < p_take, "clean_reason must replace control chars and cap 120");
    let p_prune = lease.find("fn prune(s: &mut State, now: Instant, wall: i64) -> bool").expect("prune");
    let p_lease_exp = lease.find("h.3 <= now").expect("lease ttl");
    let p_presence = lease.find("now.saturating_duration_since(v.2) < PRESENCE_TTL").expect("presence ttl");
    assert!(p_prune < p_lease_exp && p_lease_exp < p_presence, "prune must drop expired lease then stale presence");
    let p_map_cap = lease.find("if !map.contains_key(addr) && map.len() >= MAX_TRACKED_AGENTS").expect("agent cap");
    let p_map_evict = lease.find("evict_oldest(&mut map, |s| s.2);").expect("agent evict");
    let p_viewer_cap = lease.find("if !s.1.contains_key(&a.0) && s.1.len() >= MAX_VIEWERS_PER_AGENT").expect("viewer cap");
    let p_viewer_evict = lease.find("evict_oldest(&mut s.1, |v| v.2);").expect("viewer evict");
    assert!(p_map_cap < p_map_evict && p_map_evict < p_viewer_cap && p_viewer_cap < p_viewer_evict, "capacity prune then evict order");
    let serve = read_normalized(root, "crates/spawn-cli/src/serve.rs");
    let p_pre = serve.find("let is_agent_lease_post = *guarded.request().method() == Method::Post && matches!(parse_agent_route(path), Some(AgentRoute::Lease { .. }));").expect("lease pre-gate");
    let p_refuse = serve.find("if !access.can_mutate() && !is_read_method(guarded.request()) && !is_agent_lease_post { return finish(guarded, refuse_readonly_mutation); }").expect("readonly pre-gate");
    assert!(p_pre < p_refuse, "lease route pre-gate must exempt POST lease before readonly refusal");
    let p_heartbeat = serve.find("if matches!(act, agent_lease::LeaseAction::Heartbeat {}) { if access.is_cookie_auth() && !device_auth::cookie_request_is_same_origin(req)").expect("heartbeat branch");
    let p_authz = serve.find("} else { authorize_mutation_request(req, access, shared, \"an agent control lease\")?; }").expect("mutation authorize");
    let p_apply = serve.find("Ok(leases .apply(addr, access, act) .map_or_else(|e| e, |v| (200, v)))").expect("lease apply");
    assert!(p_heartbeat < p_authz && p_authz < p_apply, "lease action authorize before apply");
    let p_action_guard = serve.find("validate_agent_action(&action)?; if !matches!(action, TuiAction::WaitSettled { .. }) && let Some((l, p)) = lease_guard && let Err(c) = l.guard(address.as_str(), p) { return Ok(c); }").expect("action lease guard");
    let p_scope = serve.find("let scope = SocketScope::resolve(agent_socket, discovery_env)").expect("action scope");
    assert!(p_action_guard < p_scope, "lease guard must run before action side effects");
    let web = read_normalized(root, "web/src/components/agents/StandaloneTerminalView.tsx");
    let p_poll = web.find("useVisiblePoll(activeAddress !== null && !isReadOnly, 20_000,").expect("lease poll");
    let p_hb = web.find("postAgentLease(activeAddress, \"heartbeat\", undefined, signal)").expect("heartbeat call");
    let p_sync = web.find("const syncLease = useCallback((target: string, epoch: number) =>").expect("syncLease");
    let p_conflict = web.find("if (res.error.kind === \"state_conflict\") syncLease(targetAddress, epoch);").expect("state conflict sync");
    assert!(p_poll < p_hb && p_sync < p_conflict, "web lease poll and conflict resync order");
    assert_eq!(web.matches("if (res.error.kind === \"state_conflict\") syncLease(targetAddress, epoch);").count(), 3, "all three action handlers must resync the lease on 409");
    assert!(web.contains("data-lease-state=\"held_other\"") && web.contains("data-lease-takeover=\"\"") && web.contains("handleLease(\"takeover\")"));
    assert!(web.contains("data-lease-state=\"held_self\"") && web.contains("data-lease-release=\"\"") && web.contains("handleLease(\"release\")"));
    assert!(web.contains("data-lease-viewers={lease.viewers.length}"));
    let agents = read_normalized(root, "web/src/globalAgents.ts");
    let p_json = agents.find("async function postAgentJson(").expect("postAgentJson");
    let p_conflict_map = agents.find("if (res.status === 409) return { ok: false, error: { kind: \"state_conflict\", message: errMsg } };").expect("409 mapping");
    let p_lease_fn = agents.find("export async function postAgentLease(").expect("postAgentLease");
    let p_lease_url = agents.find("`/api/agents/${encodeURIComponent(trimmed)}/lease`").expect("lease url");
    let p_parse = agents.find("const parsed = parseControlLease(res.data);").expect("parse lease");
    assert!(p_json < p_conflict_map && p_conflict_map < p_lease_fn && p_lease_fn < p_lease_url && p_lease_url < p_parse, "globalAgents lease post order");
}
#[rustfmt::skip]
fn assert_serve_lease_absent(root: &Path) {
    assert_absences(root, &[
        ("crates/spawn-cli/src/serve/agent_lease.rs", &[
            r"if !p.can_mutate() { return Err",
            r"if !matches!(act, LeaseAction::Heartbeat {}) && !p.can_mutate()",
            r"if !matches!( act, LeaseAction::Heartbeat {} | LeaseAction::Takeover { .. } ) && let Some(h) = s.0.as_ref().filter(|h| h.0.0 != a.0)",
            r"LeaseAction::Release {} => s.0 = None,",
            r"LeaseAction::Acquire {} | LeaseAction::Renew {} => match s.0.as_mut()",
            r"wall.saturating_add(60_000)",
            r".take(1024)",
            r"const MAX_TRACKED_AGENTS: usize = 4096;",
            r"const MAX_VIEWERS_PER_AGENT: usize = 64;",
        ]),
        ("crates/spawn-cli/src/serve.rs", &[
            r"if !access.can_mutate() && !is_read_method(guarded.request()) { return finish(guarded, refuse_readonly_mutation); }",
        ]),
        ("crates/spawn-cli/src/serve/ipc/routes.rs", &[
            r"serve::AgentRoute::Lease { .. } => ipc_agent_get",
        ]),
        ("web/src/globalAgents.ts", &[
            r"`/api/agents/${trimmed}/lease`",
        ]),
        ("web/src/components/agents/StandaloneTerminalView.tsx", &[
            r"const canControl = true;",
        ]),
    ]);
}
#[rustfmt::skip]
fn lease_operator(id: &str, label: &str) -> auth_token::AuthPrincipal {
    auth_token::AuthPrincipal::DeviceOperator { device_id: id.into(), label: label.into(), via_cookie: false }
}
#[rustfmt::skip]
fn lease_viewer(id: &str, label: &str) -> auth_token::AuthPrincipal {
    auth_token::AuthPrincipal::DeviceViewer { device_id: id.into(), label: label.into(), via_cookie: true }
}
#[rustfmt::skip]
fn lease_exercise_identity_and_conflict(store: &agent_lease::AgentLeaseStore, t0: Instant) {
    let alice = lease_operator("dev_alice", "Alice MacBook");
    let bob = lease_operator("dev_bob", "Bob Linux");
    let carol = lease_viewer("dev_carol", "Carol iPad");
    assert_eq!(agent_lease::LEASE_TTL, Duration::from_mins(1));
    assert_eq!(agent_lease::PRESENCE_TTL, Duration::from_secs(45));
    assert_eq!(agent_lease::MAX_TRACKED_AGENTS, 512);
    assert_eq!(agent_lease::MAX_VIEWERS_PER_AGENT, 32);
    assert_eq!(agent_lease::actor_of(&auth_token::AuthPrincipal::LocalOwner), ("local_owner".to_string(), "Owner (local)".to_string(), "operator"));
    assert_eq!(agent_lease::actor_of(&auth_token::AuthPrincipal::AdminToken), ("admin".to_string(), "Admin".to_string(), "operator"));
    assert_eq!(agent_lease::actor_of(&carol), ("device:dev_carol".to_string(), "Carol iPad".to_string(), "viewer"));
    let blank = auth_token::AuthPrincipal::DeviceOperator { device_id: "dev_blank".into(), label: "  ".into(), via_cookie: true };
    assert_eq!(agent_lease::actor_of(&blank), ("device:dev_blank".to_string(), "dev_blank".to_string(), "operator"));
    assert!(blank.is_cookie_auth() && !alice.is_cookie_auth());
    let viewer_token = auth_token::AuthPrincipal::ReadOnlyViewer { expires_at_ms: 99_999 };
    assert_eq!(viewer_token.credential_expires_at_ms(), Some(99_999));
    assert_eq!(agent_lease::actor_of(&viewer_token), ("viewer".to_string(), "Viewer".to_string(), "viewer"));
    let acquired = store.apply_at("n1/t1", &alice, agent_lease::LeaseAction::Acquire {}, (t0, 1_000)).expect("acquire");
    assert_eq!(acquired["holder"]["actor_id"], "device:dev_alice");
    assert_eq!(acquired["holder"]["label"], "Alice MacBook");
    assert_eq!(acquired["holder"]["acquired_at_ms"], 1_000);
    assert_eq!(acquired["holder"]["expires_at_ms"], 61_000);
    assert_eq!(acquired["you"]["can_control"], true);
    assert_eq!(acquired["you"]["is_holder"], true);
    let renewed = store.apply_at("n1/t1", &alice, agent_lease::LeaseAction::Renew {}, (t0 + Duration::from_secs(20), 21_000)).expect("renew");
    assert_eq!(renewed["holder"]["acquired_at_ms"], 1_000);
    assert_eq!(renewed["holder"]["expires_at_ms"], 81_000);
    let heartbeat = store.apply_at("n1/t1", &carol, agent_lease::LeaseAction::Heartbeat {}, (t0 + Duration::from_secs(2), 3_000)).expect("heartbeat");
    assert_eq!(heartbeat["holder"]["actor_id"], "device:dev_alice");
    assert_eq!(heartbeat["you"]["can_control"], false);
    assert_eq!(heartbeat["viewers"].as_array().expect("viewers").len(), 2);
    for action in [agent_lease::LeaseAction::Acquire {}, agent_lease::LeaseAction::Renew {}, agent_lease::LeaseAction::Release {}, agent_lease::LeaseAction::Takeover { reason: Some("nope".into()) }] {
        let (status, body) = store.apply_at("n1/t1", &carol, action, (t0, 5_000)).expect_err("readonly refused");
        assert_eq!(status, 403);
        assert_eq!(body["error"], auth_token::READONLY_MUTATION_ERROR);
    }
    let (status, conflict) = store.apply_at("n1/t1", &bob, agent_lease::LeaseAction::Acquire {}, (t0 + Duration::from_secs(5), 15_000)).expect_err("lease held");
    assert_eq!(status, 409);
    assert_eq!(conflict["code"], "lease_held");
    assert_eq!(conflict["holder"]["actor_id"], "device:dev_alice");
    assert_eq!(conflict["control_lease"]["you"]["is_holder"], false);
    assert_eq!(conflict["control_lease"]["viewers"].as_array().expect("viewers").len(), 3);
    assert_eq!(store.apply_at("n1/t1", &bob, agent_lease::LeaseAction::Renew {}, (t0 + Duration::from_secs(6), 16_000)).expect_err("renew held").0, 409);
    assert_eq!(store.apply_at("n1/t1", &bob, agent_lease::LeaseAction::Release {}, (t0 + Duration::from_secs(7), 17_000)).expect_err("release held").0, 409);
    let dirty = format!("  urgent\nfix\t{}  ", "x".repeat(200));
    let taken = store.apply_at("n1/t1", &bob, agent_lease::LeaseAction::Takeover { reason: Some(dirty) }, (t0 + Duration::from_secs(10), 20_000)).expect("takeover");
    assert_eq!(taken["holder"]["actor_id"], "device:dev_bob");
    assert_eq!(taken["you"]["is_holder"], true);
    let reason = taken["holder"]["last_takeover_reason"].as_str().expect("reason");
    assert!(reason.chars().count() <= 120 && !reason.chars().any(char::is_control) && reason.starts_with("urgent fix "));
    assert_eq!(store.apply_at("n1/t1", &alice, agent_lease::LeaseAction::Acquire {}, (t0 + Duration::from_secs(12), 22_000)).expect_err("takeover held").0, 409);
    let released = store.apply_at("n1/t1", &bob, agent_lease::LeaseAction::Release {}, (t0 + Duration::from_secs(15), 25_000)).expect("release");
    assert!(released["holder"].is_null());
    assert_eq!(released["you"]["is_holder"], false);
    store.apply_at("n1/t1", &alice, agent_lease::LeaseAction::Acquire {}, (t0 + Duration::from_secs(16), 26_000)).expect("reacquire after release");
}
#[rustfmt::skip]
fn lease_exercise_ttl_and_caps(store: &agent_lease::AgentLeaseStore, t0: Instant) {
    let alice = lease_operator("dev_alice", "Alice MacBook");
    let bob = lease_operator("dev_bob", "Bob Linux");
    let carol = lease_viewer("dev_carol", "Carol iPad");
    store.apply_at("n1/t2", &alice, agent_lease::LeaseAction::Acquire {}, (t0, 1_000)).expect("acquire");
    store.apply_at("n1/t2", &carol, agent_lease::LeaseAction::Heartbeat {}, (t0, 1_000)).expect("heartbeat");
    let mid = store.view_at("n1/t2", &bob, t0 + agent_lease::PRESENCE_TTL);
    assert!(!mid["holder"].is_null());
    assert!(mid["viewers"].as_array().expect("viewers").is_empty());
    let after = store.view_at("n1/t2", &bob, t0 + agent_lease::LEASE_TTL);
    assert!(after["holder"].is_null());
    let reacquired = store.apply_at("n1/t2", &bob, agent_lease::LeaseAction::Acquire {}, (t0 + agent_lease::LEASE_TTL, 61_000)).expect("expired lease reacquire");
    assert_eq!(reacquired["holder"]["actor_id"], "device:dev_bob");
    for i in 0..(agent_lease::MAX_VIEWERS_PER_AGENT + 8) {
        let viewer = lease_viewer(&format!("v{i:03}"), &format!("Viewer {i}"));
        store.apply_at("n1/crowded", &viewer, agent_lease::LeaseAction::Heartbeat {}, (t0 + Duration::from_millis(u64::try_from(i).expect("i")), 1_000 + i64::try_from(i).expect("i"))).expect("viewer");
    }
    assert_eq!(store.view_at("n1/crowded", &auth_token::AuthPrincipal::AdminToken, t0 + Duration::from_secs(1))["viewers"].as_array().expect("viewers").len(), agent_lease::MAX_VIEWERS_PER_AGENT);
    for i in 0..(agent_lease::MAX_TRACKED_AGENTS + 16) {
        let addr = format!("n1/t{i}");
        store.apply_at(&addr, &auth_token::AuthPrincipal::LocalOwner, agent_lease::LeaseAction::Heartbeat {}, (t0 + Duration::from_millis(u64::try_from(i).expect("i")), 2_000 + i64::try_from(i).expect("i"))).expect("agent");
    }
    let newest = format!("n1/t{}", agent_lease::MAX_TRACKED_AGENTS + 15);
    assert_eq!(store.view_at(&newest, &auth_token::AuthPrincipal::LocalOwner, t0 + Duration::from_secs(1))["viewers"].as_array().expect("viewers").len(), 1);
    assert!(store.view_at("n1/t0", &auth_token::AuthPrincipal::LocalOwner, t0 + Duration::from_secs(1))["viewers"].as_array().expect("viewers").is_empty());
}
#[rustfmt::skip]
fn lease_exercise_live_apis(store: &agent_lease::AgentLeaseStore, t0: Instant) {
    let alice = lease_operator("dev_alice", "Alice MacBook");
    let bob = lease_operator("dev_bob", "Bob Linux");
    let carol = lease_viewer("dev_carol", "Carol iPad");
    let applied = store.apply("n1/live", &alice, agent_lease::LeaseAction::Acquire {}).expect("apply");
    assert_eq!(applied["holder"]["actor_id"], "device:dev_alice");
    let guarded = store.guard("n1/guard", &bob).expect("guard");
    assert_eq!(guarded["holder"]["actor_id"], "device:dev_bob");
    store.heartbeat("n1/hb", &carol);
    let hb = store.view("n1/hb", &auth_token::AuthPrincipal::AdminToken);
    assert!(hb["holder"].is_null());
    assert_eq!(hb["viewers"].as_array().expect("viewers").len(), 1);
    let live = store.view("n1/guard", &auth_token::AuthPrincipal::AdminToken);
    assert_eq!(live["holder"]["actor_id"], "device:dev_bob");
    store.apply_at("n1/active", &alice, agent_lease::LeaseAction::Heartbeat {}, (t0, 9_000)).expect("active");
    let mut agents = json!([{ "address": "n1/active" }, { "address": "n1/idle" }]);
    store.attach_to_agent_list(&mut agents, &bob);
    assert!(agents[0].get("control_lease").is_some());
    assert!(agents[1].get("control_lease").is_none());
}
#[rustfmt::skip]
fn lease_exercise_verified_kernel() {
    use agent_lease_verified::SpawnAgentControlLeaseLeaseDecision as Decision;
    let decide = agent_lease_verified::spawn_agent_control_lease_decide_control_lease;
    let expiry = agent_lease_verified::spawn_agent_control_lease_compute_expiry_ms;
    let action = agent_lease_verified::SpawnAgentControlLeaseControlAction::from_i32;
    let holder = agent_lease_verified::SpawnAgentControlLeaseHolderRelation::from_i32;
    let decision = agent_lease_verified::SpawnAgentControlLeaseLeaseDecision::from_i32;
    let (acquire_act, heartbeat_act) = (action(0).expect("acquire"), action(4).expect("heartbeat"));
    let (release_act, takeover_act, renew_act) = (action(2).expect("release"), action(3).expect("takeover"), action(1).expect("renew"));
    let (no_holder, same_actor, other_actor) = (holder(0).expect("none"), holder(1).expect("same"), holder(2).expect("other"));
    assert!(action(5).is_none() && holder(3).is_none() && decision(7).is_none());
    assert_eq!((acquire_act.as_i32(), renew_act.as_i32(), release_act.as_i32(), takeover_act.as_i32(), heartbeat_act.as_i32()), (0, 1, 2, 3, 4));
    assert_eq!((no_holder.as_i32(), same_actor.as_i32(), other_actor.as_i32()), (0, 1, 2));
    assert_eq!(decide(acquire_act, false, no_holder), Decision::DenyReadOnly403);
    assert_eq!(decide(takeover_act, false, other_actor), Decision::DenyReadOnly403);
    assert_eq!(decide(heartbeat_act, false, other_actor), Decision::AllowHeartbeat);
    assert_eq!(decide(heartbeat_act, true, other_actor), Decision::AllowHeartbeat);
    assert_eq!(decide(acquire_act, true, other_actor), Decision::DenyConflict409);
    assert_eq!(decide(renew_act, true, other_actor), Decision::DenyConflict409);
    assert_eq!(decide(release_act, true, other_actor), Decision::DenyConflict409);
    assert_eq!(decide(takeover_act, true, other_actor), Decision::AllowTakeover);
    assert_eq!(decide(release_act, true, same_actor), Decision::AllowRelease);
    assert_eq!(decide(release_act, true, no_holder), Decision::AllowRelease);
    assert_eq!(decide(acquire_act, true, same_actor), Decision::AllowRenew);
    assert_eq!(decide(renew_act, true, no_holder), Decision::AllowAcquire);
    for code in 0..=4 {
        let act = action(code).expect("action");
        for holder_code in 0..=2 {
            let relation = holder(holder_code).expect("holder");
            for can_mutate in [false, true] {
                let chosen = decide(act, can_mutate, relation);
                assert_eq!(decision(chosen.as_i32()), Some(chosen));
            }
        }
    }
    assert_eq!(expiry(1_000, 60_000), 61_000);
    assert_eq!(expiry(i64::MAX - 60_000, 60_000), i64::MAX);
    assert_eq!(expiry(i64::MAX, 60_000), i64::MAX);
    assert_eq!(expiry(i64::MIN, -60_000), i64::MIN);
    assert_eq!(expiry(-5, 5), 0);
}
#[rustfmt::skip]
#[test]
fn serve_lease_behavior_oracle() {
    let t0 = Instant::now();
    lease_exercise_verified_kernel();
    lease_exercise_identity_and_conflict(&agent_lease::AgentLeaseStore::default(), t0);
    lease_exercise_ttl_and_caps(&agent_lease::AgentLeaseStore::default(), t0);
    lease_exercise_live_apis(&agent_lease::AgentLeaseStore::default(), t0);
}
#[rustfmt::skip]
#[test]
fn serve_lease_source_contract() { let root = repo_root(); assert_serve_lease_core_source(&root); assert_serve_lease_web_source(&root); }
#[rustfmt::skip]
#[test]
fn serve_lease_refusal_contract() {
    let root = repo_root();
    assert_serve_lease_core_source(&root);
    assert_serve_lease_web_source(&root);
    assert_serve_lease_behavior(&root);
    assert_serve_lease_absent(&root);
}

// ===========================================================================
// Spec 63: Postgres hot-path lock order, concurrent index, atomic cost_price
// ===========================================================================
#[rustfmt::skip]
fn assert_postgres_hotpath_lock_source(root: &Path) {
    assert_anchors(root, &[
        ("crates/spawn-postgres/sql/schema.sql", &[
            r"-- L1 (outermost): NS_LANDING_HOLD (1399957337, never acquired by init-db) -- L0 (migration): NS_SCHEMA_MIGRATE (1399957400, bijective schema ns_key: init-db exclusive / writers shared) -- L2 (control): NS_MISSION (1399957402, key = spawn_mission_lock_key(id) > 0, or 0 global) -- L2 (admission): NS_SESSION_ADMISSION (1399957404, key = hashtext(<schema>/<session>), after the control lock) -- L3 (session): NS_SESSION (1399957401, key = hashtext(session_id))",
            r"order by hashtext(c.session_id), c.session_id, c.id",
            r"if v_last_session is distinct from v_cmd.session_id then perform pg_advisory_xact_lock(1399957401, hashtext(v_cmd.session_id)); v_last_session := v_cmd.session_id; end if;",
            r"if v_active_total is null then perform pg_advisory_xact_lock(1399957405, hashtext(current_schema()));",
            r"else perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema())); select t.shard_total into v_active_total from spawn_shard_topology t where t.singleton; end if;",
            r"perform spawn_claim_dead_letter(p_max_attempts, p_shard_total, p_shard_index);",
            r"if op = 'mcp.request' and tool = 'spawn_delegate_task' then perform pg_advisory_xact_lock(1399957401, hashtext('session_control')); end if;",
            r"-- Steady-state fast path: skip global session_control L3 when no control event, -- grant, fence, release offer, strike decay, or toolchain update is needed.",
            r"for v_held_row in select distinct r ->> 'job_id' as job_id, r ->> 'lease_epoch' as lease_epoch, r -> 'lease_epoch' as lease_epoch_json from jsonb_array_elements(v_held) r order by 1, 2 loop",
            r"create or replace function spawn_is_gate_infra_reason(p_reason text, p_note text) returns boolean language sql immutable parallel safe set search_path = '' as $$",
            r"pg_catalog.starts_with(t.s, 'verify_chain refused') or pg_catalog.starts_with(t.s, 'verify_chain: ') or pg_catalog.starts_with(t.s, 'graft quarantine rejected') or pg_catalog.starts_with(t.s, 'base does not build')",
            r"create index if not exists spawn_remote_jobs_gate_node_finished on spawn_remote_jobs (node_id, finished_at_ms desc, job_id desc)",
            r"create index if not exists spawn_node_usage_buckets_model_rates on spawn_node_usage_buckets (model, rates) include (usd);",
            r"with stale as materialized ( select distinct m.model, r.rates from (select distinct model, rates, (usd is null) as missing_usd from spawn_node_usage_buckets offset 0) m cross join lateral (select spawn_cost_price_lookup(p_prices, m.model) as rates) r where r.rates is not null and (m.missing_usd or m.rates is distinct from r.rates))",
            r"create index if not exists spawn_commands_session_user_task on spawn_commands (session_id, id desc)",
        ]),
        ("crates/spawn-postgres/src/nodes.rs", &[
            r#"const CONTROL_RECORD_TASK_INDEX: &str = "((kind -> 'detail' -> 'record' ->> 'task'), session_seq)"#,
            r"and (kind -> 'detail' -> 'record' ->> 'id') is null",
            r#"and (kind -> 'detail' -> 'record' ->> 'task') is not null";"#,
            r#"pub(crate) fn control_record_task_index( client: &mut postgres::Client, ) -> Result<(), StoreError> { Self::concurrent_index( client, "spawn_events_control_record_task", CONTROL_RECORD_TASK_INDEX, ) }"#,
            r#""spawn_events_control_record_task", CONTROL_RECORD_TASK_INDEX,"#,
            r#""select pg_try_advisory_lock($1, hashtext($2))""#,
        ]),
        ("crates/spawn-postgres/src/lib.rs", &[
            r".and_then(|()| Self::control_record_task_index(database.client_mut()));",
        ]),
        ("crates/spawn-postgres/tests/hotpath_perf.rs", &[
            r"fn gate_infra_reason_helper_handles_nulls_whitespace_and_reader_search_path() {",
            r"fn hot_query_index_plans_database_size_and_backfill_skip_priced() {",
            r"fn steady_state_claim_runtime_and_beat_do_not_block_on_contended_locks() {",
            r#"contains("spawn_events_control_record_task")"#,
            r#"contains("spawn_remote_jobs_gate_node_finished")"#,
            r"fn run_with_timeout<T: Send + 'static>",
            r#""steady-state spawn_claim_core under shared TOPO lock""#,
            r#""non-delegate spawn_node_gw_runtime under held session_control L3""#,
            r#""steady-state spawn_node_gw_beat under held session_control L3""#,
        ]),
    ]);
}
#[rustfmt::skip]
fn assert_postgres_hotpath_cost_source(root: &Path) {
    assert_anchors(root, &[
        ("crates/spawn-postgres/src/model_prices.rs", &[
            r"fn prevalidate_grading(&self, record: &Value) -> Result<(), StoreError> {",
            r#"tx.query_one("select spawn_grading_record($1)", &[record]) .map_err(db)?; tx.rollback().map_err(db)"#,
            r"fn restore_price( &self, model: &str, prior: Option<&PriceRow>, written: &PriceRow, ) -> Result<(), StoreError> {",
            r#""update spawn_model_prices set rates = $2, source = $3, updated_at_ms = $4 where model = $1 and rates = $5 and source = $6 and updated_at_ms = $7""#,
            r#""delete from spawn_model_prices where model = $1 and rates = $2 and source = $3 and updated_at_ms = $4""#,
            r"let grading = preset.map(crate::control_mask::masked); if let Some(record) = &grading { self.prevalidate_grading(record)?; }",
            r#"let graded: Result<i64, StoreError> = retry_store_concurrency(|| { self.in_tx(|tx| { Ok(tx .query_one("select spawn_grading_record($1)", &[&record]) .map_err(db)? .get(0)) }) });"#,
            r#"if let Some(written) = &written { self.restore_price(model, prior.as_ref(), written).map_err(|rollback| { StoreError::Backend(format!( "grading failed ({error}) and price rollback failed ({rollback})" )) })?; } return Err(error);"#,
            r"returning rates, source, updated_at_ms",
            r"if matches!(declaration, ModelPrice::Lookup {}) && grading.is_none() { return Ok((0, None, None)); }",
        ]),
        ("crates/spawn-postgres/src/grading.rs", &[
            r"or spawn_is_gate_infra_reason(e.kind -> 'detail' -> 'record' ->> 'reason', e.kind -> 'detail' -> 'record' ->> 'note'))",
            r"join mission_task_stage_facts f on f.task_id = case when (e.r ->> 'id') ~ '^[0-9]{1,19}$' and (e.r ->> 'id')::numeric <= 9223372036854775807 then (e.r ->> 'id')::bigint end and f.session_seq < e.session_seq and f.event_type in ('task.gated', 'task.reported', 'task.reviewed', 'task.delivered')",
            r"and (e.kind -> 'detail' -> 'record' ->> 'type') = 'task.drifted' and coalesce(e.kind -> 'detail' -> 'record' -> 'action' ->> 'type', '') <> 'refresh_facts'), prior as (",
            r"(array_agg(case when f.event_type = 'task.delivered' then pe.kind -> 'detail' -> 'record' ->> 'remote_job' end order by f.session_seq desc) filter (where f.event_type = 'task.delivered'))[1] as prev_deliver_job",
        ]),
        ("crates/spawn-postgres/sql/checkpoints.sql", &[
            r"if v_kind = 'handoff' then if p_action ? 'handoff' and (p_action #>> '{handoff,progress,snapshot_digest}') is distinct from v_ckpt.snapshot_digest then raise exception 'handoff progress.snapshot_digest % does not match confirmed checkpoint snapshot_digest %',",
            r"if jsonb_typeof(p_action -> 'recovery_spec') = 'object' and (p_action -> 'recovery_spec') ? 'handoff' and (p_action #>> '{recovery_spec,handoff,progress,snapshot_digest}') is distinct from v_ckpt.snapshot_digest then raise exception 'recovery_spec.handoff progress.snapshot_digest % does not match confirmed checkpoint snapshot_digest %',",
            r"v_ckpt.snapshot_digest using errcode = '22023'; end if; if jsonb_typeof(p_action -> 'recovery_spec') = 'object'",
            r"end if; end if; if p_action ? 'skipped_damaged_count'",
        ]),
        ("crates/spawn-postgres/tests/cost.rs", &[
            r"fn failed_grading_restores_prior_price_and_removes_new_price() {",
            r"fn serialization_failure_recording_grading_retries_cleanly() {",
            r#""the prior price row must be restored""#,
            r#""a new price row must be removed on grading failure""#,
            r#""serialization failure must be retried""#,
        ]),
        ("crates/spawn-postgres/tests/checkpoint_handoff.rs", &[
            r"fn mismatched_recovery_spec_handoff_snapshot_is_rejected_at_write_time() {",
            r#""recovery_spec.handoff progress.snapshot_digest""#,
            r#""rejected handoff must not record an action event""#,
            r#""rejected handoff must not enqueue a recovery successor""#,
        ]),
    ]);
}
#[rustfmt::skip]
fn assert_postgres_hotpath_fleet_source(root: &Path) {
    assert_anchors(root, &[
        ("crates/spawn-postgres/src/alerts.rs", &[
            r#"const NODE_GATE_HOST_FAULTS: &str = r" with now as (select spawn_now_ms() as ms), latest as ( select n.name, n.node_id, n.gate_fault_strikes, n.degraded, l.job_id, l.task_id, l.mission_id, l.kind, l.finished_at_ms, l.verdict from spawn_node_state n cross join now cross join lateral ("#,
            r"order by j.finished_at_ms desc, j.job_id desc limit 1 ) l where n.node_id is not null and l.verdict ->> 'host_fault' = 'true'",
            r"and (l.finished_at_ms >= now.ms - 14_400_000 or n.degraded)",
            r"left join lateral ( select count(*) filter (where c.fault) as faults_24h, coalesce(jsonb_agg(distinct nullif(c.verdict ->> 'scenario', '') order by nullif(c.verdict ->> 'scenario', '')) filter (where c.fault), '[]'::jsonb) as scenarios_24h from (",
            r"'scenarios_24h', coalesce(r.scenarios_24h, '[]'::jsonb),",
            r"and j.finished_at_ms >= now.ms - 86_400_000",
        ]),
        ("crates/spawn-postgres/src/fleet.rs", &[
            r"case when s.ended_at_ms is not null and s.remote_job_id is null then (select jsonb_build_object(",
            r"case when s.live then (select max(e.recorded_at_ms) from spawn_events e where e.session_id = s.session_id and e.event_name = 'execution.end_stalled' and e.execution_id = s.execution_id) end as end_stalled_at_ms,",
            r"case when dt.id is not null then jsonb_build_object('id', dt.id, 'may_reassign', spawn_task_may_reassign(dt.id)) end as delivered_task,",
            r"left join ( select distinct on (k.session_id, k.agent_id) k.session_id, k.agent_id, k.id from mission_tasks k where k.state = 'delivered' order by k.session_id, k.agent_id, k.id desc) dt",
            r"left join ( select j.session_id, j.execution_id, jsonb_agg(jsonb_build_object( 'id', j.job_id, 'kind', j.job_kind, 'started_at_ms', j.started_at_ms, 'age_ms', spawn_now_ms() - j.started_at_ms) order by j.session_seq) as jobs from agent_open_jobs j group by j.session_id, j.execution_id) jb",
            r"where s.live and s.remote_job_id is null and coalesce(p.tool_calls, 0) > 0",
            r"with now as materialized (select spawn_now_ms() as ms), recent_human as materialized (",
            r"human_intents_24h as materialized (",
            r"events as materialized ( select e.event_name from spawn_events e, now where e.event_name in ('tool.started', 'tool.failed', 'turn.failed') and e.recorded_at_ms > now.ms - 3600000),",
            r"intervened as ( select (select n from human_intents_24h) + (select count(*) from spawn_interventions v where v.kind <> 'command' and v.at_ms >= (select ms from now) - 86400000 and v.at_ms < (select ms from now)) as n),",
        ]),
    ]);
}
#[rustfmt::skip]
fn assert_postgres_hotpath_lock_behavior(root: &Path) {
    let schema = read_normalized(root, "crates/spawn-postgres/sql/schema.sql");
    let (l1, l0) = (schema.find("-- L1 (outermost)").expect("L1"), schema.find("-- L0 (migration)").expect("L0"));
    let (l2, l2_admission, l3) = (schema.find("-- L2 (control)").expect("L2"), schema.find("-- L2 (admission)").expect("L2 admission"), schema.find("-- L3 (session)").expect("L3"));
    assert!(l1 < l0 && l0 < l2 && l2 < l2_admission && l2_admission < l3, "lock hierarchy header order");
    let claim = schema.split("create or replace function spawn_claim_core(").nth(1).expect("claim_core").split("-- The first version returned no principal").next().expect("claim_core end");
    let c_l0 = claim.find("perform spawn_lock_migrate_shared();").expect("claim L0");
    let c_excl = claim.find("if v_active_total is null then perform pg_advisory_xact_lock(1399957405, hashtext(current_schema()));").expect("claim exclusive topo");
    let c_shared = claim.find("else perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));").expect("claim shared topo");
    let c_conflict = claim.find("if v_active_total is distinct from v_target_total then").expect("claim conflict");
    let c_dead = claim.find("perform spawn_claim_dead_letter(p_max_attempts, p_shard_total, p_shard_index);").expect("claim dead letter");
    assert!(c_l0 < c_excl && c_excl < c_shared && c_shared < c_conflict && c_conflict < c_dead, "claim topology shared fast path before dead-letter");
    assert!(!claim.contains("pg_advisory_xact_lock(1399957401, hashtext('session_control'))"), "steady-state claim must not lock session_control");
    let dead = schema.split("create or replace function spawn_claim_dead_letter(").nth(1).expect("dead_letter").split("-- Shared core for unsharded").next().expect("dead_letter end");
    let d_order = dead.find("order by hashtext(c.session_id), c.session_id, c.id").expect("dead hash order");
    let d_first = dead.find("if v_last_session is distinct from v_cmd.session_id then").expect("dead first session");
    let d_lock = dead.find("perform pg_advisory_xact_lock(1399957401, hashtext(v_cmd.session_id));").expect("dead L3 lock");
    let d_assign = dead.find("v_last_session := v_cmd.session_id;").expect("dead last session");
    assert!(d_order < d_first && d_first < d_lock && d_lock < d_assign, "dead-letter L3 lock per hashed session");
    let runtime = schema.split("create or replace function spawn_node_gw_runtime(").nth(1).expect("runtime").split("create or replace function ").next().expect("runtime end");
    assert_eq!(runtime.matches("perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));").count(), 1, "runtime session_control only for delegate");
    assert!(runtime.contains("if op = 'mcp.request' and tool = 'spawn_delegate_task' then perform pg_advisory_xact_lock(1399957401, hashtext('session_control')); end if;"), "runtime delegate lock guard");
    let beat = schema.split("create or replace function spawn_node_gw_beat(").nth(1).expect("beat").split("create or replace function ").next().expect("beat end");
    let b_fast = beat.find("-- Steady-state fast path: skip global session_control L3").expect("beat fast path");
    let b_held = beat.find("for v_held_row in").expect("beat held loop");
    let b_order = beat.find("order by 1, 2 loop").expect("beat order");
    let b_return = beat.find("return jsonb_build_object('ok', true,").expect("beat fast return");
    let b_l3 = beat.find("perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));").expect("beat fallback L3");
    assert!(b_fast < b_held && b_held < b_order && b_order < b_return && b_return < b_l3, "beat fast path precedes global L3");
    let helper = schema.split("create or replace function spawn_is_gate_infra_reason(").nth(1).expect("gate helper").split("drop function if exists spawn_control_apply").next().expect("gate helper end");
    assert_eq!(helper.matches("pg_catalog.starts_with(t.s,").count(), 4, "four gate infra prefixes");
    assert!(helper.contains("set search_path = ''"), "gate helper pins empty search_path");
    let backfill = schema.split("with stale as materialized").nth(1).expect("stale backfill").split("select count(*) into v_node_buckets").next().expect("backfill end");
    let b_stale = backfill.find("from spawn_node_usage_buckets offset 0").expect("stale scan");
    let b_updated = backfill.find("updated as (").expect("updated cte");
    let b_predicate = backfill.find("where c.model = s.model and (c.usd is null or c.rates is distinct from s.rates)").expect("stale predicate");
    assert!(b_stale < b_updated && b_updated < b_predicate && !backfill.contains("from picks p"), "cost backfill stale distinct path");
}
#[rustfmt::skip]
fn assert_postgres_hotpath_cost_behavior(root: &Path) {
    let prices = read_normalized(root, "crates/spawn-postgres/src/model_prices.rs");
    let prevalidate = prices.split("fn prevalidate_grading(").nth(1).expect("prevalidate").split("/// Restore the price row").next().expect("prevalidate end");
    let pv_query = prevalidate.find("tx.query_one(\"select spawn_grading_record($1)\", &[record])").expect("prevalidate query");
    let pv_rollback = prevalidate.find("tx.rollback().map_err(db)").expect("prevalidate rollback");
    assert!(pv_query < pv_rollback, "prevalidate rolls back its validation transaction");
    let restore = prices.split("fn restore_price(").nth(1).expect("restore").split("/// Effective model price catalog").next().expect("restore end");
    assert!(restore.contains("select spawn_lock_migrate_shared(); select pg_advisory_xact_lock(1399957341)"));
    assert!(restore.contains("where model = $1 and rates = $5 and source = $6 and updated_at_ms = $7"));
    assert!(restore.contains("delete from spawn_model_prices where model = $1 and rates = $2 and source = $3 and updated_at_ms = $4"));
    let cost = prices.split("pub fn cost_price(").nth(1).expect("cost_price");
    let p_pre = cost.find("let grading = preset.map(crate::control_mask::masked); if let Some(record) = &grading { self.prevalidate_grading(record)?; }").expect("prevalidation");
    let p_tx = cost.find("let (count, prior, written) = self.in_tx(|tx|").expect("price tx");
    let p_prior = cost.find("let prior: Option<PriceRow>").expect("prior read");
    let p_returning = cost.find("returning rates, source, updated_at_ms").expect("written returning");
    let p_grade = cost.find("let event: Option<i64> = match grading").expect("grading event");
    let p_retry = cost.find("let graded: Result<i64, StoreError> = retry_store_concurrency").expect("grading retry");
    let p_restore = cost.find("if let Some(written) = &written { self.restore_price(model, prior.as_ref(), written)").expect("restore on failure");
    let p_err = cost.find("return Err(error);").expect("propagate grading error");
    assert!(p_pre < p_tx && p_tx < p_prior && p_prior < p_returning && p_returning < p_grade && p_grade < p_retry && p_retry < p_restore && p_restore < p_err, "cost_price prevalidate commit retry compensate order");
    let checkpoints = read_normalized(root, "crates/spawn-postgres/sql/checkpoints.sql");
    let guard = checkpoints.find("if v_kind = 'handoff' then if p_action ? 'handoff'").expect("top-level guard");
    let nested = checkpoints.find("if jsonb_typeof(p_action -> 'recovery_spec') = 'object'").expect("nested guard");
    let recover = checkpoints.find("spawn_remote_job_recover(").expect("recover call");
    let event = checkpoints.find("perform spawn_node_event(").expect("event write");
    assert!(guard < nested && nested < recover && nested < event, "snapshot guards precede branch and event writes");
    assert_eq!(checkpoints.matches("recovery_spec.handoff progress.snapshot_digest").count(), 1);
    let perf = read_normalized(root, "crates/spawn-postgres/tests/hotpath_perf.rs");
    assert!(perf.contains("contains(\"spawn_events_control_record_task\")") && perf.contains("contains(\"spawn_remote_jobs_gate_node_finished\")") && perf.contains("contains(\"spawn_events_control_record\")"));
    assert!(perf.contains("rx.recv_timeout(Duration::from_secs(3))"), "hotpath lock test must fail closed on blocked locks");
}
#[rustfmt::skip]
fn assert_postgres_hotpath_fleet_behavior(root: &Path) {
    let alerts = read_normalized(root, "crates/spawn-postgres/src/alerts.rs");
    let faults = alerts.split("const NODE_GATE_HOST_FAULTS").nth(1).expect("faults").split("pub(crate) const DEPLOYS").next().expect("faults end");
    assert!(faults.contains("cross join lateral ( select j.job_id") && faults.contains("limit 1 ) l where n.node_id is not null"));
    assert!(faults.contains("left join lateral ( select count(*) filter (where c.fault) as faults_24h"));
    assert!(!faults.contains("row_number() over (partition by node_id") && !faults.contains("with gate_jobs as ("), "alerts must use lateral top-1 instead of windowing all jobs");
    assert!(faults.find("cross join now").expect("now") < faults.find("limit 1 ) l where").expect("limit"));
    let fleet = read_normalized(root, "crates/spawn-postgres/src/fleet.rs");
    let board = fleet.split("pub(crate) const FLEET_BOARD").nth(1).expect("board").split("pub(crate) const FLEET_HEALTH").next().expect("board end");
    let b_ended = board.find("case when s.ended_at_ms is not null and s.remote_job_id is null then").expect("board ended guard");
    let b_live = board.find("case when s.live then (select max(e.recorded_at_ms)").expect("board live guard");
    let b_dt = board.find("case when dt.id is not null then jsonb_build_object('id', dt.id").expect("board delivered task");
    assert!(b_ended < b_live && b_live < b_dt, "fleet board guard ordering");
    assert!(board.contains("left join ( select distinct on (k.session_id, k.agent_id)"));
    assert!(board.contains("on s.live and jb.session_id = s.session_id and jb.execution_id = s.execution_id"));
    assert!(board.contains("where s.live and s.remote_job_id is null and coalesce(p.tool_calls, 0) > 0"));
    let health = fleet.split("pub(crate) const FLEET_HEALTH").nth(1).expect("health");
    assert!(health.matches("as materialized").count() >= 4, "FLEET_HEALTH materializes hot CTEs");
    assert!(health.contains("from human_intents_24h") && health.contains("spawn_interventions v where v.kind <> 'command'"));
    assert!(!health.contains("from spawn_decisions d"), "FLEET_HEALTH must classify judgements and commands without spawn_decisions");
    let grading = read_normalized(root, "crates/spawn-postgres/src/grading.rs");
    let frictions = grading.split("const FRICTIONS").nth(1).expect("frictions").split("const JUDGED_TASKS").next().expect("frictions end");
    assert!(frictions.contains("spawn_is_gate_infra_reason") && frictions.contains("join mission_task_stage_facts f") && frictions.contains("prev.prev_deliver_job"));
    assert!(frictions.contains("greatest(0, j.finished_at_ms - coalesce(j.leased_at_ms, j.enqueued_at_ms))"));
    assert!(frictions.find("(e.kind -> 'detail' -> 'record' ->> 'type') = 'task.drifted'").expect("drifted branch") < frictions.find("join mission_task_stage_facts f").expect("facts join"));
}
#[rustfmt::skip]
fn assert_postgres_hotpath_absent(root: &Path) {
    assert_absences(root, &[
        ("crates/spawn-postgres/src/alerts.rs", &[
            r"with gate_jobs as ( select j.job_id, j.node_id, j.task_id, j.mission_id, j.kind, j.finished_at_ms,",
            r"row_number() over (partition by node_id order by finished_at_ms desc, job_id desc)",
        ]),
        ("crates/spawn-postgres/src/model_prices.rs", &[
            r#"let event: Option<i64> = preset .map(|r| { self.in_tx(|tx| { Ok(tx .query_one("select spawn_grading_record($1)", &[&crate::control_mask::masked(r)])"#,
            r"if matches!(declaration, ModelPrice::Lookup {}) && preset.is_none() { return Ok(0); }",
        ]),
        ("crates/spawn-postgres/sql/checkpoints.sql", &[
            r"if v_kind = 'handoff' and p_action ? 'handoff' and (p_action #>> '{handoff,progress,snapshot_digest}') is distinct from v_ckpt.snapshot_digest then",
        ]),
        ("crates/spawn-postgres/src/grading.rs", &[
            r"history as materialized ( select session_seq, recorded_at_ms, kind -> 'detail' -> 'record' ->> 'id' as task_key,",
        ]),
        ("crates/spawn-postgres/sql/schema.sql", &[
            r"with picks as ( select c.ctid as ctid, spawn_cost_price_lookup(p_prices, c.model) as rates from spawn_node_usage_buckets c), updated as (",
        ]),
        ("crates/spawn-postgres/src/fleet.rs", &[
            r"(select max(e.recorded_at_ms) from spawn_events e where s.live and e.session_id = s.session_id",
        ]),
    ]);
    let schema = read_normalized(root, "crates/spawn-postgres/sql/schema.sql");
    let runtime = schema.split("create or replace function spawn_node_gw_runtime(").nth(1).expect("runtime").split("create or replace function ").next().expect("runtime end");
    assert_eq!(runtime.matches("perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));").count(), 1, "runtime must only lock session_control for spawn_delegate_task");
    let claim = schema.split("create or replace function spawn_claim_core(").nth(1).expect("claim_core").split("-- The first version returned no principal").next().expect("claim_core end");
    assert!(!claim.contains("pg_advisory_xact_lock(1399957401, hashtext('session_control'))"), "steady-state claim must not take session_control");
    let dead = schema.split("create or replace function spawn_claim_dead_letter(").nth(1).expect("dead_letter").split("-- Shared core for unsharded").next().expect("dead_letter end");
    assert!(!dead.contains("order by c.id loop") && dead.contains("order by hashtext(c.session_id), c.session_id, c.id"), "dead-letter candidates must be ordered by hashtext session_id");
    let lib = read_normalized(root, "crates/spawn-postgres/src/lib.rs");
    assert_eq!(lib.matches(".and_then(|()| Self::control_record_task_index(database.client_mut()));").count(), 2, "both migration paths must build the concurrent index");
}
#[rustfmt::skip]
#[test]
fn postgres_hotpath_source_contract() {
    let root = repo_root();
    assert_postgres_hotpath_lock_source(&root);
    assert_postgres_hotpath_cost_source(&root);
    assert_postgres_hotpath_fleet_source(&root);
}
#[rustfmt::skip]
#[test]
fn postgres_hotpath_behavior_oracle() {
    let root = repo_root();
    assert_postgres_hotpath_lock_source(&root);
    assert_postgres_hotpath_cost_source(&root);
    assert_postgres_hotpath_fleet_source(&root);
    assert_postgres_hotpath_lock_behavior(&root);
    assert_postgres_hotpath_cost_behavior(&root);
    assert_postgres_hotpath_fleet_behavior(&root);
}
#[rustfmt::skip]
#[test]
fn postgres_hotpath_refusal_contract() {
    let root = repo_root();
    assert_postgres_hotpath_lock_source(&root);
    assert_postgres_hotpath_cost_source(&root);
    assert_postgres_hotpath_fleet_source(&root);
    assert_postgres_hotpath_lock_behavior(&root);
    assert_postgres_hotpath_cost_behavior(&root);
    assert_postgres_hotpath_fleet_behavior(&root);
    assert_postgres_hotpath_absent(&root);
}

// ===========================================================================
// Spec 64: Scorecard review_job_ms friction parity and UI-eval DOM vetos
// ===========================================================================
#[rustfmt::skip]
fn assert_scorecard_parity_source(root: &Path) {
    assert_anchors(root, &[
        ("crates/spawn-cli/src/scorecard/history.rs", &[
            r"pub(crate) review_job_ms: Value,",
            r"let wasted_ms = int(&record.review_job_ms).map_or_else( || { let anchor = t.last_review_anchor_ms.unwrap_or(t.assigned_at); record.at.saturating_sub(anchor).clamp(0, 86_400_000) }, |ms| ms.max(0), );",
            r"let wasted_secs = u64::try_from(wasted_ms / 1000).unwrap_or(0); t.sent_back = true; t.record_failure(failure, wasted_secs);",
        ]),
        ("crates/spawn-postgres/src/scorecard.rs", &[
            r"'review_job_ms', case when x.r ->> 'type' = 'task.reviewed' and coalesce(x.r ->> 'accepted', '') <> 'true'",
            r"and (x.r -> 'quality' = 'false'::jsonb or ((x.r ->> 'quality') is null and x.r ->> 'by' = 'remote-report-refused'))",
            r"and (x.r ->> 'id') ~ '^[0-9]{1,19}$' and (x.r ->> 'id')::numeric <= 922372036854775807",
            r"select max(pe.recorded_at_ms) filter (where f.event_type = 'task.reviewed') as prev_review_ms,",
            r"max(pe.recorded_at_ms) filter (where f.event_type = 'task.delivered') as prev_deliver_ms,",
            r"(array_agg(case when f.event_type = 'task.delivered' then pe.kind -> 'detail' -> 'record' ->> 'remote_job' end",
            r"from mission_task_stage_facts f",
            r"join spawn_events pe on pe.session_id = 'session_control' and pe.session_seq = f.session_seq and pe.recorded_at_ms <= e.recorded_at_ms",
            r"where f.task_id = (x.r ->> 'id')::bigint and f.session_seq < e.session_seq and f.event_type in ('task.reviewed', 'task.delivered'))",
            r"select greatest(0, j.finished_at_ms - coalesce(j.leased_at_ms, j.enqueued_at_ms))",
            r"from spawn_remote_jobs j left join p on true",
            r"where j.task_id = (x.r ->> 'id')::bigint and j.kind = 'agent' and j.finished_at_ms is not null",
            r"and j.finished_at_ms <= e.recorded_at_ms",
            r"and (p.prev_review_ms is null or j.finished_at_ms > p.prev_review_ms)",
            r"and (p.prev_deliver_ms is null or j.finished_at_ms > p.prev_deliver_ms",
            r"or (j.job_id = p.prev_deliver_job and (p.prev_review_ms is null or p.prev_deliver_ms > p.prev_review_ms)))",
            r"order by j.finished_at_ms desc, j.job_id desc limit 1) end,",
        ]),
        ("crates/spawn-cli/src/scorecard/tests.rs", &[
            r"fn review_handoff_schema_reject_records_elapsed_wasted_secs_capped_at_day() {",
            r#"json!({"type": "task.reviewed", "id": 30, "accepted": false, "by": "remote-report-refused", "review_job_ms": 12_500, "note": "handoff too large"}),"#,
            r"assert_eq!(f[0].wasted_secs, 35); assert_eq!(f[1].wasted_secs, 86_400); assert_eq!(f[2].wasted_secs, 12);",
        ]),
        ("crates/spawn-postgres/tests/grading.rs", &[
            r"fn grading_frictions_remote_agent_job_seconds_for_refused_review() {",
            r#""wasted seconds must come from finished_at_ms - leased_at_ms""#,
            r"let sf = store.scorecard_facts(i64::MAX).unwrap();",
            r#"rev_fact["review_job_ms"].as_i64(), Some(1_765_000),"#,
            r#""scorecard_facts review_job_ms must match grading_frictions remote agent duration""#,
        ]),
    ]);
}
#[rustfmt::skip]
fn assert_ui_eval_vetos_source(root: &Path) {
    assert_anchors(root, &[
        ("scripts/ui-eval.mjs", &[
            r#"const interEls = [...document.querySelectorAll("a, button, input, select, [role=button]")].filter((el) => vis(el) && !el.closest(".sr-only, [aria-hidden='true']")).map((el) => ({ el, r: clippedRect(el) })).filter((x) => x.r && x.r.right - x.r.left > 4 && x.r.bottom - x.r.top > 4).sort((a, b) => a.r.top - b.r.top);"#,
            r"const a = interEls[i], b = interEls[j]; if (b.r.top >= a.r.bottom - 6) break; const ix = Math.min(a.r.right, b.r.right) - Math.max(a.r.left, b.r.left), iy = Math.min(a.r.bottom, b.r.bottom) - Math.max(a.r.top, b.r.top);",
            r"if (!a.el.contains(b.el) && !b.el.contains(a.el) && ix > 6 && iy > 6) interOverlap.push(",
            r"const touchVeto = [], touchWarn = [], bloatedControl = [], rowHeightSkew = [], competingPrimary = [];",
            r"const { r, hitW, hitH } = effectiveHit(el);",
            r#"if (isMobile && isCtrl) { const inZoomNode = Boolean(el.closest("[data-mindmap-node]")); const checkH = inZoomNode ? Math.max(el.offsetHeight, hitH) : hitH; const checkW = inZoomNode ? Math.max(el.offsetWidth, hitW) : hitW; if (checkH < 28 || checkW < 28 || (!inZoomNode && r.height < 18)) touchVeto.push("#,
            r"else if (checkH < 44) touchWarn.push(",
            r#"["veto", "interactive_overlap", (d.interOverlap?.length ?? 0) > 0, (d.interOverlap ?? []).join(", ")]"#,
            r#"["veto", "touch_target_below_28", d.touchVeto.length > 0, d.touchVeto.join(", ")]"#,
            r#"["warn", "touch_target_below_44", d.touchWarn.length > 0, d.touchWarn.join(", ")]"#,
            r#"feel_ergonomics: (!has(allV, "touch_target_below_28") ? 1 : 0) + (!has(allW, "touch_target_below_44") ? 1 : 0)"#,
            r#"!has(mobV, "card_escape") && !has(mobV, "clipped_container") && !has(mobV, "crushed_nav_or_tabbar") && !has(mobV, "touch_target_below_28")"#,
        ]),
        ("web/src/components/features/FeatureMapView.tsx", &[
            r#"<div className="relative flex min-w-0 items-center">"#,
            r#"data-allow-x-scroll="true""#,
            r#"className="flex min-w-0 flex-nowrap items-center gap-1 overflow-x-auto pr-4 [scrollbar-width:none] sm:pr-0""#,
            r#"role="group" aria-label={t("能力地图视图模式", "Feature map view mode")}"#,
            r#"className={cx(chip(!coverage && viewMode === mode), "shrink-0 gap-1 px-1.5 sm:gap-1.5 sm:px-3", FOCUS_RING)}"#,
            r#"className={cx(chip(coverage), "shrink-0 gap-1 px-1.5 sm:gap-1.5 sm:px-3", FOCUS_RING)}"#,
            r#"<span aria-hidden="true" className="pointer-events-none absolute inset-y-0 right-0 w-5 bg-gradient-to-l from-page-canvas to-transparent sm:hidden" />"#,
        ]),
    ]);
}
#[rustfmt::skip]
fn assert_scorecard_parity_behavior(root: &Path) {
    let history = read_normalized(root, "crates/spawn-cli/src/scorecard/history.rs");
    let reviewed = history.split("fn reviewed(&mut self, record: &Record, id: Option<i64>) {").nth(1).expect("reviewed").split("fn gated(&mut self").next().expect("reviewed end");
    let mut at = 0usize;
    for needle in ["let wasted_ms = int(&record.review_job_ms).map_or_else(", "let anchor = t.last_review_anchor_ms.unwrap_or(t.assigned_at);", "record.at.saturating_sub(anchor).clamp(0, 86_400_000)", "|ms| ms.max(0),", "let wasted_secs = u64::try_from(wasted_ms / 1000).unwrap_or(0);", "t.record_failure(failure, wasted_secs);"] {
        let found = reviewed.find(needle).unwrap_or_else(|| panic!("reviewed missing {needle}"));
        assert!(found >= at, "reviewed order conflict at {needle}");
        at = found;
    }
    let scorecard = read_normalized(root, "crates/spawn-postgres/src/scorecard.rs");
    let clause = scorecard.split("'review_job_ms', case when").nth(1).expect("review_job_ms clause").split("'table', x.r -> 'table',").next().expect("clause end");
    let mut at = 0usize;
    for needle in ["x.r ->> 'type' = 'task.reviewed'", "x.r -> 'quality' = 'false'::jsonb", "x.r ->> 'by' = 'remote-report-refused'", "from mission_task_stage_facts f", "join spawn_events pe", "select greatest(0, j.finished_at_ms - coalesce(j.leased_at_ms, j.enqueued_at_ms))", "from spawn_remote_jobs j left join p on true", "p.prev_review_ms is null or j.finished_at_ms > p.prev_review_ms", "p.prev_deliver_ms is null or j.finished_at_ms > p.prev_deliver_ms", "p.prev_deliver_job and (p.prev_review_ms is null or p.prev_deliver_ms > p.prev_review_ms)", "order by j.finished_at_ms desc, j.job_id desc limit 1) end,"] {
        let found = clause.find(needle).unwrap_or_else(|| panic!("scorecard clause missing {needle}"));
        assert!(found >= at, "scorecard clause order conflict at {needle}");
        at = found;
    }
    let grading = read_normalized(root, "crates/spawn-postgres/src/grading.rs");
    let frictions = grading.split("const FRICTIONS").nth(1).expect("frictions").split("const JUDGED_TASKS").next().expect("frictions end");
    assert!(frictions.contains("greatest(0, j.finished_at_ms - coalesce(j.leased_at_ms, j.enqueued_at_ms))") && frictions.contains("order by j.finished_at_ms desc, j.job_id desc limit 1") && frictions.contains("prev.prev_deliver_job"), "grading friction parity anchors");
}
#[rustfmt::skip]
fn assert_ui_eval_vetos_behavior(root: &Path) {
    let ui = read_normalized(root, "scripts/ui-eval.mjs");
    let inter_decl = ui.split("const interEls =").nth(1).expect("interEls").split(';').next().expect("interEls end");
    assert!(inter_decl.contains(".sort((a, b) => a.r.top - b.r.top)"), "interEls sorted by top");
    assert!(!inter_decl.contains(".slice("), "interEls must scan the full DOM without slice truncation");
    let overlap = ui.split("const interEls =").nth(1).expect("interEls").split("for (const el of document.querySelectorAll(\"code, pre, .mono\"))").next().expect("overlap end");
    let p_break = overlap.find("if (b.r.top >= a.r.bottom - 6) break;").expect("row sweep break");
    let p_rect = overlap.find("const ix = Math.min(a.r.right, b.r.right) - Math.max(a.r.left, b.r.left), iy = Math.min(a.r.bottom, b.r.bottom) - Math.max(a.r.top, b.r.top);").expect("overlap rect");
    let p_push = overlap.find("if (!a.el.contains(b.el) && !b.el.contains(a.el) && ix > 6 && iy > 6) interOverlap.push(").expect("overlap push");
    assert!(p_break < p_rect && p_rect < p_push, "overlap sweep breaks then computes intersection and pushes");
    let touch = ui.split("const touchVeto = [], touchWarn = [], bloatedControl = [], rowHeightSkew = [], competingPrimary = [];").nth(1).expect("touch").split("let cls = Number(window.__uiEvalCls || 0);").next().expect("touch end");
    let p_mobile = touch.find("if (isMobile && isCtrl) {").expect("mobile only");
    let p_zoom = touch.find("const inZoomNode = Boolean(el.closest(\"[data-mindmap-node]\")); const checkH = inZoomNode ? Math.max(el.offsetHeight, hitH) : hitH;").expect("mindmap zoom precedence");
    let p_veto = touch.find("if (checkH < 28 || checkW < 28 || (!inZoomNode && r.height < 18)) touchVeto.push(").expect("touch veto 28");
    let p_warn = touch.find("else if (checkH < 44) touchWarn.push(").expect("touch warn 44");
    assert!(p_mobile < p_zoom && p_zoom < p_veto && p_veto < p_warn, "touch target veto precedence");
    assert!(ui.contains("[\"veto\", \"interactive_overlap\", (d.interOverlap?.length ?? 0) > 0, (d.interOverlap ?? []).join(\", \")]"), "interactive overlap veto rule");
    assert!(ui.contains("[\"veto\", \"touch_target_below_28\", d.touchVeto.length > 0, d.touchVeto.join(\", \")]"), "touch veto rule");
    assert!(ui.contains("[\"warn\", \"touch_target_below_44\", d.touchWarn.length > 0, d.touchWarn.join(\", \")]"), "touch warn rule");
    let features = read_normalized(root, "web/src/components/features/FeatureMapView.tsx");
    let leading = features.split("leading={").nth(1).expect("leading").split("{!coverage && data").next().expect("leading end");
    let p_group = leading.find("data-allow-x-scroll=\"true\"").expect("scroll group");
    let p_pr = leading.find("pr-4 [scrollbar-width:none] sm:pr-0").expect("right padding");
    let p_fade = leading.find("sm:hidden").expect("mobile fade");
    assert!(p_group < p_pr && p_pr < p_fade, "FeatureMapView mobile scroll and fade order");
    assert_eq!(leading.matches("shrink-0 gap-1 px-1.5 sm:gap-1.5 sm:px-3").count(), 2, "mapped view-mode chips and coverage chip stay shrink-0");
    assert!(leading.contains("overflow-x-auto") && leading.contains("pointer-events-none absolute inset-y-0 right-0"), "mobile scroll group and fade overlay");
}
#[rustfmt::skip]
fn assert_scorecard_friction_absent(root: &Path) {
    assert_absences(root, &[
        ("crates/spawn-cli/src/scorecard/history.rs", &[
            r"let anchor = t.last_review_anchor_ms.unwrap_or(t.assigned_at); let wasted_ms = record.at.saturating_sub(anchor).clamp(0, 86_400_000);",
        ]),
        ("crates/spawn-postgres/src/scorecard.rs", &[
            r"greatest(0, j.finished_at_ms - j.enqueued_at_ms)",
            r"'review_job_ms', null,",
        ]),
        ("scripts/ui-eval.mjs", &[
            r".slice(0, 180)",
            r"const a = interEls[i], b = interEls[j], ix =",
        ]),
        ("web/src/components/features/FeatureMapView.tsx", &[
            r#"items-center gap-1 overflow-x-auto [scrollbar-width:none]""#,
        ]),
    ]);
}
#[rustfmt::skip]
#[test]
fn scorecard_friction_source_contract() {
    let root = repo_root();
    assert_scorecard_parity_source(&root);
    assert_ui_eval_vetos_source(&root);
}
#[rustfmt::skip]
#[test]
fn scorecard_friction_behavior_oracle() {
    let root = repo_root();
    assert_scorecard_parity_source(&root);
    assert_ui_eval_vetos_source(&root);
    assert_scorecard_parity_behavior(&root);
    assert_ui_eval_vetos_behavior(&root);
}
#[rustfmt::skip]
#[test]
fn scorecard_friction_refusal_contract() {
    let root = repo_root();
    assert_scorecard_parity_source(&root);
    assert_ui_eval_vetos_source(&root);
    assert_scorecard_parity_behavior(&root);
    assert_ui_eval_vetos_behavior(&root);
    assert_scorecard_friction_absent(&root);
}
// ===========================================================================
// Witness contract oracle
// ===========================================================================
#[rustfmt::skip]
#[test]
fn phase21_intent_spec_net_contract_oracle() {
    let root = repo_root();
    assert_serve_lease_core_source(&root);
    assert_serve_lease_web_source(&root);
    assert_serve_lease_behavior(&root);
    assert_serve_lease_absent(&root);
    lease_exercise_verified_kernel();
    assert_postgres_hotpath_lock_source(&root);
    assert_postgres_hotpath_cost_source(&root);
    assert_postgres_hotpath_fleet_source(&root);
    assert_postgres_hotpath_lock_behavior(&root);
    assert_postgres_hotpath_cost_behavior(&root);
    assert_postgres_hotpath_fleet_behavior(&root);
    assert_postgres_hotpath_absent(&root);
    assert_scorecard_parity_source(&root);
    assert_ui_eval_vetos_source(&root);
    assert_scorecard_parity_behavior(&root);
    assert_ui_eval_vetos_behavior(&root);
    assert_scorecard_friction_absent(&root);
    assert_eq!(read_normalized(&root, "crates/spawn-cli/src/serve/agent_lease.rs").matches("lease_held").count(), 1);
    assert!(read_normalized(&root, "crates/spawn-postgres/src/model_prices.rs").matches("prevalidate_grading").count() >= 2);
    assert!(read_normalized(&root, "scripts/ui-eval.mjs").contains(".sort((a, b) => a.r.top - b.r.top)"));
}
