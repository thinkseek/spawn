//! Phase-12 executable `.intent` spec-net oracle tests for production invariants:
//! serve-web-device-auth-upgrade-deadline-and-resize-clamp,
//! model-family-owner-automation-and-web-guard-invariants, and
//! web-storepoll-stable-clocks-and-slim-decoders.
//!
//! Verifies all 64 workspace `.intent` specifications through the real
//! `spawn-core` DSL compiler/verifier, asserts every witness anchors a real
//! test oracle, enforces real `#[test]` oracles for the three new specs,
//! rejects adversarial mutations of them, and exercises their invariants against
//! real source contracts and real `spawn-core` behavior.
use spawn_core::automation::{
    DeliveryTarget, OutboundAuth, OutboundDecision, OutboundState, OutboundVerifyOutcome,
    decide_outbound_step,
};
use spawn_core::coord::{
    Acceptance, IntentChain, IntentSpec, IntentViolation, NonEmpty, Text, TightnessCheck,
    TightnessCheckKind, Witness, WitnessOracle, contract_intent_violations, parse_intent_document,
    parse_intent_dsl, same_model_family, verify_intent_chain,
};
use std::collections::{BTreeMap, BTreeSet};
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
        "spec/intent/serve-web-device-auth-upgrade-deadline-and-resize-clamp.intent",
        "serve-web-device-auth-upgrade-deadline-and-resize-clamp",
    ),
    (
        "spec/intent/model-family-owner-automation-and-web-guard-invariants.intent",
        "model-family-owner-automation-and-web-guard-invariants",
    ),
    (
        "spec/intent/web-storepoll-stable-clocks-and-slim-decoders.intent",
        "web-storepoll-stable-clocks-and-slim-decoders",
    ),
];
#[rustfmt::skip]
const DEVICE_AUTH_HOLDS: &[&[&str]] = &[
    &["p_device_auth_can_mutate", "p_source_contract", "p_behavioral_oracle"],
    &["p_upgrade_prep_deadline", "p_upgrade_response_clears", "p_source_contract", "p_behavioral_oracle"],
    &["p_resize_clamp_unit", "p_source_contract", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const DEVICE_AUTH_MUST_NOT: &[&[&str]] = &[
    &["c_device_auth_gate_bypass"],
    &["c_upgrade_deadline_regression"],
    &["c_resize_unclamped"],
];
#[rustfmt::skip]
const MODEL_OWNER_WEB_HOLDS: &[&[&str]] = &[
    &["p_model_family_delimiters", "p_source_contract", "p_behavioral_oracle"],
    &["p_sending_confirmed_first", "p_owner_landing_message", "p_automation_sending_guard", "p_guardrail_ledger_spend", "p_source_contract", "p_behavioral_oracle"],
    &["p_source_contract", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const MODEL_OWNER_WEB_MUST_NOT: &[&[&str]] = &[
    &["c_model_family_delimiter_bypass"],
    &["c_owner_automation_spend_lease_bypass"],
    &["c_web_guard_leak"],
];
#[rustfmt::skip]
const STOREPOLL_HOLDS: &[&[&str]] = &[
    &["p_storepoll_stability", "p_behavioral_oracle"],
    &["p_isolated_clocks", "p_behavioral_oracle"],
    &["p_slim_decoders", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const STOREPOLL_MUST_NOT: &[&[&str]] = &[
    &["c_storepoll_churn"],
    &["c_clock_parent_rerender"],
    &["c_decoder_dead_code"],
];
#[rustfmt::skip]
fn witness_maps(label: &str) -> (&'static [&'static [&'static str]], &'static [&'static [&'static str]]) {
    match label {
        "spec/intent/serve-web-device-auth-upgrade-deadline-and-resize-clamp.intent" => (DEVICE_AUTH_HOLDS, DEVICE_AUTH_MUST_NOT),
        "spec/intent/model-family-owner-automation-and-web-guard-invariants.intent" => (MODEL_OWNER_WEB_HOLDS, MODEL_OWNER_WEB_MUST_NOT),
        "spec/intent/web-storepoll-stable-clocks-and-slim-decoders.intent" => (STOREPOLL_HOLDS, STOREPOLL_MUST_NOT),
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
fn phase12_all_37_specs_verify_strictly_and_anchor_real_oracles() {
    let root = repo_root();
    let (real_fns, real_targets) = real_rust_test_names(&root);
    let mut real_tests = real_fns.clone();
    real_tests.extend(real_targets);
    assert!(
        real_fns.contains("phase12_intent_spec_net_contract_oracle"),
        "phase12 oracle test function must be discovered"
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
fn phase12_new_specs_verify_and_anchor_every_rule() {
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
fn phase12_specs_reject_adversarial_mutations_for_every_witness() {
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
// ===========================================================================
// Spec 35: Device auth canMutate gate, Passthrough upgrade-prep deadline, resize clamp
// ===========================================================================
#[rustfmt::skip]
fn assert_device_auth_can_mutate(root: &Path) {
    let rel = "web/src/components/DeviceAuthModal.tsx";
    let modal = read_normalized(root, rel);
    assert_contains_packed(
        &modal,
        rel,
        "const canMutate = Boolean(session?.can_mutate) && !readOnly;\u{1f}const bindAbortRef = useRef<AbortController | null>(null);\u{1f}const handleBindCurrentBrowser = async () => { if (bindingBrowser || !canMutate) return; bindAbortRef.current?.abort(); const controller = new AbortController(); bindAbortRef.current = controller; const isCurrent = () => mountedRef.current && !controller.signal.aborted;\u{1f}bindCurrentDeviceCookie( { label: bindLabel.trim() || defaultLabel, role: \"operator\", mint_new: false, }, controller.signal, );\u{1f}if (!isCurrent() || bind.kind === \"stale\") return;\u{1f}if (isCurrent() && authSame(epochBefore, syncBefore)) {\u{1f}if (bindAbortRef.current === controller) bindAbortRef.current = null;\u{1f}const handleRevoke = async (device: DeviceTokenRecord) => { if (revokingId || signOutBusy || !canMutate) return;\u{1f}{canMutate && session && !session.cookie_bound && session.principal !== \"local_owner\" && (",
    );
    assert_absent_packed(&modal, rel, "session && session.can_mutate && !session.cookie_bound");
}
#[rustfmt::skip]
fn assert_upgrade_prep_deadline(root: &Path) {
    let rel = "crates/spawn-cli/src/serve/transport.rs";
    let transport = read_normalized(root, rel);
    assert_contains_packed(
        &transport,
        rel,
        "const UPGRADE_PREP_TIMEOUT: Duration = Duration::from_secs(18);\u{1f}const RESPONSE_PROBE_MAX: usize = 256;\u{1f}response_probe: Option<Vec<u8>>,\u{1f}fn update_request_read_deadline(&mut self, now: Instant) { if !self.awaiting_request_bytes() || self.response_probe.is_none() {\u{1f}fn observe_upgrade_response(&mut self, bytes: &[u8]) { if !matches!(self.framing, ClientFraming::Passthrough) { return; }\u{1f}let room = RESPONSE_PROBE_MAX.saturating_sub(probe.len());\u{1f}if let Some(nl) = probe.iter().position(|b| *b == b'\\n') {\u{1f}let status = line .strip_prefix(b\"HTTP/1.\") .and_then(|rest| rest.get(2..5))\u{1f}if status.is_some_and(|code| (200..1000).contains(&code)) { self.request_read_deadline = None; return; }\u{1f}self.observe_upgrade_response(&scratch[..read]);\u{1f}if head_done && matches!(self.framing, ClientFraming::Passthrough) { self.request_read_deadline = Some(now.checked_add(UPGRADE_PREP_TIMEOUT).unwrap_or(now)); }\u{1f}response_probe: Some(Vec::new()),",
    );
    let rel = "crates/spawn-cli/src/serve/transport/tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn upgrade_passthrough_keeps_request_read_deadline_until_grant() {\u{1f}assert_eq!( open.request_read_deadline, Some(base + UPGRADE_PREP_TIMEOUT) );\u{1f}fn upgrade_prep_deadline_survives_bridge_budget_then_expires() {\u{1f}fn non_101_upgrade_response_clears_prep_deadline() {\u{1f}assert_eq!(open.request_read_deadline, None);\u{1f}fn relayed(deadline: StreamDeadline, queued: &[u8]) -> (Open, TcpStream, TcpStream) {\u{1f}response_probe: Some(Vec::new()),",
    );
}
#[rustfmt::skip]
fn assert_resize_clamp(root: &Path) {
    let rel = "crates/spawn-cli/src/serve/attach.rs";
    let attach = read_normalized(root, rel);
    assert_contains_packed(
        &attach,
        rel,
        "const MIN_RESIZE_COLS: u16 = 2;\u{1f}const MAX_RESIZE_COLS: u16 = 500;\u{1f}const MIN_RESIZE_ROWS: u16 = 2;\u{1f}const MAX_RESIZE_ROWS: u16 = 200;\u{1f}fn clamp_resize_dims(cols: u16, rows: u16) -> (u16, u16) { ( cols.clamp(MIN_RESIZE_COLS, MAX_RESIZE_COLS), rows.clamp(MIN_RESIZE_ROWS, MAX_RESIZE_ROWS), ) }\u{1f}fn send_ready(&mut self) -> bool { let (cols, rows) = clamp_resize_dims(self.grid.cols, self.grid.rows); self.grid.cols = cols; self.grid.rows = rows;\u{1f}Ok(Some(HerdrAttachFrame::Resize { cols, rows })) => { let (cols, rows) = clamp_resize_dims(cols, rows);\u{1f}fn resize_dims_clamp_to_client_bounds() { assert_eq!(clamp_resize_dims(65535, 65535), (500, 200)); assert_eq!(clamp_resize_dims(0, 0), (2, 2)); }",
    );
    let rel = "web/src/terminalGeometry.ts";
    let geometry = read_normalized(root, rel);
    assert_contains_packed(
        &geometry,
        rel,
        "export const ATTACH_RESIZE_COLS_MIN = 2;\u{1f}export const ATTACH_RESIZE_COLS_MAX = 500;\u{1f}export const ATTACH_RESIZE_ROWS_MIN = 2;\u{1f}export const ATTACH_RESIZE_ROWS_MAX = 200;\u{1f}export const clampAttachGrid = (cols: number, rows: number): { cols: number; rows: number } => ({ cols: Math.min(ATTACH_RESIZE_COLS_MAX, Math.max(ATTACH_RESIZE_COLS_MIN, Math.round(cols))), rows: Math.min(ATTACH_RESIZE_ROWS_MAX, Math.max(ATTACH_RESIZE_ROWS_MIN, Math.round(rows))), });",
    );
    let rel = "web/src/agentAttach.ts";
    let agent = read_normalized(root, rel);
    assert_contains_packed(
        &agent,
        rel,
        "const grid = clampAttachGrid(raw.cols, raw.rows); return { type: \"ready\", mode: raw.mode, address: raw.address, ...grid };\u{1f}const grid = clampAttachGrid(raw.cols, raw.rows); return { type: \"size\", ...grid };",
    );
}
// ===========================================================================
// Spec 36: Model-family delimiters, owner/automation spend+lease, web guards
// ===========================================================================
#[rustfmt::skip]
fn assert_model_family_delimiters(root: &Path) {
    let rel = "crates/spawn-core/src/coord/intent.rs";
    let intent = read_normalized(root, rel);
    assert_contains_packed(
        &intent,
        rel,
        "part.split(|ch: char| !ch.is_ascii_alphanumeric()) .filter(|tok| !tok.is_empty())",
    );
    let rel = "crates/spawn-core/src/coord/tests/intent.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn model_family_blocks_delimited_and_nested_self_review_bypasses() {\u{1f}(\"claude-opus-4\", \"claude@opus-4\"),\u{1f}(\"claude-opus-4\", \"claude+sonnet-4\"),\u{1f}(\"gpt-5\", \"gpt=5\"),",
    );
}
#[rustfmt::skip]
fn assert_owner_and_automation_invariants(root: &Path) {
    let rel = "crates/spawn-cli/src/integrate/owner.rs";
    let owner = read_normalized(root, rel);
    assert_contains_packed(
        &owner,
        rel,
        "fn moved_under_landing(source: &str, now: &str, lease_err: Option<String>) -> String { let lease = lease_err.map_or_else(String::new, |err| format!(\": {err}\")); format!(\"main of {source} moved to {now} under the owner's landing{lease}\") }\u{1f}moved, moved_under_landing(source, &now, lease.err()), true,",
    );
    let rel = "crates/spawn-cli/src/integrate/owner_tests.rs";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "fn moved_under_landing_names_the_lease_error_only_when_the_lease_failed() {\u{1f}\"main of /s moved to c1 under the owner's landing\"\u{1f}\"main of /s moved to c1 under the owner's landing: stale lease\"",
    );
    let rel = "crates/spawn-core/src/automation/mod.rs";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "if let Some(OutboundVerifyOutcome::ConfirmedDelivered { receipt_id }) = verify_outcome { return OutboundDecision::AlreadyDelivered { receipt_id: receipt_id.clone(), }; } let lease_active = now_ms >= *attempted_at_ms && now_ms .checked_sub(*attempted_at_ms) .is_some_and(|age| age < OUTBOUND_SEND_LEASE_MS); if lease_active { OutboundDecision::SendInFlight",
    );
    let rel = "crates/spawn-core/src/automation/schedule_tests.rs";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "fn sending_lease_treats_negative_clock_skew_as_expired_and_checks_confirmed_delivery_first() {\u{1f}OutboundDecision::AlreadyDelivered { receipt_id: \"rcpt-1\".into() }",
    );
    let rel = "crates/spawn-cli/src/automations.rs";
    let automations = read_normalized(root, rel);
    assert_contains_packed(
        &automations,
        rel,
        "if let OutboundDecision::SendInFlight { idempotency_key, channel, recipient, .. } = &decision { let probe = adapter.verify(channel, recipient, idempotency_key); if matches!(probe, OutboundVerifyOutcome::ConfirmedDelivered { .. }) {\u{1f}OutboundDecision::VerifyBeforeRetry { .. } => match current { OutboundState::Sending { .. } => ( bump_verify_attempts(current), Some( \"outbound send claim lease expired; verifying outcome before retry\".to_string(), ), ),",
    );
    let rel = "crates/spawn-cli/src/automations/tests.rs";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "fn outbound_fresh_sending_claim_rejects_concurrent_reclaim() {\u{1f}.human_automation(\"pause\", &json!({ \"id\": auto.id, \"reason\": \"hold\" }))\u{1f}assert_eq!(concurrent.sends, 0);",
    );
    let rel = "crates/spawn-postgres/src/automations.rs";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "cancel_inflight_runs(&mut tx, automation_id, &safe_reason, now_ms, landing_free)?; refresh_automation_spend(&mut tx, automation_id)?;",
    );
    let rel = "crates/spawn-postgres/sql/automations.sql";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "-- Fold partial ledger debits from cancelled runs into run cost and shown spend. with ledger as (\u{1f}set cost_usd_micros = l.ledger_cost from ledger l where r.id = l.id and l.ledger_cost > 0 and l.ledger_cost <> l.old_cost\u{1f}update spawn_automations a set spent_usd_micros = greatest(a.spent_usd_micros + delta.d, 0) from delta where a.id = v_id;",
    );
    let rel = "crates/spawn-postgres/tests/automations_redteam.rs";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "fn automation_guardrail_stop_folds_partial_ledger_cost_into_spent() {\u{1f}assert_eq!(spent_usd(&store, mission_id), 256);",
    );
}
#[rustfmt::skip]
fn assert_web_guards(root: &Path) {
    let rel = "web/src/automations.ts";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "\"pending_publish\", \"sending\", \"outcome_unknown\"\u{1f}if (k === \"sending\") return { kind: k, idempotency_key: readText(o.idempotency_key), channel: readText(o.channel), recipient: readText(o.recipient), draft_ref: readText(o.draft_ref), attempted_at_ms: readNumber(o.attempted_at_ms), verify_attempts: readNumber(o.verify_attempts) };",
    );
    let rel = "web/src/components/automations/AutomationsView.tsx";
    assert_contains_packed(&read_normalized(root, rel), rel, "sending: [\"发送中\", \"sending\"],");
    let rel = "web/src/components/missions/DeliverableShowcase.tsx";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "useEffect(() => { setItems([]); const params = new URLSearchParams\u{1f}useEffect(() => { if (active && !media.some((item) => item.sha256 === active.sha256)) setActive(null); }, [active, media]);",
    );
    let rel = "web/src/components/missions/TaskPanel.tsx";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "setVerifyState({ kind: \"idle\" }); setReviseOpen(false); setReviseReason(\"\");",
    );
    let rel = "web/src/framework/store.ts";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "victim ??= this.missingSnapshots.keys().next().value; if (victim !== undefined) this.missingSnapshots.delete(victim);",
    );
    let rel = "web/src/stream.ts";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "if (this.authEpochValue() !== epoch) { controller.abort(); this.cursor = null;\u{1f}const abandon = () => { void reader.cancel().catch(() => undefined); controller.abort(); };\u{1f}if (stale()) { abandon(); return QUIET_FAILURE; }",
    );
}
// ===========================================================================
// Spec 37: Web useStorePoll stability, isolated 1Hz clocks, slim decoders
// ===========================================================================
#[rustfmt::skip]
fn assert_storepoll_stability(root: &Path) {
    let rel = "web/src/storePoll.ts";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "const specKey = `${intervalMs}\\u0000${sseIntervalMs}\\u0000${liveTopicsKey}`;\u{1f}specKey: string;\u{1f}const subscribe = useCallback( (onChange: () => void) => appStore.subscribe(onChange, storeKey), [storeKey], );\u{1f}activeHolderRef.current = { storeKey, specKey, holder };\u{1f}if (active && active.storeKey === storeKey) active.holder.load = load; }, [storeKey, load]);\u{1f}if (!active || active.storeKey !== storeKey || active.specKey === specKey) return; active.specKey = specKey;\u{1f}return useSyncExternalStore(subscribe, getSnapshot, getSnapshot);",
    );
}
#[rustfmt::skip]
fn assert_isolated_clocks(root: &Path) {
    let rel = "web/src/components/hardware/NodeFleetSection.tsx";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "export function SeenAgo({ ms, locale }: { ms: number | null; locale: Locale }) { useNow(1_000); return ms === null || !Number.isFinite(ms) || ms <= 0 ? tr(locale, \"从未上报\", \"never seen\") : relativeTime(ms, locale); }\u{1f}{t(\"上报\", \"seen\")} <SeenAgo ms={node.last_seen_ms} locale={locale} />",
    );
    let rel = "web/src/components/hardware/HardwareView.tsx";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "function LiveHostPressureBanner(p: { nodes: readonly HardwareNode[]; locale: Locale; canMutate: boolean; }) { const now = useNow(1_000); return <HostPressureBanner nodes={p.nodes} now={now} locale={p.locale} canMutate={p.canMutate} />; }\u{1f}<LiveHostPressureBanner nodes={data.nodes} locale={locale} canMutate={!readOnly} />\u{1f}{t(\"心跳\", \"seen\")} <SeenAgo ms={node.last_seen_ms} locale={locale} />",
    );
    let rel = "web/src/components/home/Home.tsx";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "function SinceAge({ ms, locale }: { ms: number; locale: Locale }) { useNow(1_000); return sinceText(ms, locale); }\u{1f}const HandlerBadge = ({ disp }: { disp: { label: string; tone: \"ok\" | \"info\" | \"wait\" | \"fail\" } }) => ( <span className={cx(\"inline-flex shrink-0 items-center rounded px-1.5 py-0.5 text-micro font-medium ring-1 ring-inset\", recoveryToneClass(disp.tone))}> {disp.label} </span> );\u{1f}const AutoRetryHandlerBadge = ({ handler, locale }: { handler: Extract<HandlerKind, { kind: \"auto_retry\" }>; locale: Locale }) => ( <HandlerBadge disp={handlerDisplay(handler, locale, useNow(1_000))} /> );\u{1f}<AutoRetryHandlerBadge handler={task.handler} locale={locale} />\u{1f}<HandlerBadge disp={handlerDisplay(task.handler, locale, 0)} />\u{1f}<SinceAge ms={oldestMs} locale={locale} />\u{1f}<SinceAge ms={task.since_ms} locale={locale} />",
    );
}
#[rustfmt::skip]
fn assert_slim_decoders(root: &Path) {
    let rel = "web/src/framework/decoders.ts";
    let decoders = read_normalized(root, rel);
    assert_contains_packed(
        &decoders,
        rel,
        "export const MAX_DECODE_DEPTH = 128;\u{1f}export const decode = <T>(decoder: Decoder<T>, raw: unknown): T => decoder(raw, rootContext());\u{1f}export function tryDecode<T>(decoder: Decoder<T>, raw: unknown): DecodeResult<T> {\u{1f}export const decodeOrNull =\u{1f}export const decodeFiniteNumber: Decoder<number> = (raw, ctx) => typeof raw === \"number\" && Number.isFinite(raw) ? raw : fail(ctx, `expected finite number, got ${typeName(raw)}`);\u{1f}export const decodeRecord: Decoder<Record<string, unknown>> = (raw, ctx) => {\u{1f}if (ctx.depth >= MAX_DECODE_DEPTH) fail(ctx, `nesting exceeds depth ${MAX_DECODE_DEPTH}`);",
    );
    assert_absent_packed(
        &decoders,
        rel,
        "describeValue\u{1f}decodeOrDefault\u{1f}wireStringIssue\u{1f}decodeString\u{1f}decodeWireString\u{1f}decodeSafeInt\u{1f}decodeBoolean\u{1f}decodeNull\u{1f}decodeArray\u{1f}decodeNullable\u{1f}decodeOptional\u{1f}decodeLiteral\u{1f}decodeShape\u{1f}decodeTaggedUnion\u{1f}childContext\u{1f}TaggedVariant",
    );
}
// ===========================================================================
// Witness contract oracles
// ===========================================================================
#[rustfmt::skip]
#[test]
fn device_auth_can_mutate_and_bind_abort_contract() {
    assert_device_auth_can_mutate(&repo_root());
}
#[rustfmt::skip]
#[test]
fn device_auth_upgrade_deadline_and_resize_clamp_source_contract() {
    let root = repo_root();
    assert_device_auth_can_mutate(&root);
    assert_upgrade_prep_deadline(&root);
    assert_resize_clamp(&root);
}
#[rustfmt::skip]
#[test]
fn device_auth_upgrade_deadline_and_resize_clamp_refusal_contract() {
    let root = repo_root();
    assert_device_auth_can_mutate(&root);
    assert_upgrade_prep_deadline(&root);
    assert_resize_clamp(&root);
    let rel = "web/src/components/DeviceAuthModal.tsx";
    assert_absent_packed(&read_normalized(&root, rel), rel, "session && session.can_mutate && !session.cookie_bound");
    let rel = "crates/spawn-cli/src/serve/transport.rs";
    assert_absent_packed(&read_normalized(&root, rel), rel, "if !self.awaiting_request_bytes() { self.request_read_deadline = None; } else if self.request_read_deadline.is_none() { self.request_read_deadline = Some(now.checked_add(self.request_read_timeout).unwrap_or(now)); }");
    let rel = "crates/spawn-cli/src/serve/attach.rs";
    assert_absent_packed(&read_normalized(&root, rel), rel, "fn send_ready(&mut self) -> bool { self.grid.ready_sent = true;");
    let rel = "web/src/agentAttach.ts";
    assert_absent_packed(&read_normalized(&root, rel), rel, "return { type: \"ready\", mode: raw.mode, address: raw.address, cols: raw.cols, rows: raw.rows };\u{1f}return { type: \"size\", cols: raw.cols, rows: raw.rows };");
}
#[rustfmt::skip]
#[test]
fn model_family_owner_automation_and_web_guard_source_contract() {
    let root = repo_root();
    assert_model_family_delimiters(&root);
    assert_owner_and_automation_invariants(&root);
    assert_web_guards(&root);
    for (a, b) in [("claude-opus-4", "claude@opus-4"), ("claude-opus-4", "claude+sonnet-4"), ("gpt-5", "gpt=5")] {
        assert!(same_model_family(a, b), "{a} vs {b} must share a family");
    }
    assert!(same_model_family("claude-sonnet-4", "claude/gemini-3-pro"));
    assert!(!same_model_family("claude-sonnet-4", "google/gemini-3-pro"));
    let auth = OutboundAuth::PublishAuthorized { channel: "sandbox_sink".into(), allowed_recipients: vec!["a@example.invalid".into()], grant_id: "g".into(), expires_at_ms: None };
    let target = DeliveryTarget::OutboundChannel { channel: "sandbox_sink".into(), recipient: "a@example.invalid".into() };
    let sending = OutboundState::Sending { idempotency_key: "k".into(), channel: "sandbox_sink".into(), recipient: "a@example.invalid".into(), draft_ref: "d".into(), attempted_at_ms: 1_000, verify_attempts: 0 };
    let confirmed = OutboundVerifyOutcome::ConfirmedDelivered { receipt_id: "rcpt-1".into() };
    assert_eq!(decide_outbound_step(&auth, &target, &sending, Some(&confirmed), 1_000), OutboundDecision::AlreadyDelivered { receipt_id: "rcpt-1".into() });
    assert!(matches!(decide_outbound_step(&auth, &target, &sending, None, 999), OutboundDecision::VerifyBeforeRetry { .. }));
    assert!(matches!(decide_outbound_step(&auth, &target, &sending, Some(&OutboundVerifyOutcome::ConfirmedNotDelivered {}), 999), OutboundDecision::SendAuthorized { .. }));
    assert!(matches!(decide_outbound_step(&auth, &target, &sending, None, 1_001), OutboundDecision::SendInFlight { .. }));
}
#[rustfmt::skip]
#[test]
fn model_family_owner_automation_and_web_guard_refusal_contract() {
    let root = repo_root();
    assert_model_family_delimiters(&root);
    assert_owner_and_automation_invariants(&root);
    assert_web_guards(&root);
    let rel = "crates/spawn-core/src/coord/intent.rs";
    assert_absent_packed(&read_normalized(&root, rel), rel, "part.split(|ch: char| matches!(ch, '-' | '_' | '.' | ':' | '/') || ch.is_whitespace())");
    let rel = "crates/spawn-cli/src/integrate/owner.rs";
    assert_absent_packed(&read_normalized(&root, rel), rel, "format!( \"main of {source} moved to {now} under the owner's landing: {}\", lease.err().unwrap_or_default() )");
    let rel = "crates/spawn-core/src/automation/mod.rs";
    assert_absent_packed(&read_normalized(&root, rel), rel, "if now_ms.saturating_sub(*attempted_at_ms) < OUTBOUND_SEND_LEASE_MS {");
    let rel = "crates/spawn-cli/src/automations.rs";
    assert_absent_packed(&read_normalized(&root, rel), rel, "if now_ms.saturating_sub(*attempted_at_ms) < OUTBOUND_SEND_LEASE_MS {");
    let rel = "web/src/automations.ts";
    assert_absent_packed(&read_normalized(&root, rel), rel, "[\"not_required\", \"draft_ready\", \"pending_publish\", \"outcome_unknown\", \"verified_published\", \"publish_blocked\"]");
    let rel = "web/src/components/missions/DeliverableShowcase.tsx";
    assert_absent_packed(&read_normalized(&root, rel), rel, "useEffect(() => { const params = new URLSearchParams({ limit: taskId ? \"16\" : \"24\" });");
    let rel = "web/src/components/missions/TaskPanel.tsx";
    assert_absent_packed(&read_normalized(&root, rel), rel, "setVerifyState({ kind: \"idle\" }); }, [taskIdentity]);");
    let rel = "web/src/framework/store.ts";
    assert_absent_packed(&read_normalized(&root, rel), rel, "for (const key of this.missingSnapshots.keys()) { if (this.listeners.has(key)) continue; this.missingSnapshots.delete(key); break; }");
    let rel = "web/src/stream.ts";
    assert_absent_packed(&read_normalized(&root, rel), rel, "if (stale()) return QUIET_FAILURE;");
}
#[rustfmt::skip]
#[test]
fn web_storepoll_stability_source_contract() {
    assert_storepoll_stability(&repo_root());
}
#[rustfmt::skip]
#[test]
fn web_isolated_clocks_source_contract() {
    assert_isolated_clocks(&repo_root());
}
#[rustfmt::skip]
#[test]
fn web_slim_decoders_source_contract() {
    assert_slim_decoders(&repo_root());
}
#[rustfmt::skip]
#[test]
fn web_storepoll_clock_decoder_refusal_contract() {
    let root = repo_root();
    assert_storepoll_stability(&root);
    assert_isolated_clocks(&root);
    assert_slim_decoders(&root);
    let rel = "web/src/storePoll.ts";
    assert_absent_packed(&read_normalized(&root, rel), rel, "}, [storeKey, load, intervalMs, sseIntervalMs, liveTopicsKey, enabled]);\u{1f}return useSyncExternalStore( (onChange) => appStore.subscribe(onChange, storeKey), getSnapshot, getSnapshot, );");
    let rel = "web/src/components/hardware/HardwareView.tsx";
    assert_absent_packed(&read_normalized(&root, rel), rel, "{t(\"上报\", \"seen\")} {agoText(node.last_seen_ms, locale)}\u{1f}{t(\"心跳\", \"seen\")} {agoText(node.last_seen_ms, locale)}\u{1f}<HostPressureBanner nodes={data.nodes} now={now} locale={locale} canMutate={!readOnly} />");
    let rel = "web/src/components/home/Home.tsx";
    assert_absent_packed(&read_normalized(&root, rel), rel, "const disp = task.handler ? handlerDisplay(task.handler, locale, now) : null;\u{1f}{oldestMs !== null && ` ${sinceText(oldestMs, locale)}`}\u{1f}{task.since_ms !== null && ` ${sinceText(task.since_ms, locale)}`}");
}
#[rustfmt::skip]
#[test]
fn phase12_intent_spec_net_contract_oracle() {
    let root = repo_root();
    assert_device_auth_can_mutate(&root);
    assert_upgrade_prep_deadline(&root);
    assert_resize_clamp(&root);
    assert_model_family_delimiters(&root);
    assert_owner_and_automation_invariants(&root);
    assert_web_guards(&root);
    assert_storepoll_stability(&root);
    assert_isolated_clocks(&root);
    assert_slim_decoders(&root);
}
