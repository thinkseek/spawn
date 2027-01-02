//! Phase-20 executable `.intent` spec-net oracle tests for production invariants:
//! serve-attach-tokenless-owner-uid-guard,
//! serve-answers-canonical-query-key-and-slot-cap, and
//! handoff-checkpoint-exact-candidate-and-live-terminal-cache-budget.
//!
//! Verifies all 64 workspace `.intent` specifications through the real
//! `spawn-core` DSL compiler/verifier, asserts every witness anchors a real
//! test oracle, enforces real `#[test]` oracles for the three new specs,
//! rejects adversarial mutations of them, and exercises their invariants against
//! real attach owner-UID guard source contracts, the production answers cache
//! module, the production handoff checkpoint selector, and the terminal cache
//! byte-budget source contract.

use spawn_core::coord::{
    Acceptance, IntentChain, IntentSpec, IntentViolation, NonEmpty, Text, TightnessCheck,
    TightnessCheckKind, Witness, WitnessOracle, contract_intent_violations, parse_intent_document,
    parse_intent_dsl, verify_intent_chain,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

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
        "spec/intent/serve-attach-tokenless-owner-uid-guard.intent",
        "serve-attach-tokenless-owner-uid-guard",
    ),
    (
        "spec/intent/serve-answers-canonical-query-key-and-slot-cap.intent",
        "serve-answers-canonical-query-key-and-slot-cap",
    ),
    (
        "spec/intent/handoff-checkpoint-exact-candidate-and-live-terminal-cache-budget.intent",
        "handoff-checkpoint-exact-candidate-and-live-terminal-cache-budget",
    ),
];
#[rustfmt::skip]
const ATTACH_HOLDS: &[&[&str]] = &[
    &["p_attach_guard_source", "p_guard_behavior", "p_ticket_matrix", "p_behavioral_oracle"],
    &["p_attach_guard_source", "p_uid_matrix", "p_guard_behavior", "p_behavioral_oracle"],
    &["p_ticket_matrix", "p_uid_matrix", "p_guard_behavior", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const ATTACH_MUST_NOT: &[&[&str]] = &[
    &["c_tokenless_bypass"],
    &["c_uid_exemption_bypass"],
    &["c_tokenless_bypass", "c_uid_exemption_bypass"],
];
#[rustfmt::skip]
const ANSWERS_HOLDS: &[&[&str]] = &[
    &["p_answers_source", "p_answers_behavior", "p_answers_helpers_unit", "p_behavioral_oracle"],
    &["p_answers_source", "p_answers_behavior", "p_answers_unit", "p_behavioral_oracle"],
    &["p_answers_unit", "p_answers_helpers_unit", "p_answers_behavior", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const ANSWERS_MUST_NOT: &[&[&str]] = &[
    &["c_raw_key_bypass"],
    &["c_slot_cap_bypass"],
    &["c_raw_key_bypass", "c_slot_cap_bypass"],
];
#[rustfmt::skip]
const HANDOFF_HOLDS: &[&[&str]] = &[
    &["p_handoff_source", "p_handoff_behavior", "p_handoff_unit", "p_behavioral_oracle"],
    &["p_cache_source", "p_cache_unit", "p_behavioral_oracle"],
    &["p_cache_source", "p_cache_invalidation_unit", "p_cache_loader_unit", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const HANDOFF_MUST_NOT: &[&[&str]] = &[
    &["c_handoff_dup_bypass"],
    &["c_cache_budget_bypass"],
    &["c_cache_budget_bypass"],
];
#[rustfmt::skip]
fn witness_maps(label: &str) -> (&'static [&'static [&'static str]], &'static [&'static [&'static str]]) {
    match label {
        "spec/intent/serve-attach-tokenless-owner-uid-guard.intent" => (ATTACH_HOLDS, ATTACH_MUST_NOT),
        "spec/intent/serve-answers-canonical-query-key-and-slot-cap.intent" => (ANSWERS_HOLDS, ANSWERS_MUST_NOT),
        "spec/intent/handoff-checkpoint-exact-candidate-and-live-terminal-cache-budget.intent" => (HANDOFF_HOLDS, HANDOFF_MUST_NOT),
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
fn phase20_all_61_specs_verify_strictly_and_anchor_real_oracles() {
    let root = repo_root();
    let (real_fns, real_targets) = real_rust_test_names(&root);
    let mut real_tests = real_fns.clone();
    real_tests.extend(real_targets);
    assert!(real_fns.contains("phase20_intent_spec_net_contract_oracle"), "phase20 oracle test function must be discovered");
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
fn phase20_new_specs_verify_and_anchor_every_rule() {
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
fn phase20_specs_reject_adversarial_mutations_for_every_witness() {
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
// Shared production answers/cache modules for real behavior
// ===========================================================================
mod lock {
    use std::sync::{Mutex, MutexGuard, PoisonError};

    pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
        m.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

mod gzip {
    pub(crate) const MIN_COMPRESS_BYTES: usize = 512;

    pub(crate) fn accepts_gzip(_accept_encoding: Option<&str>) -> bool {
        false
    }

    pub(crate) fn compress_if_smaller(_input: &[u8]) -> Option<Vec<u8>> {
        None
    }
}

const BUSY: &str = "busy:";

fn reader_target() -> u64 {
    17
}

fn give_back_reader() {}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn header<'a>(request: &'a tiny_http::Request, name: &'static str) -> Option<&'a str> {
    request
        .headers()
        .iter()
        .find(|h| h.field.equiv(name))
        .map(|h| h.value.as_str())
}

fn static_header(name: &'static str, value: &str) -> tiny_http::Header {
    tiny_http::Header::from_bytes(name, value).expect("static header")
}

fn no_referrer() -> tiny_http::Header {
    static_header("Referrer-Policy", "no-referrer")
}

fn successor_link() -> Option<tiny_http::Header> {
    None
}

#[path = "../src/serve/input_cache.rs"]
mod input_cache;

#[path = "../src/serve/answers.rs"]
mod answers;

#[path = "../src/remote_agent/handoff.rs"]
mod handoff;

fn touch_production_roots() {
    use std::time::Duration;
    let _ = &answers::respond;
    let _ = answers::file_etag(b"x");
    let _ = &answers::stamp;
    let _ = answers::AnswerStamp::from_raw([0; 5]);
    let _ = &answers::ANSWERS;
    let _ = &handoff::select_recoverable_checkpoint;
    let _ = &handoff::build_and_validate_handoff;
    let _ = &handoff::attach_checkpoint_and_handoff;
    assert_eq!(
        input_cache::Freshness::of(Duration::ZERO),
        input_cache::Freshness::Now
    );
    let cache = input_cache::TtlCache::new(Duration::from_secs(5), 64, |v: &usize, _| *v);
    assert_eq!(
        *cache
            .get(input_cache::Freshness::Shared, || Ok(1usize))
            .expect("get"),
        1
    );
    assert_eq!(
        *cache
            .get_for_target(9, input_cache::Freshness::Shared, || Ok(2usize))
            .expect("target"),
        2
    );
}

fn exercise_key(path: &str, query: &str) -> String {
    answers::key(path, query)
}

fn exercise_slot_cap(keys: usize) -> usize {
    use std::time::Duration;
    let cache = answers::Answers::default();
    for i in 0..keys {
        let key = format!("/api/cost?mission={i}");
        let ans = cache.get(&key, Duration::from_secs(1), || {
            answers::Answer::new(200, format!("{{\"i\":{i}}}"), None)
        });
        assert_eq!(ans.status, 200);
    }
    cache.len()
}

// ===========================================================================
// Spec 59: Attach tokenless loopback interactive owner-UID guard
// ===========================================================================
#[rustfmt::skip]
fn assert_attach_owner_uid_source(root: &Path) {
    assert_anchors(root, &[
        ("crates/spawn-cli/src/serve.rs", &[
            r#"pub(super) fn owners_client(peer: Option<SocketAddr>, port: Option<u16>) -> bool { let tables: Vec<String> = ["/proc/net/tcp", "/proc/net/tcp6"] .iter() .filter_map(|path| std::fs::read_to_string(path).ok()) .collect(); let uid = peer .zip(port) .and_then(|(p, port)| peer_uid(p, port, &tables)); local_exemption(true, peer, uid, owner_uid()) }"#,
            r"fn peer_uid(peer: SocketAddr, port: u16, tables: &[String]) -> Option<u32> { let peer = plain(peer); tables .iter() .flat_map(|t| proc_sockets(t)) .find(|s| s.local == peer && s.remote.port() == port) .map(|s| s.uid) }",
            r#"fn owner_uid() -> Option<u32> { Path::new("/proc/self") .exists() .then(spawn_host::current_uid) }"#,
            r"fn local_exemption( enabled: bool, peer: Option<SocketAddr>, peer_uid: Option<u32>, owner: Option<u32>, ) -> bool { enabled && peer.is_some_and(|p| plain(p).ip().is_loopback()) && owner.is_some() && peer_uid == owner }",
        ]),
        ("crates/spawn-cli/src/serve/attach.rs", &[
            r#"if ticket_mode.is_interactive() { if !principal.can_mutate() { return Err(( 403, "forbidden: read-only credentials cannot open an interactive terminal".to_string(), )); } if matches!(principal, super::auth_token::AuthPrincipal::LocalOwner) && shared.token.is_none() && !super::owners_client(shared.peer(request), shared.port) { return Err(( 403, "forbidden: with no SPAWN_SERVE_TOKEN set, only the owner's own client on this machine opens an interactive terminal".to_string(), )); } ensure_interactive_target(shared, &address_text, visibility)?; } open_attach("#,
            r##"let r403_uid = run_ticket_auth_case(None, None, None, br#"{"mode":"interactive"}"#, false); assert!(r403_uid.starts_with("HTTP/1.1 403"), "{r403_uid}");"##,
            r"port: known_port.then_some(port),",
        ]),
        ("crates/spawn-cli/src/serve/tests/auth_and_writes.rs", &[
            r#"assert!(!local_exemption(false, Some(address("127.0.0.1:1")), Some(1000), Some(1000))); assert!(local_exemption(true, Some(address("127.0.0.1:1")), Some(1000), Some(1000))); assert!(!local_exemption(true, Some(address("127.0.0.1:1")), Some(1001), Some(1000))); assert!(owner_uid().is_some());"#,
            r#"assert_eq!(peer_uid(address("127.0.0.1:54321"), 9999, &tables), None);"#,
        ]),
    ]);
}
#[rustfmt::skip]
fn assert_attach_owner_uid_behavior(root: &Path) {
    let attach = read_normalized(root, "crates/spawn-cli/src/serve/attach.rs");
    let body = attach.split("fn mint_ticket_body(").nth(1).expect("mint_ticket_body");
    let p_readonly = body.find("if !principal.can_mutate()").expect("read-only guard");
    let p_owner = body.find("matches!(principal, super::auth_token::AuthPrincipal::LocalOwner)").expect("local owner guard");
    let p_client = body.find("!super::owners_client(shared.peer(request), shared.port)").expect("owners_client guard");
    let p_deny = body.find("only the owner's own client on this machine opens an interactive terminal").expect("403 text");
    let p_target = body.find("ensure_interactive_target(shared, &address_text, visibility)?").expect("target guard");
    let p_open = body.find("open_attach(").expect("open attach");
    assert!(p_readonly < p_owner && p_owner < p_client && p_client < p_deny && p_deny < p_target && p_target < p_open, "attach guard order: {p_readonly} {p_owner} {p_client} {p_deny} {p_target} {p_open}");
    let serve = read_normalized(root, "crates/spawn-cli/src/serve.rs");
    let owners = serve.split("pub(super) fn owners_client(").nth(1).expect("owners_client");
    let p_tcp = owners.find("\"/proc/net/tcp\"").expect("proc tcp");
    let p_tcp6 = owners.find("\"/proc/net/tcp6\"").expect("proc tcp6");
    let p_uid = owners.find("peer_uid(p, port, &tables)").expect("peer uid");
    let p_exempt = owners.find("local_exemption(true, peer, uid, owner_uid())").expect("local exemption");
    assert!(p_tcp < p_tcp6 && p_tcp6 < p_uid && p_uid < p_exempt, "owners_client order");
    let exempt = serve.split("fn local_exemption(").nth(1).expect("local_exemption");
    let p_enabled = exempt.find("enabled").expect("enabled");
    let p_loop = exempt.find("plain(p).ip().is_loopback()").expect("loopback");
    let p_owner = exempt.find("owner.is_some()").expect("owner");
    let p_eq = exempt.find("peer_uid == owner").expect("uid equality");
    assert!(p_enabled < p_loop && p_loop < p_owner && p_owner < p_eq, "local_exemption order");
    assert!(attach.contains(r##"run_ticket_auth_case(None, None, None, br#"{"mode":"interactive"}"#, false)"##));
    assert!(attach.contains(r#"assert!(r403_uid.starts_with("HTTP/1.1 403"), "{r403_uid}");"#));
}
#[rustfmt::skip]
fn assert_attach_owner_uid_absent(root: &Path) {
    assert_absences(root, &[
        ("crates/spawn-cli/src/serve/attach.rs", &[
            r#"if ticket_mode.is_interactive() { if !principal.can_mutate() { return Err(( 403, "forbidden: read-only credentials cannot open an interactive terminal".to_string(), )); } ensure_interactive_target(shared, &address_text, visibility)?;"#,
        ]),
        ("crates/spawn-cli/src/serve.rs", &[
            r"pub(super) fn owners_client(peer: Option<SocketAddr>, port: Option<u16>) -> bool { peer.is_some_and(|p| plain(p).ip().is_loopback()) }",
            r"enabled && peer.is_some_and(|p| plain(p).ip().is_loopback()) && peer_uid == owner",
        ]),
    ]);
}
#[rustfmt::skip]
#[test]
fn serve_attach_owner_uid_source_contract() { assert_attach_owner_uid_source(&repo_root()); }
#[rustfmt::skip]
#[test]
fn serve_attach_owner_uid_behavior_oracle() { assert_attach_owner_uid_behavior(&repo_root()); }
#[rustfmt::skip]
#[test]
fn serve_attach_owner_uid_refusal_contract() {
    let root = repo_root();
    assert_attach_owner_uid_source(&root);
    assert_attach_owner_uid_behavior(&root);
    assert_attach_owner_uid_absent(&root);
    assert!(read_normalized(&root, "crates/spawn-cli/src/serve/attach.rs").contains("only the owner's own client on this machine opens an interactive terminal"));
    assert!(read_normalized(&root, "crates/spawn-cli/src/serve.rs").contains("owner.is_some() && peer_uid == owner"));
}
// ===========================================================================
// Spec 60: Serve answers canonical query keys and hard MAX_SLOTS cap
// ===========================================================================
#[rustfmt::skip]
fn assert_answers_canonical_source(root: &Path) {
    assert_anchors(root, &[
        ("crates/spawn-cli/src/serve/answers.rs", &[
            r"const MAX_SLOTS: usize = 256;",
            r#"fn allowed_query_params(path: &str) -> &'static [&'static str] { match path { "/api/missions" => &["summary"], "/api/objectives/pane" => &["mission"], "/api/features" => &["limit", "mission"], "/api/scorecard" | "/api/scorecard/delivery" => &["mission", "since", "until"], "/api/scorecard/fleet" | "/api/interventions" => &["until", "window"], "/api/alerts" => &["active", "since", "window"], "/api/cost" => &[ "allocation", "mission", "task", "watermark_event_id", "watermark_ms", "window", ], p if p == "/api/graft/monitor" || p.starts_with("/api/graft/monitor/") => &["window"], _ => &[], } }"#,
            r#"pub(super) fn key(path: &str, query: &str) -> String { let allowed = allowed_query_params(path); if allowed.is_empty() || query.is_empty() { return path.to_string(); } let mut pairs: Vec<_> = query .split('&') .filter_map(|p| { p.split_once('=') .filter(|(k, _)| allowed.contains(k)) .map(|(k, _)| (k, p)) }) .collect(); if pairs.is_empty() { return path.to_string(); } pairs.sort_by_key(|(k, _)| *k); format!( "{path}?{}", pairs .into_iter() .map(|(_, p)| p) .collect::<Vec<_>>() .join("&") ) }"#,
            r"if slots.len() >= MAX_SLOTS { let mut idle: Vec<_> = slots .iter() .filter_map(|(k, s)| { let st = (s.pins.load(Ordering::Acquire) == 0) .then(|| s.state.try_lock().ok())??; (st.flight.is_none() && st.active_loads == 0) .then(|| (st.kept.as_ref().map(|c| c.validated_at), k.clone())) }) .collect(); idle.sort_by_key(|(at, _)| *at); for (_, k) in idle.into_iter().take(slots.len() - MAX_SLOTS + 1) { slots.remove(&k); } } if slots.len() >= MAX_SLOTS { Arc::new(SlotEntry::default()) } else { Arc::clone(slots.entry(key.to_string()).or_default()) }",
            r"if slots.len() >= SWEEP_PAST {",
            r#"assert_eq!( key("/api/features", "&&mission=2&token=x&noise=9&limit=5&"), "/api/features?limit=5&mission=2" );"#,
            r#"assert_eq!( key("/api/missions", "token=x&summary=1"), "/api/missions?summary=1" );"#,
        ]),
        ("crates/spawn-cli/src/serve/tests/mod.rs", &[
            r"fn answers_cache_canonicalizes_keys_and_enforces_hard_slot_cap() {",
            r#"assert_eq!( key("/api/cost", "window=7d&bogus=9&mission=3&token=secret"), "/api/cost?mission=3&window=7d" );"#,
            r#"assert!( cache.len() <= 256, "answers cache slots must stay bounded by hard cap independent of SHARE_FOR, got {}", cache.len() );"#,
        ]),
    ]);
}
#[rustfmt::skip]
fn assert_answers_canonical_behavior() {
    assert_eq!(exercise_key("/api/home", "noise=1&a=2"), "/api/home");
    assert_eq!(exercise_key("/api/cost", "window=7d&bogus=9&mission=3&token=secret"), "/api/cost?mission=3&window=7d");
    assert_eq!(exercise_key("/api/cost", "mission=3&window=7d"), exercise_key("/api/cost", "window=7d&mission=3&ignored=yes"));
    assert_eq!(exercise_key("/api/graft/monitor/dir", "x=1&window=1h"), "/api/graft/monitor/dir?window=1h");
    assert_eq!(exercise_key("/api/fleet", "limit=5&mission=2"), "/api/fleet");
    assert_eq!(exercise_key("/api/features", "&&mission=2&token=x&noise=9&limit=5&"), "/api/features?limit=5&mission=2");
    assert_eq!(exercise_key("/api/alerts", "window=1h&active=1&token=x"), "/api/alerts?active=1&window=1h");
    assert!(!exercise_key("/api/cost", "window=7d&token=secret").contains("token"));
    assert_eq!(exercise_slot_cap(400), 256);
    assert_eq!(exercise_slot_cap(600), 256);
}
#[rustfmt::skip]
#[test]
fn serve_answers_canonical_key_source_contract() { assert_answers_canonical_source(&repo_root()); }
#[rustfmt::skip]
#[test]
fn serve_answers_canonical_key_behavior_oracle() { assert_answers_canonical_behavior(); }
#[rustfmt::skip]
#[test]
fn serve_answers_canonical_key_refusal_contract() {
    let root = repo_root();
    assert_answers_canonical_source(&root);
    assert_answers_canonical_behavior();
    assert_absences(&root, &[
        ("crates/spawn-cli/src/serve/answers.rs", &[
            r#"let mut out: Option<String> = None; for pair in query.split('&') { if pair.is_empty() || pair.starts_with("token=") || pair == "token" { continue; }"#,
            r"if slots.len() > SWEEP_PAST {",
            "pub(super) fn key(path: &str, query: &str) -> String { query.to_string() }",
        ]),
    ]);
    assert_eq!(exercise_key("/api/home", "token=a&mission=1"), "/api/home");
    let key = exercise_key("/api/scorecard", "until=9&since=1&mission=2");
    assert_eq!(key, "/api/scorecard?mission=2&since=1&until=9");
    assert!(exercise_slot_cap(600) <= 256);
}
// ===========================================================================
// Spec 61: Handoff exact checkpoint candidate and live terminal cache budget
// ===========================================================================
#[rustfmt::skip]
fn assert_handoff_exact_candidate_source(root: &Path) {
    assert_anchors(root, &[
        ("crates/spawn-cli/src/remote_agent/handoff.rs", &[
            r"pub(super) fn row_to_candidate(row: &RemoteCheckpointRow) -> CheckpointCandidate { CheckpointCandidate { turn_seq: u64::try_from(row.turn_seq).ok(), lease_epoch: u64::try_from(row.lease_epoch).ok(), snapshot_digest: row.snapshot_digest.clone(), tree_digest: row.tree_digest.clone(), context_bundle_digest: row.context_bundle_digest.clone(), transcript_tail_digest: row.transcript_tail_digest.clone(), recorded_at_ms: row.recorded_at_ms, } }",
            r"pub(super) fn select_checkpoint_from_cas( rows: Vec<RemoteCheckpointRow>, cas: &Store, old_job_id: &str, ) -> Result<SelectedCheckpoint, String> { let candidates: Vec<_> = rows.iter().map(row_to_candidate).collect();",
            r#"let row = rows .into_iter() .find(|r| row_to_candidate(r) == chosen) .ok_or("selected checkpoint vanished from candidate list")?;"#,
            r"select_checkpoint_from_cas(rows, &cas, old_job_id).map(Some)",
        ]),
        ("crates/spawn-cli/src/remote_agent/handoff_tests.rs", &[
            r"fn select_checkpoint_from_cas_picks_exact_verified_row_among_duplicate_turn_and_snapshot() {",
            r#"let selected = super::select_checkpoint_from_cas(vec![damaged, valid], &cas, "job-dup") .expect("fallback to verified row");"#,
            r#"assert_eq!(selected.row.lease_epoch, 1); assert_eq!(selected.row.recorded_at_ms, 100); assert_eq!(selected.row.tree_digest, tree.to_string()); assert_eq!(selected.row.summary.as_deref(), Some("verified original"));"#,
        ]),
    ]);
}
#[rustfmt::skip]
fn make_checkpoint_row(value: serde_json::Value) -> spawn_postgres::RemoteCheckpointRow {
    serde_json::from_value(value).expect("RemoteCheckpointRow")
}
#[rustfmt::skip]
#[test]
fn handoff_checkpoint_exact_candidate_behavior_oracle() {
    let dir = std::env::temp_dir().join(format!("spawn-phase20-handoff-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())));
    let _ = std::fs::remove_dir_all(&dir);
    let cas = spawn_cas::Store::open(dir.join("cas")).expect("cas");
    let tree = cas.put_tree(&spawn_cas::Tree::default()).expect("tree");
    let snap_bytes = spawn_cas::Snapshot { tree: tree.clone(), parents: Vec::new(), commit_body: b"checkpoint\n".to_vec() }.encode().expect("encode");
    let snap = cas.put_bytes(spawn_cas::NS_DATA, &snap_bytes).expect("snapshot");
    let bad_ctx = cas.put_bytes(spawn_cas::NS_DATA, br#"{"not":"a manifest"}"#).expect("bad ctx");
    let damaged = make_checkpoint_row(json!({
        "job_id": "job-dup", "lease_epoch": 2, "turn_seq": 4, "node_id": "n2",
        "snapshot_digest": snap.to_string(), "tree_digest": tree.to_string(),
        "context_bundle_digest": bad_ctx.to_string(), "summary": "damaged duplicate",
        "source_event_id": "e2", "idempotency_key": "k2", "reason": "manual", "recorded_at_ms": 200,
    }));
    let valid = make_checkpoint_row(json!({
        "job_id": "job-dup", "lease_epoch": 1, "turn_seq": 4, "node_id": "n1",
        "snapshot_digest": snap.to_string(), "tree_digest": tree.to_string(),
        "summary": "verified original", "source_event_id": "e1", "idempotency_key": "k1",
        "reason": "manual", "recorded_at_ms": 100,
    }));
    let selected = handoff::select_checkpoint_from_cas(vec![damaged, valid], &cas, "job-dup").expect("fallback to verified row");
    let exact = handoff::row_to_candidate(&selected.row);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(selected.fallback_used);
    assert_eq!(selected.skipped_damaged.len(), 1);
    assert_eq!(selected.row.lease_epoch, 1);
    assert_eq!(selected.row.recorded_at_ms, 100);
    assert_eq!(selected.row.tree_digest, tree.to_string());
    assert_eq!(selected.row.summary.as_deref(), Some("verified original"));
    assert_eq!(exact, spawn_host::CheckpointCandidate { turn_seq: Some(4), lease_epoch: Some(1), snapshot_digest: snap.to_string(), tree_digest: tree.to_string(), context_bundle_digest: None, transcript_tail_digest: None, recorded_at_ms: 100 });
}
#[rustfmt::skip]
#[test]
fn handoff_checkpoint_exact_candidate_source_contract() { assert_handoff_exact_candidate_source(&repo_root()); }
#[rustfmt::skip]
#[test]
fn handoff_checkpoint_exact_candidate_refusal_contract() {
    let root = repo_root();
    assert_handoff_exact_candidate_source(&root);
    assert_absences(&root, &[
        ("crates/spawn-cli/src/remote_agent/handoff.rs", &[
            r"r.snapshot_digest == chosen.snapshot_digest && u64::try_from(r.turn_seq).ok() == chosen.turn_seq",
            r"let row = rows .into_iter() .find(|r| { r.snapshot_digest == chosen.snapshot_digest",
        ]),
    ]);
    let handoff_src = read_normalized(&root, "crates/spawn-cli/src/remote_agent/handoff.rs");
    let row_to = handoff_src.split("pub(super) fn row_to_candidate(").nth(1).expect("row_to_candidate");
    let literal = row_to.split("-> CheckpointCandidate { CheckpointCandidate {").nth(1).expect("struct literal");
    let literal = literal.split("} }").next().expect("literal end");
    for field in ["turn_seq", "lease_epoch", "snapshot_digest", "tree_digest", "context_bundle_digest", "transcript_tail_digest", "recorded_at_ms"] {
        assert!(literal.contains(field), "row_to_candidate must map {field}");
    }
    assert!(handoff_src.contains("row_to_candidate(r) == chosen"));
}
#[rustfmt::skip]
fn assert_live_terminal_cache_source(root: &Path) {
    assert_anchors(root, &[
        ("crates/spawn-cli/src/serve.rs", &[
            r"const LIVE_MANAGED_TERMINALS_TTL: Duration = Duration::from_secs(3);",
            r"fn discovered_terminals_bytes(items: &[spawn_core::tui::DiscoveredTerminal], cap: usize) -> usize { use spawn_core::tui::{DiscoveredTerminal, TerminalOrigin}; if items.len() > 4096 { return cap.saturating_add(1); }",
            r"let opt = |s: &Option<String>| s.as_deref().map_or(0, str::len); let vec_b = |xs: &[String]| xs.iter().map(|s| s.len() + 24).sum::<usize>();",
            r"let origin = match &term.origin { TerminalOrigin::SpawnManaged { owner_session, terminal_name, workspace, } => owner_session.len() + terminal_name.len() + opt(workspace), TerminalOrigin::External {} => 0, };",
            r"let labels: usize = term .labels .iter() .map(|(k, v)| k.len() + v.len() + 48) .sum(); let strs = term.address.len() + term.cwd.len() + term.title.len() + origin + labels; let opts = opt(&term.driver_kind) + opt(&term.machine) + opt(&term.name); let meta = opt(&term.agent) + opt(&term.current_activity); let dyn_b = vec_b(&term.argv) + term.screen_preview.as_deref().map_or(0, vec_b);",
            r"let next = total .saturating_add(std::mem::size_of::<DiscoveredTerminal>() + strs + opts + meta) .saturating_add(dyn_b); (next <= cap).then_some(next) }) .unwrap_or_else(|| cap.saturating_add(1)) }",
            r"static LIVE_MANAGED_TERMINALS: TtlCache<Vec<spawn_core::tui::DiscoveredTerminal>> = TtlCache::new( LIVE_MANAGED_TERMINALS_TTL, input_cache::KEPT_BYTES_MAX, |v, cap| discovered_terminals_bytes(v, cap), );",
            r"let out = bridge.ensure_guardian(&name); LIVE_MANAGED_TERMINALS.invalidate_all(); let out = out?;",
            r#"if action == "restart" { LIVE_MANAGED_TERMINALS.invalidate_all(); }"#,
            r"fn live_managed_terminals_for_fleet( freshness: Freshness, gateway_bridge: Option<&attach::GatewayBridgeClient>, ) -> Result<Arc<Vec<spawn_core::tui::DiscoveredTerminal>>, String> {",
            r#"let remote = bridge .list_terminals(false, DiscoveryScope::SpawnManagedOnly) .map_err(|(status, why)| { format!("gateway terminal bridge list failed ({status}): {why}") })?;"#,
            r"drop(store); let live_terminals = live_managed_terminals_for_fleet(freshness, gateway_bridge)?;",
        ]),
        ("crates/spawn-cli/src/serve/tests/mod.rs", &[
            r"fn discovered_terminals_bytes_bounds_entries_and_byte_budget() {",
            r#"assert!( super::discovered_terminals_bytes(&[make(cap)], cap) > cap, "oversized screen_preview must exceed byte cap instead of counting as 1" );"#,
            r#"let many: Vec<_> = (0..4097).map(|_| make(0)).collect(); assert!( super::discovered_terminals_bytes(&many, usize::MAX / 2) > usize::MAX / 2, "entry count above 4096 must be rejected" );"#,
            r"fn guardian_ensure_error_still_invalidates_live_managed_terminals_cache() {",
            r"fn live_managed_terminals_propagates_bridge_errors_without_caching() {",
        ]),
    ]);
}
#[rustfmt::skip]
fn assert_live_terminal_cache_behavior(root: &Path) {
    let serve = read_normalized(root, "crates/spawn-cli/src/serve.rs");
    let bytes_fn = serve.split("fn discovered_terminals_bytes(").nth(1).expect("discovered_terminals_bytes");
    let p_count = bytes_fn.find("if items.len() > 4096").expect("entry cap");
    let p_size = bytes_fn.find("std::mem::size_of::<DiscoveredTerminal>()").expect("struct size");
    let p_preview = bytes_fn.find("term.screen_preview.as_deref().map_or(0, vec_b)").expect("preview bytes");
    let p_cap = bytes_fn.find("(next <= cap).then_some(next)").expect("cap check");
    let p_overflow = bytes_fn.find("unwrap_or_else(|| cap.saturating_add(1))").expect("overflow signal");
    assert!(p_count < p_preview && p_preview < p_size && p_size < p_cap && p_cap < p_overflow, "discovered_terminals_bytes order: {p_count} {p_preview} {p_size} {p_cap} {p_overflow}");
    assert!(bytes_fn.contains("total .saturating_add(") && bytes_fn.contains(".saturating_add(dyn_b)"), "saturating arithmetic");
    let static_fn = serve.split("static LIVE_MANAGED_TERMINALS").nth(1).expect("LIVE_MANAGED_TERMINALS");
    assert!(static_fn.contains("input_cache::KEPT_BYTES_MAX"));
    assert!(static_fn.contains("|v, cap| discovered_terminals_bytes(v, cap)"));
    let invalidations = serve.matches("LIVE_MANAGED_TERMINALS.invalidate_all();").count();
    assert!(invalidations >= 6, "expected terminal invalidations around mutations, got {invalidations}");
    let guardian = serve.split("fn node_guardian_ensure(").nth(1).expect("node_guardian_ensure");
    let p_ensure = guardian.find("bridge.ensure_guardian(&name)").expect("ensure call");
    let p_invalidate = guardian.find("LIVE_MANAGED_TERMINALS.invalidate_all();").expect("invalidate");
    let p_question = guardian.find("let out = out?;").expect("propagate error after invalidation");
    assert!(p_ensure < p_invalidate && p_invalidate < p_question, "guardian ensure must invalidate before propagating error");
    let cache_tests = read_normalized(root, "crates/spawn-cli/src/serve/tests/mod.rs");
    assert!(cache_tests.contains(r#"assert_eq!( hits.load(Ordering::SeqCst), 2, "guardian ensure error must invalidate the terminal cache" );"#));
    assert!(cache_tests.contains(r#"assert!(err.contains("bridge unavailable"), "{err}");"#));
}
#[rustfmt::skip]
#[test]
fn live_terminal_cache_byte_budget_source_contract() { assert_live_terminal_cache_source(&repo_root()); }
#[rustfmt::skip]
#[test]
fn live_terminal_cache_byte_budget_refusal_contract() {
    let root = repo_root();
    assert_live_terminal_cache_source(&root);
    assert_live_terminal_cache_behavior(&root);
    assert_absences(&root, &[
        ("crates/spawn-cli/src/serve.rs", &[
            r"TtlCache::new(LIVE_MANAGED_TERMINALS_TTL, 4096, |v, _| v.len())",
            r"let live_terminals = live_managed_terminals_for_fleet(freshness, gateway_bridge);",
            r"let out = bridge.ensure_guardian(&name)?; LIVE_MANAGED_TERMINALS.invalidate_all();",
        ]),
    ]);
    assert!(read_normalized(&root, "crates/spawn-cli/src/serve.rs").contains(r#"let remote = bridge .list_terminals(false, DiscoveryScope::SpawnManagedOnly) .map_err(|(status, why)| { format!("gateway terminal bridge list failed ({status}): {why}") })?;"#));
}
// ===========================================================================
// Witness contract oracle
// ===========================================================================
#[rustfmt::skip]
#[test]
fn phase20_intent_spec_net_contract_oracle() {
    let root = repo_root();
    assert_attach_owner_uid_source(&root);
    assert_attach_owner_uid_behavior(&root);
    assert_attach_owner_uid_absent(&root);
    assert_answers_canonical_source(&root);
    assert_answers_canonical_behavior();
    assert_handoff_exact_candidate_source(&root);
    assert_live_terminal_cache_source(&root);
    assert_live_terminal_cache_behavior(&root);
    assert_eq!(exercise_key("/api/cost", "window=7d&mission=3&token=x"), "/api/cost?mission=3&window=7d");
    assert_eq!(exercise_slot_cap(400), 256);
    assert!(read_normalized(&root, "crates/spawn-cli/src/serve/attach.rs").contains("only the owner's own client on this machine opens an interactive terminal"));
    assert!(read_normalized(&root, "crates/spawn-cli/src/remote_agent/handoff.rs").matches("row_to_candidate").count() >= 2);
    touch_production_roots();
}
