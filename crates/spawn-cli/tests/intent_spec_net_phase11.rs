//! Phase-11 executable `.intent` spec-net oracle tests for production invariants:
//! postgres-pgpass-lock-order-and-retry, ansi-dcs-bidi-protected-and-codegraph-caps,
//! and deploy-heredoc-git-config-and-push-hardening.
//!
//! Verifies all 64 workspace `.intent` specifications through the real
//! `spawn-core` DSL compiler/verifier, asserts every witness anchors a real
//! test oracle, enforces real `#[test]` oracles for the three new specs,
//! rejects adversarial mutations of them, and exercises their invariants against
//! real source contracts and real `spawn-core`, `spawn-codegraph`, and
//! `spawn-postgres` behavior.
use spawn_core::coord::{
    Acceptance, IntentChain, IntentSpec, IntentViolation, NonEmpty, ProtectedList, RepoPath, Text,
    TightnessCheck, TightnessCheckKind, Witness, WitnessOracle, contract_intent_violations,
    find_test_env_in_production, parse_intent_document, parse_intent_dsl, verify_intent_chain,
};
use spawn_core::feature_coverage::{
    BoundaryPolicy, CompiledBoundary, ExclusionRule, match_exclusion,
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
        "spec/intent/postgres-pgpass-lock-order-and-retry.intent",
        "postgres-pgpass-lock-order-and-retry",
    ),
    (
        "spec/intent/ansi-dcs-bidi-protected-and-codegraph-caps.intent",
        "ansi-dcs-bidi-protected-and-codegraph-caps",
    ),
    (
        "spec/intent/deploy-heredoc-git-config-and-push-hardening.intent",
        "deploy-heredoc-git-config-and-push-hardening",
    ),
];
#[rustfmt::skip]
const POSTGRES_HOLDS: &[&[&str]] = &[
    &["p_pgpass_single_fd", "p_pgpass_source"],
    &["p_admission_lock_order", "p_admission_source"],
    &["p_retry_cache", "p_unit_retry", "p_unit_cache", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const POSTGRES_MUST_NOT: &[&[&str]] = &[
    &["c_pgpass_unsafe_read"],
    &["c_admission_lock_inversion"],
    &["c_retry_cache_bypass"],
];
#[rustfmt::skip]
const ANSI_HOLDS: &[&[&str]] = &[
    &["p_env_hygiene_braced", "p_env_hygiene_clean", "p_source_contract", "p_behavioral_oracle"],
    &["p_ansi_controls", "p_tui_sgr", "p_source_contract", "p_behavioral_oracle"],
    &["p_tui_bidi", "p_source_contract", "p_behavioral_oracle"],
    &["p_protected_separators", "p_protected_malformed", "p_source_contract", "p_behavioral_oracle"],
    &["p_codegraph_caps", "p_source_contract", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const ANSI_MUST_NOT: &[&[&str]] = &[
    &["c_env_hygiene_brace_hide"],
    &["c_ansi_control_leak"],
    &["c_protected_fail_open"],
    &["c_codegraph_oversize_dispatch"],
];
#[rustfmt::skip]
const DEPLOY_HOLDS: &[&[&str]] = &[
    &["p_heredoc_tokenizer", "p_behavioral_oracle"],
    &["p_gitconfig_normalize", "p_behavioral_oracle"],
    &["p_boundary_glob", "p_boundary_source", "p_behavioral_oracle"],
    &["p_raw_archive_bounds", "p_unit_raw_archive", "p_unit_push_curl", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const DEPLOY_MUST_NOT: &[&[&str]] = &[
    &["c_heredoc_or_gitconfig_bypass"],
    &["c_heredoc_or_gitconfig_bypass"],
    &["c_boundary_or_sandbox_bypass"],
    &["c_raw_archive_or_push_curl_bypass"],
];
#[rustfmt::skip]
fn witness_maps(label: &str) -> (&'static [&'static [&'static str]], &'static [&'static [&'static str]]) {
    match label {
        "spec/intent/postgres-pgpass-lock-order-and-retry.intent" => (POSTGRES_HOLDS, POSTGRES_MUST_NOT),
        "spec/intent/ansi-dcs-bidi-protected-and-codegraph-caps.intent" => (ANSI_HOLDS, ANSI_MUST_NOT),
        "spec/intent/deploy-heredoc-git-config-and-push-hardening.intent" => (DEPLOY_HOLDS, DEPLOY_MUST_NOT),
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
fn phase11_all_34_specs_verify_strictly_and_anchor_real_oracles() {
    let root = repo_root();
    let (real_fns, real_targets) = real_rust_test_names(&root);
    let mut real_tests = real_fns.clone();
    real_tests.extend(real_targets);
    assert!(
        real_fns.contains("phase11_intent_spec_net_contract_oracle"),
        "phase11 oracle test function must be discovered"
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
fn phase11_new_specs_verify_and_anchor_every_rule() {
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
fn phase11_specs_reject_adversarial_mutations_for_every_witness() {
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
// Spec 32: Postgres pgpass single-fd loading, admission lock order, concurrency retry/cache
// ===========================================================================
#[rustfmt::skip]
fn assert_pgpass_credential_loading(root: &Path) {
    let rel = "crates/spawn-postgres/src/passfile.rs";
    let passfile = read_normalized(root, rel);
    assert_contains_packed(
        &passfile,
        rel,
        "const PASSFILE_MAX_BYTES: u64 = 64 * 1024;\u{1f}fn open_passfile(path: &Path) -> std::io::Result<std::fs::File> {\u{1f}options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);\u{1f}let file = match open_passfile(path) {\u{1f}let meta = file.metadata().map_err(|error| fail(error.to_string()))?;\u{1f}if !meta.is_file() {\u{1f}let mode = meta.permissions().mode() & 0o777;\u{1f}if mode != 0o400 && mode != 0o600 {\u{1f}let mut reader = file.take(PASSFILE_MAX_BYTES + 1);\u{1f}if bytes.len() as u64 > PASSFILE_MAX_BYTES {\u{1f}return Err(fail(format!(\"passfile exceeds {PASSFILE_MAX_BYTES} bytes\")));",
    );
    assert!(passfile.contains("refused(path);"));
    assert!(passfile.contains("fn passfile_rejects_symlink_fifo_loose_mode_and_oversize_and_accepts_0400_0600() {"));
}
fn admission_mutating_functions(root: &Path) -> BTreeSet<String> {
    let src = read_normalized(root, "crates/spawn-postgres/tests/lock_order_guard.rs");
    let marker = "const ADMISSION_MUTATING_FUNCTIONS: &[&str] = &[";
    let start = src.find(marker).expect("admission mutating list") + marker.len();
    let end = start
        + src[start..]
            .find("];")
            .expect("admission mutating list end");
    src[start..end]
        .split('"')
        .enumerate()
        .filter(|(i, _)| i % 2 == 1)
        .map(|(_, part)| part.to_string())
        .collect()
}
#[rustfmt::skip]
fn assert_admission_lock_order(root: &Path) {
    let rel = "crates/spawn-postgres/tests/lock_order_guard.rs";
    let guard = read_normalized(root, rel);
    assert_contains_packed(
        &guard,
        rel,
        "const ADMISSION_SQL: &str = spawn_postgres::ADMISSION_SCHEMA;\u{1f}const ADMISSION_MUTATING_FUNCTIONS: &[&str] = &[\u{1f}const EXEMPT_DML_FUNCTIONS: &[&str] = &[];\u{1f}fn extract_admission_schema(sql: &str, violations: &mut Vec<Violation>) -> ExtractedSchema {\u{1f}if skipped_grant_blocks != 1 {\u{1f}fn check_admission_mutators(extracted: &ExtractedSchema, violations: &mut Vec<Violation>) {\u{1f}for name in ADMISSION_MUTATING_FUNCTIONS {\u{1f}lock.tier == AdvisoryLockTier::L0SchemaMigrate && lock.strength == LockStrength::SharedBlocking && lock.scope == LockScope::Transaction && lock.cond_depth == 0\u{1f}reason: \"mutating admission function must start with unconditional spawn_lock_migrate_shared()\".to_string(),\u{1f}if let Some(dml) = scan.dmls.first().filter(|dml| dml.token_idx < l0.token_idx) {\u{1f}fn audit_admission_sql(sql: &str) -> Result<AuditSummary, Vec<Violation>> {\u{1f}check_admission_mutators(&extracted, &mut violations);\u{1f}fn admission_sql_audits_mutating_functions_lock_order_and_grant_block() {\u{1f}summary.total_functions > ADMISSION_MUTATING_FUNCTIONS.len(),\u{1f}summary.dml_functions >= 14,\u{1f}summary.do_blocks, 0,",
    );
    let expected: BTreeSet<String> = [
        "spawn_dispatch_policy_set",
        "spawn_dispatch_grant_issue",
        "spawn_dispatch_grant_revoke",
        "spawn_budget_account_upsert",
        "spawn_budget_reserve",
        "spawn_budget_mark_outbound",
        "spawn_budget_settle",
        "spawn_budget_timeout",
        "spawn_budget_late_debit",
        "spawn_budget_cancel_before_outbound",
        "spawn_dispatch_fence_claim",
        "spawn_dispatch_fence_mark_outbound",
        "spawn_dispatch_fence_cancel",
        "spawn_dispatch_audit_record",
        "spawn_budget_reconcile",
    ]
    .map(str::to_string)
    .into_iter()
    .collect();
    assert_eq!(admission_mutating_functions(root), expected, "lock-order guard must audit every mutating admission function");
    let admission = spawn_postgres::ADMISSION_SCHEMA;
    for name in &expected {
        let needle = format!("create or replace function {name}(");
        let start = admission.find(&needle).unwrap_or_else(|| panic!("admission.sql missing {name}"));
        let end = admission[start + needle.len()..]
            .find("create or replace function ")
            .map_or(admission.len(), |offset| start + needle.len() + offset);
        let body = &admission[start..end];
        assert!(body.contains("perform spawn_lock_migrate_shared();"), "{name} must take shared L0");
    }
    assert!(admission.matches("perform spawn_lock_migrate_shared();").count() >= expected.len());
}
#[rustfmt::skip]
fn assert_retry_and_cache(root: &Path) {
    let rel = "crates/spawn-postgres/src/lib.rs";
    let pg = read_normalized(root, rel);
    assert_contains_packed(
        &pg,
        rel,
        "const READ_RETRIES: u32 = 4;\u{1f}fn retry_concurrency<T>( run: impl FnMut() -> Result<T, postgres::Error>, ) -> Result<T, postgres::Error> { retry_with( READ_RETRIES, read_concurrency_failure, |attempt| std::thread::sleep(read_retry_pause(attempt)), run, ) }\u{1f}struct Statements(std::collections::HashMap<Box<str>, postgres::Statement>);\u{1f}const BOUND: usize = 1024;\u{1f}fn stale_statement(error: &postgres::Error) -> bool {\u{1f}fn with_statement_raw<T>(\u{1f}Err(error) if stale_statement(&error) => {\u{1f}if statements.0.len() >= Statements::BOUND { statements.0.clear(); }\u{1f}fn query_one_raw(&self, sql: &str, params: &Params<'_>) -> Result<Row, postgres::Error> {\u{1f}fn query(&self, sql: &str, params: &Params<'_>) -> Result<Vec<Row>, StoreError> { retry_concurrency(|| { self.with_statement_raw(&mut self.lock(), sql, |c, s| c.query(s, params)) }) .map_err(|error| backend(&error)) }\u{1f}fn query_opt(&self, sql: &str, params: &Params<'_>) -> Result<Option<Row>, StoreError> { retry_concurrency(|| { self.with_statement_raw(&mut self.lock(), sql, |c, s| c.query_opt(s, params)) }) .map_err(|error| backend(&error)) }\u{1f}fn query_one(&self, sql: &str, params: &Params<'_>) -> Result<Row, StoreError> { retry_concurrency(|| { self.with_statement_raw(&mut self.lock(), sql, |c, s| c.query_one(s, params)) }) .map_err(|error| backend(&error)) }\u{1f}fn execute(&self, sql: &str, params: &Params<'_>) -> Result<u64, StoreError> { retry_concurrency(|| { self.with_statement_raw(&mut self.lock(), sql, |c, s| c.execute(s, params)) }) .map_err(|error| backend(&error)) }\u{1f}fn retry_store_concurrency<T>(run: impl FnMut() -> Result<T, StoreError>) -> Result<T, StoreError> { retry_with( READ_RETRIES, store_concurrency_failure, |attempt| std::thread::sleep(read_retry_pause(attempt)), run, ) }\u{1f}fn in_ro_tx<T>( &self, mut run: impl FnMut(&mut postgres::Transaction<'_>) -> Result<T, StoreError>, ) -> Result<T, StoreError> { retry_store_concurrency(|| {",
    );
    let rel = "crates/spawn-postgres/src/coord_read.rs";
    assert_contains_packed(&read_normalized(root, rel), rel, "self.in_ro_tx(|tx| {\u{1f}let attempt = fold.clone();");
    let rel = "crates/spawn-postgres/src/d6_refs.rs";
    assert_contains_packed(&read_normalized(root, rel), rel, "crate::retry_concurrency(|| { self.with_statement_raw( &mut self.lock(), RECORD_SNAPSHOTS_SQL,");
    let rel = "crates/spawn-postgres/src/raw_sessions.rs";
    assert_contains_packed(&read_normalized(root, rel), rel, "self.query_map(\u{1f}Ok(self.query_opt(&sql, &[&id])?.as_ref().map(row_to_segment))");
    let rel = "crates/spawn-postgres/src/follow_ups.rs";
    assert_contains_packed(&read_normalized(root, rel), rel, "let now: i64 = self.query_scalar(\"select spawn_now_ms()\", &[])?;");
    let rel = "crates/spawn-postgres/src/gateway.rs";
    assert_contains_packed(&read_normalized(root, rel), rel, "human_write(self.query_one_raw(HUMAN_INPUT, &[&session.as_str(), &key.as_str(), &text]))");
    let rel = "crates/spawn-postgres/src/agent_queue.rs";
    assert_contains_packed(&read_normalized(root, rel), rel, ".query_one_raw(");
    let rel = "crates/spawn-postgres/src/device_tokens.rs";
    assert_contains_packed(&read_normalized(root, rel), rel, ".query_one_raw(\"select spawn_human_device_tokens($1, $2)\", &[&op, payload])");
}
// ===========================================================================
// Spec 33: cfg(test) braces, ANSI control strings/bidi, protected rules, codegraph caps
// ===========================================================================
#[rustfmt::skip]
fn assert_env_hygiene_braced(root: &Path) {
    let rel = "crates/spawn-core/src/coord/env_hygiene.rs";
    let env = read_normalized(root, rel);
    assert_contains_packed(
        &env,
        rel,
        "fn skip_rust_item(src: &str, mut i: usize) -> usize {\u{1f}U::P(b'}') => { depth = depth.saturating_sub(1); if depth == 0 { return i; } }\u{1f}U::P(b';') if depth == 0 => return i,\u{1f}fn braced_cfg_test_module_does_not_hide_following_production_env_ref() {\u{1f}fn cfg_test_module_containing_only_test_refs_stays_clean() {",
    );
}
#[rustfmt::skip]
fn assert_ansi_bidi(root: &Path) {
    let rel = "crates/spawn-core/src/screen.rs";
    let screen = read_normalized(root, rel);
    assert_contains_packed(
        &screen,
        rel,
        "pub(crate) fn is_valid_sgr_params(params: &str) -> bool { params.bytes().all(|b| (0x30..=0x3f).contains(&b)) }\u{1f}const C1_ST: char = '\\u{9c}';\u{1f}const C1_DCS: char = '\\u{90}';\u{1f}const C1_SOS: char = '\\u{98}';\u{1f}const C1_OSC: char = '\\u{9d}';\u{1f}const C1_PM: char = '\\u{9e}';\u{1f}const C1_APC: char = '\\u{9f}';\u{1f}fn consume_string_until_st(chars: &mut CharCursor<'_>) {\u{1f}fn consume_osc(chars: &mut CharCursor<'_>) {\u{1f}fn consume_csi<'a>(raw: &'a str, chars: &mut CharCursor<'a>) -> Option<&'a str> {\u{1f}Some('P' | 'X' | '^' | '_') => {\u{1f}if character == C1_ST {\u{1f}if matches!(character, C1_DCS | C1_SOS | C1_PM | C1_APC) {\u{1f}if character == C1_OSC {\u{1f}(valid && !intermediates && final_byte == Some('m')).then(|| &raw[start..end])\u{1f}if !text.contains(ESC) && !text.chars().any(|c| ('\\u{80}'..='\\u{9f}').contains(&c)) {\u{1f}fn ansi_control_strings_c1_and_malformed_sgr_contract() {",
    );
    let rel = "crates/spawn-core/src/tui.rs";
    let tui = read_normalized(root, rel);
    assert_contains_packed(
        &tui,
        rel,
        "fn is_display_format_control(c: char) -> bool {\u{1f}'\\u{061c}' | '\\u{200b}'..='\\u{200f}' | '\\u{202a}'..='\\u{202e}' | '\\u{2066}'..='\\u{2069}' | '\\u{feff}'\u{1f}let clean: String = stripped .chars() .filter(|ch| !ch.is_control() && !is_display_format_control(*ch)) .collect();\u{1f}fn clean_plain_line(raw: &str) -> String { strip_ansi(raw) .chars() .filter(|ch| !ch.is_control() && !is_display_format_control(*ch)) .collect() }\u{1f}if crate::screen::is_valid_sgr_params(params) {\u{1f}fn display_format_controls_are_stripped_from_title_and_preview() {\u{1f}fn canonicalize_styled_line_drops_malformed_sgr_controls() {",
    );
}
#[rustfmt::skip]
fn assert_protected_rules(root: &Path) {
    let rel = "crates/spawn-core/src/coord/protected.rs";
    let protected = read_normalized(root, rel);
    assert_contains_packed(
        &protected,
        rel,
        "for line in text.split(['\\n', '\\r', '\\u{2028}', '\\u{2029}', '\\u{0085}']) {\u{1f}Some(\"\") => {}\u{1f}validate_rule(line, excepted)?;\u{1f}validate_rule(line, line)?;\u{1f}fn validate_rule(line: &str, rule: &str) -> Result<(), String> {\u{1f}if rule.chars().any(char::is_control) {\u{1f}if rule.trim() != rule || rule.trim().is_empty() {\u{1f}if component == \".\" || component == \"..\" {\u{1f}fn bare_cr_and_unicode_line_separators_split_rules() {\u{1f}fn malformed_rules_are_rejected_instead_of_failing_open() {",
    );
}
#[rustfmt::skip]
fn assert_codegraph_caps(root: &Path) {
    let rel = "crates/spawn-codegraph/src/lib.rs";
    let cg = read_normalized(root, rel);
    assert_contains_packed(
        &cg,
        rel,
        "pub const MAX_SOURCE_BYTES: u64 = 2 * 1024 * 1024;\u{1f}pub fn parse(source: &str) -> GoFileFacts { if source.len() as u64 > crate::MAX_SOURCE_BYTES { return GoFileFacts { unparsed: Some(format!( \"source exceeds MAX_SOURCE_BYTES ({} bytes)\", crate::MAX_SOURCE_BYTES )), ..GoFileFacts::default() }; }\u{1f}pub fn build(inventory: &BTreeSet<String>, sources: &BTreeMap<String, String>) -> CodeGraph { let limit = usize::try_from(MAX_SOURCE_BYTES).unwrap_or(usize::MAX); if sources.values().all(|text| text.len() <= limit) { return resolve::build(inventory, sources); }\u{1f}let bounded: BTreeMap<String, String> = sources .iter() .filter(|(_, text)| text.len() <= limit) .map(|(path, text)| (path.clone(), text.clone())) .collect();\u{1f}code: DiagnosticCode::Skipped,\u{1f}message: format!(\"source exceeds MAX_SOURCE_BYTES ({MAX_SOURCE_BYTES} bytes)\"),\u{1f}fn oversized_sources_are_skipped_before_language_parsers() {",
    );
}
// ===========================================================================
// Spec 34: Shell heredoc tokenizer, gitconfig normalization, boundary/sandbox, raw archive/push
// ===========================================================================
#[rustfmt::skip]
fn assert_heredoc_tokenizer(root: &Path) {
    let rel = "scripts/check-code-health.py";
    let health = read_normalized(root, rel);
    assert_contains_packed(
        &health,
        rel,
        "def _ansi_c_decode(body: str) -> str | None:\u{1f}def _normalize_shell_quotes(line: str) -> str:\u{1f}line = _normalize_shell_quotes(line)\u{1f}_SHELL_RESERVED = frozenset({\"if\", \"then\", \"elif\", \"else\", \"while\", \"until\", \"do\", \"!\", \"{\", \"}\"})\u{1f}if _ENV_ASSIGN_RE.match(word) or word in _SHELL_RESERVED:\u{1f}if base in (\"timeout\", \"nice\"):\u{1f}return any(a == \"/dev/stdin\" or a.startswith(\"/dev/fd/\") or a.startswith(\"<(\") for a in words[idx + 1:])\u{1f}first = sum(1 for i in range(start, op_idx) if tokens[i] in _PIPE_OPS)\u{1f}body_start: int | None = None\u{1f}if body_start is not None:\u{1f}for ln, raw in enumerate(raw_lines[body_start:], start=body_start + 1):\u{1f}if code.endswith(\"\\\\\") and (len(code) - len(code.rstrip(\"\\\\\"))) % 2 == 1:\u{1f}_ASCII_WORD = bytes(int(chr(i).isalnum() or i == 95) for i in range(128))\u{1f}def rust_adt(masked: str) -> dict[str, int]:\u{1f}if \"serde\" not in masked and \"bool\" not in masked: return dict.fromkeys(ADT_SIGNALS, 0)\u{1f}if \"bool\" not in s: return out\u{1f}\"--command-timeout\"\u{1f}\"--other-user\"",
    );
}
#[rustfmt::skip]
fn assert_gitconfig_normalization(root: &Path) {
    let rel = "deploy/docker/run-inherit.sh";
    let inherit = read_normalized(root, rel);
    assert_contains_packed(
        &inherit,
        rel,
        "def join_continuations(text: str) -> list[str]:\u{1f}if not continuing and raw.lstrip().startswith((\"#\", \";\")):\u{1f}def normalize_git_value(value: str) -> str | None:\u{1f}return None if q else \"\".join(out)\u{1f}if norm is None or re.match(r\"\\[\\s*include(?:if)?\\b\", line, re.IGNORECASE):\u{1f}if k.startswith((\"include.\", \"includeif.\")) or any(w in k for w in SECRET_KEYS):\u{1f}if (k == \"helper\" or k.endswith(\".helper\")) and v.startswith(\"!\"):",
    );
}
#[rustfmt::skip]
fn assert_boundary_and_sandbox(root: &Path) {
    let rel = "crates/spawn-core/src/feature_coverage.rs";
    let coverage = read_normalized(root, rel);
    assert_contains_packed(
        &coverage,
        rel,
        "fn compile(pattern: &'a str) -> Option<Self> { if !valid_boundary_pattern(pattern) { return None; }\u{1f}fn valid_boundary_pattern(pattern: &str) -> bool { pattern.len() <= MAX_EXCLUSION_PATTERN_BYTES && pattern.split('/').count() <= MAX_EXCLUSION_PATTERN_SEGMENTS && !pattern.split('/').any(str::is_empty) }\u{1f}.find(|rule| valid_boundary_pattern(&rule.pattern) && glob_matches(&rule.pattern, trimmed))\u{1f}fn boundary_patterns_reject_empty_segments() {",
    );
    let rel = "scripts/check-docs.py";
    let docs = read_normalized(root, rel);
    assert_contains_packed(
        &docs,
        rel,
        "FENCE_RE = re.compile(r\"^(?P<lead> {0,3})(?P<marker>`{3,}|~{3,})(?P<info>.*)$\")\u{1f}candidate = candidate[:-3].rstrip(\"/\")\u{1f}\"crates\": (\"crates\", \"crates/__probe__\", \"crates/__probe__/src/lib.rs\"),\u{1f}if any(not seg for seg in p.split(\"/\")): return f\"boundary.exclusions pattern {p!r} contains an empty path segment\"",
    );
    let rel = "scripts/sandbox.sh";
    let sandbox = read_normalized(root, rel);
    assert_contains_packed(
        &sandbox,
        rel,
        "sandbox_fetch_tmp=${TMPDIR:-/tmp}\u{1f}case \"$sandbox_fetch_tmp\" in /*) ;; *) sandbox_fetch_tmp=\"$PWD/$sandbox_fetch_tmp\" ;; esac\u{1f}sandbox_fetch_home=$(cd -- \"$sandbox_fetch_home\" && pwd -P) || return 1\u{1f}sandbox_fetch_prev=$sandbox_fetch_parent\u{1f}case \"$sandbox_fetch_parent\" in / | .) break ;; esac\u{1f}[ \"$sandbox_fetch_parent\" != \"$sandbox_fetch_prev\" ] || break\u{1f}if [ -z \"$HOME\" ] || ! sandbox_under_home \"$sandbox_cargo_home\"; then\u{1f}set -- \"$@\" --tmpfs \"$sandbox_cargo_home\"",
    );
}
#[rustfmt::skip]
fn assert_raw_archive_and_push(root: &Path) {
    let rel = "crates/spawn-cli/src/raw_archive.rs";
    let raw = read_normalized(root, rel);
    assert_contains_packed(
        &raw,
        rel,
        "fn verify_no_symlink_ancestors(path: &Path, create_missing: bool) -> Result<(), String> {\u{1f}Ok(meta) if meta.file_type().is_symlink() => { return Err(format!(\"{}: ancestor is a symlink\", cur.display())); }\u{1f}fn ensure_parent(path: &Path) -> Result<(), String> { verify_no_symlink_ancestors(path, true) }\u{1f}const MAX_CIPHERTEXT_BYTES: usize = spawn_node_proto::raw_archive::MAX_RAW_SESSION_CIPHERTEXT_BYTES;\u{1f}fn check_ciphertext_len(id: i64, len: i64) -> Result<(), String> { if len < 0 || u64::try_from(len).is_ok_and(|n| n > MAX_CIPHERTEXT_BYTES as u64) {\u{1f}fn read_local_segment(path: &Path) -> Result<Vec<u8>, String> { verify_no_symlink_ancestors(path, false)?;\u{1f}verify_no_symlink_ancestors(&path, false)?;\u{1f}verify_no_symlink_ancestors(env_file, false)?;\u{1f}let raw_path = format!(\"/{}/{}\", self.bucket, key);\u{1f}max-filesize = {MAX_CIPHERTEXT_BYTES}\u{1f}fn audit102_guards() {",
    );
    let rel = "crates/spawn-cli/src/serve/push_transport.rs";
    let push = read_normalized(root, rel);
    assert_contains_packed(
        &push,
        rel,
        "fn curl_args(endpoint: &str, resolve: &str, authorization: &str) -> Vec<String> { vec![ \"-q\".into(), \"-sS\".into(), \"--proto\".into(), \"=https\".into(), \"--proto-redir\".into(), \"=https\".into(), \"--max-redirs\".into(), \"0\".into(), \"--noproxy\".into(),\u{1f}fn curl_isolated() {\u{1f}assert_eq!(a[0], \"-q\");",
    );
}
// ===========================================================================
// Witness contract oracles
// ===========================================================================
#[test]
fn postgres_pgpass_credential_loading_contract() {
    assert_pgpass_credential_loading(&repo_root());
}
#[test]
fn postgres_admission_lock_order_contract() {
    assert_admission_lock_order(&repo_root());
}
#[test]
fn postgres_retry_and_prepared_cache_contract() {
    assert_retry_and_cache(&repo_root());
}
#[test]
fn postgres_pgpass_lock_and_retry_refusal_contract() {
    let root = repo_root();
    assert_pgpass_credential_loading(&root);
    assert_admission_lock_order(&root);
    assert_retry_and_cache(&root);
    let rel = "crates/spawn-postgres/src/passfile.rs";
    let passfile = read_normalized(&root, rel);
    assert_absent_packed(
        &passfile,
        rel,
        "let meta = match std::fs::metadata(path) {\u{1f}if meta.permissions().mode() & 0o077 != 0 {\u{1f}let raw = std::fs::read_to_string(path) .map_err(|error| PassfileConfigError::PassfileRead {",
    );
    let rel = "crates/spawn-postgres/src/gateway.rs";
    assert_absent_packed(
        &read_normalized(&root, rel),
        rel,
        "self.lock() .query_one(HUMAN_INPUT,",
    );
    let rel = "crates/spawn-postgres/src/raw_sessions.rs";
    assert_absent_packed(
        &read_normalized(&root, rel),
        rel,
        "let rows = self .lock() .query(",
    );
    let rel = "crates/spawn-postgres/tests/lock_order_guard.rs";
    assert_absent_packed(
        &read_normalized(&root, rel),
        rel,
        "const ADMISSION_MUTATING_FUNCTIONS: &[&str] = &[];",
    );
}
#[test]
fn ansi_protected_and_codegraph_caps_source_contract() {
    let root = repo_root();
    assert_env_hygiene_braced(&root);
    assert_ansi_bidi(&root);
    assert_protected_rules(&root);
    assert_codegraph_caps(&root);
    // Real behavior: braced cfg(test) module cannot hide a following production env ref.
    let path = RepoPath::new("crates/spawn-cli/src/integrate.rs").expect("path");
    let src = "#[cfg(test)]\nmod tests {\n    const KEY: &str = \"SPAWN_GATE_TEST_PG_FAIL\";\n    fn braces() { let _ = \"}\"; }\n}\npub fn run() { let _ = std::env::var(\"SPAWN_GATE_TEST_PG_FAIL\"); }\n";
    assert_eq!(
        find_test_env_in_production(&path, src).as_deref(),
        Some("SPAWN_GATE_TEST_PG_FAIL")
    );
    let clean = "pub fn run() -> bool { true }\n#[cfg(test)]\nmod tests {\n    const KEY: &str = \"SPAWN_GATE_TEST_PG_FAIL\";\n}\n";
    assert_eq!(find_test_env_in_production(&path, clean), None);
    // Real behavior: C1/DCS/OSC controls and malformed SGR are stripped; bidi controls removed.
    for raw in [
        "a\x1bPhidden\x1b\\b",
        "a\x1bXhidden\x1b\\b",
        "a\x1b^hidden\x1b\\b",
        "a\x1b_hidden\x1b\\b",
        "a\u{90}hidden\u{9c}b",
        "a\u{98}hidden\u{9c}b",
        "a\u{9e}hidden\u{9c}b",
        "a\u{9f}hidden\u{9c}b",
        "a\x1b]2;title\u{9c}b",
        "a\u{9d}2;title\u{9c}b",
        "a\u{9c}b",
    ] {
        assert_eq!(spawn_core::tui::sanitize_title(raw), "ab", "{raw:?}");
    }
    assert_eq!(
        spawn_core::tui::sanitize_title("safe\u{202e}txt.exe"),
        "safetxt.exe"
    );
    assert_eq!(
        spawn_core::tui::extract_screen_preview("safe\u{202e}txt.exe\n\u{2066}ok\u{200b}\n"),
        Some(vec!["safetxt.exe".to_string(), "ok".to_string()])
    );
    assert_eq!(
        spawn_core::tui::sanitize_screen_preview(&["x\u{202d}y\u{feff}z".to_string()]),
        Some(vec!["xyz".to_string()])
    );
    // Real behavior: bare CR and Unicode separators split protected rules; malformed rules fail closed.
    for bytes in [
        b"web/\r!web/index.html\rscripts/\r".as_slice(),
        "web/\u{2028}!web/index.html\u{2029}scripts/\u{0085}".as_bytes(),
    ] {
        let list = ProtectedList::parse(bytes).expect("parse");
        assert!(list.protects("web/other.html"));
        assert!(!list.protects("web/index.html"));
        assert!(list.protects("scripts/gate.sh"));
    }
    for bytes in [
        b"web/\n../secret\n".as_slice(),
        b"web/\n.\n",
        b"/etc/passwd\n",
        b"web//x\n",
        b"web/\nbad\x1b[31m\n",
        b"web/\n\tindented\n",
        b"!../secret\n",
    ] {
        assert!(ProtectedList::parse(bytes).is_err(), "{bytes:?}");
    }
    assert!(
        ProtectedList::parse(b"web/\n!\n")
            .expect("bare !")
            .protects("web/x")
    );
    // Real behavior: codegraph enforces MAX_SOURCE_BYTES before parser dispatch.
    let limit = usize::try_from(spawn_codegraph::MAX_SOURCE_BYTES).expect("limit");
    let big = "a".repeat(limit + 1);
    let facts = spawn_codegraph::go::parse(&big);
    assert!(
        facts
            .unparsed
            .as_deref()
            .is_some_and(|msg| msg.contains("MAX_SOURCE_BYTES"))
    );
    let graph = spawn_codegraph::build_from_table(&[
        ("src/big.rs", &big),
        ("web/big.ts", &big),
        ("cmd/big.go", &big),
        ("pkg/big.py", &big),
    ]);
    for path in ["src/big.rs", "web/big.ts", "cmd/big.go", "pkg/big.py"] {
        assert!(
            graph.diagnostics.iter().any(|d| {
                d.path == path && d.code == spawn_core::feature_deps::DiagnosticCode::Skipped
            }),
            "{path}: {:?}",
            graph.diagnostics
        );
    }
}
#[test]
fn ansi_protected_and_codegraph_caps_refusal_contract() {
    let root = repo_root();
    assert_env_hygiene_braced(&root);
    assert_ansi_bidi(&root);
    assert_protected_rules(&root);
    assert_codegraph_caps(&root);
    let rel = "crates/spawn-core/src/coord/env_hygiene.rs";
    assert_absent_packed(
        &read_normalized(&root, rel),
        rel,
        "U::P(b'}' | b';') if depth == 0 => return i,",
    );
    let rel = "crates/spawn-core/src/screen.rs";
    assert_absent_packed(
        &read_normalized(&root, rel),
        rel,
        "let end = chars.find(|&(_, next)| ('\\u{40}'..='\\u{7e}').contains(&next));",
    );
    let rel = "crates/spawn-core/src/tui.rs";
    assert_absent_packed(
        &read_normalized(&root, rel),
        rel,
        "let clean: String = stripped.chars().filter(|ch| !ch.is_control()).collect();\u{1f}if params .bytes() .all(|b| b.is_ascii_digit() || matches!(b, b';' | b':'))",
    );
    let rel = "crates/spawn-core/src/coord/protected.rs";
    assert_absent_packed(
        &read_normalized(&root, rel),
        rel,
        "for line in text.lines() {",
    );
    let rel = "crates/spawn-codegraph/src/lib.rs";
    assert_absent_packed(
        &read_normalized(&root, rel),
        rel,
        "pub fn build(inventory: &BTreeSet<String>, sources: &BTreeMap<String, String>) -> CodeGraph { resolve::build(inventory, sources) }",
    );
    // Real behavior: empty-segment boundary patterns are rejected by both matchers.
    for bad in ["crates/**//**", "crates///**"] {
        let mut policy = BoundaryPolicy::default_generic_boundary("t");
        policy.exclusions = vec![ExclusionRule {
            id: "x".into(),
            pattern: bad.into(),
            category: "t".into(),
            reason: "t".into(),
        }];
        let compiled = CompiledBoundary::new(&policy);
        assert!(compiled.match_exclusion("crates/a").is_none(), "{bad}");
        assert!(match_exclusion(&policy, "crates/a").is_none(), "{bad}");
    }
}
#[test]
fn deploy_heredoc_gitconfig_boundary_contract() {
    let root = repo_root();
    assert_heredoc_tokenizer(&root);
    assert_gitconfig_normalization(&root);
    assert_boundary_and_sandbox(&root);
}
#[test]
fn raw_archive_and_push_curl_hardening_contract() {
    assert_raw_archive_and_push(&repo_root());
}
#[test]
fn deploy_heredoc_gitconfig_and_push_refusal_contract() {
    let root = repo_root();
    assert_heredoc_tokenizer(&root);
    assert_gitconfig_normalization(&root);
    assert_boundary_and_sandbox(&root);
    assert_raw_archive_and_push(&root);
    let rel = "deploy/docker/run-inherit.sh";
    assert_absent_packed(
        &read_normalized(&root, rel),
        rel,
        "def unquote_value(value: str) -> str:",
    );
    let rel = "scripts/check-docs.py";
    assert_absent_packed(
        &read_normalized(&root, rel),
        rel,
        "\"crates\": (\"crates/__probe__\", \"crates/__probe__/src/lib.rs\"),",
    );
    let rel = "crates/spawn-core/src/feature_coverage.rs";
    assert_absent_packed(
        &read_normalized(&root, rel),
        rel,
        ".filter(|rule| valid_boundary_pattern(&rule.pattern)) .map(|rule| (rule, CompiledPattern::compile(&rule.pattern)))",
    );
    let rel = "crates/spawn-cli/src/raw_archive.rs";
    assert_absent_packed(
        &read_normalized(&root, rel),
        rel,
        "crate::config::s3_get_object(\u{1f}fn ensure_parent(path: &Path) -> Result<(), String> { let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {",
    );
    let rel = "crates/spawn-cli/src/serve/push_transport.rs";
    assert_absent_packed(
        &read_normalized(&root, rel),
        rel,
        "vec![ \"-sS\".into(), \"--proto\".into(), \"=https\".into(), \"--noproxy\".into(),",
    );
}
#[test]
fn phase11_intent_spec_net_contract_oracle() {
    let root = repo_root();
    assert_pgpass_credential_loading(&root);
    assert_admission_lock_order(&root);
    assert_retry_and_cache(&root);
    assert_env_hygiene_braced(&root);
    assert_ansi_bidi(&root);
    assert_protected_rules(&root);
    assert_codegraph_caps(&root);
    assert_heredoc_tokenizer(&root);
    assert_gitconfig_normalization(&root);
    assert_boundary_and_sandbox(&root);
    assert_raw_archive_and_push(&root);
}
