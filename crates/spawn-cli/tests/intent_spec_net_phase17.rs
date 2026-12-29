//! Phase-17 executable `.intent` spec-net oracle tests for production invariants:
//! model-family-and-probe-segment-fail-closed-matching,
//! ipc-pool-write-probe-and-terminal-metadata-sanitization, and
//! ttl-cache-singleflight-and-closed-adt-state-contracts.
//!
//! Verifies all 64 workspace `.intent` specifications through the real
//! `spawn-core` DSL compiler/verifier, asserts every witness anchors a real
//! test oracle, enforces real `#[test]` oracles for the three new specs,
//! rejects adversarial mutations of them, and exercises their invariants against
//! real `spawn-core` model-family, boundary matcher, and terminal sanitization
//! behavior, source contracts, and the shared `TtlCache` implementation.

mod lock {
    use std::sync::{Mutex, MutexGuard, PoisonError};

    pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
        m.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn reader_target() -> u64 {
    17
}

fn give_back_reader() {}

#[path = "../src/serve/input_cache.rs"]
mod input_cache;

use serde_json::json;
use spawn_core::agent_events::{
    DiscoveryConfidence, SessionAttachment, SessionDiscoveryMethod, SessionDiscoveryStatus,
    SessionFileFormat, TerminalTelemetrySummary,
};
use spawn_core::coord::{
    Acceptance, IntentChain, IntentSpec, IntentViolation, NonEmpty, Text, TightnessCheck,
    TightnessCheckKind, Witness, WitnessOracle, contract_intent_violations, parse_intent_document,
    parse_intent_dsl, same_model_family, verify_intent_chain,
};
use spawn_core::feature_coverage::{
    BoundaryPolicy, CompiledBoundary, ExclusionRule, match_exclusion,
};
use spawn_core::port::AgentStatus;
use spawn_core::tui::{
    DiscoveredTerminal, ExitCause, MAX_TUI_TITLE_CHARS, SCREEN_PREVIEW_MAX_LINE_CHARS,
    SCREEN_PREVIEW_MAX_LINES, TerminalLiveState, TerminalOrigin, extract_screen_preview,
    sanitize_screen_preview, sanitize_title,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, mpsc};
use std::thread;
use std::time::Duration;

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
        "spec/intent/model-family-and-probe-segment-fail-closed-matching.intent",
        "model-family-and-probe-segment-fail-closed-matching",
    ),
    (
        "spec/intent/ipc-pool-write-probe-and-terminal-metadata-sanitization.intent",
        "ipc-pool-write-probe-and-terminal-metadata-sanitization",
    ),
    (
        "spec/intent/ttl-cache-singleflight-and-closed-adt-state-contracts.intent",
        "ttl-cache-singleflight-and-closed-adt-state-contracts",
    ),
];
#[rustfmt::skip]
const FAMILY_PROBE_HOLDS: &[&[&str]] = &[
    &["p_family_behavior", "p_source_contract", "p_behavioral_oracle"],
    &["p_family_behavior", "p_source_contract", "p_behavioral_oracle"],
    &["p_probe_behavior", "p_source_contract", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const FAMILY_PROBE_MUST_NOT: &[&[&str]] = &[
    &["c_family_bypass"],
    &["c_probe_overmatch"],
];
#[rustfmt::skip]
const POOL_TERMINAL_HOLDS: &[&[&str]] = &[
    &["p_pool_source", "p_pool_unit", "p_behavioral_oracle"],
    &["p_pool_source", "p_pool_unit", "p_behavioral_oracle"],
    &["p_terminal_behavior", "p_terminal_source", "p_behavioral_oracle"],
    &["p_terminal_behavior", "p_terminal_source", "p_behavioral_oracle"],
    &["p_terminal_source", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const POOL_TERMINAL_MUST_NOT: &[&[&str]] = &[
    &["c_pool_probe_bypass"],
    &["c_terminal_sanitize_bypass"],
    &["c_terminal_sanitize_bypass"],
];
#[rustfmt::skip]
const TTL_CLOSED_ADT_HOLDS: &[&[&str]] = &[
    &["p_ttl_behavior", "p_ttl_unit", "p_behavioral_oracle"],
    &["p_ttl_behavior", "p_ttl_source", "p_ttl_unit", "p_behavioral_oracle"],
    &["p_ttl_source", "p_attestation_unit", "p_closed_adt_unit", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const TTL_CLOSED_ADT_MUST_NOT: &[&[&str]] = &[
    &["c_ttl_bypass"],
    &["c_ttl_bypass"],
    &["c_closed_adt_bool_bypass"],
];
#[rustfmt::skip]
fn witness_maps(label: &str) -> (&'static [&'static [&'static str]], &'static [&'static [&'static str]]) {
    match label {
        "spec/intent/model-family-and-probe-segment-fail-closed-matching.intent" => (FAMILY_PROBE_HOLDS, FAMILY_PROBE_MUST_NOT),
        "spec/intent/ipc-pool-write-probe-and-terminal-metadata-sanitization.intent" => (POOL_TERMINAL_HOLDS, POOL_TERMINAL_MUST_NOT),
        "spec/intent/ttl-cache-singleflight-and-closed-adt-state-contracts.intent" => (TTL_CLOSED_ADT_HOLDS, TTL_CLOSED_ADT_MUST_NOT),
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
fn phase17_all_52_specs_verify_strictly_and_anchor_real_oracles() {
    let root = repo_root();
    let (real_fns, real_targets) = real_rust_test_names(&root);
    let mut real_tests = real_fns.clone();
    real_tests.extend(real_targets);
    assert!(
        real_fns.contains("phase17_intent_spec_net_contract_oracle"),
        "phase17 oracle test function must be discovered"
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
fn phase17_new_specs_verify_and_anchor_every_rule() {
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
fn phase17_specs_reject_adversarial_mutations_for_every_witness() {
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
fn assert_contains_all(source: &str, rel: &str, needles: &[&str]) {
    for needle in needles {
        assert!(
            source.contains(needle),
            "{rel} must contain contract anchor: {needle}"
        );
    }
}
fn assert_absent_all(source: &str, rel: &str, needles: &[&str]) {
    for needle in needles {
        assert!(
            !source.contains(needle),
            "{rel} must not contain retired or unsafe anchor: {needle}"
        );
    }
}
// ===========================================================================
// Spec 50: Model-family cross-segment matching and probe segment boundaries
// ===========================================================================
#[rustfmt::skip]
fn family_tightness_spec(author: &str, reviewer: &str) -> IntentSpec {
    IntentSpec {
        id: Text::new("family-tightness").expect("id"),
        must_hold: NonEmpty::new(vec![Text::new("goal").expect("hold")]).expect("holds"),
        must_not: NonEmpty::new(vec![Text::new("no leak").expect("not")]).expect("nots"),
        witnesses: NonEmpty::new(vec![
            Witness::Positive { id: Text::new("p1").expect("id"), claim: Text::new("positive").expect("claim"), oracle: Some(WitnessOracle::Test { name: Text::new("model_family_cross_segment_aliases_and_unknown_suffixes_behavior").expect("name") }) },
            Witness::Counterexample { id: Text::new("c1").expect("id"), claim: Text::new("negative").expect("claim"), oracle: Some(WitnessOracle::Test { name: Text::new("model_family_and_probe_boundary_refusal_contract").expect("name") }) },
        ]).expect("witnesses"),
        tightness_checks: vec![TightnessCheck {
            kind: TightnessCheckKind::AdversarialSpecGaming {},
            author_id: Text::new(author).expect("author"),
            reviewer_id: Text::new(reviewer).expect("reviewer"),
            surviving_exploits: vec![Text::new("c1").expect("exploit")],
        }],
    }
}
#[rustfmt::skip]
fn assert_family_tightness_refusals() {
    let acceptance = vec![
        Acceptance::Test { name: Text::new("model_family_cross_segment_aliases_and_unknown_suffixes_behavior").expect("name") },
        Acceptance::Test { name: Text::new("model_family_and_probe_boundary_refusal_contract").expect("name") },
    ];
    for (author, reviewer) in [
        ("claude-opus-4", "gpt-claude-opus-4"),
        ("claude-sonnet-4", "anthropic/claude-opus-4/openai"),
        ("claude-opus-4", "sonnet-4"),
        ("gpt-5", "chatgpt-4"),
        ("acme-llm-70b", "acme-llm"),
    ] {
        let spec = family_tightness_spec(author, reviewer);
        let errs = expect_violation(&chain_of(spec.clone()), "same family tightness");
        assert!(errs.iter().any(|v| matches!(v, IntentViolation::SelfReviewedTightness { .. })), "{author} vs {reviewer}: {errs:?}");
        let produced = contract_intent_violations(&spec, &acceptance, Some(author));
        assert!(produced.iter().any(|v| matches!(v, IntentViolation::SelfReviewedTightness { .. })), "producer {author} vs {reviewer}: {produced:?}");
    }
    for (author, reviewer, producer) in [
        ("claude-opus-4", "gpt-5", "google/gemini-4-pro"),
        ("acme-llm-70b", "other-llm-8b", "claude-sonnet-4"),
    ] {
        let spec = family_tightness_spec(author, reviewer);
        verify_intent_chain(&chain_of(spec.clone()), true).unwrap_or_else(|e| panic!("{author} vs {reviewer}: {e:?}"));
        let crossed = contract_intent_violations(&spec, &acceptance, Some(producer));
        assert!(!crossed.iter().any(|v| matches!(v, IntentViolation::SelfReviewedTightness { .. })), "{author} vs {reviewer} under {producer}: {crossed:?}");
    }
    let producer_review = family_tightness_spec("claude-opus-4", "gpt-5");
    let produced = contract_intent_violations(&producer_review, &acceptance, Some("openai/gpt-4o"));
    assert!(produced.iter().any(|v| matches!(v, IntentViolation::SelfReviewedTightness { actor_id, .. } if actor_id.as_str() == "gpt-5")), "{produced:?}");
}
#[test]
fn model_family_cross_segment_aliases_and_unknown_suffixes_behavior() {
    for (a, b) in [
        ("gpt-claude-opus-4", "gpt-5"),
        ("gpt-claude-opus-4", "claude-sonnet-4"),
        ("anthropic/claude-opus-4/openai", "claude-sonnet-4"),
        ("anthropic/claude-opus-4/openai", "gpt-5"),
        ("claude/gemini-3-pro", "claude-sonnet-4"),
        ("claude/gemini-3-pro", "gemini-4-neon"),
        ("nova-pro", "nova-lite"),
        ("chatgpt-4", "gpt-5"),
        ("sonnet-4", "claude-opus-4"),
        ("mixtral-8x7b", "mistral-large-latest"),
    ] {
        assert!(same_model_family(a, b), "expected same family: {a} vs {b}");
    }
    for (a, b) in [
        ("nova-pro", "claude-sonnet-4"),
        ("acme-llm-70b", "other-llm-70b"),
        ("model-a", "model-b"),
        ("qwen2.5-72b", "mistral-large"),
        ("claude-opus-4", "gpt-5"),
        ("openai/gpt-4o", "claude-sonnet-4"),
        ("anthropic/claude-opus-4", "openai/gpt-4o"),
    ] {
        assert!(
            !same_model_family(a, b),
            "expected distinct families: {a} vs {b}"
        );
    }
    for variant in [
        "acme-llm-70b",
        "acme-llm-8b",
        "acme-llm-3.5b",
        "acme-llm-rev2",
        "acme-llm-lite",
        "acme-llm-micro",
        "acme-llm-high",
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
    assert_family_tightness_refusals();
}
#[rustfmt::skip]
fn boundary_policy(patterns: &[&str]) -> BoundaryPolicy {
    let mut policy = BoundaryPolicy::default_generic_boundary("test");
    policy.exclusions = patterns.iter().enumerate().map(|(index, pattern)| ExclusionRule { id: format!("rule-{index}"), pattern: (*pattern).to_string(), category: "test".to_string(), reason: "test".to_string() }).collect();
    policy
}
#[test]
fn probe_segment_dir_boundary_behavior() {
    let policy = boundary_policy(&["**/__probe__/**"]);
    let compiled = CompiledBoundary::new(&policy);
    for dir in [
        "src",
        "crates/spawn-core",
        "src/probe",
        "__probe__x",
        "a/__probe__x",
    ] {
        assert!(
            compiled.match_directory_exclusion(dir).is_none(),
            "probe pattern must not match {dir}"
        );
    }
    for dir in ["__probe__", "src/__probe__", "/src//__probe__/"] {
        assert!(
            compiled.match_directory_exclusion(dir).is_some(),
            "probe pattern must match {dir}"
        );
        assert!(
            compiled.match_exclusion(dir).is_some(),
            "probe file exclusion must match {dir}"
        );
    }
    for path in ["src/__probe__/a.rs", "__probe__/x", "a/b/__probe__/c.rs"] {
        assert_eq!(
            compiled.match_exclusion(path).map(|r| r.id.as_str()),
            Some("rule-0"),
            "compiled probe match: {path}"
        );
        assert_eq!(
            match_exclusion(&policy, path).map(|r| r.id.as_str()),
            Some("rule-0"),
            "free probe match: {path}"
        );
    }
    for path in [
        "src/a.rs",
        "src/__probe__x/a.rs",
        "crates/spawn-core/src/lib.rs",
        "__probe__x/a.rs",
    ] {
        assert!(
            compiled.match_exclusion(path).is_none(),
            "compiled probe miss: {path}"
        );
        assert!(
            match_exclusion(&policy, path).is_none(),
            "free probe miss: {path}"
        );
    }
}
#[rustfmt::skip]
fn assert_family_and_probe_source(root: &Path) {
    let rel = "crates/spawn-core/src/coord/intent.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &[
        r#"const ALIASES: [(&str, &str); 10] = [ ("mistral", "mistral"), ("mixtral", "mistral"), ("codestral", "mistral"), ("chatgpt", "gpt"), ("sonnet", "claude"), ("opus", "claude"), ("haiku", "claude"), ("nova", "nova"), ("openai", "gpt"), ("anthropic", "claude"), ];"#,
        r#"let is_size_or_rev = |tok: &str| { let bytes = tok.as_bytes(); if let Some((&last, prefix)) = bytes.split_last() && matches!(last, b'b' | b'k' | b'm') && !prefix.is_empty() && prefix.iter().all(u8::is_ascii_digit) { return true; } if let Some(rest) = tok.strip_prefix("rev") && !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) { return true; } matches!( tok, "lite" | "micro" | "premier" | "ultra" | "air" | "base" | "chat" ) };"#,
        r"while end > 1 && (is_version(toks[end - 1]) || is_effort(toks[end - 1]) || is_size_or_rev(toks[end - 1])) { end -= 1; }",
        r"fn recognized_families(raw: &str) -> Set<&'static str> { let canonical = canonical_principal(raw); canonical .split('/') .flat_map(|part| { part.split(|ch: char| !ch.is_ascii_alphanumeric()) .filter(|tok| !tok.is_empty()) }) .filter_map(model_family_base) .collect() }",
        r"pub fn same_model_family(a: &str, b: &str) -> bool { let (ra, rb) = (recognized_families(a), recognized_families(b)); if !ra.is_empty() && !rb.is_empty() { return !ra.is_disjoint(&rb); } let (fa, fb) = (model_family(a), model_family(b)); if fa.is_empty() || fb.is_empty() { canonical_principal(a) == canonical_principal(b) } else { fa == fb } }",
    ]);
    let rel = "crates/spawn-core/src/feature_coverage.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &[
        r#"if let Some(segment) = raw.strip_prefix("**/").and_then(|s| s.strip_suffix("/**")) && !segment.is_empty() && !segment.contains('/') && !segment.contains('*') && !segment.contains('?') { return Some(Self::AnySegmentDir(segment)); }"#,
        r"Self::AnySegmentDir(segment) => { !trimmed.is_empty() && trimmed.contains(segment) && trimmed.split('/').any(|part| part == segment) }",
        r"Self::DirPrefix(_) | Self::AnySegmentDir(_) => { let basename = trimmed.rsplit('/').next().unwrap_or(trimmed); self.matches(trimmed, basename) }",
    ]);
    let rel = "crates/spawn-core/src/feature_coverage_tests.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &[
        r#"fn probe_named_any_segment_dir_rule_does_not_match_every_directory() { let policy = boundary_with(&["**/__probe__/**"]); let compiled = CompiledBoundary::new(&policy); assert!(compiled.match_directory_exclusion("src").is_none()); assert!( compiled .match_directory_exclusion("crates/spawn-core") .is_none() ); assert!( compiled .match_directory_exclusion("src/__probe__") .is_some() ); assert!(compiled.match_directory_exclusion("__probe__").is_some()); assert!(compiled.match_exclusion("src/__probe__/a.rs").is_some()); assert!(compiled.match_exclusion("src/a.rs").is_none()); }"#,
    ]);
}
#[rustfmt::skip]
#[test]
fn model_family_and_probe_boundary_source_contract() { assert_family_and_probe_source(&repo_root()); }
#[rustfmt::skip]
#[test]
fn model_family_and_probe_boundary_refusal_contract() {
    let root = repo_root();
    assert_family_and_probe_source(&root);
    let rel = "crates/spawn-core/src/coord/intent.rs";
    assert_absent_all(&read_normalized(&root, rel), rel, &[
        r#"const ALIASES: [(&str, &str); 7] = [ ("mistral", "mistral"), ("mixtral", "mistral"), ("codestral", "mistral"), ("chatgpt", "gpt"), ("sonnet", "claude"), ("opus", "claude"), ("haiku", "claude"), ];"#,
        r"while end > 1 && (is_version(toks[end - 1]) || is_effort(toks[end - 1])) { end -= 1; }",
    ]);
    let rel = "crates/spawn-core/src/feature_coverage.rs";
    assert_absent_all(&read_normalized(&root, rel), rel, &[
        r#"segment != "__probe__""#,
    ]);
    assert!(same_model_family("gpt-claude-opus-4", "gpt-5"));
    assert!(same_model_family("anthropic/claude-opus-4/openai", "gpt-5"));
    assert!(same_model_family("acme-llm-70b", "acme-llm"));
    assert!(!same_model_family("acme-llm-70b", "other-llm-70b"));
    let policy = boundary_policy(&["**/__probe__/**"]);
    let compiled = CompiledBoundary::new(&policy);
    assert!(compiled.match_directory_exclusion("src").is_none());
    assert!(compiled.match_directory_exclusion("src/__probe__").is_some());
}
// ===========================================================================
// Spec 51: IPC pool write probe and terminal metadata sanitization
// ===========================================================================
fn has_forbidden_display(text: &str) -> bool {
    text.chars().any(|ch| {
        ch.is_control()
            || matches!(
                ch,
                '\u{061c}'
                    | '\u{200b}'..='\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{feff}'
            )
    })
}
fn nasty_terminal_fixture(secret: &str, ansi: &str, bidi: &str, url: &str) -> DiscoveredTerminal {
    let pure_bidi = "\u{202e}\u{200b}\u{feff}\u{2066}\u{2069}";
    let mut labels = BTreeMap::new();
    labels.insert(format!("{secret}.{ansi}"), format!("{url} {bidi}"));
    let mut preview: Vec<String> = (0..10)
        .map(|index| format!("{ansi}line-{index} {secret} {}", "q".repeat(200)))
        .collect();
    preview.insert(3, "   ".to_string());
    preview.push(pure_bidi.to_string());
    preview.push("\x1b[0m".to_string());
    DiscoveredTerminal {
        structured_driver: false,
        driver_kind: Some(format!("pty {ansi} {secret} {bidi} {}", "d".repeat(400))),
        address: format!("{ansi}{bidi}t1 {secret} {}", "a".repeat(400)),
        machine: Some(format!("{bidi}node {secret} {}", "m".repeat(400))),
        name: Some(format!("{ansi}name {secret} {}", "n".repeat(400))),
        origin: TerminalOrigin::SpawnManaged {
            owner_session: format!("{ansi}owner {secret} {}", "o".repeat(400)),
            terminal_name: format!("{bidi}term {secret} {}", "t".repeat(400)),
            workspace: Some(format!("{url} {secret} {}", "w".repeat(5000))),
        },
        state: TerminalLiveState::Exited {
            cause: ExitCause::Lost {
                reason: Some(format!("{ansi}lost {url} {secret} {}", "r".repeat(5000))),
            },
        },
        cwd: format!("{ansi}{url} {secret} {}", "c".repeat(5000)),
        title: format!("{ansi}title {secret} {bidi}{}", "h".repeat(400)),
        argv: vec![
            "claude".to_string(),
            format!("--api-key={secret} {ansi} {bidi} {}", "g".repeat(5000)),
        ],
        labels,
        cols: 80,
        rows: 24,
        agent: Some(format!("{ansi}claude {secret} {bidi}")),
        agent_status: AgentStatus::Idle,
        agent_phase: None,
        current_activity: Some(format!("{ansi}act {secret} {bidi}{}", "v".repeat(400))),
        screen_preview: Some(preview),
        session: Some(SessionAttachment {
            path: format!("{ansi}/tmp/{secret}/session.jsonl{}", "p".repeat(5000)),
            format: SessionFileFormat::GenericJsonl,
            method: SessionDiscoveryMethod::ProcessOpenFd,
            confidence: DiscoveryConfidence::ExactFd,
            native_session_id: Some(format!("{bidi}sid {secret} {}", "s".repeat(400))),
            cwd: Some(format!("{url} {secret} {ansi}{}", "x".repeat(5000))),
        }),
        telemetry: Some(TerminalTelemetrySummary {
            process_count: 2,
            child_count: 1,
            total_rss_kib: 1024,
            active_command: Some(format!(
                "curl {url} {secret} {ansi}{bidi}{}",
                "y".repeat(5000)
            )),
            discovery_status: SessionDiscoveryStatus::ReadFailed {
                reason: format!("denied {url} {secret} {bidi}{}", "z".repeat(5000)),
            },
            session_bytes: Some(10),
            session_mtime_ms: Some(20),
        }),
        turn: 0,
        keep: false,
    }
}
fn assert_terminal_fields_clean(terminal: &DiscoveredTerminal, secret: &str) {
    let check = |label: &str, value: &str, max: usize| {
        assert!(
            value.chars().count() <= max,
            "{label}: {} chars > {max}",
            value.chars().count()
        );
        assert!(
            !has_forbidden_display(value),
            "{label}: forbidden display char in {value:?}"
        );
        assert!(!value.contains(secret), "{label}: secret leaked: {value:?}");
        assert!(
            !value.contains("pw-secret"),
            "{label}: url password leaked: {value:?}"
        );
    };
    check("address", &terminal.address, MAX_TUI_TITLE_CHARS);
    check(
        "machine",
        terminal.machine.as_deref().unwrap_or(""),
        MAX_TUI_TITLE_CHARS,
    );
    check(
        "driver_kind",
        terminal.driver_kind.as_deref().unwrap_or(""),
        MAX_TUI_TITLE_CHARS,
    );
    check(
        "name",
        terminal.name.as_deref().unwrap_or(""),
        MAX_TUI_TITLE_CHARS,
    );
    check("title", &terminal.title, MAX_TUI_TITLE_CHARS);
    check("cwd", &terminal.cwd, 4096);
    for arg in &terminal.argv {
        check("argv", arg, 4096);
    }
    for (key, value) in &terminal.labels {
        check("label key", key, 4096);
        check("label value", value, 4096);
    }
    match &terminal.origin {
        TerminalOrigin::SpawnManaged {
            owner_session,
            terminal_name,
            workspace,
        } => {
            check("owner_session", owner_session, MAX_TUI_TITLE_CHARS);
            check("terminal_name", terminal_name, MAX_TUI_TITLE_CHARS);
            check("workspace", workspace.as_deref().unwrap_or(""), 4096);
        }
        TerminalOrigin::External {} => panic!("expected managed origin"),
    }
    match &terminal.state {
        TerminalLiveState::Exited {
            cause: ExitCause::Lost { reason },
        } => check("exit reason", reason.as_deref().unwrap_or(""), 4096),
        other => panic!("unexpected state: {other:?}"),
    }
    let session = terminal.session.as_ref().expect("session");
    check("session path", &session.path, 4096);
    check(
        "native session id",
        session.native_session_id.as_deref().unwrap_or(""),
        MAX_TUI_TITLE_CHARS,
    );
    check("session cwd", session.cwd.as_deref().unwrap_or(""), 4096);
    let telemetry = terminal.telemetry.as_ref().expect("telemetry");
    check(
        "active_command",
        telemetry.active_command.as_deref().unwrap_or(""),
        4096,
    );
    let SessionDiscoveryStatus::ReadFailed { reason } = &telemetry.discovery_status else {
        panic!("expected read failed telemetry");
    };
    check("read failed reason", reason, 4096);
    check(
        "agent",
        terminal.agent.as_deref().unwrap_or(""),
        MAX_TUI_TITLE_CHARS,
    );
    check(
        "current_activity",
        terminal.current_activity.as_deref().unwrap_or(""),
        120,
    );
}
fn assert_terminal_preview_clean(terminal: &DiscoveredTerminal, secret: &str) {
    assert_eq!(terminal.address.chars().count(), MAX_TUI_TITLE_CHARS);
    assert_eq!(terminal.cwd.chars().count(), 4096);
    assert_eq!(
        terminal
            .current_activity
            .as_deref()
            .map(|s| s.chars().count()),
        Some(120)
    );
    let rows = terminal.screen_preview.as_ref().expect("preview");
    assert_eq!(rows.len(), SCREEN_PREVIEW_MAX_LINES);
    for (index, row) in rows.iter().enumerate() {
        assert!(
            row.chars().count() <= SCREEN_PREVIEW_MAX_LINE_CHARS,
            "preview row too long: {row}"
        );
        assert!(
            !has_forbidden_display(row),
            "forbidden preview char: {row:?}"
        );
        assert!(!row.contains(secret), "preview secret leaked: {row:?}");
        assert!(!row.trim().is_empty(), "preview row must be non-empty");
        assert_eq!(row, row.trim_end(), "preview row must stay trimmed");
        assert!(
            row.contains(&format!("line-{} ", index + 2)),
            "preview tail order: {row:?}"
        );
        assert!(
            !row.contains(&format!("line-{} ", index + 1)),
            "preview dropped head: {row:?}"
        );
    }
    let encoded = serde_json::to_string(terminal).expect("encoded terminal");
    assert!(encoded.contains("[redacted]"), "{encoded}");
    assert!(!encoded.contains(secret) && !encoded.contains("pw-secret"));
}
fn assert_terminal_direct_sanitizers(secret: &str, ansi: &str, bidi: &str) {
    let pure_bidi = "\u{202e}\u{200b}\u{feff}\u{2066}\u{2069}";
    let title = sanitize_title(&format!("{ansi}safe {secret} {bidi}{}", "w".repeat(300)));
    assert_eq!(title.chars().count(), MAX_TUI_TITLE_CHARS);
    assert!(title.contains("safe") && title.contains("[redacted]"));
    assert!(!has_forbidden_display(&title) && !title.contains(secret));
    assert_eq!(
        sanitize_screen_preview(&[
            "\x1b[31ma\x1b[0m".to_string(),
            "  ".to_string(),
            pure_bidi.to_string(),
            "b".to_string(),
        ]),
        Some(vec!["a".to_string(), "b".to_string()])
    );
    assert_eq!(
        extract_screen_preview("\x1b[31ma\x1b[0m\n\n  \n\u{202e}\nb\n"),
        Some(vec!["a".to_string(), "b".to_string()])
    );
}
fn assert_terminal_empty_metadata_filtered(terminal: &DiscoveredTerminal) {
    let pure_bidi = "\u{202e}\u{200b}\u{feff}\u{2066}\u{2069}";
    let pure_ansi = "\x1b[31m\x1b[0m\x1b]2;t\x07\x1bPhidden\x1b\\\u{9d}2;x\u{9c}";
    let mut filtered = DiscoveredTerminal {
        driver_kind: None,
        address: format!("{pure_ansi}t1"),
        machine: None,
        name: None,
        origin: TerminalOrigin::External {},
        state: TerminalLiveState::Live { pid: Some(1) },
        cwd: " ".to_string(),
        title: "\x1b[31m\x1b[0m".to_string(),
        argv: Vec::new(),
        labels: BTreeMap::new(),
        agent: Some(format!("{pure_ansi}{pure_bidi}")),
        current_activity: Some(format!("{pure_bidi}{pure_ansi}")),
        screen_preview: Some(vec![
            pure_bidi.to_string(),
            "\x1b[0m".to_string(),
            "   ".to_string(),
        ]),
        session: None,
        telemetry: None,
        ..terminal.clone()
    };
    filtered.redact_metadata();
    assert_eq!(filtered.agent, None);
    assert_eq!(filtered.current_activity, None);
    assert_eq!(filtered.screen_preview, None);
    assert!(!has_forbidden_display(&filtered.address));
}
#[test]
fn terminal_metadata_ansi_bidi_bounds_behavior_oracle() {
    let secret = "sk-ant-0123456789abcdef";
    let ansi = "\x1b[31mred\x1b[0m\x1b]2;title\x07\x1bPhidden\x1b\\\u{9b}2;x\u{9c}";
    let bidi = "\u{202e}evil\u{200b}\u{feff}\u{2066}iso\u{2069}";
    let url = "https://user:pw-secret@example.com/ws";
    let mut terminal = nasty_terminal_fixture(secret, ansi, bidi, url);
    terminal.redact_metadata();
    assert_terminal_fields_clean(&terminal, secret);
    assert_terminal_preview_clean(&terminal, secret);
    assert_terminal_direct_sanitizers(secret, ansi, bidi);
    assert_terminal_empty_metadata_filtered(&terminal);
}
#[rustfmt::skip]
fn assert_ipc_pool_and_terminal_source(root: &Path) {
    let rel = "crates/spawn-cli/src/serve/ipc/mod.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &[
        r"const IDLE_VERIFY_AFTER: Duration = Duration::from_secs(30);",
        r"fn ensure_connected_inner(&mut self, force_probe: bool) -> Result<&PostgresStore, PoolError> { if self.conn.is_none() { for _ in 0..self.pool.max {",
        r"let needs_probe = force_probe || idle.returned_at.elapsed() >= IDLE_VERIFY_AFTER;",
        r"if !idle.store.is_closed() && (!needs_probe || idle.store.backend_pid().is_ok()) {",
        r"self.reused = true; self.conn = Some(idle.store);",
        r"pub(crate) fn ensure_connected(&mut self) -> Result<&PostgresStore, PoolError> { self.ensure_connected_inner(false) }",
        r"fn into_probed(mut self) -> Result<CheckedOutConn, PoolError> { self.ensure_connected_inner(true)?; Ok(CheckedOutConn { slot: self }) }",
        r"pub(crate) fn with_write<T>( pool: &Arc<RoleConnPool>, op: impl FnOnce(&PostgresStore) -> Result<T, StoreError>, ) -> Result<T, (u16, String)> { let conn = pool .checkout_probed() .map_err(PoolError::status_and_message)?;",
        r"let retry_fresh = conn.was_reused() && matches!(first_err, StoreError::Unreachable(_));",
        r"let evict = self.broken.load(Ordering::Acquire) || std::thread::panicking() || conn.as_ref().is_some_and(PostgresStore::is_closed);",
        r"if guard.idle.len() + guard.in_use <= self.pool.max {",
    ]);
    let rel = "crates/spawn-cli/src/serve/ipc/tests.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &[
        r"fn ipc_pool_zero_io_return_idle_probe_and_dead_eviction() {",
        r"let pid5 = super::with_write(&pool, spawn_postgres::PostgresStore::backend_pid).unwrap();",
        r"let pid6 = slot.ensure_connected().unwrap().backend_pid().unwrap();",
        r"assert!(!slot.was_reused());",
    ]);
    let rel = "crates/spawn-core/src/tui.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &[
        r"const MAX_METADATA_FIELD_CHARS: usize = 4096;",
        r"fn sanitize_metadata_field(raw: &str, max_chars: usize) -> String { crate::redact::redact(&clean_plain_line(raw)) .chars() .take(max_chars) .collect() }",
        r"clean_opt(&mut self.driver_kind, MAX_TUI_TITLE_CHARS); self.address = sanitize_metadata_field(&self.address, MAX_TUI_TITLE_CHARS); clean_opt(&mut self.machine, MAX_TUI_TITLE_CHARS);",
        r"self.labels = self .labels .iter() .map(|(key, value)| (clean(key), clean(value))) .collect();",
        r"clean_opt(&mut session.native_session_id, MAX_TUI_TITLE_CHARS); clean_opt(&mut session.cwd, MAX_METADATA_FIELD_CHARS);",
        r"clean_opt(&mut telemetry.active_command, MAX_METADATA_FIELD_CHARS);",
        r"fn sanitize_title(raw: &str) -> String { crate::redact::redact(&clean_plain_line(raw)) .chars() .take(MAX_TUI_TITLE_CHARS) .collect() }",
        r"fn clean_preview_line(stripped: &str) -> String { let clean: String = stripped .chars() .filter(|ch| !ch.is_control() && !is_display_format_control(*ch)) .collect(); crate::redact::redact(&clean) .trim_end() .chars() .take(SCREEN_PREVIEW_MAX_LINE_CHARS) .collect() }",
        r"pub fn sanitize_screen_preview(lines: &[String]) -> Option<Vec<String>> { let mut cleaned: Vec<String> = lines .iter() .map(|line| clean_preview_line(&strip_ansi(line))) .filter(|line| !line.trim().is_empty()) .collect(); if cleaned.is_empty() { return None; } if cleaned.len() > SCREEN_PREVIEW_MAX_LINES { let drain_end = cleaned.len() - SCREEN_PREVIEW_MAX_LINES; cleaned.drain(..drain_end); } Some(cleaned) }",
        r"fn clean_plain_line(raw: &str) -> String { strip_ansi(raw) .chars() .filter(|ch| !ch.is_control() && !is_display_format_control(*ch)) .collect() }",
        r"fn is_display_format_control(c: char) -> bool { matches!( c, '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}' ) }",
    ]);
    let rel = "crates/spawn-cli/src/agent_cmd.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &[r"for terminal in &mut terminals { terminal.redact_metadata(); }"]);
    let rel = "crates/spawn-host/src/herdr_global.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &[r"discovered.redact_metadata();"]);
    let rel = "crates/spawn-node-proto/src/terminal_bridge.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &[r"discovered.redact_metadata(); discovered }"]);
}
#[rustfmt::skip]
#[test]
fn ipc_pool_and_terminal_metadata_source_contract() { assert_ipc_pool_and_terminal_source(&repo_root()); }
#[rustfmt::skip]
#[test]
fn ipc_pool_and_terminal_metadata_refusal_contract() {
    let root = repo_root();
    assert_ipc_pool_and_terminal_source(&root);
    let rel = "crates/spawn-cli/src/serve/ipc/mod.rs";
    assert_absent_all(&read_normalized(&root, rel), rel, &[
        r"fn checkout_verified_inner(",
        r"idle_for: Option<Duration>",
        r"pub(crate) fn with_write<T>( pool: &Arc<RoleConnPool>, op: impl FnOnce(&PostgresStore) -> Result<T, StoreError>, ) -> Result<T, (u16, String)> { let conn = pool .checkout_verified()",
    ]);
    let rel = "crates/spawn-core/src/tui.rs";
    let tui = read_normalized(&root, rel);
    assert_absent_all(&tui, rel, &[
        r"pub fn redact_metadata(&mut self) { let clean = crate::redact::redact;",
        r"clean_opt(&mut self.driver_kind);",
    ]);
    let title = sanitize_title("\x1b[31m\x1b]2;x\x07\x1bPdcs\x1b\\\u{202e}\u{200b}visible");
    assert_eq!(title, "visible");
    assert!(!has_forbidden_display(&sanitize_title("\u{2066}abc\u{2069}\u{feff}")));
    assert_eq!(terminal_preview_probe_len("\x1b[31mred\x1b[0m"), 1);
}
fn terminal_preview_probe_len(line: &str) -> usize {
    sanitize_screen_preview(&[line.to_string()]).map_or(0, |rows| rows.len())
}
// ===========================================================================
// Spec 52: TtlCache singleflight, generation ordering, and closed ADTs
// ===========================================================================
#[rustfmt::skip]
#[test]
fn ttl_cache_singleflight_generation_and_cap_behavior() {
    use input_cache::{Freshness, KEPT_BYTES_MAX, TtlCache, json_bytes, json_bytes_capped};
    assert_eq!(Freshness::of(Duration::ZERO), Freshness::Now);
    assert_eq!(Freshness::of(Duration::from_nanos(1)), Freshness::Shared);
    let v = json!({"a": "hello", "b": [1, 2, 3]});
    let sz = json_bytes(&v);
    assert!(sz > 0 && sz < KEPT_BYTES_MAX);
    assert_eq!(json_bytes_capped(&v, sz + 16), sz);
    assert_eq!(json_bytes_capped(&v, 4), 5);
    assert_eq!(json_bytes_capped(&json!(null), 32), 32);
    assert_eq!(json_bytes_capped(&json!(null), 31), 32);

    let cache = Arc::new(TtlCache::new(Duration::from_secs(5), 64, |v: &usize, _| *v));
    let loads = Arc::new(AtomicUsize::new(0));
    let bar = Arc::new(Barrier::new(2));
    let handles: Vec<_> = (0..2).map(|_| {
        let (c, b, l) = (Arc::clone(&cache), Arc::clone(&bar), Arc::clone(&loads));
        thread::spawn(move || {
            b.wait();
            *c.get_for_target(5, Freshness::Shared, || {
                l.fetch_add(1, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(40));
                Ok(7usize)
            }).expect("singleflight load")
        })
    }).collect();
    for handle in handles { assert_eq!(handle.join().expect("thread"), 7); }
    assert_eq!(loads.load(Ordering::SeqCst), 1, "shared misses must coalesce");
    let hit = cache.get_for_target(5, Freshness::Shared, || { loads.fetch_add(100, Ordering::SeqCst); Ok(99usize) }).expect("cached hit");
    assert_eq!(*hit, 7);
    assert_eq!(loads.load(Ordering::SeqCst), 1);
    let now = cache.get_for_target(5, Freshness::Now, || Ok(30usize)).expect("fresh load");
    assert_eq!(*now, 30);
    let after_now = cache.get_for_target(5, Freshness::Shared, || Err("must hit fresh kept".to_string())).expect("fresh kept");
    assert_eq!(*after_now, 30);

    let err_cache = TtlCache::new(Duration::from_secs(5), 64, |v: &usize, _| *v);
    assert!(err_cache.get_for_target(6, Freshness::Shared, || Err("boom".to_string())).is_err());
    assert_eq!(*err_cache.get_for_target(6, Freshness::Shared, || Ok(11usize)).expect("failure not cached"), 11);

    let panic_cache = TtlCache::new(Duration::from_secs(5), 64, |v: &usize, _| *v);
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        panic_cache.get_for_target(7, Freshness::Shared, || -> Result<usize, String> { panic!("boom") })
    }));
    assert!(panicked.is_err(), "loader must panic");
    assert_eq!(*panic_cache.get_for_target(7, Freshness::Shared, || Ok(13usize)).expect("panic not cached and slot released"), 13);

    let gen_cache = Arc::new(TtlCache::new(Duration::from_secs(5), 1024, |v: &usize, _| *v));
    let (started_tx, started_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let gc = Arc::clone(&gen_cache);
    let old_loader = thread::spawn(move || {
        *gc.get_for_target(8, Freshness::Shared, || {
            started_tx.send(()).expect("started");
            release_rx.recv().expect("release");
            Ok(100usize)
        }).expect("old loader")
    });
    started_rx.recv().expect("old loader started");
    gen_cache.invalidate_all();
    let fresh = gen_cache.get_for_target(8, Freshness::Shared, || Ok(200usize)).expect("fresh load");
    assert_eq!(*fresh, 200);
    release_tx.send(()).expect("release old loader");
    assert_eq!(old_loader.join().expect("old loader thread"), 100);
    let kept = gen_cache.get_for_target(8, Freshness::Shared, || Err("stale overwrite".to_string())).expect("newer kept survives stale landing");
    assert_eq!(*kept, 200);

    let cap_cache = TtlCache::new(Duration::from_secs(5), 10, |v: &usize, _| *v);
    assert_eq!(*cap_cache.get_for_target(9, Freshness::Shared, || Ok(99usize)).expect("oversize load"), 99);
    assert_eq!(*cap_cache.get_for_target(9, Freshness::Shared, || Ok(10usize)).expect("oversize not kept"), 10);
    assert_eq!(*cap_cache.get_for_target(9, Freshness::Shared, || Err("kept 10".to_string())).expect("exact weight cached"), 10);

    let ttl_cache = TtlCache::new(Duration::from_millis(20), 64, |v: &usize, _| *v);
    assert_eq!(*ttl_cache.get_for_target(10, Freshness::Shared, || Ok(1usize)).expect("first"), 1);
    thread::sleep(Duration::from_millis(50));
    assert_eq!(*ttl_cache.get_for_target(10, Freshness::Shared, || Ok(2usize)).expect("expired"), 2);

    let target_cache = TtlCache::new(Duration::from_secs(5), 64, |v: &usize, _| *v);
    assert_eq!(*target_cache.get_for_target(20, Freshness::Shared, || Ok(20usize)).expect("target 20"), 20);
    assert_eq!(*target_cache.get_for_target(21, Freshness::Shared, || Ok(21usize)).expect("target 21"), 21);
    assert_eq!(*target_cache.get_for_target(20, Freshness::Shared, || Err("hit 20".to_string())).expect("target isolated"), 20);

    let reader_cache = TtlCache::new(Duration::from_secs(5), 64, |v: &usize, _| *v);
    assert_eq!(*reader_cache.get(Freshness::Shared, || Ok(42usize)).expect("reader get"), 42);
    assert_eq!(*reader_cache.get(Freshness::Shared, || Err("hit 42".to_string())).expect("reader hit"), 42);
}
#[rustfmt::skip]
fn assert_ttl_and_closed_adt_source(root: &Path) {
    let rel = "crates/spawn-cli/src/serve/input_cache.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &[
        r"const TARGETS_KEPT: usize = 8;",
        r"pub(super) const KEPT_BYTES_MAX: usize = 1 << 20;",
        r"pub(super) fn json_bytes_capped(value: &Value, cap: usize) -> usize { let mut total = 0usize; if add_json_bytes(value, &mut total, cap) { total } else { cap.saturating_add(1) } }",
        r"pub(super) fn wait(&self) -> Result<Arc<T>, String> { let mut outcome = lock(&self.outcome); loop { if let Some(given) = outcome.as_ref() { return given.clone(); } outcome = self .ended .wait(outcome) .unwrap_or_else(PoisonError::into_inner); } }",
        r"pub(super) fn end(&self, given: Result<Arc<T>, String>) { *lock(&self.outcome) = Some(given); self.ended.notify_all(); }",
        r"fn keep( &mut self, (generation, at): (u64, Instant), value: &Arc<T>, weight: usize, max_bytes: usize, ) { if self.newest > generation { return; } self.newest = generation; self.kept = (weight <= max_bytes).then(|| Kept { at, value: Arc::clone(value), }); }",
        r"pub(super) fn invalidate_all(&self) { let mut state = lock(&self.state); let generation = state.begin(); for slot in &mut state.slots { slot.newest = generation; slot.kept = None; slot.flight = None; } }",
        r"if slot.newest > flight.generation { return slot.kept.as_ref().map_or(WaitDecision::Fallback, |k| { WaitDecision::Take(Arc::clone(&k.value)) }); }",
        r"if given.is_ok() && at.saturating_duration_since(flight.at) >= self.ttl { return WaitDecision::Fallback; }",
        r"if slot .kept .as_ref() .is_some_and(|k| at.saturating_duration_since(k.at) >= self.ttl) { slot.kept = None; }",
        r"state.slots.retain(|s| !s.idle());",
        r"impl<T> Drop for Landing<'_, T> { fn drop(&mut self) { if !self.landed { self.end(&Err(PANICKED.to_string())); } } }",
        r"impl<T> Drop for WaiterHold<'_, T> { fn drop(&mut self) { let mut state = lock(&self.cache.state); let slot = state.slot(self.target); slot.waiters = slot.waiters.saturating_sub(1); } }",
        r"self.get_for_target(super::reader_target(), freshness, load)",
        r"super::give_back_reader,",
        r"let flight = Flight::new(generation, at);",
        r"let given = flight.wait();",
    ]);
    let rel = "crates/spawn-cli/src/serve/feature_map/runtime_obs.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &[
        r"pub(super) struct AttestationCache { lists: RefCell<HashMap<(i64, String), Vec<Value>>>, commits: RefCell<HashMap<Vec<i64>, BTreeSet<String>>>, ca_rows: RefCell<HashMap<Vec<i64>, Vec<Value>>>, }",
        r"fn group_key(missions: &[i64]) -> Vec<i64> { let mut key = missions.to_vec(); key.sort_unstable(); key.dedup(); key }",
        r"if let Some(hit) = cell.and_then(|c| c.borrow().get(&key).cloned()) { return Ok(hit); } let value = load(&key)?; if let Some(c) = cell { c.borrow_mut().insert(key, value.clone()); } Ok(value)",
        r"fn cached_opt_deduplicates_hits_and_normalizes_mission_group_key() {",
    ]);
    let rel = "crates/spawn-cli/src/serve/core_lines.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &[
        r"pub(super) enum FreshnessState { Fresh {}, Stale {}, NotMeasuredYet {}, } impl Default for FreshnessState { fn default() -> Self { Self::Fresh {} } }",
        r"pub(super) freshness: FreshnessState,",
        r#"if matches!(figure.freshness, FreshnessState::Stale {}) { answer["stale"] = json!(true); }"#,
        r"if !matches!(figure.freshness, FreshnessState::NotMeasuredYet {}) { figure.freshness = if status.stale(now_ms) { FreshnessState::Stale {} } else { FreshnessState::Fresh {} }; }",
        r"fn core_lines_ranges_states_and_parts_timing_matrix() {",
    ]);
    let rel = "crates/spawn-cli/src/serve/agent_queue.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &[
        r"enum SendPlan { Direct { policy: SendPolicy }, InterruptFirst { force: bool }, }",
        r"fn send_plan(interrupt: bool, guard: Option<ScreenGuard>, force: bool) -> SendPlan { if interrupt { SendPlan::InterruptFirst { force } } else { SendPlan::Direct { policy: send_policy(guard, force, false), } } }",
        r"let (interrupt, policy) = match spec.plan { SendPlan::Direct { policy } => (None, policy), SendPlan::InterruptFirst { force } => ( Some(run(&TuiAction::Interrupt { timeout_ms: Some(5_000), })?), send_policy(None, force, false), ), };",
    ]);
    let rel = "crates/spawn-core/src/bridge/prompt_state.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &[
        r"pub(super) enum PromptStage { #[default] AwaitingStartup, TrustAnswered, PromptSeen, }",
        r"pub(super) stage: PromptStage,",
        r"stage: PromptStage::AwaitingStartup,",
    ]);
    let rel = "crates/spawn-core/src/bridge/trust.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &[r"progress.stage = PromptStage::TrustAnswered;"]);
    let rel = "crates/spawn-core/src/bridge/launching.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &[
        r"progress.stage = PromptStage::PromptSeen;",
        r"progress.stage == PromptStage::AwaitingStartup",
        r"progress.stage != PromptStage::PromptSeen",
    ]);
}
#[rustfmt::skip]
#[test]
fn ttl_cache_and_closed_adt_source_contract() { assert_ttl_and_closed_adt_source(&repo_root()); }
#[rustfmt::skip]
#[test]
fn ttl_cache_and_closed_adt_refusal_contract() {
    let root = repo_root();
    assert_ttl_and_closed_adt_source(&root);
    let rel = "crates/spawn-cli/src/serve/input_cache.rs";
    assert_absent_all(&read_normalized(&root, rel), rel, &[
        r"self.kept = Some(",
        r"slot.kept = Some(",
        r"if self.newest >= generation",
    ]);
    let rel = "crates/spawn-cli/src/serve/core_lines.rs";
    assert_absent_all(&read_normalized(&root, rel), rel, &[
        r"pub(super) stale: bool",
        r"pub(super) not_measured_yet: bool",
    ]);
    let rel = "crates/spawn-core/src/bridge/prompt_state.rs";
    assert_absent_all(&read_normalized(&root, rel), rel, &[
        r"answered_trust: bool",
        r"prompt_seen: bool",
    ]);
    let rel = "crates/spawn-cli/src/serve/agent_queue.rs";
    assert_absent_all(&read_normalized(&root, rel), rel, &[
        r"do_interrupt: bool",
        r"let guard_after = interrupt.is_none().then_some(spec.expected_guard).flatten();",
    ]);
    let cache = input_cache::TtlCache::new(Duration::from_secs(5), 5, |v: &usize, _| *v);
    assert_eq!(*cache.get_for_target(1, input_cache::Freshness::Shared, || Ok(6usize)).expect("oversize load"), 6);
    assert_eq!(*cache.get_for_target(1, input_cache::Freshness::Shared, || Ok(7usize)).expect("oversize refused"), 7);
}
// ===========================================================================
// Witness contract oracles
// ===========================================================================
#[rustfmt::skip]
#[test]
fn phase17_intent_spec_net_contract_oracle() {
    let root = repo_root();
    assert_family_and_probe_source(&root);
    assert_ipc_pool_and_terminal_source(&root);
    assert_ttl_and_closed_adt_source(&root);
    model_family_cross_segment_aliases_and_unknown_suffixes_behavior();
    probe_segment_dir_boundary_behavior();
    terminal_metadata_ansi_bidi_bounds_behavior_oracle();
    ttl_cache_singleflight_generation_and_cap_behavior();
    assert!(same_model_family("gpt-claude-opus-4", "claude-sonnet-4"));
    assert!(same_model_family("acme-llm-70b", "acme-llm"));
    let policy = boundary_policy(&["**/__probe__/**"]);
    let compiled = CompiledBoundary::new(&policy);
    assert!(compiled.match_directory_exclusion("src").is_none());
    assert!(compiled.match_directory_exclusion("src/__probe__").is_some());
}
