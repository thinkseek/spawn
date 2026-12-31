//! Phase-15 executable `.intent` spec-net oracle tests for production invariants:
//! checkpoint-handoff-work-evidence-preservation,
//! ui-eval-origin-isolated-auth-and-commit-pinned-l15-ratchet, and
//! web-agents-two-screen-and-readonly-settings-contract.
//!
//! Verifies all 64 workspace `.intent` specifications through the real
//! `spawn-core` DSL compiler/verifier, asserts every witness anchors a real
//! test oracle, enforces real `#[test]` oracles for the three new specs,
//! rejects adversarial mutations of them, and exercises their invariants against
//! real production handoff code, the ui-eval node module, web navigation and
//! viewer filtering behavior, and source contracts.

#[path = "../src/remote_agent/handoff.rs"]
mod handoff;

use serde_json::{Value, json};
use spawn_core::coord::{
    Acceptance, IntentChain, IntentSpec, IntentViolation, NonEmpty, Text, TightnessCheck,
    TightnessCheckKind, Witness, WitnessOracle, contract_intent_violations, parse_intent_document,
    parse_intent_dsl, verify_intent_chain,
};
use spawn_core::node_proto::handoff::{
    CrossModelHandoff, DataBoundary, DataClassification, HandoffEvidence, TargetExecutionAuth,
    validate_cross_model_handoff,
};
use spawn_postgres::{NodeV1, RemoteCheckpointRow, RemoteJob};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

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
        "spec/intent/checkpoint-handoff-work-evidence-preservation.intent",
        "checkpoint-handoff-work-evidence-preservation",
    ),
    (
        "spec/intent/ui-eval-origin-isolated-auth-and-commit-pinned-l15-ratchet.intent",
        "ui-eval-origin-isolated-auth-and-commit-pinned-l15-ratchet",
    ),
    (
        "spec/intent/web-agents-two-screen-and-readonly-settings-contract.intent",
        "web-agents-two-screen-and-readonly-settings-contract",
    ),
];
#[rustfmt::skip]
const HANDOFF_HOLDS: &[&[&str]] = &[
    &["p_handoff_behavior", "p_handoff_unit", "p_handoff_mismatch_unit", "p_goal_fallback", "p_handoff_source", "p_behavioral_oracle"],
    &["p_handoff_behavior", "p_handoff_unit", "p_handoff_source", "p_behavioral_oracle"],
    &["p_store_lookup", "p_handoff_source", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const HANDOFF_MUST_NOT: &[&[&str]] = &[
    &["c_handoff_mismatch"],
    &["c_handoff_evidence_drop"],
    &["c_store_scope_bypass"],
];
#[rustfmt::skip]
const UI_EVAL_HOLDS: &[&[&str]] = &[
    &["p_ui_eval_behavior", "p_ui_eval_source", "p_behavioral_oracle"],
    &["p_ui_eval_behavior", "p_ui_eval_source", "p_behavioral_oracle"],
    &["p_ui_eval_behavior", "p_ui_eval_source", "p_ui_eval_schema", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const UI_EVAL_MUST_NOT: &[&[&str]] = &[
    &["c_cookie_origin_bypass"],
    &["c_commit_pin_bypass"],
    &["c_ratchet_overlay_bypass"],
];
#[rustfmt::skip]
const WEB_SHELL_HOLDS: &[&[&str]] = &[
    &["p_navigation_behavior", "p_navigation_source", "p_behavioral_oracle"],
    &["p_navigation_source", "p_readonly_source", "p_behavioral_oracle"],
    &["p_navigation_source", "p_readonly_source", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const WEB_SHELL_MUST_NOT: &[&[&str]] = &[
    &["c_route_bypass"],
    &["c_screen_mix"],
    &["c_settings_mutation"],
];
#[rustfmt::skip]
fn witness_maps(label: &str) -> (&'static [&'static [&'static str]], &'static [&'static [&'static str]]) {
    match label {
        "spec/intent/checkpoint-handoff-work-evidence-preservation.intent" => (HANDOFF_HOLDS, HANDOFF_MUST_NOT),
        "spec/intent/ui-eval-origin-isolated-auth-and-commit-pinned-l15-ratchet.intent" => (UI_EVAL_HOLDS, UI_EVAL_MUST_NOT),
        "spec/intent/web-agents-two-screen-and-readonly-settings-contract.intent" => (WEB_SHELL_HOLDS, WEB_SHELL_MUST_NOT),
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
fn is_attribute_line(line: &str) -> bool {
    let b = line.as_bytes();
    if b.first() != Some(&b'#') {
        return false;
    }
    let mut j = 1;
    if b.get(j) == Some(&b'!') {
        j += 1;
    }
    while b.get(j).is_some_and(u8::is_ascii_whitespace) {
        j += 1;
    }
    b.get(j) == Some(&b'[')
}
fn attr_open_brackets(attr: &str) -> i32 {
    attr.bytes().fold(0, |d, b| {
        d + if b == b'[' {
            1
        } else if b == b']' {
            -1
        } else {
            0
        }
    })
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
            while attr_open_brackets(&attr) > 0 && i < lines.len() {
                attr.push(' ');
                attr.push_str(lines[i].trim());
                i += 1;
            }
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
#[test]
fn phase15_all_46_specs_verify_strictly_and_anchor_real_oracles() {
    let root = repo_root();
    let (real_fns, real_targets) = real_rust_test_names(&root);
    let mut real_tests = real_fns.clone();
    real_tests.extend(real_targets);
    assert!(
        real_fns.contains("phase15_intent_spec_net_contract_oracle"),
        "phase15 oracle test function must be discovered"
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
                if let Some(WitnessOracle::Test { name }) = witness.oracle() {
                    assert!(
                        real_tests.contains(name.as_str()),
                        "{label}: test oracle '{}' has no real Rust test or target",
                        name.as_str()
                    );
                }
            }
        }
    }
}
#[test]
fn phase15_new_specs_verify_and_anchor_every_rule() {
    let root = repo_root();
    let (real_fns, _) = real_rust_test_names(&root);
    for (label, node_name) in NEW_SPECS {
        let source = read_raw(&root, label);
        let chain = parse_chain(&source);
        let receipt = verify_intent_chain(&chain, true)
            .unwrap_or_else(|violations| panic!("{label}: verify: {violations:?}"));
        assert_eq!((receipt.node_count, receipt.edge_count), (1, 0));
        let node = single_spec(&chain);
        assert_eq!(node.id.as_str(), node_name);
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
#[test]
fn phase15_specs_reject_adversarial_mutations_for_every_witness() {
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
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}
fn read_normalized(root: &Path, rel: &str) -> String {
    let path = root.join(rel);
    let body = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    body.split_whitespace().collect::<Vec<_>>().join(" ")
}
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
fn run_node(root: &Path, script: &str, label: &str) {
    let output = Command::new("node")
        .args(["--input-type=module", "--eval", script])
        .current_dir(root)
        .output();
    let output = match output {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => panic!("{label}: spawn node: {error}"),
    };
    assert!(
        output.status.success(),
        "{label}: node failed: status={:?}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

// ===========================================================================
// Spec 44: Checkpoint handoff work and evidence preservation
// ===========================================================================
fn source_checkpoint_row() -> RemoteCheckpointRow {
    serde_json::from_value(json!({
        "job_id": "handoff-source", "lease_epoch": 1, "turn_seq": 2, "node_id": "origin",
        "snapshot_digest": format!("sha256:{}", "a".repeat(64)),
        "tree_digest": format!("sha256:{}", "b".repeat(64)),
        "context_bundle_digest": format!("sha256:{}", "c".repeat(64)),
        "summary": "ledger summary", "source_event_id": "source",
        "idempotency_key": "key", "reason": "manual", "recorded_at_ms": 10,
    }))
    .expect("source checkpoint row")
}
fn handoff_job(spec_handoff: Option<Value>) -> RemoteJob {
    let mut spec = json!({
        "inputs": {
            "engine": "claude",
            "model": "first",
            "initial_prompt": "ship feature",
            "workspace": { "repo": "test" },
        }
    });
    if let Some(handoff) = spec_handoff {
        spec["handoff"] = handoff;
    }
    serde_json::from_value(json!({
        "job_id": "handoff-source", "cell_id": "c0", "kind": "agent", "state": "queued",
        "priority": 0, "judging_id": null, "mission_id": 7, "task_id": 42, "spec": spec,
        "requires": {}, "cost": {}, "base_commit": null, "attended_on": null,
        "excluded_nodes": [], "fault_nodes": [], "node_id": null, "lease_epoch": 1,
        "lease_expires_ms": null, "grace_until_ms": null, "attempts": 0, "max_attempts": 1,
        "enqueued_at_ms": 0, "queue_deadline_ms": null, "leased_at_ms": null,
        "finished_at_ms": null, "exit_code": null, "result": null, "result_sha256": null,
        "log_sha256": null, "log_bytes": null,
    }))
    .expect("predecessor remote job")
}
fn handoff_destination() -> NodeV1 {
    serde_json::from_value(json!({
        "name": "dest", "cell_id": "c0", "status": "active", "node_id": "dest-node",
        "host_fault_strikes": 0, "drained": false, "degraded": false, "beat_seq": 1,
        "warm_bases": [], "lost_recorded": false,
        "spec": { "engine_models": { "codex": ["codex-second"] }, "labels": [] },
    }))
    .expect("destination node")
}
fn approved_handoff(ckpt: &RemoteCheckpointRow) -> Value {
    let snapshot_digest = ckpt.snapshot_digest.clone();
    let tree_digest = ckpt.tree_digest.clone();
    let context_bundle_digest = ckpt.context_bundle_digest.clone();
    let job_id = ckpt.job_id.clone();
    json!({
        "version": 1,
        "goal": "approved goal must not replace the ledger goal",
        "constraints": [],
        "data_boundary": {
            "cell_id": "c0", "project": "test",
            "classification": { "level": "internal" }, "required_labels": [],
        },
        "progress": {
            "checkpoint_turn_seq": ckpt.turn_seq,
            "checkpoint_lease_epoch": ckpt.lease_epoch,
            "snapshot_digest": snapshot_digest,
            "tree_digest": tree_digest,
            "context_bundle_digest": context_bundle_digest.clone(),
            "summary": "approved summary must not replace ledger summary",
            "completed_items": ["wrote regression test"],
            "pending_items": ["ship patch"],
        },
        "evidence": [
            { "kind": "test", "name": "regression", "passed": true },
            {
                "kind": "check", "name": "checkpoint_digest_confirmed", "passed": true,
                "summary": format!(
                    "turn {} snapshot {} confirmed at {}",
                    ckpt.turn_seq, ckpt.snapshot_digest, ckpt.recorded_at_ms
                ),
            },
            {
                "kind": "blob", "path": ".spawn/checkpoint-context.json",
                "digest": context_bundle_digest.unwrap_or_default(),
            },
        ],
        "native_session": {
            "kind": "portable_handoff_required",
            "reason": { "reason": "model_changed" },
        },
        "attribution": {
            "task_id": 42, "mission_id": "7", "lineage_root_job_id": "handoff-source",
            "predecessor_job_id": job_id, "source_engine": "claude", "source_model": "first",
            "target_engine": "codex", "target_model": "second",
        },
    })
}
fn handoff_target_auth() -> TargetExecutionAuth {
    TargetExecutionAuth {
        engine: "codex".into(),
        model: "codex-second".into(),
        authorized_models: vec!["codex-second".into()],
        boundary: DataBoundary {
            cell_id: "c0".into(),
            project: "test".into(),
            classification: DataClassification::Internal {},
            required_labels: Vec::new(),
        },
        node_labels: Vec::new(),
    }
}
fn approved_handoff_merge(ckpt: &RemoteCheckpointRow, destination: &NodeV1) -> CrossModelHandoff {
    let old_job = handoff_job(None);
    let event = approved_handoff(ckpt);
    let handoff = handoff::build_and_validate_handoff(
        &old_job,
        Some(&event),
        ckpt,
        destination,
        "codex",
        "codex-second",
    )
    .expect("approved handoff must validate");
    assert_eq!(handoff.version, 1);
    assert_eq!(handoff.goal, "ship feature");
    assert_eq!(handoff.progress.completed_items, ["wrote regression test"]);
    assert_eq!(handoff.progress.pending_items, ["ship patch"]);
    assert_eq!(handoff.progress.summary, "ledger summary");
    assert_eq!(handoff.progress.snapshot_digest, ckpt.snapshot_digest);
    assert_eq!(handoff.progress.tree_digest, ckpt.tree_digest);
    assert_eq!(
        handoff.progress.context_bundle_digest,
        ckpt.context_bundle_digest
    );
    assert_eq!(handoff.progress.checkpoint_turn_seq, 2);
    assert_eq!(handoff.progress.checkpoint_lease_epoch, 1);
    assert_eq!(handoff.attribution.predecessor_job_id, "handoff-source");
    assert_eq!(
        handoff
            .evidence
            .iter()
            .filter(|item| matches!(item, HandoffEvidence::Check { name, .. } if name == "checkpoint_digest_confirmed"))
            .count(),
        1
    );
    assert_eq!(
        handoff
            .evidence
            .iter()
            .filter(|item| matches!(item, HandoffEvidence::Blob { .. }))
            .count(),
        1
    );
    assert!(handoff.evidence.contains(&HandoffEvidence::Test {
        name: "regression".into(),
        passed: true,
        digest: None,
    }));
    assert!(
        validate_cross_model_handoff(&handoff, &handoff_target_auth()).is_ok(),
        "the merged handoff must pass destination authorization"
    );
    let candidate = handoff::row_to_candidate(ckpt);
    assert_eq!(candidate.snapshot_digest, ckpt.snapshot_digest);
    assert_eq!(candidate.turn_seq, Some(2));
    handoff
}
fn assert_handoff_refuses_mismatches(ckpt: &RemoteCheckpointRow, destination: &NodeV1) {
    let old_job = handoff_job(None);
    let event = approved_handoff(ckpt);
    for path in [
        "/progress/snapshot_digest",
        "/attribution/predecessor_job_id",
    ] {
        let mut wrong = event.clone();
        *wrong.pointer_mut(path).expect("pointer") = json!("different source");
        let spec_job = handoff_job(Some(event.clone()));
        let err = handoff::build_and_validate_handoff(
            &spec_job,
            Some(&wrong),
            ckpt,
            destination,
            "codex",
            "codex-second",
        )
        .expect_err("mismatched explicit approval must fail");
        assert_eq!(
            err,
            "approved handoff does not match the selected job and snapshot"
        );
    }
    let spec_job = handoff_job(Some(event.clone()));
    let fallback = handoff::build_and_validate_handoff(
        &spec_job,
        None,
        ckpt,
        destination,
        "codex",
        "codex-second",
    )
    .expect("matching spec handoff must be used");
    assert_eq!(fallback.progress.completed_items, ["wrote regression test"]);
    assert_eq!(fallback.progress.pending_items, ["ship patch"]);
    assert_eq!(
        fallback
            .evidence
            .iter()
            .filter(|item| matches!(item, HandoffEvidence::Check { .. }))
            .count(),
        1
    );
    let mut stale = event.clone();
    *stale
        .pointer_mut("/progress/snapshot_digest")
        .expect("pointer") = json!("sha256:other");
    let stale_job = handoff_job(Some(stale));
    let defaults = handoff::build_and_validate_handoff(
        &stale_job,
        None,
        ckpt,
        destination,
        "codex",
        "codex-second",
    )
    .expect("stale predecessor spec handoff is ignored");
    assert!(defaults.progress.completed_items.is_empty());
    assert!(defaults.progress.pending_items.is_empty());
    assert_eq!(defaults.evidence.len(), 2);
    let mut other = ckpt.clone();
    other.job_id = "another-job".into();
    let err = handoff::build_and_validate_handoff(
        &old_job,
        None,
        &other,
        destination,
        "codex",
        "codex-second",
    )
    .expect_err("checkpoint from another job must fail");
    assert_eq!(err, "selected checkpoint belongs to a different job");
    let bad = json!({
        "progress": { "snapshot_digest": ckpt.snapshot_digest },
        "attribution": { "predecessor_job_id": ckpt.job_id },
    });
    let err = handoff::build_and_validate_handoff(
        &old_job,
        Some(&bad),
        ckpt,
        destination,
        "codex",
        "codex-second",
    )
    .expect_err("malformed approval must fail");
    assert!(err.starts_with("invalid approved handoff:"), "{err}");
}
#[test]
fn checkpoint_handoff_preserves_work_evidence_and_rejects_mismatch() {
    let ckpt = source_checkpoint_row();
    let destination = handoff_destination();
    let merged = approved_handoff_merge(&ckpt, &destination);
    let selected = handoff::SelectedCheckpoint {
        row: ckpt.clone(),
        fallback_used: true,
        skipped_damaged: Vec::new(),
    };
    let mut rec_spec = json!({ "inputs": { "engine": "claude", "model": "first" } });
    handoff::attach_checkpoint_and_handoff(
        &mut rec_spec,
        &selected,
        Some(&merged),
        Some("codex"),
        Some("codex-second"),
    );
    assert_eq!(rec_spec["checkpoint_turn_seq"], json!(2));
    assert_eq!(rec_spec["inputs"]["engine"], "codex");
    assert_eq!(rec_spec["inputs"]["model"], "codex-second");
    assert_eq!(
        rec_spec["handoff"]["progress"]["completed_items"],
        json!(["wrote regression test"])
    );
    assert_eq!(rec_spec["checkpoint_fallback"]["fallback_used"], true);
    assert_eq!(rec_spec["checkpoint_fallback"]["skipped_damaged_count"], 0);
    let _ = std::hint::black_box(handoff::select_recoverable_checkpoint);
    assert_handoff_refuses_mismatches(&ckpt, &destination);
}
#[rustfmt::skip]
fn assert_checkpoint_handoff_source(root: &Path) {
    let rel = "crates/spawn-cli/src/remote_agent/handoff.rs";
    let handoff_src = read_normalized(root, rel);
    assert_contains_all(
        &handoff_src,
        rel,
        &[
            r#"if ckpt.job_id != old_job.job_id { return Err("selected checkpoint belongs to a different job".into()); }"#,
            r#"let matches_source = |h: &Value| { h["progress"]["snapshot_digest"].as_str() == Some(&ckpt.snapshot_digest) && h["attribution"]["predecessor_job_id"].as_str() == Some(&ckpt.job_id) };"#,
            r#"if event.is_some_and(|h| !matches_source(h)) { return Err("approved handoff does not match the selected job and snapshot".into()); }"#,
            r"let approved = event.or_else(|| spec_handoff.filter(|h| matches_source(h)));",
            r#"let h = CrossModelHandoff::deserialize(approved) .map_err(|e| format!("invalid approved handoff: {e}"))?;"#,
            r"( h.progress.completed_items, h.progress.pending_items, h.evidence, )",
            r"if !evidence.contains(&confirmed) { evidence.push(confirmed); }",
            r"if !evidence.contains(&blob) { evidence.push(blob); }",
            r#"summary: ckpt .summary .clone() .unwrap_or_else(|| format!("Confirmed checkpoint turn {}", ckpt.turn_seq)),"#,
            r#"fn handoff_goal(inputs: &Value, summary: Option<&str>) -> String { inputs["initial_prompt"] .as_str() .filter(|s| !s.trim().is_empty()) .or_else(|| inputs["prompt"].as_str().filter(|s| !s.trim().is_empty())) .or_else(|| summary.filter(|s| !s.trim().is_empty())) .unwrap_or("Continue verified task from confirmed workspace checkpoint") .to_string() }"#,
        ],
    );
    let rel = "crates/spawn-cli/src/remote_agent.rs";
    let remote_agent = read_normalized(root, rel);
    assert_contains_all(
        &remote_agent,
        rel,
        &[
            r"let approved = store .latest_approved_checkpoint_handoff( old_job.task_id, old_job_id, &selected.row.snapshot_digest, ) .map_err(|e| e.to_string())?;",
            r"Some(handoff::build_and_validate_handoff( old_job, approved.as_ref(), &selected.row, destination, engine, tgt_model, )?)",
        ],
    );
    let rel = "crates/spawn-postgres/src/checkpoints.rs";
    let checkpoints = read_normalized(root, rel);
    assert_contains_all(
        &checkpoints,
        rel,
        &[
            r"pub fn latest_approved_checkpoint_handoff( &self, task_id: Option<i64>, job_id: &str, snapshot_digest: &str, ) -> Result<Option<Value>, StoreError> { self.query_opt_json(",
            r#""select record -> 'handoff' from (\ select id, kind #> '{detail,record}' as record from spawn_events \ where session_id = 'session_control' and source = 'control' and event_name = 'node.recorded'\ ) events where record ->> 'type' = 'checkpoint.action' and record ->> 'action' = 'handoff' \ and record ->> 'job_id' = $2 and record ->> 'snapshot_digest' = $3 \ and ($1::bigint is null or record -> 'task_id' = to_jsonb($1::bigint)) and record ? 'handoff' \ order by id desc limit 1""#,
            r"&[&task_id, &job_id, &snapshot_digest]",
        ],
    );
    let rel = "crates/spawn-postgres/sql/checkpoints.sql";
    let sql = read_normalized(root, rel);
    assert_contains_all(
        &sql,
        rel,
        &[
            r"if p_action ? 'handoff' then v_rec_spec := v_rec_spec || jsonb_build_object('handoff', p_action -> 'handoff'); end if;",
            r") || case when v_kind = 'handoff' and p_action ? 'handoff' then jsonb_build_object('handoff', p_action -> 'handoff') else '{}'::jsonb end,",
        ],
    );
    let rel = "crates/spawn-postgres/tests/checkpoint_handoff.rs";
    let integration = read_normalized(root, rel);
    assert_contains_all(
        &integration,
        rel,
        &[
            r"fn latest_approved_checkpoint_handoff_is_scoped_to_the_source() {",
            r"assert_eq!(lookup(Some(task + 1), job, &snapshot), None);",
            r#"assert_eq!(lookup(Some(task), "another-source", &snapshot), None);"#,
        ],
    );
}
#[test]
fn checkpoint_handoff_source_contract() {
    assert_checkpoint_handoff_source(&repo_root());
}
fn assert_handoff_refusal_behavior(ckpt: &RemoteCheckpointRow, destination: &NodeV1) {
    let old_job = handoff_job(None);
    let event = approved_handoff(ckpt);
    let mut wrong_snapshot = event.clone();
    *wrong_snapshot
        .pointer_mut("/progress/snapshot_digest")
        .expect("pointer") = json!("different source");
    let spec_job = handoff_job(Some(event.clone()));
    assert_eq!(
        handoff::build_and_validate_handoff(
            &spec_job,
            Some(&wrong_snapshot),
            ckpt,
            destination,
            "codex",
            "codex-second",
        )
        .expect_err("snapshot mismatch must fail"),
        "approved handoff does not match the selected job and snapshot"
    );
    let mut wrong_predecessor = event.clone();
    *wrong_predecessor
        .pointer_mut("/attribution/predecessor_job_id")
        .expect("pointer") = json!("other-job");
    assert_eq!(
        handoff::build_and_validate_handoff(
            &spec_job,
            Some(&wrong_predecessor),
            ckpt,
            destination,
            "codex",
            "codex-second",
        )
        .expect_err("predecessor mismatch must fail"),
        "approved handoff does not match the selected job and snapshot"
    );
    let stale_job = handoff_job(Some(wrong_snapshot));
    let defaults = handoff::build_and_validate_handoff(
        &stale_job,
        None,
        ckpt,
        destination,
        "codex",
        "codex-second",
    )
    .expect("stale spec must be ignored");
    assert!(defaults.progress.completed_items.is_empty());
    assert!(defaults.progress.pending_items.is_empty());
    assert_eq!(defaults.evidence.len(), 2);
    let mut another_job = ckpt.clone();
    another_job.job_id = "another-job".into();
    assert_eq!(
        handoff::build_and_validate_handoff(
            &old_job,
            None,
            &another_job,
            destination,
            "codex",
            "codex-second",
        )
        .expect_err("cross-job checkpoint must fail"),
        "selected checkpoint belongs to a different job"
    );
    let merged = handoff::build_and_validate_handoff(
        &old_job,
        Some(&event),
        ckpt,
        destination,
        "codex",
        "codex-second",
    )
    .expect("valid handoff");
    assert_eq!(
        merged
            .evidence
            .iter()
            .filter(|item| matches!(item, HandoffEvidence::Check { name, .. } if name == "checkpoint_digest_confirmed"))
            .count(),
        1
    );
    assert_eq!(
        merged
            .evidence
            .iter()
            .filter(|item| matches!(item, HandoffEvidence::Blob { .. }))
            .count(),
        1
    );
    assert_eq!(merged.progress.summary, "ledger summary");
}
fn assert_handoff_refusal_source(root: &Path) {
    let rel = "crates/spawn-cli/src/remote_agent/handoff.rs";
    assert_absent_all(
        &read_normalized(root, rel),
        rel,
        &[
            r"let (progress, evidence) = ckpt_progress_and_evidence(ckpt);",
            r"completed_items: Vec::new(),",
            r"pending_items: Vec::new(),",
        ],
    );
    let rel = "crates/spawn-cli/src/remote_agent.rs";
    assert_absent_all(
        &read_normalized(root, rel),
        rel,
        &[
            r"handoff::build_and_validate_handoff( old_job, &selected.row, destination, engine, tgt_model, )",
        ],
    );
    let rel = "crates/spawn-postgres/src/checkpoints.rs";
    assert_absent_all(
        &read_normalized(root, rel),
        rel,
        &[
            r"record ->> 'action' = 'handoff' and record ->> 'job_id' = $2 order by id desc limit 1",
            r"from spawn_events where session_id = 'session_control' and event_name = 'node.recorded' order by id desc limit 1",
        ],
    );
    let rel = "crates/spawn-postgres/sql/checkpoints.sql";
    assert_absent_all(
        &read_normalized(root, rel),
        rel,
        &[
            r") || case when v_kind = 'handoff' then jsonb_build_object('handoff', p_action -> 'handoff')",
            r"checkpoint.action', jsonb_build_object( 'task_id', p_task_id, 'action', v_kind, 'job_id', v_job_id, 'turn_seq', v_ckpt.turn_seq, 'snapshot_digest', v_ckpt.snapshot_digest, 'result', v_result ) ,",
        ],
    );
}
#[test]
fn checkpoint_handoff_refusal_contract() {
    let root = repo_root();
    assert_checkpoint_handoff_source(&root);
    let ckpt = source_checkpoint_row();
    let destination = handoff_destination();
    assert_handoff_refusal_behavior(&ckpt, &destination);
    assert_handoff_refusal_source(&root);
}

// ===========================================================================
// Spec 45: UI eval origin-isolated auth and commit-pinned L1.5 ratchet
// ===========================================================================
const UI_EVAL_BEHAVIOR_SCRIPT: &str = r#"
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";

const m = await import(pathToFileURL(path.resolve("scripts/ui-eval.mjs")).href);
for (const name of ["parseArgs", "safeSlug", "loadEvalCookies", "projectConfig", "resolveCommit", "resolveL15", "aggregateProject", "evaluateViewL1"]) {
  assert.equal(typeof m[name], "function", `missing export ${name}`);
}
const opts = m.parseArgs(["--projects", "spawn,chenllm.com", "--screenshots", "/tmp/s", "--xray", "--l2", "--include-linux"]);
assert.deepEqual(opts.projects, ["spawn", "chenllm.com"]);
assert.equal(opts.screenshots, "/tmp/s");
assert.equal(opts.xray, true);
assert.equal(opts.l2, true);
assert.equal(opts.includeLinux, true);
assert.throws(() => m.parseArgs(["--projects", "nope"]));
assert.throws(() => m.parseArgs(["--screenshots"]));
assert.throws(() => m.parseArgs(["--unknown"]));
assert.equal(m.safeSlug(".."), "_");
assert.equal(m.safeSlug("."), "_");
assert.equal(m.safeSlug(""), "_");
assert.equal(m.safeSlug("a/../../b"), "a_____b");
assert.equal(m.safeSlug("fleet-dark:desktop"), "fleet-dark_desktop");

const sp = m.projectConfig("spawn");
assert.equal(sp.routes.length, 14);
assert.equal(sp.routes.filter((r) => r.dark).length, 4);
assert.ok(sp.initJs.startsWith(`try{if(location.origin===${JSON.stringify(new URL(sp.url).origin)}){`));
assert.match(sp.initJs, /location\.origin===/);
assert.equal(m.projectConfig("chenllm.com", { includeLinux: false }).routes.length, 1);
assert.equal(m.projectConfig("chenllm.com", { includeLinux: true }).routes.length, 2);
const prevGraft = process.env.GRAFT_EVAL_TOKEN;
process.env.GRAFT_EVAL_TOKEN = "graft_tok_1234";
try {
  const graft = m.projectConfig("graft");
  assert.ok(graft.initJs.startsWith(`try{if(location.origin===${JSON.stringify(new URL(graft.url).origin)}){`));
  assert.ok(graft.initJs.includes('localStorage.setItem("graft_token","graft_tok_1234")'));
} finally {
  if (prevGraft === undefined) delete process.env.GRAFT_EVAL_TOKEN; else process.env.GRAFT_EVAL_TOKEN = prevGraft;
}

const dir = fs.mkdtempSync(path.join(os.tmpdir(), "ui-eval-phase15-"));
try {
  const hdr = path.join(dir, "hdr.txt");
  fs.writeFileSync(hdr, "spawn_session=secret1234; Path=/; SameSite=Lax; HttpOnly");
  assert.deepEqual(m.loadEvalCookies("graft", "https://graft.chenllm.com", hdr), []);
  assert.deepEqual(m.loadEvalCookies("pa", "https://pa.chenllm.com", hdr), []);
  const c = m.loadEvalCookies("spawn", "https://spawn.chenllm.com", hdr);
  assert.equal(c.length, 1);
  assert.equal(c[0].name, "spawn_session");
  assert.equal(c[0].domain, "spawn.chenllm.com");
  assert.equal(c[0].path, "/");
  assert.equal(c[0].secure, true);

  const jsonFile = path.join(dir, "cookies.json");
  fs.writeFileSync(jsonFile, JSON.stringify([
    { name: "ok", value: "tok1234", domain: ".chenllm.com" },
    { name: "other", value: "tok5678", domain: "evil.example" },
    { name: "", value: "bad" },
    { name: "sub", value: "tok9999", domain: "spawn.chenllm.com", httpOnly: true },
  ]));
  const filtered = m.loadEvalCookies("spawn", "https://spawn.chenllm.com", jsonFile);
  assert.deepEqual(filtered.map((x) => [x.name, x.domain]), [["ok", "spawn.chenllm.com"], ["sub", "spawn.chenllm.com"]]);
  assert.equal(filtered[1].httpOnly, true);

  const bad = path.join(dir, "bad.json");
  fs.writeFileSync(bad, "[leaked_secret_999]");
  assert.throws(() => m.loadEvalCookies("spawn", "https://spawn.chenllm.com", bad), {
    name: "Error",
    message: "invalid JSON in SPAWN_EVAL_COOKIE_FILE",
  });
  const obj = path.join(dir, "obj.json");
  fs.writeFileSync(obj, JSON.stringify({ name: "x", value: "y" }));
  assert.throws(() => m.loadEvalCookies("spawn", "https://spawn.chenllm.com", obj), {
    message: "SPAWN_EVAL_COOKIE_FILE JSON must be an array",
  });
  assert.throws(() => m.loadEvalCookies("spawn", "https://spawn.chenllm.com", path.join(dir, "missing")));
  try {
    m.loadEvalCookies("spawn", "not a url?token=leaked_secret_999", hdr);
    assert.fail("invalid url must throw");
  } catch (e) {
    assert.match(e.message, /^invalid target URL for cookies:/);
    assert.ok(!e.message.includes("leaked_secret_999"), e.message);
  }
} finally {
  fs.rmSync(dir, { recursive: true, force: true });
}

const prevMap = process.env.UI_EVAL_COMMIT_MAP;
const prevCommit = process.env.UI_EVAL_COMMIT;
try {
  process.env.UI_EVAL_COMMIT_MAP = JSON.stringify({ spawn: "abcdef0123456789" });
  delete process.env.UI_EVAL_COMMIT;
  assert.equal(m.resolveCommit("https://spawn.chenllm.com", "spawn"), "abcdef012345");
  assert.equal(m.resolveCommit("https://spawn.chenllm.com", "graft"), "live");
  process.env.UI_EVAL_COMMIT = "0123456789abcdef";
  assert.equal(m.resolveCommit("https://spawn.chenllm.com", "spawn"), "abcdef012345");
  assert.equal(m.resolveCommit("https://graft.chenllm.com", "graft"), "0123456789ab");
} finally {
  if (prevMap === undefined) delete process.env.UI_EVAL_COMMIT_MAP; else process.env.UI_EVAL_COMMIT_MAP = prevMap;
  if (prevCommit === undefined) delete process.env.UI_EVAL_COMMIT; else process.env.UI_EVAL_COMMIT = prevCommit;
}
const l15 = { pinned_commit: "aaaabbbbcccc", l15_ab_win_or_tie: true, axes: { benchmark_fit: 4 } };
assert.equal(m.resolveL15(l15, "aaaabbbbcccc").expired, false);
assert.equal(m.resolveL15(l15, "aaaabbbbccccdddd").expired, false);
assert.equal(m.resolveL15(l15, "ddddeeeeffff").reason, "l15_commit_drift");
assert.equal(m.resolveL15(l15, "live").reason, "l15_unverified_live_commit");
assert.equal(m.resolveL15(l15, "").reason, "l15_unverified_live_commit");
assert.deepEqual(m.resolveL15(null, "aaaabbbbcccc"), { active: null, expired: false, reason: null });

const cleanMetrics = () => ({
  rootOverflow: false, clipped: [], escaped: [], occluded: [], codeOverflow: [], truncNoTitle: [],
  mobileNavDrop: false, autospaceDoc: "normal", autospaceBody: "normal", fontSynthWeight: "none",
  codeTaBad: [], h1Conflict: [], wideProse: 0, brokenImages: 0, cls: 0,
  contrastVeto: [], contrastWarn: [], touchVeto: [], touchWarn: [], leaks: [], textLen: 200,
});
const cleanView = (view, viewport) => m.evaluateViewL1(view, viewport, cleanMetrics(), [], []);
const views = [cleanView("fleet:desktop", "desktop"), cleanView("fleet:mobile", "mobile")];
const fullL15 = {
  pinned_commit: "1234567890ab", l15_ab_win_or_tie: true, l2_chaos_pass: true, l3_telemetry_pass: true,
  axes: { hierarchy_signal: 5, rhythm_optical: 5, feel_ergonomics: 5, type_surface: 5, mobile_resilience: 5, benchmark_fit: 5 },
};
const l4 = m.aggregateProject("spawn", "https://spawn.chenllm.com", views, fullL15, { commit: "1234567890ab", l2: { l2_chaos_pass: true, drills: [] } });
assert.equal(l4.ceiling_cap, 94);
assert.equal(l4.score, 94);
assert.deepEqual(l4.grade, { kind: "L4_Signature" });
assert.deepEqual(Object.keys(l4).sort(), ["axes", "ceiling_cap", "ceiling_reason", "evaluated_commit", "grade", "l1_counts", "l1_verdict", "next_upgrade", "project", "score", "target_url", "top_bottleneck", "views_checked"]);
assert.deepEqual(Object.keys(l4.l1_counts).sort(), ["pass", "veto", "warn"]);
assert.deepEqual(Object.keys(l4.axes).sort(), ["benchmark_fit", "feel_ergonomics", "hierarchy_signal", "mobile_resilience", "rhythm_optical", "type_surface"]);

const drift = m.aggregateProject("spawn", "https://spawn.chenllm.com", views, fullL15, { commit: "ddddeeeeffff", l2: { l2_chaos_pass: true, drills: [] } });
assert.equal(drift.ceiling_cap, 74);
assert.equal(drift.ceiling_reason, "l15_commit_drift");
assert.equal(drift.next_upgrade, "run cross-family L1.5 blind A/B benchmark");
const live = m.aggregateProject("spawn", "https://spawn.chenllm.com", views, fullL15, { commit: "live", l2: { l2_chaos_pass: true, drills: [] } });
assert.equal(live.ceiling_cap, 74);
assert.equal(live.ceiling_reason, "l15_unverified_live_commit");

const bogus = m.aggregateProject("spawn", "https://spawn.chenllm.com", views, {
  pinned_commit: "1234567890ab", l15_ab_win_or_tie: "false", l2_chaos_pass: "false", l3_telemetry_pass: "false", top_bottleneck: 42,
}, { commit: "1234567890ab" });
assert.equal(bogus.ceiling_cap, 74);
assert.equal(typeof bogus.top_bottleneck, "string");
const noL2 = m.aggregateProject("spawn", "https://spawn.chenllm.com", views, {
  pinned_commit: "1234567890ab", l15_ab_win_or_tie: true, l2_chaos_pass: "false", l3_telemetry_pass: true,
}, { commit: "1234567890ab" });
assert.equal(noL2.ceiling_cap, 79);
assert.equal(noL2.ceiling_reason, "no_l2_chaos_pass");
const l2Fail = m.aggregateProject("spawn", "https://spawn.chenllm.com", views, {
  pinned_commit: "1234567890ab", l15_ab_win_or_tie: true, l2_chaos_pass: true, l3_telemetry_pass: true,
}, { commit: "1234567890ab", l2: { l2_chaos_pass: false, drills: [] } });
assert.equal(l2Fail.ceiling_cap, 79);
assert.equal(l2Fail.ceiling_reason, "l2_drill_failed");
const noL3 = m.aggregateProject("spawn", "https://spawn.chenllm.com", views, {
  pinned_commit: "1234567890ab", l15_ab_win_or_tie: true, l2_chaos_pass: true, l3_telemetry_pass: "true",
}, { commit: "1234567890ab" });
assert.equal(noL3.ceiling_cap, 84);
assert.equal(noL3.ceiling_reason, "no_l3_telemetry");
const weirdAxes = m.aggregateProject("spawn", "https://spawn.chenllm.com", views, {
  pinned_commit: "1234567890ab", l15_ab_win_or_tie: true, l2_chaos_pass: true, l3_telemetry_pass: true,
  axes: { hierarchy_signal: -2, rhythm_optical: Infinity, type_surface: "5", benchmark_fit: 9, mobile_resilience: NaN },
}, { commit: "1234567890ab", l2: { l2_chaos_pass: true, drills: [] } });
assert.equal(weirdAxes.axes.hierarchy_signal, 0);
assert.equal(weirdAxes.axes.benchmark_fit, 5);
assert.equal(weirdAxes.axes.rhythm_optical, 3);
assert.equal(weirdAxes.axes.type_surface, 3);
assert.equal(weirdAxes.axes.mobile_resilience, 3);

const vetoView = m.evaluateViewL1("fleet:mobile", "mobile", { ...cleanMetrics(), rootOverflow: true }, [], []);
const vetoed = m.aggregateProject("spawn", "https://spawn.chenllm.com", [views[0], vetoView], fullL15, { commit: "1234567890ab" });
assert.equal(vetoed.ceiling_cap, 49);
assert.equal(vetoed.l1_verdict.kind, "Veto");
const warnView = m.evaluateViewL1("fleet:mobile", "mobile", { ...cleanMetrics(), cls: 0.2 }, [], []);
const warned = m.aggregateProject("spawn", "https://spawn.chenllm.com", [views[0], warnView], fullL15, { commit: "1234567890ab" });
assert.equal(warned.ceiling_cap, 69);
assert.deepEqual(warned.l1_verdict, { kind: "Warn", count: 1 });
"#;
#[rustfmt::skip]
fn assert_ui_eval_source(root: &Path) {
    let rel = "scripts/ui-eval.mjs";
    let src = read_normalized(root, rel);
    assert_contains_all(
        &src,
        rel,
        &[
            r#"const COOKIE_ATTRS = new Set(["path", "domain", "expires", "max-age", "secure", "httponly", "samesite", "priority", "partitioned"]);"#,
            r#"export const safeSlug = (s) => { const cleaned = String(s ?? "").replace(/[^a-zA-Z0-9._-]+/g, "_").replace(/\.{2,}/g, "_").replace(/^[._]+|[._]+$/g, ""); return cleaned || "_"; };"#,
            r"const dynamicSecrets = new Set( [process.env.SPAWN_EVAL_TOKEN, process.env.SPAWN_SERVE_TOKEN, process.env.PA_EVAL_TOKEN, process.env.GRAFT_EVAL_TOKEN, process.env.SPAWN_UI_EVAL_TOKEN] .map((v) => v?.trim()).filter((v) => v && v.length >= 4), );",
            r#"const registerSecret = (v) => { const s = String(v ?? "").trim(); if (s.length >= 4) dynamicSecrets.add(s); };"#,
            r#"const scrubSecrets = (s) => { let out = String(s ?? ""); for (const tok of dynamicSecrets) out = out.split(tok).join("[REDACTED]"); return out; };"#,
            r#"export function parseArgs(argv) { const opts = { projects: [...ALL_PROJECTS], out: null, details: null, l15: null, push: null, screenshots: null, xray: false, l2: false, includeLinux: process.env.CHENLLM_INCLUDE_LINUX === "1", help: false };"#,
            r#"if (a === "--xray") { opts.xray = true; continue; } if (a === "--l2") { opts.l2 = true; continue; } if (a === "--include-linux") { opts.includeLinux = true; continue; }"#,
            r#"else if (a === "--screenshots") opts.screenshots = next();"#,
            r#"const domainMatchesHost = (cookieDomain, host) => { const d = String(cookieDomain || "").trim().toLowerCase().replace(/^\./, ""), h = host.toLowerCase(); return Boolean(d) && (h === d || h.endsWith(`.${d}`)); };"#,
            r#"export function loadEvalCookies(project, targetUrl, cookieFile = process.env.SPAWN_EVAL_COOKIE_FILE) { if (project !== "spawn") return [];"#,
            r"if (!raw) return []; let url; try { url = new URL(targetUrl); } catch { throw new Error(`invalid target URL for cookies: ${redactUrl(targetUrl)}`); }",
            r#"try { parsed = JSON.parse(raw); } catch { throw new Error("invalid JSON in SPAWN_EVAL_COOKIE_FILE"); }"#,
            r#"if (!domainMatchesHost(dom, host)) continue; registerSecret(c.value); out.push({ name: c.name.trim(), value: c.value, domain: host, path: c.path || "/", secure: c.secure ?? secure, httpOnly: Boolean(c.httpOnly) });"#,
            r#"if (!name || COOKIE_ATTRS.has(name.toLowerCase())) return []; registerSecret(value); return [{ name, value, domain: host, path: "/", secure }];"#,
            r#"const originGuardedStorage = (url, entries) => { const origin = new URL(url).origin; const sets = entries.filter(([, v]) => v).map(([k, v]) => `localStorage.setItem(${JSON.stringify(k)},${JSON.stringify(v)});`).join(""); return sets ? `try{if(location.origin===${JSON.stringify(origin)}){${sets}}}catch{}` : ""; };"#,
            r#"const spawnRoutes = ["fleet", "inbox", "agents", "missions", "graft", "hardware", "cost", "grading", "features", "scorecard", "sessions", "automation", "settings", "show"] .map((id) => ({ id, path: `/#/${id}`, dark: ["fleet", "agents", "grading", "missions"].includes(id) }));"#,
            r#"const chenRoutes = [{ id: "home", path: "/", light: true }, ...(opts.includeLinux ? [{ id: "linux", base: linuxUrl, path: "/" }] : [])];"#,
            r#"export function resolveCommit(targetUrl, project = "") { if (process.env.UI_EVAL_COMMIT_MAP?.trim()) { try { const m = JSON.parse(process.env.UI_EVAL_COMMIT_MAP); if (project && typeof m?.[project] === "string" && m[project].trim()) return m[project].trim().slice(0, 12); } catch { /* ignore bad map */ } } if (process.env.UI_EVAL_COMMIT?.trim()) return process.env.UI_EVAL_COMMIT.trim().slice(0, 12);"#,
            r#"export function resolveL15(rawL15, evaluatedCommit) { if (!rawL15 || typeof rawL15 !== "object") return { active: null, expired: false, reason: null }; const pin = typeof rawL15.pinned_commit === "string" ? rawL15.pinned_commit.trim().toLowerCase() : ""; const cur = String(evaluatedCommit || "").trim().toLowerCase(); if (pin && pin !== "live") { if (!cur || cur === "live") return { active: null, expired: true, reason: "l15_unverified_live_commit" }; if (pin.slice(0, 12) !== cur.slice(0, 12)) return { active: null, expired: true, reason: "l15_commit_drift" }; } return { active: rawL15, expired: false, reason: null }; }"#,
            r"export function aggregateProject(project, targetUrl, views, l15, opts = {}) { const evaluated_commit = opts.commit ?? resolveCommit(targetUrl, project);",
            r"const abWin = l15Active?.l15_ab_win_or_tie === true; const l2Pass = opts.l2 ? opts.l2.l2_chaos_pass === true : l15Active?.l2_chaos_pass === true; const l3Pass = l15Active?.l3_telemetry_pass === true;",
            r#"const [ceiling_cap, ceiling_reason] = l1_counts.veto > 0 ? [49, "open_l1_veto"] : l1_counts.warn > 0 ? [69, "open_l1_warn"] : !abWin ? [74, l15Expired ? l15ExpiredReason : "no_l15_benchmark_ab"] : !l2Pass ? [79, opts.l2 ? "l2_drill_failed" : "no_l2_chaos_pass"] : !l3Pass ? [84, "no_l3_telemetry"] : [94, "full_l1_to_l3_verified"];"#,
            r#"if (l15Active?.axes && typeof l15Active.axes === "object") { for (const k of Object.keys(axes)) if (typeof l15Active.axes[k] === "number" && Number.isFinite(l15Active.axes[k])) axes[k] = clamp(l15Active.axes[k], 0, 5); }"#,
            r#"const l15Text = (k) => (typeof l15Active?.[k] === "string" && l15Active[k].trim() ? l15Active[k].trim() : "");"#,
            r#"const { browserContextId } = await conn.send("Target.createBrowserContext", { disposeOnDetach: true });"#,
            r#"const { targetId } = await conn.send("Target.createTarget", { url: "about:blank", browserContextId });"#,
            r#"for (const c of cookies) { const res = await send("Network.setCookie", c); if (res?.success === false) throw new Error(`Network.setCookie rejected cookie ${c.name}`); }"#,
            r#"if (proj === "spawn" && m) { try { localStorage.setItem("spawn.theme", m); } catch {} window.dispatchEvent(new Event("spawn:theme-change")); }"#,
            r"if (opts.screenshots) await page.screenshot(path.join(opts.screenshots, `${slug}.png`));",
            r"if (opts.xray) { const xray = await page.evalJs(xrayProbeFn, vp.mobile); res.xray = xray;",
            r"const l2 = opts.l2 ? { l2_chaos_pass: l2Drills.length > 0 && l2Drills.every((d) => d.ok), drills: l2Drills } : null;",
            r"async function runL2Drills(page, project, cfg, vpName) {",
            r#"await step("route-switch-missions", null, async () => {"#,
            r#"await step("composer-and-chips","#,
            r#"await step("mobile-drawer-open-close","#,
            r"if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) { main().catch((e) => { process.stderr.write(`ui-eval: ${scrubSecrets(e?.message ?? String(e))}\n`); process.exit(1); }); }",
        ],
    );
    let mut rel = "web/test/uiEval.test.ts";
    let tests = read_normalized(root, rel);
    assert_contains_all(
        &tests,
        rel,
        &[
            r#"test("parseArgs parses X-Ray, screenshot, L2, linux, and rejects bad flags", () => {"#,
            r#"test("safeSlug prevents traversal dots and empty slugs", () => {"#,
            r#"test("projectConfig scopes localStorage injection by origin and expands routes", () => {"#,
            r#"test("loadEvalCookies scopes cookies strictly to spawn and matching hosts", () => {"#,
            r#"assert.throws(() => loadEvalCookies("spawn", "https://spawn.chenllm.com", bad), { name: "Error", message: "invalid JSON in SPAWN_EVAL_COOKIE_FILE", });"#,
            r#"test("resolveCommit and resolveL15 enforce strict commit pinning including live expiry", () => {"#,
            r#"test("aggregateProject enforces ratchet caps, strict overlay types, and Rust schema keys", () => {"#,
            r#"// String "false" must never unlock caps; numeric bottleneck ignored."#,
        ],
    );
    rel = "crates/spawn-cli/src/serve/ui_eval.rs";
    let schema = read_normalized(root, rel);
    assert_contains_all(
        &schema,
        rel,
        &[
            r"pub(super) struct L1Counts { pub veto: u32, pub warn: u32, pub pass: u32, }",
            r"pub(super) struct UiEvalAxes { pub hierarchy_signal: u8, pub rhythm_optical: u8, pub feel_ergonomics: u8, pub type_surface: u8, pub mobile_resilience: u8, pub benchmark_fit: u8, }",
            r"pub(super) struct ProjectUiEval { pub project: String, pub target_url: String, pub evaluated_commit: String, pub views_checked: u32, pub l1_verdict: UiGateVerdict, pub l1_counts: L1Counts, pub score: u8, pub ceiling_cap: u8, pub ceiling_reason: String, pub grade: UiEvalGrade, pub axes: UiEvalAxes, pub top_bottleneck: String, pub next_upgrade: String, }",
            r"pub(super) struct UiEvalSnapshot { pub generated_at_ms: i64, pub evaluator_version: String, pub projects: Vec<ProjectUiEval>, }",
            r#"if p.score > 94 || p.ceiling_cap > 100 || p.score > p.ceiling_cap { return bad("invalid score/ceiling_cap"); }"#,
            r#"if (v > 0 && p.ceiling_cap > 49) || (w > 0 && p.ceiling_cap > 69) { return bad("ceiling exceeds L1 defect cap"); }"#,
            r#"if axes.iter().any(|x| *x > 5) { return bad("axes must be 0..=5"); }"#,
        ],
    );
}
#[test]
fn ui_eval_origin_isolated_auth_and_ratchet_behavior_oracle() {
    run_node(
        &repo_root(),
        UI_EVAL_BEHAVIOR_SCRIPT,
        "ui-eval origin and ratchet behavior",
    );
}
#[test]
fn ui_eval_origin_and_ratchet_source_contract() {
    assert_ui_eval_source(&repo_root());
}
#[test]
fn ui_eval_snapshot_rust_schema_contract() {
    assert_ui_eval_source(&repo_root());
}
#[test]
fn ui_eval_origin_and_ratchet_refusal_contract() {
    let root = repo_root();
    assert_ui_eval_source(&root);
    let rel = "scripts/ui-eval.mjs";
    let src = read_normalized(&root, rel);
    assert_absent_all(
        &src,
        rel,
        &[
            r"const CONFIGURED_SECRETS = [ process.env.SPAWN_EVAL_TOKEN,",
            r#"const scrubSecrets = (s) => CONFIGURED_SECRETS.reduce((acc, tok) => acc.split(tok).join("[REDACTED]"), String(s ?? ""));"#,
            r#"if (raw.startsWith("[") || raw.startsWith("{")) { let parsed = JSON.parse(raw);"#,
            r"catch { throw new Error(`invalid JSON in SPAWN_EVAL_COOKIE_FILE: ${e.message}`); }",
            r#"localStorage.setItem("spawn.serve.token",${JSON.stringify(spawnTok)});"#,
            r"if (process.env.UI_EVAL_COMMIT?.trim()) return process.env.UI_EVAL_COMMIT.trim();",
            r#"if (pin && pin !== "live") { return { active: rawL15, expired: false, reason: null }; }"#,
            r"if (l15?.axes) for (const k of Object.keys(axes)) if (l15.axes[k] !== undefined) axes[k] = clamp(l15.axes[k], 0, 5);",
            r#": !l15?.l15_ab_win_or_tie ? [74, "no_l15_benchmark_ab"] : !l15?.l2_chaos_pass ? [79, "no_l2_chaos_pass"] : !l15?.l3_telemetry_pass ? [84, "no_l3_telemetry"] : [94, "full_l1_to_l3_verified"];"#,
            r#": l15?.top_bottleneck || ""#,
            r"main().catch((e) => { process.stderr.write(`ui-eval: ${e?.message ?? String(e)}\n`); process.exit(1); });",
        ],
    );
    assert!(src.contains("scrubSecrets(e?.message ?? String(e))"));
    assert!(src.contains("if (project !== \"spawn\") return [];"));
    assert!(src.contains("if (!domainMatchesHost(dom, host)) continue;"));
    assert!(src.contains("location.origin===${JSON.stringify(origin)}"));
    assert!(src.contains("const abWin = l15Active?.l15_ab_win_or_tie === true;"));
    assert!(src.contains("const l2Pass = opts.l2 ? opts.l2.l2_chaos_pass === true : l15Active?.l2_chaos_pass === true;"));
    assert!(src.contains("const l3Pass = l15Active?.l3_telemetry_pass === true;"));
    assert!(src.contains("Number.isFinite(l15Active.axes[k])"));
}

// ===========================================================================
// Spec 46: Web #/agents two-screen and read-only #/settings contract
// ===========================================================================
const WEB_SHELL_BEHAVIOR_SCRIPT: &str = r##"
import assert from "node:assert/strict";
import path from "node:path";
import { pathToFileURL } from "node:url";

const nav = await import(pathToFileURL(path.resolve("web/src/navigation.ts")).href);
const snapshot = await import(pathToFileURL(path.resolve("web/src/agent-runtime/snapshot.ts")).href);
assert.deepEqual(nav.FIVE_ENTRIES.map((e) => e.id), ["home", "projects", "agents", "observe", "settings"]);
const agentsEntry = nav.FIVE_ENTRIES.find((e) => e.id === "agents");
assert.equal(agentsEntry.defaultView, "agents");
assert.deepEqual([...agentsEntry.views], ["agents", "sessions", "terminal"]);
const observe = nav.FIVE_ENTRIES.find((e) => e.id === "observe");
assert.equal(observe.defaultView, "hardware");
assert.deepEqual([...observe.views], ["hardware", "scorecard", "grading", "cost", "automation"]);
const settings = nav.FIVE_ENTRIES.find((e) => e.id === "settings");
assert.equal(settings.defaultView, "settings");
assert.deepEqual([...settings.views], ["settings"]);
assert.deepEqual([...nav.SETTINGS_TABS], ["subscriptions", "policies"]);
assert.equal(nav.primaryEntryOf("agents"), "agents");
assert.equal(nav.primaryEntryOf("sessions"), "agents");
assert.equal(nav.primaryEntryOf("terminal"), "agents");
assert.equal(nav.primaryEntryOf("settings"), "settings");
assert.equal(nav.primaryEntryOf("hardware"), "observe");
assert.equal(nav.primaryEntryOf("scorecard"), "observe");
assert.equal(nav.primaryEntryOf("grading"), "observe");
assert.equal(nav.primaryEntryOf("cost"), "observe");
assert.equal(nav.primaryEntryOf("automation"), "observe");
assert.ok(!nav.ALL_NAV_VIEWS.includes("terminal"));

const cases = [
  ["#/agents", { view: "agents", detail: null }],
  ["#/agents?terminal=n252%2Ft7", { view: "agents", detail: "n252/t7" }],
  ["#/agents/n252%2Ft7", { view: "agents", detail: "n252/t7" }],
  ["#/agents?terminal=", { view: "agents", detail: null }],
  ["#/chat", { view: "agents", detail: null }],
  ["#/chat/agents", { view: "agents", detail: null }],
  ["#/chat?terminal=n252%2Ft7", { view: "agents", detail: "n252/t7" }],
  ["#/chat/sess-1", { view: "agents", detail: "sess-1" }],
  ["#/chat/sessions", { view: "sessions", detail: null }],
  ["#/chat/sessions/s-1", { view: "sessions", detail: "s-1" }],
  ["#/settings", { view: "settings", detail: null }],
  ["#/settings/subscriptions", { view: "settings", detail: "subscriptions" }],
  ["#/settings/policies", { view: "settings", detail: "policies" }],
  ["#/settings/unknown", { view: "settings", detail: null }],
  ["#/subscriptions", { view: "settings", detail: "subscriptions" }],
  ["#/policies", { view: "settings", detail: "policies" }],
  ["#/settings/cost", { view: "cost", detail: null }],
  ["#/settings/hardware?node=n1", { view: "hardware", detail: "n1" }],
  ["#/settings/hardware", { view: "hardware", detail: null }],
];
for (const [hash, want] of cases) assert.deepEqual(nav.routeFromHash(hash), want, hash);

assert.equal(nav.hashFor({ view: "agents", detail: null }), "#/agents");
assert.equal(nav.hashFor({ view: "agents", detail: "n252/t7" }), "#/agents?terminal=n252%2Ft7");
assert.equal(nav.hashFor({ view: "settings", detail: "policies" }), "#/settings/policies");
assert.equal(nav.hashFor({ view: "settings", detail: "subscriptions" }), "#/settings/subscriptions");
assert.equal(nav.hashFor({ view: "agents", detail: "n252/t7" }, "#/agents?terminal=n252%2Ft7&mission=4"), "#/agents?terminal=n252%2Ft7&mission=4");
assert.equal(nav.hashFor({ view: "settings", detail: "policies" }, "#/settings/policies?mission=4"), "#/settings/policies?mission=4");
assert.equal(nav.hashFor({ view: "settings", detail: null }), "#/settings");
assert.equal(nav.hashFor({ view: "grading", detail: null }, "#/grading?tab=models"), "#/grading?tab=models");
assert.equal(nav.hashFor({ view: "grading", detail: null }, "#/grading?tab=replay&mission=4"), "#/grading?tab=replay&mission=4");
assert.equal(nav.gradingTabFromHash("#/grading?tab=replay"), "replay");
assert.equal(nav.gradingTabFromHash("#/grading"), "rsi");
assert.equal(nav.gradingTabFromHash("#/grading?task=42"), "replay");

const terminals = [
  { address: "n1/t1", origin: { kind: "spawn_managed", owner_session: "s1", terminal_name: "t1", workspace: null }, labels: {} },
  { address: "x1/t2", origin: { kind: "external" }, labels: {} },
  { address: "x1/t3", origin: { kind: "external" }, labels: { "spawn.source": "t3_code" } },
  { address: "x1/t4", origin: { kind: "external" }, agent: "claude", labels: {} },
  { address: "x1/t5", origin: { kind: "external" }, labels: { "spawn.source": "pa_wal" } },
];
const viewer = { kind: "viewer", expiresAtMs: 1 };
const operator = { kind: "operator" };
assert.deepEqual(snapshot.visibleAgentsForRole(terminals, viewer).map((t) => t.address), ["n1/t1", "x1/t3", "x1/t4", "x1/t5"]);
assert.deepEqual(snapshot.visibleAgentsForRole(terminals, operator).map((t) => t.address), ["n1/t1", "x1/t2", "x1/t3", "x1/t4", "x1/t5"]);
"##;
#[rustfmt::skip]
fn assert_web_shell_navigation_source(root: &Path) {
    let rel = "web/src/navigation.ts";
    assert_contains_all(
        &read_normalized(root, rel),
        rel,
        &[
            r#"id: "agents", defaultView: "agents", views: ["agents", "sessions", "terminal"],"#,
            r#"id: "observe", defaultView: "hardware", views: ["hardware", "scorecard", "grading", "cost", "automation"],"#,
            r#"id: "settings", defaultView: "settings", views: ["settings"],"#,
            r#"export const SETTINGS_TABS: readonly SettingsTab[] = ["subscriptions", "policies"];"#,
            r#"case "chat": if (detail === "sessions") return { view: "sessions", detail: null }; if (detail?.startsWith("sessions/")) return { view: "sessions", detail: detail.slice(9) || null }; return { view: "agents", detail: queryParam(hash, "terminal") ?? (detail === "agents" ? null : detail), };"#,
            r#"case "subscriptions": case "policies": return { view: "settings", detail: head };"#,
            r#"case "settings": if (detail === "cost") return { view: "cost", detail: null }; if (detail === "hardware") return { view: "hardware", detail: queryParam(hash, "node") }; return { view: "settings", detail: SETTINGS_TABS.find((t) => t === detail) ?? null };"#,
            r#"case "agents": return { view: "agents", detail: queryParam(hash, "terminal") ?? detail };"#,
            r##"case "agents": base = route.detail === null ? "#/agents" : `#/agents?terminal=${encodeURIComponent(route.detail)}`; break;"##,
            r#"case "fleet": case "inbox": case "terminal": case "features": case "settings": base = route.detail === null ? `#/${route.view}` : `#/${route.view}/${encodeURIComponent(route.detail)}`; break;"#,
            r"return parsed.view === route.view && parsed.detail === route.detail ? withRouteContext(base, routeContextFromHash(current)) : base;",
        ],
    );
    let rel = "web/src/App.tsx";
    assert_contains_all(
        &read_normalized(root, rel),
        rel,
        &[
            r#"const isPureTerminal = route.view === "terminal" || (route.view === "agents" && route.detail !== null);"#,
            r#"window.location.hash = hashFor({ view: "agents", detail: null });"#,
            r#"<StandaloneTerminalView key={route.detail ?? ""} address={route.detail} role={auth.tokenRole} onBackToConsole={backToSwarmOverview} />"#,
            r#"const isReadOnly = authSessionError !== null || baseRole.kind === "viewer" || (authSession !== null && !authSession.can_mutate);"#,
            r"const tokenRole = useMemo<SessionRole>(() => resolveSessionRole(baseRole, isReadOnly), [baseRole, isReadOnly]);",
            r#"makeTab("agents", "实时对话与终端", "Live & Terminal", { view: "agents", detail: null }, view === "agents")"#,
            r#"makeTab("subscriptions", "订阅", "Subscriptions", { view: "settings", detail: "subscriptions" }, view === "settings" && route.detail !== "policies", undefined, undefined, "订阅", "Subs")"#,
            r#"makeTab("policies", "策略与访问", "Policies & Access", { view: "settings", detail: "policies" }, view === "settings" && route.detail === "policies", undefined, undefined, "策略", "Policies")"#,
            r"<AgentsConsoleView role={tokenRole} onSelectAddress={selectAgentAddress}",
            r#"view === "settings" && route.detail !== "policies" ? ( <SubscriptionsView /> ) : view === "settings" ? ( <SettingsView missions={missions} authSession={authSession} readOnly={isReadOnly}"#,
            r"newChatOpen && !isReadOnly",
            r"masterOpen && !isReadOnly",
            r"onOpenMaster: isReadOnly ? undefined : openMaster",
            r"onOpenNewTask={isReadOnly ? undefined : openNewChat}",
            r"<PushCardView readOnly={isReadOnly} />",
            r"<DeviceAuthModal session={authSession} hasStoredToken={hasStoredToken} appSigningOut={signingOut} readOnly={isReadOnly}",
        ],
    );
}
#[rustfmt::skip]
fn assert_web_shell_agents_source(root: &Path) {
    let rel = "web/src/components/agents/AgentsConsoleView.tsx";
    assert_contains_all(
        &read_normalized(root, rel),
        rel,
        &[
            r#"const isReadOnly = role.kind === "viewer";"#,
            r"const visibleAgents = useMemo( () => visibleAgentsForRole(rawAgents, role), [rawAgents, role], );",
            r"if (isReadOnly || summonInFlightRef.current !== null) return;",
            r#"recentSources={!isReadOnly && statusFilter === "all" && !query.trim() && <RecentSources node={nodeFilter} />}"#,
            r"isReadOnly={isReadOnly}",
        ],
    );
    let rel = "web/src/components/agents/StandaloneTerminalView.tsx";
    assert_contains_all(
        &read_normalized(root, rel),
        rel,
        &[
            r#"const isReadOnly = role.kind === "viewer";"#,
            r"return cached ? visibleAgentsForRole(cached.agents, role) : [];",
            r"setTerminals(visibleAgentsForRole(res.data.agents, role));",
            r"const interactiveCapable = shouldUseInteractiveAttach(!isReadOnly, observeOnlyCarrier);",
            r"readOnly={isReadOnly}",
        ],
    );
    let rel = "web/src/agent-runtime/snapshot.ts";
    assert_contains_all(
        &read_normalized(root, rel),
        rel,
        &[
            r#"export const isViewerVisibleAgent = ( a: Pick<DiscoveredTerminal, "origin" | "agent" | "labels">, ): boolean => a.origin.kind === "spawn_managed" || a.labels?.["spawn.source"] === "t3_code" || a.labels?.["spawn.source"] === "pa_wal" || Boolean(a.agent?.trim());"#,
            r#"export const visibleAgentsForRole = ( agents: readonly DiscoveredTerminal[], role: SessionRole, ): DiscoveredTerminal[] => role.kind === "viewer" ? agents.filter(isViewerVisibleAgent) : [...agents];"#,
        ],
    );
    let rel = "web/src/token.ts";
    assert_contains_all(
        &read_normalized(root, rel),
        rel,
        &[
            r#"if (readOnly === true) { return role?.kind === "viewer" ? role : { kind: "viewer", expiresAtMs: nowMs + TEN_YEARS_MS }; }"#,
            r#"if (role) return role; if (readOnly === false) return { kind: "operator" }; return { kind: "viewer", expiresAtMs: nowMs + TEN_YEARS_MS };"#,
        ],
    );
}
#[rustfmt::skip]
fn assert_web_shell_settings_source(root: &Path) {
    let rel = "web/src/components/settings/SettingsView.tsx";
    assert_contains_all(
        &read_normalized(root, rel),
        rel,
        &[
            r"readOnly: boolean;",
            r#"label={readOnly ? t("只读访问", "Read-only") : t("可操控权限", "Operator access")}"#,
            r#"readOnly ? t("只读访客（Viewer）", "Read-only viewer") : t("可操控成员（Operator）", "Operator")"#,
            r#""Read-only session: inspect projects, progress, spend and evidence; all mutating actions are hidden.","#,
            r"<PushSection readOnly={readOnly} />",
        ],
    );
    let rel = "web/src/components/settings/PushSection.tsx";
    assert_contains_all(
        &read_normalized(root, rel),
        rel,
        &[
            r"// Owner opt-in card for mobile terminal Web Push. This is a device preference,",
            r"// not a Keep subscription, so it lives on the policies/access page, never on",
            r"// the strictly read-only Subscriptions view.",
            r"if (p.readOnly || busy || !supported) return;",
            r"disabled={p.readOnly || busy || !supported}",
        ],
    );
    let rel = "web/src/components/subscriptions/SubscriptionsView.tsx";
    assert_contains_all(
        &read_normalized(root, rel),
        rel,
        &[
            r#"t("只读实时状态", "Read-only live truth")"#,
            r#""Strictly read-only live view: shows deduplicated subscription quotas, live Keep leases, PostgreSQL budget accounts, and graded presets without reading or exposing credentials.","#,
        ],
    );
    let rel = "web/test/console.test.ts";
    assert_contains_all(
        &read_normalized(root, rel),
        rel,
        &[
            r#"test("agents route uses #/agents?terminal= and preserves legacy #/agents/<addr>", () => {"#,
            r##"assert.equal(hashFor({ view: "agents", detail: "n252/t7" }), "#/agents?terminal=n252%2Ft7");"##,
            r##"assert.deepEqual(routeFromHash("#/agents/n252%2Ft7"), { view: "agents", detail: "n252/t7" });"##,
        ],
    );
    let rel = "web/test/auth.test.ts";
    assert_contains_all(
        &read_normalized(root, rel),
        rel,
        &[
            r#"test("degraded auth session forces read-only role and write gates", () => {"#,
            r#"const isReadOnly = authSessionError !== null \|\| baseRole\.kind === "viewer""#,
        ],
    );
}
fn assert_web_shell_source(root: &Path) {
    assert_web_shell_navigation_source(root);
    assert_web_shell_agents_source(root);
    assert_web_shell_settings_source(root);
}
#[test]
fn web_agents_two_screen_and_settings_navigation_behavior_oracle() {
    run_node(
        &repo_root(),
        WEB_SHELL_BEHAVIOR_SCRIPT,
        "web agents/settings navigation behavior",
    );
}
#[test]
fn web_agents_two_screen_and_settings_source_contract() {
    assert_web_shell_source(&repo_root());
}
fn assert_web_shell_refusal_source(root: &Path) {
    let rel = "web/src/navigation.ts";
    assert_absent_all(
        &read_normalized(root, rel),
        rel,
        &[
            r#"case "agents": return { view: "agents", detail: queryParam(hash, "agent") ?? detail };"#,
            r#"case "agents": return { view: "agents", detail: queryParam(hash, "terminal") };"#,
            r#"return { view: "settings", detail: "policies" };"#,
        ],
    );
    let rel = "web/src/App.tsx";
    assert_absent_all(
        &read_normalized(root, rel),
        rel,
        &[
            r#"view === "settings" && route.detail !== "policies" ? ( <SettingsView"#,
            r"onOpenMaster: openMaster",
            r"onOpenNewTask={openNewChat}",
            r"<PushCardView readOnly={false} />",
            r"appSigningOut={signingOut} onClose=",
        ],
    );
    let rel = "web/src/components/agents/AgentsConsoleView.tsx";
    assert_absent_all(
        &read_normalized(root, rel),
        rel,
        &[
            r"if (summonInFlightRef.current !== null) return;",
            r"if (isReadOnly && summonInFlightRef.current !== null) return;",
        ],
    );
    let rel = "web/src/components/agents/StandaloneTerminalView.tsx";
    assert_absent_all(
        &read_normalized(root, rel),
        rel,
        &[
            r"shouldUseInteractiveAttach(true, observeOnlyCarrier)",
            r#"shouldUseInteractiveAttach(role.kind !== "viewer", observeOnlyCarrier)"#,
            r"return cached ? cached.agents : [];",
        ],
    );
    let rel = "web/src/agent-runtime/snapshot.ts";
    assert_absent_all(
        &read_normalized(root, rel),
        rel,
        &[
            r#"role.kind === "viewer" ? [...agents] : agents.filter((a) => a.origin.kind === "spawn_managed");"#,
            r#"role.kind === "viewer" ? agents : [...agents];"#,
        ],
    );
    let rel = "web/src/components/settings/SettingsView.tsx";
    assert_absent_all(
        &read_normalized(root, rel),
        rel,
        &[
            r"<PushSection readOnly={false} />",
            r#"label={readOnly ? t("可操控权限", "Operator access") : t("只读访问", "Read-only")}"#,
        ],
    );
    let rel = "web/src/components/settings/PushSection.tsx";
    assert_absent_all(
        &read_normalized(root, rel),
        rel,
        &[
            r"if (busy || !supported) return;",
            r"disabled={busy || !supported}",
            r"if (p.readOnly && busy) return;",
        ],
    );
    let rel = "web/src/components/subscriptions/SubscriptionsView.tsx";
    assert_absent_all(
        &read_normalized(root, rel),
        rel,
        &[
            r"PushSection",
            r"registerBrowserPush",
            r"setPushEnabled",
            r"disableBrowserPush",
            r"pushSupported",
        ],
    );
}
const WEB_SHELL_REFUSAL_SCRIPT: &str = r##"
import assert from "node:assert/strict";
import path from "node:path";
import { pathToFileURL } from "node:url";
const nav = await import(pathToFileURL(path.resolve("web/src/navigation.ts")).href);
const snapshot = await import(pathToFileURL(path.resolve("web/src/agent-runtime/snapshot.ts")).href);
assert.deepEqual(nav.routeFromHash("#/agents"), { view: "agents", detail: null });
assert.equal(nav.routeFromHash("#/agents?terminal=old").detail, "old");
assert.equal(nav.routeFromHash("#/settings/unknown").view, "settings");
assert.equal(nav.routeFromHash("#/settings/unknown").detail, null);
assert.equal(nav.routeFromHash("#/chat/sessions").view, "sessions");
assert.equal(nav.routeFromHash("#/settings/policies").detail, "policies");
assert.ok(nav.hashFor({ view: "agents", detail: "n1/t2" }).startsWith("#/agents?terminal="));
assert.ok(!nav.hashFor({ view: "agents", detail: "n1/t2" }).startsWith("#/agents/n1"));
const terms = [
  { address: "n1/t1", origin: { kind: "spawn_managed" }, labels: {} },
  { address: "x1/t2", origin: { kind: "external" }, labels: {} },
  { address: "x1/t3", origin: { kind: "external" }, labels: { "spawn.source": "t3_code" } },
  { address: "x1/t4", origin: { kind: "external" }, agent: "codex", labels: {} },
];
assert.deepEqual(snapshot.visibleAgentsForRole(terms, { kind: "viewer", expiresAtMs: 1 }).map((t) => t.address), ["n1/t1", "x1/t3", "x1/t4"]);
"##;
#[test]
fn web_agents_two_screen_and_settings_refusal_contract() {
    let root = repo_root();
    assert_web_shell_source(&root);
    assert_web_shell_refusal_source(&root);
    run_node(&root, WEB_SHELL_REFUSAL_SCRIPT, "web shell route refusal");
}

// ===========================================================================
// Witness contract oracles
// ===========================================================================
#[rustfmt::skip]
#[test]
fn phase15_intent_spec_net_contract_oracle() {
    let root = repo_root();
    assert_checkpoint_handoff_source(&root);
    assert_ui_eval_source(&root);
    assert_web_shell_source(&root);
    let ckpt = source_checkpoint_row();
    let old_job = handoff_job(None);
    let destination = handoff_destination();
    let event = approved_handoff(&ckpt);
    let merged = handoff::build_and_validate_handoff(&old_job, Some(&event), &ckpt, &destination, "codex", "codex-second").expect("handoff");
    assert_eq!(merged.progress.completed_items, ["wrote regression test"]);
    assert_eq!(merged.progress.summary, "ledger summary");
    assert_eq!(merged.progress.snapshot_digest, ckpt.snapshot_digest);
    assert!(merged.evidence.contains(&HandoffEvidence::Test { name: "regression".into(), passed: true, digest: None }));
    let handoff_json = serde_json::to_value(&merged).expect("handoff json");
    let decoded: CrossModelHandoff = serde_json::from_value(handoff_json).expect("handoff round-trip");
    assert_eq!(decoded.progress.pending_items, ["ship patch"]);
}
