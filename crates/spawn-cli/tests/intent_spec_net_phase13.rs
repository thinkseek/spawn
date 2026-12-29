//! Phase-13 executable `.intent` spec-net oracle tests for production invariants:
//! boundary-matcher-slash-normalization-and-wildcard-precedence,
//! discovered-terminal-metadata-redaction, and
//! pool-idle-probe-home-store-reuse-and-preflight-fsmonitor.
//!
//! Verifies all 64 workspace `.intent` specifications through the real
//! `spawn-core` DSL compiler/verifier, asserts every witness anchors a real
//! test oracle, enforces real `#[test]` oracles for the three new specs,
//! rejects adversarial mutations of them, and exercises their invariants against
//! real source contracts and real `spawn-core` behavior.
use spawn_core::agent_events::{
    DiscoveryConfidence, SessionAttachment, SessionDiscoveryMethod, SessionDiscoveryStatus,
    SessionFileFormat, TerminalTelemetrySummary,
};
use spawn_core::coord::{
    Acceptance, IntentChain, IntentSpec, IntentViolation, NonEmpty, Text, TightnessCheck,
    TightnessCheckKind, Witness, WitnessOracle, contract_intent_violations, parse_intent_document,
    parse_intent_dsl, verify_intent_chain,
};
use spawn_core::feature_coverage::{
    BoundaryPolicy, CompiledBoundary, ExclusionRule, match_exclusion,
};
use spawn_core::port::AgentStatus;
use spawn_core::tui::{DiscoveredTerminal, ExitCause, TerminalLiveState, TerminalOrigin};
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
        "spec/intent/boundary-matcher-slash-normalization-and-wildcard-precedence.intent",
        "boundary-matcher-slash-normalization-and-wildcard-precedence",
    ),
    (
        "spec/intent/discovered-terminal-metadata-redaction.intent",
        "discovered-terminal-metadata-redaction",
    ),
    (
        "spec/intent/pool-idle-probe-home-store-reuse-and-preflight-fsmonitor.intent",
        "pool-idle-probe-home-store-reuse-and-preflight-fsmonitor",
    ),
];
#[rustfmt::skip]
const BOUNDARY_HOLDS: &[&[&str]] = &[
    &["p_matcher_agreement", "p_source_contract", "p_behavioral_oracle"],
    &["p_empty_segment_rejection", "p_source_contract", "p_behavioral_oracle"],
    &["p_double_slash_glob", "p_source_contract", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const BOUNDARY_MUST_NOT: &[&[&str]] = &[
    &["c_shallow_trim"],
    &["c_empty_segment_accept"],
    &["c_star_literal_shadow"],
];
#[rustfmt::skip]
const REDACTION_HOLDS: &[&[&str]] = &[
    &["p_redact_metadata_secrets", "p_cli_ls_redacts", "p_behavioral_oracle"],
    &["p_cli_ls_redacts", "p_behavioral_oracle"],
    &["p_host_and_bridge_redact", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const REDACTION_MUST_NOT: &[&[&str]] = &[
    &["c_secret_leak"],
    &["c_inline_sanitize"],
    &["c_unredacted_discovery"],
];
#[rustfmt::skip]
const POOL_HOME_PREFLIGHT_HOLDS: &[&[&str]] = &[
    &["p_pool_zero_io_evict", "p_behavioral_oracle"],
    &["p_home_store_reuse", "p_behavioral_oracle"],
    &["p_preflight_fsmonitor", "p_handoff_nofollow", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const POOL_HOME_PREFLIGHT_MUST_NOT: &[&[&str]] = &[
    &["c_pool_drop_probe"],
    &["c_home_reopen"],
    &["c_fsmonitor_or_symlink"],
];
#[rustfmt::skip]
fn witness_maps(label: &str) -> (&'static [&'static [&'static str]], &'static [&'static [&'static str]]) {
    match label {
        "spec/intent/boundary-matcher-slash-normalization-and-wildcard-precedence.intent" => (BOUNDARY_HOLDS, BOUNDARY_MUST_NOT),
        "spec/intent/discovered-terminal-metadata-redaction.intent" => (REDACTION_HOLDS, REDACTION_MUST_NOT),
        "spec/intent/pool-idle-probe-home-store-reuse-and-preflight-fsmonitor.intent" => (POOL_HOME_PREFLIGHT_HOLDS, POOL_HOME_PREFLIGHT_MUST_NOT),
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
fn phase13_all_40_specs_verify_strictly_and_anchor_real_oracles() {
    let root = repo_root();
    let (real_fns, real_targets) = real_rust_test_names(&root);
    let mut real_tests = real_fns.clone();
    real_tests.extend(real_targets);
    assert!(
        real_fns.contains("phase13_intent_spec_net_contract_oracle"),
        "phase13 oracle test function must be discovered"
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
fn phase13_new_specs_verify_and_anchor_every_rule() {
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
fn phase13_specs_reject_adversarial_mutations_for_every_witness() {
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
// ===========================================================================
// Spec 38: Boundary matcher slash normalization and wildcard precedence
// ===========================================================================
#[rustfmt::skip]
fn assert_boundary_matcher_source(root: &Path) {
    let rel = "crates/spawn-core/src/feature_coverage.rs";
    let coverage = read_normalized(root, rel);
    assert_contains_all(
        &coverage,
        rel,
        &[
            r"pub fn match_exclusion(&self, path: &str) -> Option<&'a ExclusionRule> { let normalized = normalize_match_slashes(path); let trimmed = normalized.as_ref(); let basename = trimmed.rsplit('/').next().unwrap_or(trimmed); self.rules .iter() .find_map(|(rule, pat)| pat.matches(trimmed, basename).then_some(*rule)) }",
            r"pub fn match_directory_exclusion(&self, dir_rel: &str) -> Option<&'a ExclusionRule> { let normalized = normalize_match_slashes(dir_rel); self.rules .iter() .find_map(|(rule, pat)| pat.matches_dir(normalized.as_ref()).then_some(*rule)) }",
            r#"fn normalize_match_slashes(raw: &str) -> Cow<'_, str> { let trimmed = raw.trim_matches('/'); if trimmed.contains("//") { Cow::Owned( trimmed .split('/') .filter(|part| !part.is_empty()) .collect::<Vec<_>>() .join("/"), ) } else { Cow::Borrowed(trimmed)"#,
            r"pub fn match_exclusion<'a>(policy: &'a BoundaryPolicy, path: &str) -> Option<&'a ExclusionRule> { let normalized = normalize_match_slashes(path); let trimmed = normalized.as_ref(); policy .exclusions .iter() .find(|rule| valid_boundary_pattern(&rule.pattern) && glob_matches(&rule.pattern, trimmed))",
            r"let pattern_norm = normalize_match_slashes(pattern);",
            r"let path_norm = normalize_match_slashes(path);",
            r"if pi < p.len() && p[pi] == *qmark { pi += 1; ti += 1; } else if pi < p.len() && p[pi] == *star { star_idx = Some(pi); match_idx = ti; pi += 1; } else if pi < p.len() && p[pi] == t[ti] { pi += 1; ti += 1; }",
        ],
    );
    let rel = "crates/spawn-core/src/feature_coverage_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_all(
        &tests,
        rel,
        &[
            r#"fn compiled_and_free_boundary_matchers_agree_on_normalized_patterns_and_paths() { let patterns = [ "a//**", "a/**/b", "**/x", "**/x/**", "**/*", "**/?", "a/**", "a/b", "/a/**", "a/", ]; let paths = [ "a", "a/b", "a/x", "a/x/b", "a//b", "/a/b/", "a/b/c", "x", "**", "a/**", "", ];"#,
            r#"fn boundary_matchers_normalize_slashes_and_reject_empty_segment_rules() { let invalid = boundary_with(&["a//**"]); let compiled = CompiledBoundary::new(&invalid); for path in ["a", "a/x", "/a/x/"] { assert!(compiled.match_exclusion(path).is_none()); assert!(match_exclusion(&invalid, path).is_none()); } assert!(glob_matches("a//**", "a") && glob_matches("a//**", "a/x")); assert!(glob_matches("**/*", "a/**"));"#,
            r#"fn glob_matches_handles_double_slash_before_trailing_double_star() { assert!(glob_matches("a//**", "a")); assert!(!glob_matches("a//**", "b"));"#,
        ],
    );
}
#[rustfmt::skip]
fn boundary_policy(patterns: &[&str]) -> BoundaryPolicy {
    let mut policy = BoundaryPolicy::default_generic_boundary("test");
    policy.exclusions = patterns
        .iter()
        .enumerate()
        .map(|(index, pattern)| ExclusionRule {
            id: format!("rule-{index}"),
            pattern: (*pattern).to_string(),
            category: "test".to_string(),
            reason: "test".to_string(),
        })
        .collect();
    policy
}
#[rustfmt::skip]
fn assert_boundary_matcher_behavior() {
    for (pattern, path, matched) in [
        ("a*", "a*b", true),
        ("**/x", "/x/", true),
        ("a/**/b", "/a//x/b/", true),
        ("a/**/b", "a/b", true),
        ("a/**/b", "a/y/c", false),
        ("a//**", "a", false),
        ("a//**", "a/x", false),
    ] {
        let policy = boundary_policy(&[pattern]);
        let compiled = CompiledBoundary::new(&policy);
        assert_eq!(compiled.match_exclusion(path).is_some(), matched, "compiled {pattern:?} vs {path:?}");
        assert_eq!(match_exclusion(&policy, path).is_some(), matched, "free {pattern:?} vs {path:?}");
    }
    let policy = boundary_policy(&["a/**/b", "**/x"]);
    let compiled = CompiledBoundary::new(&policy);
    for path in ["a/b", "a/x/b", "a//x/b", "/a/x/b/", "x", "/x/", "a/x"] {
        assert_eq!(
            compiled.match_exclusion(path).map(|rule| rule.id.as_str()),
            match_exclusion(&policy, path).map(|rule| rule.id.as_str()),
            "path {path:?}"
        );
    }
}
// ===========================================================================
// Spec 39: Discovered terminal metadata redaction
// ===========================================================================
#[rustfmt::skip]
fn assert_redact_metadata_core(root: &Path) {
    let rel = "crates/spawn-core/src/tui.rs";
    let tui = read_normalized(root, rel);
    assert_contains_all(
        &tui,
        rel,
        &[
            r"pub fn redact_metadata(&mut self) { let clean = |raw: &str| sanitize_metadata_field(raw, MAX_METADATA_FIELD_CHARS); let clean_opt = |value: &mut Option<String>, cap: usize| { if let Some(text) = value { *text = sanitize_metadata_field(text, cap); } }; clean_opt(&mut self.driver_kind, MAX_TUI_TITLE_CHARS); self.address = sanitize_metadata_field(&self.address, MAX_TUI_TITLE_CHARS); clean_opt(&mut self.machine, MAX_TUI_TITLE_CHARS); self.name = self.name.as_deref().map(sanitize_title); self.cwd = clean(&self.cwd); self.title = sanitize_title(&self.title); self.argv = self.argv.iter().map(|arg| clean(arg)).collect(); self.labels = self .labels .iter() .map(|(key, value)| (clean(key), clean(value))) .collect(); self.agent = self .agent .as_deref() .map(sanitize_title) .filter(|s| !s.is_empty()); self.current_activity = self .current_activity .as_deref() .map(|s| sanitize_title(s).chars().take(120).collect()) .filter(|s: &String| !s.is_empty()); self.screen_preview = self .screen_preview .as_deref() .and_then(sanitize_screen_preview);",
            r"match &mut self.origin { TerminalOrigin::SpawnManaged { owner_session, terminal_name, workspace, } => { *owner_session = sanitize_metadata_field(owner_session, MAX_TUI_TITLE_CHARS); *terminal_name = sanitize_metadata_field(terminal_name, MAX_TUI_TITLE_CHARS); clean_opt(workspace, MAX_METADATA_FIELD_CHARS); } TerminalOrigin::External {} => {} }",
            r"if let TerminalLiveState::Exited { cause: ExitCause::Lost { reason: Some(reason), }, } = &mut self.state { *reason = clean(reason); }",
            r"if let Some(session) = &mut self.session { session.path = clean(&session.path); clean_opt(&mut session.native_session_id, MAX_TUI_TITLE_CHARS); clean_opt(&mut session.cwd, MAX_METADATA_FIELD_CHARS); }",
            r"if let Some(telemetry) = &mut self.telemetry { clean_opt(&mut telemetry.active_command, MAX_METADATA_FIELD_CHARS); if let crate::agent_events::SessionDiscoveryStatus::ReadFailed { reason } = &mut telemetry.discovery_status { *reason = clean(reason); } }",
        ],
    );
    let rel = "crates/spawn-node-proto/tests/node_protocol_v1.rs";
    let protocol = read_normalized(root, rel);
    assert_contains_all(
        &protocol,
        rel,
        &[
            r"fn discovered_terminal_metadata_redacts_embedded_secrets() {",
            r#"let discovered = summary.to_discovered("n1"); let encoded = serde_json::to_string(&discovered).unwrap(); assert!(encoded.contains("[redacted]"), "{encoded}"); for leaked in [secret, "pw-secret"] { assert!(!encoded.contains(leaked), "leaked {leaked:?}: {encoded}");"#,
        ],
    );
}
#[rustfmt::skip]
fn assert_cli_ls_redaction(root: &Path) {
    let rel = "crates/spawn-cli/src/agent_cmd.rs";
    let cli = read_normalized(root, rel);
    assert_contains_all(&cli, rel, &[r"for terminal in &mut terminals { terminal.redact_metadata(); }"]);
}
#[rustfmt::skip]
fn assert_discovery_redaction(root: &Path) {
    let rel = "crates/spawn-host/src/herdr_global.rs";
    let herdr = read_normalized(root, rel);
    assert_contains_all(
        &herdr,
        rel,
        &[
            r"let mut discovered = DiscoveredTerminal { structured_driver: false, driver_kind: None, address, machine,",
            r#"keep: item["keep"].as_bool().unwrap_or(false), }; discovered.redact_metadata(); Ok(Some(discovered))"#,
        ],
    );
    let rel = "crates/spawn-node-proto/src/terminal_bridge.rs";
    let bridge = read_normalized(root, rel);
    assert_contains_all(
        &bridge,
        rel,
        &[
            r"pub fn to_discovered(&self, node_name: &str) -> DiscoveredTerminal {",
            r"let mut discovered = DiscoveredTerminal { structured_driver: self.structured_driver,",
            r"keep: self.keep, }; discovered.redact_metadata(); discovered }",
        ],
    );
}
#[rustfmt::skip]
fn assert_redacted_terminal_behavior() {
    let secret = "sk-ant-0123456789abcdef";
    let url = "https://user:pw-secret@example.com/ws";
    let mut labels = BTreeMap::new();
    labels.insert("spawn.carrier".into(), format!("Bearer tok-{secret}"));
    labels.insert(format!("{secret}.key"), "value".into());
    let mut terminal = DiscoveredTerminal {
        structured_driver: false,
        driver_kind: Some(format!("pty {secret}")),
        address: "t1".into(),
        machine: None,
        name: Some(format!("name {secret}")),
        origin: TerminalOrigin::SpawnManaged {
            owner_session: format!("owner {secret}"),
            terminal_name: "t1".into(),
            workspace: Some(format!("ws {url}")),
        },
        state: TerminalLiveState::Exited {
            cause: ExitCause::Lost { reason: Some(format!("lost {secret}")) },
        },
        cwd: format!("/home/u/{secret}"),
        title: format!("title {secret}"),
        argv: vec!["claude".into(), format!("--api-key={secret}"), url.into()],
        labels,
        cols: 80,
        rows: 24,
        agent: Some(format!("claude {secret}")),
        agent_status: AgentStatus::Idle,
        agent_phase: None,
        current_activity: Some(format!("act {secret}")),
        screen_preview: Some(vec![format!("screen {secret}")]),
        session: Some(SessionAttachment {
            path: format!("/tmp/{secret}/session.jsonl"),
            format: SessionFileFormat::GenericJsonl,
            method: SessionDiscoveryMethod::ProcessOpenFd,
            confidence: DiscoveryConfidence::ExactFd,
            native_session_id: Some(secret.to_string()),
            cwd: Some(format!("{url} {secret}")),
        }),
        telemetry: Some(TerminalTelemetrySummary {
            process_count: 2,
            child_count: 1,
            total_rss_kib: 1024,
            active_command: Some(format!("curl {url} {secret}")),
            discovery_status: SessionDiscoveryStatus::ReadFailed {
                reason: format!("denied {secret}"),
            },
            session_bytes: Some(10),
            session_mtime_ms: Some(20),
        }),
        turn: 0,
        keep: false,
    };
    terminal.redact_metadata();
    let encoded = serde_json::to_string(&terminal).expect("discovered json");
    assert!(encoded.contains("[redacted]"), "{encoded}");
    assert!(!encoded.contains(secret), "leaked {secret:?}: {encoded}");
    assert!(!encoded.contains("pw-secret"), "leaked url password: {encoded}");
    assert!(terminal.labels.keys().all(|key| !key.contains(secret)));
    assert!(terminal.argv.iter().all(|arg| !arg.contains(secret)));
}
// ===========================================================================
// Spec 40: IPC pool zero-I/O probe, home store reuse, preflight fsmonitor
// ===========================================================================
#[rustfmt::skip]
fn assert_ipc_pool_source(root: &Path) {
    let rel = "crates/spawn-cli/src/serve/ipc/mod.rs";
    let pool = read_normalized(root, rel);
    assert_contains_all(
        &pool,
        rel,
        &[
            r"const IDLE_VERIFY_AFTER: Duration = Duration::from_secs(30);",
            r"struct IdleConn { store: PostgresStore, returned_at: Instant, } struct PoolState { idle: Vec<IdleConn>, in_use: usize, }",
            r"pub(crate) struct PoolSlot { pool: Arc<RoleConnPool>, conn: Option<PostgresStore>, reused: bool, broken: AtomicBool, }",
            r"let evict = self.broken.load(Ordering::Acquire) || std::thread::panicking() || conn.as_ref().is_some_and(PostgresStore::is_closed);",
            r"guard.idle.push(IdleConn { store, returned_at: Instant::now(), });",
            r"fn ensure_connected_inner(&mut self, force_probe: bool) -> Result<&PostgresStore, PoolError> { if self.conn.is_none() { for _ in 0..self.pool.max { let popped = { self.pool.lock_state().idle.pop() }; let Some(idle) = popped else { break; }; let needs_probe = force_probe || idle.returned_at.elapsed() >= IDLE_VERIFY_AFTER; if !idle.store.is_closed() && (!needs_probe || idle.store.backend_pid().is_ok()) { self.reused = true; self.conn = Some(idle.store); return Ok(self.conn.as_ref().expect(",
            r"pub(crate) fn age_idle_for_test(&self, age: Duration) { let mut guard = self.lock_state(); for idle in &mut guard.idle { if let Some(earlier) = idle.returned_at.checked_sub(age) { idle.returned_at = earlier; } } }",
            r"let conn = pool .checkout_verified() .map_err(PoolError::status_and_message)?; match op(&conn) { Ok(value) => Ok(value), Err(first_err) => { conn.mark_broken(); let retry_fresh = conn.was_reused() && matches!(first_err, StoreError::Unreachable(_)); drop(conn); if !retry_fresh { return Err((500, first_err.to_string())); } let fresh = pool .checkout_probed() .map_err(PoolError::status_and_message)?; op(&fresh).map_err(|err| { fresh.mark_broken(); (500, err.to_string()) })",
            r"pub(crate) fn with_write<T>( pool: &Arc<RoleConnPool>, op: impl FnOnce(&PostgresStore) -> Result<T, StoreError>, ) -> Result<T, (u16, String)> { let conn = pool .checkout_probed() .map_err(PoolError::status_and_message)?;",
        ],
    );
    let rel = "crates/spawn-cli/src/serve/ipc/tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_all(
        &tests,
        rel,
        &[
            r"fn ipc_pool_zero_io_return_idle_probe_and_dead_eviction() {",
            r"// 2. Closed connection is evicted by PoolSlot::drop via zero-I/O is_closed() even without mark_broken().",
            r"let c1 = pool.checkout_verified().unwrap(); assert!(!c1.is_closed()); let pid1 = c1.backend_pid().unwrap(); drop(c1); let c2 = pool.checkout_verified().unwrap(); assert!(c2.was_reused_for_test()); assert_eq!(c2.backend_pid().unwrap(), pid1); assert_eq!(pool.open_conns(), 1); assert_eq!(pool.peak_open_conns(), 1);",
            r"let pid_after_retry = super::with_read(&pool, spawn_postgres::PostgresStore::backend_pid).unwrap(); assert_ne!(pid_after_retry, pid3); assert_eq!(pool.stats(), (0, 1));",
            r"pool.age_idle_for_test(Duration::from_mins(1)); let c4 = pool.checkout_verified().unwrap(); assert!(!c4.was_reused_for_test());",
        ],
    );
}
#[rustfmt::skip]
fn assert_home_store_reuse_source(root: &Path) {
    let rel = "crates/spawn-cli/src/serve/home.rs";
    let home = read_normalized(root, rel);
    assert_contains_all(
        &home,
        rel,
        &[
            r"let nodes = super::merged_nodes(&store); let alerts = crate::alerts::active_window(&store, None).map(|mut rows| { super::retain_active_alerts(&mut rows); rows }); Ok(CoreReads { agents, remote_agents, follow_ups, restarts_24h, now_ms, home_facts, triage, nodes, alerts, })",
        ],
    );
}
#[rustfmt::skip]
fn assert_preflight_git_hardening_source(root: &Path) {
    let rel = "crates/spawn-cli/src/coord_cli/mod.rs";
    let coord = read_normalized(root, rel);
    assert_contains_all(
        &coord,
        rel,
        &[
            r#"pub(crate) fn git_capture_bounded(root: Option<&Path>, args: &[&str], cap: usize) -> Result<Vec<u8>, String> { let (rendered, mut cmd) = (args.join(" "), crate::sources::controller_git()); if let Some(root) = root { cmd.arg("-C").arg(root); } cmd.args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null", "-c", "core.attributesFile=/dev/null"]).args(args).stdout(Stdio::piped()).stderr(Stdio::piped());"#,
            r#"if read.is_err() || out.len() > cap { let _ = child.kill(); let _ = child.wait(); let _ = err_reader.join(); return Err(format!("git {rendered}: stdout is over {cap} bytes")); }"#,
        ],
    );
    let rel = "crates/spawn-cli/src/coord_cli/preflight.rs";
    let preflight = read_normalized(root, rel);
    assert_contains_all(
        &preflight,
        rel,
        &[
            r"fn git_capture(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> { super::git_capture_bounded(Some(root), args, MAX_REGISTRY_BYTES) }",
            r#"let args = [ "diff", "--no-ext-diff", "--name-only", "-z", "--diff-filter=ACMR", "--end-of-options", &spec, ]; let diff = git_capture(root, &args)?;"#,
            r"fn preflight_git_ignores_repo_fsmonitor_hook() {",
            r#"assert_eq!(command(&["--repo-root".to_string(), repo_s.to_string()]), Ok(0)); assert!(!marker.exists(), "preflight must not run repo-local fsmonitor");"#,
        ],
    );
}
#[rustfmt::skip]
fn assert_handoff_seal_source(root: &Path) {
    let rel = "crates/spawn-cli/src/deliver/seal.rs";
    let seal = read_normalized(root, rel);
    assert_contains_all(
        &seal,
        rel,
        &[
            r"fn read_regular_file_capped(path: &std::path::Path, cap: usize, what: &str) -> std::io::Result<Vec<u8>> { let flags = rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::CLOEXEC;",
            r"if !file.metadata()?.file_type().is_file() { return Err(bad()); }",
            r#"let bytes = match read_regular_file_capped(path, RECORD_CAP, "a handoff") { Ok(bytes) => bytes, Err(error) if error.kind() == std::io::ErrorKind::NotFound => { return invalid(format!("there is no `{shown}`")); } Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => { return invalid(format!("`{shown}` is not a regular file")); }"#,
            r"fn preflight_file_rejects_symlink_and_non_regular() {",
            r#"std::os::unix::fs::symlink(&golden, &link).unwrap(); assert!(matches!(preflight_file(&link, None), Ok(HandoffPreflight::Invalid { violations }) if violations[0].contains("not a regular file")));"#,
        ],
    );
}
// ===========================================================================
// Witness contract oracles
// ===========================================================================
#[rustfmt::skip]
#[test]
fn boundary_matcher_slash_normalization_source_contract() {
    let root = repo_root();
    assert_boundary_matcher_source(&root);
    assert_boundary_matcher_behavior();
}
#[rustfmt::skip]
#[test]
fn discovered_terminal_metadata_redaction_source_contract() {
    let root = repo_root();
    assert_redact_metadata_core(&root);
    assert_cli_ls_redaction(&root);
    assert_redacted_terminal_behavior();
}
#[rustfmt::skip]
#[test]
fn discovered_terminal_metadata_discovery_source_contract() {
    let root = repo_root();
    assert_discovery_redaction(&root);
    assert_redacted_terminal_behavior();
}
#[rustfmt::skip]
#[test]
fn pool_home_preflight_fsmonitor_source_contract() {
    let root = repo_root();
    assert_ipc_pool_source(&root);
    assert_home_store_reuse_source(&root);
    assert_preflight_git_hardening_source(&root);
    assert_handoff_seal_source(&root);
}
#[rustfmt::skip]
#[test]
fn boundary_matcher_slash_normalization_refusal_contract() {
    let root = repo_root();
    assert_boundary_matcher_source(&root);
    assert_boundary_matcher_behavior();
    let rel = "crates/spawn-core/src/feature_coverage.rs";
    let coverage = read_normalized(&root, rel);
    assert_absent_all(
        &coverage,
        rel,
        &[
            r"pub fn match_exclusion(&self, path: &str) -> Option<&'a ExclusionRule> { let trimmed = path.trim_end_matches('/');",
            r"pub fn match_exclusion<'a>(policy: &'a BoundaryPolicy, path: &str) -> Option<&'a ExclusionRule> { let trimmed = path.trim_end_matches('/'); policy .exclusions .iter() .find(|rule| valid_boundary_pattern(&rule.pattern) && glob_matches(&rule.pattern, trimmed))",
            r"pub(crate) fn glob_matches(pattern: &str, path: &str) -> bool { let trimmed = pattern.trim_end_matches('/');",
            r"let candidate_parts = Segments::from_split(path.trim_end_matches('/'));",
            r"if pi < p.len() && (p[pi] == *qmark || p[pi] == t[ti]) { pi += 1; ti += 1; } else if pi < p.len() && p[pi] == *star {",
        ],
    );
}
#[rustfmt::skip]
#[test]
fn discovered_terminal_metadata_redaction_refusal_contract() {
    let root = repo_root();
    assert_redact_metadata_core(&root);
    assert_cli_ls_redaction(&root);
    assert_discovery_redaction(&root);
    assert_redacted_terminal_behavior();
    let rel = "crates/spawn-cli/src/agent_cmd.rs";
    let cli = read_normalized(&root, rel);
    assert_absent_all(
        &cli,
        rel,
        &[
            r"terminal.title = spawn_core::tui::sanitize_title(&terminal.title); terminal.agent = terminal .agent .as_deref() .map(spawn_core::tui::sanitize_title) .filter(|s| !s.is_empty());",
            r"terminal.screen_preview = terminal .screen_preview .as_deref() .and_then(spawn_core::tui::sanitize_screen_preview);",
        ],
    );
    let rel = "crates/spawn-host/src/herdr_global.rs";
    assert_absent_all(
        &read_normalized(&root, rel),
        rel,
        &[r#"keep: item["keep"].as_bool().unwrap_or(false), }))"#],
    );
    let rel = "crates/spawn-node-proto/src/terminal_bridge.rs";
    assert_absent_all(
        &read_normalized(&root, rel),
        rel,
        &[r"telemetry: self.telemetry.clone(), turn: self.turn, keep: self.keep, } } }"],
    );
}
#[rustfmt::skip]
#[test]
fn pool_home_preflight_fsmonitor_refusal_contract() {
    let root = repo_root();
    assert_ipc_pool_source(&root);
    assert_home_store_reuse_source(&root);
    assert_preflight_git_hardening_source(&root);
    assert_handoff_seal_source(&root);
    let rel = "crates/spawn-cli/src/serve/ipc/mod.rs";
    assert_absent_all(
        &read_normalized(&root, rel),
        rel,
        &[
            r"conn.as_ref().is_some_and(|s| s.backend_pid().is_err());",
            r"struct PoolState { idle: Vec<PostgresStore>, in_use: usize, }",
            r"pub(crate) fn checkout_verified(self: &Arc<Self>) -> Result<CheckedOutConn, PoolError> { for _ in 0..=self.max { let conn = self.checkout()?; if !conn.was_reused() || conn.backend_pid().is_ok() { return Ok(conn); }",
            r"let conn = pool.checkout().map_err(PoolError::status_and_message)?;",
        ],
    );
    let rel = "crates/spawn-cli/src/serve/home.rs";
    assert_absent_all(
        &read_normalized(&root, rel),
        rel,
        &[
            r#"drop(store); Ok(CoreReads { agents, remote_agents, follow_ups, restarts_24h, now_ms, home_facts, triage, nodes: super::nodes().map(|mut answer| answer["nodes"].take()), alerts: super::alerts("active=1"), })"#,
            r#"nodes: super::nodes().map(|mut answer| answer["nodes"].take()),"#,
        ],
    );
    let rel = "crates/spawn-cli/src/coord_cli/preflight.rs";
    assert_absent_all(
        &read_normalized(&root, rel),
        rel,
        &[r#"let output = std::process::Command::new("git") .arg("-C") .arg(root) .args(args) .output() .map_err(|e| format!("git {rendered}: {e}"))?;"#],
    );
    let rel = "crates/spawn-cli/src/deliver/seal.rs";
    assert_absent_all(
        &read_normalized(&root, rel),
        rel,
        &[
            r"let meta = match std::fs::symlink_metadata(path) { Ok(m) => m,",
            r"let mut bytes = Vec::new(); std::fs::File::open(path)",
        ],
    );
}
#[rustfmt::skip]
#[test]
fn phase13_intent_spec_net_contract_oracle() {
    let root = repo_root();
    assert_boundary_matcher_source(&root);
    assert_boundary_matcher_behavior();
    assert_redact_metadata_core(&root);
    assert_cli_ls_redaction(&root);
    assert_discovery_redaction(&root);
    assert_redacted_terminal_behavior();
    assert_ipc_pool_source(&root);
    assert_home_store_reuse_source(&root);
    assert_preflight_git_hardening_source(&root);
    assert_handoff_seal_source(&root);
}
