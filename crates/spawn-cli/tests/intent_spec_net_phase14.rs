//! Phase-14 executable `.intent` spec-net oracle tests for production invariants:
//! postgres-topo-lock-guard-migrated-dml-and-session-counters,
//! interventions-auto-recovery-exclusion-and-human-intent-index, and
//! quota-pool-aimd-recovery-and-failover-selection.
//!
//! Verifies all 64 workspace `.intent` specifications through the real
//! `spawn-core` DSL compiler/verifier, asserts every witness anchors a real
//! test oracle, enforces real `#[test]` oracles for the three new specs,
//! rejects adversarial mutations of them, and exercises their invariants against
//! real source contracts, the exported `spawn-postgres` schema, and real
//! `spawn-core` recovery behavior.
use spawn_core::coord::{
    Acceptance, IntentChain, IntentSpec, IntentViolation, NonEmpty, Text, TightnessCheck,
    TightnessCheckKind, Witness, WitnessOracle, contract_intent_violations, parse_intent_document,
    parse_intent_dsl, verify_intent_chain,
};
use spawn_core::grading::SkillGrade;
use spawn_core::node_proto::json::OrderedMap;
use spawn_core::node_proto::result::{
    AUTH_FAILURE, AUTH_REVOKED, QUOTA_EXHAUSTED, RATE_LIMITED, ResultMeta, Termination,
};
use spawn_core::task_recovery::{
    AttemptOutcome, AuthFailureCause, CandidateAuth, CandidateRequirements,
    DEFAULT_MAX_AUTO_RETRIES, DEFAULT_POOL_ADMISSION_CAP, FailoverCandidate, FailoverSelection,
    FaultHints, MAX_COOLDOWN_MS, MAX_POOL_ADMISSION_CAP, MIN_RATE_LIMIT_MS,
    POOL_ADMISSION_SPACING_MS, PoolAdmission, PoolAuthState, PoolEventOutcome, PoolTracker,
    PoolWaitReason, QuotaPoolEvent, RecoveryAttemptRecord, RecoveryPhase, RecoveryStopReason,
    RemoteFaultKind, SideEffectState, TaskRecoveryEvent, TaskRecoveryState, bounded_retry_delay_ms,
    classify_remote_fault, cooldown_until_ms, select_failover_candidate,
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
        "spec/intent/postgres-topo-lock-guard-migrated-dml-and-session-counters.intent",
        "postgres-topo-lock-guard-migrated-dml-and-session-counters",
    ),
    (
        "spec/intent/interventions-auto-recovery-exclusion-and-human-intent-index.intent",
        "interventions-auto-recovery-exclusion-and-human-intent-index",
    ),
    (
        "spec/intent/quota-pool-aimd-recovery-and-failover-selection.intent",
        "quota-pool-aimd-recovery-and-failover-selection",
    ),
];
#[rustfmt::skip]
const TOPO_HOLDS: &[&[&str]] = &[
    &["p_topo_guard_behavior", "p_topo_guard_source", "p_schema_topo_hoist", "p_behavioral_oracle"],
    &["p_migrated_dml_source", "p_behavioral_oracle"],
    &["p_pgpass_unit", "p_pgpass_source", "p_behavioral_oracle"],
    &["p_session_counters_test", "p_session_slimming_source", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const TOPO_MUST_NOT: &[&[&str]] = &[
    &["c_topo_inversion"],
    &["c_l0_dml_bypass"],
    &["c_pgpass_bypass"],
    &["c_counter_index_recovery_regression"],
];
#[rustfmt::skip]
const INTERVENTIONS_HOLDS: &[&[&str]] = &[
    &["p_view_predicate", "p_behavioral_oracle"],
    &["p_index_human_intents", "p_behavioral_oracle"],
    &["p_experience_contract", "p_experience_db", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const INTERVENTIONS_MUST_NOT: &[&[&str]] = &[
    &["c_auto_recovery_counted"],
    &["c_dispatch_scan"],
    &["c_window_filter_drop"],
];
#[rustfmt::skip]
const QUOTA_RECOVERY_HOLDS: &[&[&str]] = &[
    &["p_pool_aimd", "p_pool_unit", "p_pool_admission_unit", "p_pool_ramp_unit", "p_behavioral_oracle"],
    &["p_fault_retry_failover", "p_recovery_cli_unit", "p_source_contract", "p_behavioral_oracle"],
    &["p_fault_retry_failover", "p_source_contract", "p_behavioral_oracle"],
    &["p_task_state", "p_source_contract", "p_behavioral_oracle"],
    &["p_recovery_cli_unit", "p_source_contract", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const QUOTA_RECOVERY_MUST_NOT: &[&[&str]] = &[
    &["c_aimd_bypass"],
    &["c_fault_failover_bypass"],
    &["c_wake_env_bypass"],
];
#[rustfmt::skip]
fn witness_maps(label: &str) -> (&'static [&'static [&'static str]], &'static [&'static [&'static str]]) {
    match label {
        "spec/intent/postgres-topo-lock-guard-migrated-dml-and-session-counters.intent" => (TOPO_HOLDS, TOPO_MUST_NOT),
        "spec/intent/interventions-auto-recovery-exclusion-and-human-intent-index.intent" => (INTERVENTIONS_HOLDS, INTERVENTIONS_MUST_NOT),
        "spec/intent/quota-pool-aimd-recovery-and-failover-selection.intent" => (QUOTA_RECOVERY_HOLDS, QUOTA_RECOVERY_MUST_NOT),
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
fn phase14_all_43_specs_verify_strictly_and_anchor_real_oracles() {
    let root = repo_root();
    let (real_fns, real_targets) = real_rust_test_names(&root);
    let mut real_tests = real_fns.clone();
    real_tests.extend(real_targets);
    assert!(
        real_fns.contains("phase14_intent_spec_net_contract_oracle"),
        "phase14 oracle test function must be discovered"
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
fn phase14_new_specs_verify_and_anchor_every_rule() {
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
fn phase14_specs_reject_adversarial_mutations_for_every_witness() {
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
fn normalized_schema() -> String {
    spawn_postgres::SCHEMA
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
#[rustfmt::skip]
fn schema_function<'a>(schema: &'a str, name: &str) -> &'a str {
    let needle = format!("create or replace function {name}(");
    let start = schema
        .find(&needle)
        .unwrap_or_else(|| panic!("schema missing function {name}"));
    let rest = &schema[start..];
    let end = rest.find("end $$;").map_or(rest.len(), |offset| offset + "end $$;".len());
    &rest[..end]
}

// ===========================================================================
// Spec 41: Postgres TOPO lock guard, migrated DML, pgpass, session counters
// ===========================================================================
#[rustfmt::skip]
const SUBMIT_CONTROL_FUNCTIONS: &[&str] = &[
    "spawn_task_delivery_submit",
    "spawn_session_local_submit",
    "spawn_node_gw_runtime",
    "spawn_control_record",
    "spawn_control_record_keyed",
    "spawn_control_refold",
];
#[rustfmt::skip]
fn assert_topo_lock_guard_source(root: &Path) {
    let rel = "crates/spawn-postgres/tests/lock_order_guard.rs";
    let guard = read_normalized(root, rel);
    assert_contains_all(
        &guard,
        rel,
        &[
            "fn compute_transitive_locks( fn_scans: &[(String, BodyScan)], triggers: &[ParsedTrigger], ) -> TransitiveLockMap {",
            "let mut trigger_map: BTreeMap<(&str, DmlKind), Vec<&str>> = BTreeMap::new();",
            "format!(\"{name} [trigger {}] -> {chain}\", dml.table)",
            "fn check_cross_function_locks( fn_scans: &[(String, BodyScan)], do_scans: &[(String, BodyScan)], triggers: &[ParsedTrigger], violations: &mut Vec<Violation>, ) {",
            "check_cross_function_locks(&fn_scans, &do_scans, &extracted.triggers, &mut violations);",
            "Self::L2TopologyShard => matches!( next, Self::L2TopologyShard | Self::L2Control | Self::L2SessionAdmission | Self::L2NodeName | Self::L3Session )",
            "fn mutation_rejects_cross_function_and_trigger_topology_shard_inversions() {",
            "struct CrossFunctionState { must_held: HeldMap, may_held: HeldMap,",
            "fn intersect_held(a: &HeldMap, b: &HeldMap) -> HeldMap {",
            "fn unconditional_callee_locks(fn_scans: &[(String, BodyScan)]) -> BTreeMap<String, HeldMap> {",
            "hoisted TOPO shared must pass cross-function + trigger guard",
        ],
    );
}
#[rustfmt::skip]
fn assert_schema_topo_hoist() {
    let schema = normalized_schema();
    let rel = "spawn_postgres::SCHEMA";
    assert_contains_all(
        &schema,
        rel,
        &[
            "create trigger spawn_child_finished after update of state on mission_tasks for each row",
            "perform spawn_lock_migrate_shared(); perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));",
        ],
    );
    for name in SUBMIT_CONTROL_FUNCTIONS {
        let body = schema_function(&schema, name);
        let l0 = body
            .find("perform spawn_lock_migrate_shared();")
            .unwrap_or_else(|| panic!("{name} must take shared L0"));
        let topo = body
            .find("perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));")
            .unwrap_or_else(|| panic!("{name} must hoist shared TOPO"));
        assert!(l0 < topo, "{name}: L0 must precede shared TOPO");
        assert_eq!(
            &body[topo - "perform spawn_lock_migrate_shared(); ".len()..topo],
            "perform spawn_lock_migrate_shared(); ",
            "{name}: shared TOPO must immediately follow spawn_lock_migrate_shared"
        );
    }
}
#[test]
fn postgres_topo_lock_cross_function_guard_and_schema_contract() {
    let root = repo_root();
    assert_topo_lock_guard_source(&root);
    assert_schema_topo_hoist();
}
#[rustfmt::skip]
fn assert_migrated_dml_source(root: &Path) {
    let rel = "crates/spawn-postgres/src/lib.rs";
    assert_contains_all(
        &read_normalized(root, rel),
        rel,
        &[
            "fn in_migrated_tx<T>( &self, mut run: impl FnMut(&mut postgres::Transaction<'_>) -> Result<T, StoreError>, ) -> Result<T, StoreError> { retry_store_concurrency(|| { self.in_tx(|tx| { tx.execute(\"select spawn_lock_migrate_shared()\", &[]) .map_err(|error| backend(&error))?; run(tx) }) }) }",
            "fn execute_migrated(&self, sql: &str, params: &Params<'_>) -> Result<u64, StoreError> { self.in_migrated_tx(|tx| tx.execute(sql, params).map_err(|error| backend(&error))) }",
            "fn exec_void_migrated(&self, sql: &str, params: &Params<'_>) -> Result<(), StoreError> { self.execute_migrated(sql, params).map(|_| ()) }",
        ],
    );
    let rel = "crates/spawn-postgres/src/model_prices.rs";
    assert_contains_all(
        &read_normalized(root, rel),
        rel,
        &["self.in_migrated_tx(|tx| { tx.execute(\"select pg_advisory_xact_lock(1399957341)\", &[]) .map_err(db)?;"],
    );
    let rel = "crates/spawn-postgres/src/coord.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &["self.exec_void_migrated( \"insert into coord_chain_bundles"]);
    let rel = "crates/spawn-postgres/src/deliverables.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &["self.in_migrated_tx(|tx| { let row = tx .query_one("]);
    let rel = "crates/spawn-postgres/src/features.rs";
    assert_contains_all(
        &read_normalized(root, rel),
        rel,
        &[
            "feature_attestation_upsert_for_signer(&self, mission: i64, commit: &str, signer: &str, statement: &str, signature: &str) -> Result<u64, StoreError> { execute_migrated(",
            "self.execute_migrated( FEATURE_MAP_UPSERT,",
        ],
    );
    let rel = "crates/spawn-postgres/src/fold_snapshots.rs";
    assert_contains_all(
        &read_normalized(root, rel),
        rel,
        &["self.exec_void_migrated( \"delete from spawn_session_fold_snapshots"],
    );
    let rel = "crates/spawn-postgres/src/cost.rs";
    assert_contains_all(
        &read_normalized(root, rel),
        rel,
        &[
            "fn in_cost_write_tx<T>( &self, f: impl FnOnce(&mut postgres::Transaction<'_>) -> Result<(T, bool), StoreError>, ) -> Result<T, StoreError> { self.in_tx(|tx| { tx.batch_execute( \"select spawn_lock_migrate_shared(); select pg_advisory_xact_lock(1399957341)\", )",
            "pub fn cost_archive_mark(&self, agent: &str, files: &[ArchiveFile]) -> Result<(), StoreError> { let files = to_json_arg(\"the files\", files)?; self.in_cost_write_tx(|tx| {",
        ],
    );
    let rel = "crates/spawn-postgres/src/command_queue.rs";
    assert_contains_all(
        &read_normalized(root, rel),
        rel,
        &[
            "let expire_leases = |client: &mut Client| -> Result<u64, StoreError> { let mut tx = client.transaction().map_err(|e| crate::backend(&e))?; tx.execute(\"select spawn_lock_migrate_shared()\", &[]) .map_err(|e| crate::backend(&e))?;",
            "self.exec_void_migrated( \"update spawn_bridge_shards set checked_ms = spawn_now_ms(),",
        ],
    );
}
#[rustfmt::skip]
fn assert_pgpass_hardening_source(root: &Path) {
    let rel = "crates/spawn-postgres/src/passfile.rs";
    assert_contains_all(
        &read_normalized(root, rel),
        rel,
        &[
            "is_none_or(<[u8]>::is_empty) && let Some(path) = passfile { fill_from(&mut config, path, resolved_user.as_deref())?; }",
            "fn reject_symlink_ancestors(path: &Path) -> std::io::Result<()> { let Some(parent) = path.parent() else { return Ok(()); }; let mut prefix = PathBuf::new();",
            "if std::fs::symlink_metadata(&prefix)?.file_type().is_symlink() {",
            "#[cfg(unix)] reject_symlink_ancestors(path)?;",
            "fn parse_effective_uid(status: &str) -> Option<u32> { status.lines().find_map(|line| { line.strip_prefix(\"Uid:\")? .split_whitespace() .nth(1)? .parse() .ok() }) }",
            "if meta.uid() != euid { return Err(fail(format!( \"passfile owner uid {} does not match effective uid {euid}\", meta.uid() ))); }",
            "fn passfile_empty_url_password_symlink_parent_and_effective_uid_contract() {",
        ],
    );
}
#[test]
fn postgres_migrated_dml_and_passfile_hardening_contract() {
    let root = repo_root();
    assert_migrated_dml_source(&root);
    assert_pgpass_hardening_source(&root);
}
#[rustfmt::skip]
fn assert_session_counters_source() {
    let schema = normalized_schema();
    let rel = "spawn_postgres::SCHEMA";
    assert_contains_all(
        &schema,
        rel,
        &[
            "tool_calls bigint not null default 0, executions bigint not null default 0",
            "count(*) filter (where event_name = 'tool.started') as tool_calls, count(*) filter (where event_name = 'execution.started') as executions",
            "tool_calls = excluded.tool_calls, executions = excluded.executions;",
            "tool_calls = p.tool_calls + case when p_kind ->> 'name' = 'tool.started' then 1 else 0 end, executions = p.executions + case when p_kind ->> 'name' = 'execution.started' then 1 else 0 end",
            "create index if not exists spawn_events_control_type_seq on spawn_events ((kind -> 'detail' -> 'record' ->> 'type'), session_seq) where session_id = 'session_control' and event_name = 'control.recorded';",
            "create index if not exists spawn_events_host_storage on spawn_events (recorded_at_ms) where session_id = 'session_control' and event_name = 'control.recorded' and kind -> 'detail' -> 'record' ->> 'type' = 'host.storage';",
            "create index if not exists spawn_events_host_core_lines on spawn_events (recorded_at_ms) where session_id = 'session_control' and event_name = 'control.recorded' and kind -> 'detail' -> 'record' ->> 'type' = 'host.core_lines';",
            "create index if not exists spawn_events_admission on spawn_events (session_seq) where session_id = 'session_control' and event_name = 'control.recorded' and kind -> 'detail' -> 'record' ->> 'type' in ('admission.waiting', 'admission.admitted');",
            "create index if not exists spawn_events_control_source_away on spawn_events (session_seq) where session_id = 'session_control' and event_name = 'control.recorded' and kind -> 'detail' -> 'record' ->> 'type' in ('alert.fired', 'alert.cleared') and kind -> 'detail' -> 'record' ->> 'kind' = 'source_away';",
            "create index if not exists spawn_events_gate_room on spawn_events (session_seq) where session_id = 'session_control' and event_name = 'control.recorded' and kind -> 'detail' -> 'record' ->> 'type' = 'task.gated' and kind -> 'detail' -> 'record' ->> 'verdict' = 'no_room' and kind -> 'detail' -> 'record' ->> 'escalate' = 'true';",
            "create index if not exists spawn_events_gate_host_fault on spawn_events (session_seq) where session_id = 'session_control' and event_name = 'control.recorded' and kind -> 'detail' -> 'record' ->> 'type' = 'task.gated' and kind -> 'detail' -> 'record' ->> 'verdict' = 'host_fault' and kind -> 'detail' -> 'record' ->> 'escalate' = 'true';",
            "create index if not exists spawn_events_gate_base_disagrees on spawn_events (session_seq) where session_id = 'session_control' and event_name = 'control.recorded' and kind -> 'detail' -> 'record' ->> 'type' = 'task.gated' and kind -> 'detail' -> 'record' ->> 'verdict' = 'host_fault' and kind -> 'detail' -> 'record' ->> 'evidence' = 'base_disagrees' and kind -> 'detail' -> 'record' ->> 'alert' = 'true';",
            "drop index if exists spawn_events_source_push, spawn_events_objective_solved, spawn_events_host_disk, spawn_events_host_envelope, spawn_events_host_storage_bytes, spawn_events_landing, spawn_events_backup, spawn_events_alert, spawn_events_source_moved;",
        ],
    );
}
#[rustfmt::skip]
fn assert_fleet_board_counters_source(root: &Path) {
    let rel = "crates/spawn-postgres/src/fleet.rs";
    let fleet = read_normalized(root, rel);
    assert_contains_all(&fleet, rel, &["'tool_calls', coalesce(p.tool_calls, 0), 'executions', coalesce(p.executions, 0)"]);
    let start = fleet.find("pub(crate) const FLEET_BOARD").expect("FLEET_BOARD const");
    let end = fleet.find("pub(crate) const FLEET_HEALTH").expect("FLEET_HEALTH const");
    let board = &fleet[start..end];
    assert_absent_all(
        board,
        rel,
        &[
            "'tool_calls', (select count(*) from spawn_events e",
            "'executions', (select count(*) from spawn_events e",
            "where e.session_id = s.session_id and e.event_name = 'tool.started'",
            "where e.session_id = s.session_id and e.event_name = 'execution.started'",
        ],
    );
}
#[rustfmt::skip]
fn assert_batched_recovery_source(root: &Path) {
    let rel = "crates/spawn-postgres/src/task_recovery.rs";
    assert_contains_all(
        &read_normalized(root, rel),
        rel,
        &[
            "pub fn scheduled_recovery_tasks(&self) -> Result<Vec<ScheduledRecoveryTask>, StoreError> { let mut scheduled: BTreeMap<i64, TaskRecoveryState> =",
            "where k.id = any($1) order by k.id asc",
        ],
    );
}
#[test]
fn postgres_session_counters_consolidated_index_and_batched_recovery_contract() {
    let root = repo_root();
    assert_session_counters_source();
    assert_fleet_board_counters_source(&root);
    assert_batched_recovery_source(&root);
}
#[rustfmt::skip]
#[test]
fn postgres_topo_lock_migrated_dml_refusal_contract() {
    let root = repo_root();
    assert_topo_lock_guard_source(&root);
    assert_schema_topo_hoist();
    assert_migrated_dml_source(&root);
    assert_pgpass_hardening_source(&root);
    assert_session_counters_source();
    assert_fleet_board_counters_source(&root);
    assert_batched_recovery_source(&root);
    let rel = "crates/spawn-postgres/src/passfile.rs";
    assert_absent_all(
        &read_normalized(&root, rel),
        rel,
        &[
            "if config.get_password().is_none() && let Some(path) = passfile",
            "fn open_passfile(path: &Path) -> std::io::Result<std::fs::File> { let mut options = std::fs::OpenOptions::new();",
            "let parsed: u32 = status.lines().next()",
        ],
    );
    let rel = "crates/spawn-postgres/src/lib.rs";
    assert_absent_all(
        &read_normalized(&root, rel),
        rel,
        &[
            "fn execute_migrated(&self, sql: &str, params: &Params<'_>) -> Result<u64, StoreError> { self.execute(sql, params) }",
            "tx.execute(\"select pg_advisory_xact_lock(1399957341)\", &[]).map_err(|error| backend(&error))?; tx.execute(\"select spawn_lock_migrate_shared()\", &[])",
        ],
    );
    let rel = "crates/spawn-postgres/src/fleet.rs";
    let fleet = read_normalized(&root, rel);
    let start = fleet.find("pub(crate) const FLEET_BOARD").expect("FLEET_BOARD");
    let end = fleet.find("pub(crate) const FLEET_HEALTH").expect("FLEET_HEALTH");
    assert!(!fleet[start..end].contains("from spawn_events e where e.session_id = s.session_id and e.event_name = 'tool.started'"));
    let schema = normalized_schema();
    for retired in [
        "spawn_events_source_push",
        "spawn_events_objective_solved",
        "spawn_events_host_disk",
        "spawn_events_host_envelope",
        "spawn_events_host_storage_bytes",
        "spawn_events_landing",
        "spawn_events_backup",
        "spawn_events_alert",
        "spawn_events_source_moved",
    ] {
        assert!(
            !schema.contains(&format!("create index if not exists {retired}")),
            "retired index {retired} must not be created"
        );
    }
    for restored in [
        "spawn_events_host_storage",
        "spawn_events_host_core_lines",
        "spawn_events_admission",
        "spawn_events_control_source_away",
        "spawn_events_gate_room",
        "spawn_events_gate_host_fault",
        "spawn_events_gate_base_disagrees",
    ] {
        assert!(
            schema.contains(&format!("create index if not exists {restored}")),
            "restored targeted partial index {restored} must be created"
        );
    }
    let rel = "crates/spawn-postgres/src/task_recovery.rs";
    assert_absent_all(
        &read_normalized(&root, rel),
        rel,
        &["where k.id = $1\", &[&task_id]"],
    );
}

// ===========================================================================
// Spec 42: Interventions auto-recovery exclusion and human-intent index
// ===========================================================================
#[rustfmt::skip]
fn assert_interventions_view_source() {
    let schema = normalized_schema();
    let rel = "spawn_postgres::SCHEMA";
    assert_contains_all(
        &schema,
        rel,
        &[
            "create or replace view spawn_interventions as",
            "and (r.type <> 'mission.resumed' or r.record ->> 'by' in ('human', 'owner'))",
            "where r.type in ('mission.resumed', 'mission.paused', 'mission.unpaused') and spawn_experience_int(r.record -> 'id') is not null",
            "from spawn_human_intents i",
        ],
    );
    let view_start = schema.find("create or replace view spawn_interventions as").expect("view");
    let view = &schema[view_start..];
    let first_union = view.find("union all").expect("command union");
    assert!(view[..first_union].contains("from spawn_human_intents i"), "command interventions must come from spawn_human_intents");
    let resume_start = view.find("where r.type in ('mission.resumed'").expect("resume branch");
    let resume_end = view[resume_start..].find("union all").expect("resume union");
    let resume = &view[resume_start..resume_start + resume_end];
    assert!(resume.contains("and (r.type <> 'mission.resumed' or r.record ->> 'by' in ('human', 'owner'))"));
}
#[rustfmt::skip]
fn assert_human_intent_index_source() {
    let schema = normalized_schema();
    let rel = "spawn_postgres::SCHEMA";
    assert_contains_all(
        &schema,
        rel,
        &[
            "create or replace view spawn_human_intents as",
            "where c.principal in ('human', 'spawn') window k as (partition by c.principal, c.session_id, c.action order by c.id)",
            "create index if not exists spawn_commands_human_intent on spawn_commands (created_at_ms, id) where principal in ('human', 'spawn');",
        ],
    );
}
#[test]
fn interventions_auto_recovery_exclusion_source_contract() {
    assert_interventions_view_source();
    assert_human_intent_index_source();
}
#[rustfmt::skip]
fn assert_experience_interventions_source(root: &Path) {
    let rel = "crates/spawn-postgres/src/experience.rs";
    assert_contains_all(
        &read_normalized(root, rel),
        rel,
        &[
            "from spawn_human_intents i cross join lateral (select count(*)::integer as n from unnest(i.created_at_ms) t(created) where t.created < $2) k where i.at_ms >= $1 and i.at_ms < $2",
            "from spawn_interventions v where v.kind <> 'command' and v.at_ms >= $1 and v.at_ms < $2",
            "'interventions', (select coalesce(jsonb_object_agg(kind, n), '{}'::jsonb) from (select i.kind, count(*) as n from spawn_interventions i where i.at_ms >= $1 and i.at_ms < $2 group by i.kind) t)",
            "pub fn experience_window(&self, since_ms: i64, until_ms: i64) -> Result<Value, StoreError> { query_json(WINDOW, &since_ms, &until_ms) }",
            "pub fn interventions_window(&self, since_ms: i64, until_ms: i64) -> Result<Value, StoreError> { query_json(INTERVENTIONS, &since_ms, &until_ms) }",
        ],
    );
    let rel = "crates/spawn-postgres/tests/experience.rs";
    assert_contains_all(
        &read_normalized(root, rel),
        rel,
        &[
            "fn spawn_interventions_excludes_auto_recovery_resumes_and_indexes_human_intents() {",
            "\"only human/owner mission.resumed and mission.unpaused count as resumes (auto-recovery and null by excluded)\"",
            "assert_eq!( resumes, 3,",
            "assert_eq!(pauses, 1);",
            "plan_text.contains(\"spawn_commands_human_intent\")",
        ],
    );
}
#[test]
fn interventions_human_intent_index_and_experience_contract() {
    assert_experience_interventions_source(&repo_root());
}
#[rustfmt::skip]
#[test]
fn interventions_auto_recovery_exclusion_refusal_contract() {
    let root = repo_root();
    assert_interventions_view_source();
    assert_human_intent_index_source();
    assert_experience_interventions_source(&root);
    let schema = normalized_schema();
    let rel = "spawn_postgres::SCHEMA";
    assert_absent_all(
        &schema,
        rel,
        &[
            "where r.type in ('mission.resumed', 'mission.paused', 'mission.unpaused') and spawn_experience_int(r.record -> 'id') is not null union all",
            "where c.principal in ('human') window k as",
        ],
    );
    let rel = "crates/spawn-postgres/src/experience.rs";
    assert_absent_all(
        &read_normalized(&root, rel),
        rel,
        &[
            "from spawn_interventions v where v.at_ms >= $1 and v.at_ms < $2",
            "from spawn_human_intents i where i.at_ms >= $1 and i.at_ms < $2",
            "select i.kind, count(*) as n from spawn_interventions i group by i.kind",
        ],
    );
}

// ===========================================================================
// Spec 43: Quota-pool AIMD recovery and failover selection
// ===========================================================================
fn cooled(pool: &str, until_ms: i64) -> QuotaPoolEvent {
    QuotaPoolEvent::Cooled {
        pool_id: pool.to_string(),
        cooling_until_ms: until_ms,
        reason: "rate_limited".to_string(),
    }
}
fn assert_pool_cap_clamps() {
    assert!(PoolTracker::with_cap(0).get("nonexistent").is_none());
    assert_eq!(
        PoolTracker::with_cap(0).admission("pool-x", 0, 1),
        PoolAdmission::Wait {
            until_ms: None,
            reason: PoolWaitReason::Concurrency {}
        }
    );
    assert_eq!(
        PoolTracker::with_cap(999).admission("pool-x", 0, 63),
        PoolAdmission::Admit {
            admitted: MAX_POOL_ADMISSION_CAP,
            cap: MAX_POOL_ADMISSION_CAP
        }
    );
    assert_eq!(
        PoolTracker::with_cap(999).admission("pool-x", 0, 64),
        PoolAdmission::Wait {
            until_ms: None,
            reason: PoolWaitReason::Concurrency {}
        }
    );
}
fn assert_pool_aimd_and_admission() {
    let mut tracker = PoolTracker::with_cap(8);
    tracker.apply(&cooled("pool-a", 10_000));
    assert_eq!(tracker.get("pool-a").expect("pool").admitted, 4);
    tracker.apply(&cooled("pool-a", 5_000));
    assert_eq!(
        tracker.get("pool-a").expect("pool").cooling_until_ms,
        Some(10_000)
    );
    for expected in [1, 1] {
        tracker.apply(&cooled("pool-a", 10_000));
        assert_eq!(tracker.get("pool-a").expect("pool").admitted, expected);
    }
    assert_eq!(tracker.get("pool-a").expect("pool").cap, 8);
    assert_eq!(
        tracker.admission("pool-a", 9_999, 0),
        PoolAdmission::Wait {
            until_ms: Some(10_000),
            reason: PoolWaitReason::Cooling {}
        }
    );
    assert_eq!(
        tracker.admission("pool-a", 10_000, 1),
        PoolAdmission::Wait {
            until_ms: None,
            reason: PoolWaitReason::Concurrency {}
        }
    );
    assert_eq!(
        tracker.admission("pool-a", 10_000, 0),
        PoolAdmission::Admit {
            admitted: 1,
            cap: 8
        }
    );
    tracker.apply(&QuotaPoolEvent::Admitted {
        pool_id: "pool-a".into(),
        job_id: "job-1".into(),
        at_ms: 10_000,
    });
    assert_eq!(
        tracker.admission("pool-a", 10_001, 0),
        PoolAdmission::Wait {
            until_ms: Some(10_000 + POOL_ADMISSION_SPACING_MS),
            reason: PoolWaitReason::Spacing {}
        }
    );
    assert_eq!(
        tracker.admission("pool-a", 10_000 + POOL_ADMISSION_SPACING_MS, 0),
        PoolAdmission::Admit {
            admitted: 1,
            cap: 8
        }
    );
    for expected in [2, 3, 4, 5, 6, 7, 8, 8] {
        tracker.apply(&QuotaPoolEvent::Succeeded {
            pool_id: "pool-a".into(),
        });
        assert_eq!(tracker.get("pool-a").expect("pool").admitted, expected);
    }
    tracker.apply(&cooled("pool-b", 10_000));
    tracker.apply(&QuotaPoolEvent::Admitted {
        pool_id: "pool-b".into(),
        job_id: "job-2".into(),
        at_ms: 10_000,
    });
    tracker.apply(&cooled("pool-b", 20_000));
    assert_eq!(tracker.get("pool-b").expect("pool").next_admit_at_ms, None);
    assert!(matches!(
        tracker.admission("pool-b", 20_000, 0),
        PoolAdmission::Admit {
            admitted: 2,
            cap: 8
        }
    ));
}
fn assert_pool_reauth_once() {
    let mut auth = PoolTracker::with_cap(4);
    let auth_401 = |at_ms| QuotaPoolEvent::AuthFailed {
        pool_id: "pool-auth".into(),
        cause: AuthFailureCause::Http401 {},
        at_ms,
        reason: "unauthorized".into(),
    };
    assert_eq!(auth.apply(&auth_401(1)), PoolEventOutcome::Updated {});
    assert_eq!(auth.get("pool-auth").expect("auth").consecutive_401, 1);
    assert!(!auth.get("pool-auth").expect("auth").needs_reauth());
    assert!(matches!(
        auth.apply(&auth_401(2)),
        PoolEventOutcome::TriggerReauthOnce {
            cause: AuthFailureCause::Http401 {},
            ..
        }
    ));
    assert!(auth.get("pool-auth").expect("auth").needs_reauth());
    assert!(matches!(
        auth.get("pool-auth").expect("auth").auth_state,
        PoolAuthState::ReauthRequired {
            triggered_at_ms: 2,
            ..
        }
    ));
    assert_eq!(auth.apply(&auth_401(3)), PoolEventOutcome::Updated {});
    assert_eq!(auth.get("pool-auth").expect("auth").reauth_triggers, 1);
    auth.apply(&QuotaPoolEvent::ReauthCompleted {
        pool_id: "pool-auth".into(),
        by: "human".into(),
    });
    assert!(!auth.get("pool-auth").expect("auth").needs_reauth());
    assert_eq!(auth.get("pool-auth").expect("auth").consecutive_401, 0);
    assert_eq!(auth.get("pool-auth").expect("auth").cooling_until_ms, None);
    let revoked = QuotaPoolEvent::AuthFailed {
        pool_id: "pool-auth".into(),
        cause: AuthFailureCause::Revoked {},
        at_ms: 4,
        reason: "revoked".into(),
    };
    assert!(matches!(
        auth.apply(&revoked),
        PoolEventOutcome::TriggerReauthOnce { .. }
    ));
    assert!(matches!(auth.apply(&revoked), PoolEventOutcome::Updated {}));
    assert_eq!(auth.get("pool-auth").expect("auth").reauth_triggers, 2);
    let mut fresh = PoolTracker::with_cap(2);
    let revoked_fresh = QuotaPoolEvent::AuthFailed {
        pool_id: "pool-fresh".into(),
        cause: AuthFailureCause::Revoked {},
        at_ms: 1,
        reason: "revoked".into(),
    };
    assert!(matches!(
        fresh.apply(&revoked_fresh),
        PoolEventOutcome::TriggerReauthOnce { .. }
    ));
    assert!(matches!(
        fresh.apply(&revoked_fresh),
        PoolEventOutcome::Updated {}
    ));
}
#[test]
fn quota_pool_aimd_admission_behavior_oracle() {
    assert_pool_cap_clamps();
    assert_pool_aimd_and_admission();
    assert_pool_reauth_once();
}
#[rustfmt::skip]
fn test_meta(exit_code: Option<i64>, wrapper_error: Option<&str>, env: &[(&str, &str)], termination: Termination, seconds: u64) -> ResultMeta {
    let env = (!env.is_empty()).then(|| env.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect::<OrderedMap<String>>());
    ResultMeta {
        v: spawn_core::node_proto::VERSION,
        job_id: "job-1".into(),
        lease_epoch: 1,
        exit_code,
        signal: None,
        termination,
        seconds,
        verdict_raw: None,
        stdout_bytes: 0,
        log_bytes: 0,
        log_sha256: "a".repeat(64),
        truncated: None,
        inputs: None,
        env,
        wrapper_error: wrapper_error.map(str::to_string),
        agent_return: None,
        tmpfs_peak_mb: None,
    }
}
#[rustfmt::skip]
fn candidate(preset: &str, engine: &str, model: &str, pool: &str, grade: SkillGrade, rank: u32) -> FailoverCandidate {
    FailoverCandidate {
        preset_id: preset.into(),
        engine: engine.into(),
        model: model.into(),
        quota_pool: pool.into(),
        grade,
        authorization: CandidateAuth::Authorized {},
        capabilities: vec!["tool-use".into()],
        context_window_tokens: Some(200_000),
        rpm_limit: Some(60),
        price_per_mtok_micros: Some(1_000_000),
        cost_rank: rank,
        cooling_until_ms: None,
    }
}
#[rustfmt::skip]
fn requirements() -> CandidateRequirements {
    CandidateRequirements {
        required_grade: SkillGrade::L2,
        allowed_engines: vec!["claude".into(), "codex".into()],
        allowed_models: vec!["sonnet".into(), "gpt".into()],
        required_capabilities: vec!["tool-use".into()],
        min_context_tokens: Some(100_000),
        min_rpm: Some(10),
        max_price_per_mtok_micros: Some(2_000_000),
        exclude_pools: vec!["pool-failed".into()],
        exclude_presets: vec!["preset-tried".into()],
    }
}
fn assert_fault_classification_basic() {
    let hints = FaultHints::default();
    let meta = |wrapper: Option<&str>, exit: Option<i64>| {
        test_meta(exit, wrapper, &[], Termination::Ran, 1)
    };
    assert!(matches!(
        classify_remote_fault(&meta(Some(RATE_LIMITED), None), &hints, 1_000),
        Some(RemoteFaultKind::RateLimited { .. })
    ));
    assert!(matches!(
        classify_remote_fault(&meta(Some(QUOTA_EXHAUSTED), None), &hints, 1_000),
        Some(RemoteFaultKind::QuotaExhausted { reset_at_ms: None })
    ));
    assert!(matches!(
        classify_remote_fault(&meta(Some(AUTH_FAILURE), None), &hints, 1_000),
        Some(RemoteFaultKind::AuthFailure {
            auth_cause: AuthFailureCause::Http401 {}
        })
    ));
    assert!(matches!(
        classify_remote_fault(&meta(Some(AUTH_REVOKED), None), &hints, 1_000),
        Some(RemoteFaultKind::AuthFailure {
            auth_cause: AuthFailureCause::Revoked {}
        })
    ));
    assert!(matches!(
        classify_remote_fault(&meta(None, Some(1)), &hints, 1_000),
        Some(RemoteFaultKind::ExitNoCommits { exit_code: Some(1) })
    ));
    let handback = test_meta(
        Some(125),
        Some("sandbox_failed"),
        &[],
        Termination::Ran,
        120,
    );
    assert!(handback.is_post_run_handback_failure());
    assert!(matches!(
        classify_remote_fault(&handback, &hints, 1_000),
        Some(RemoteFaultKind::ExitNoCommits {
            exit_code: Some(125)
        })
    ));
    let early = test_meta(Some(125), Some("sandbox_failed"), &[], Termination::Ran, 5);
    assert!(!early.is_post_run_handback_failure());
    assert!(classify_remote_fault(&early, &hints, 1_000).is_none());
    let timeout = test_meta(None, None, &[], Termination::TimedOut, 1);
    assert!(matches!(
        classify_remote_fault(&timeout, &hints, 1_000),
        Some(RemoteFaultKind::UnknownSideEffect { .. })
    ));
    let clean_timeout = test_meta(
        None,
        None,
        &[("side_effect_state", "clean")],
        Termination::TimedOut,
        1,
    );
    assert!(classify_remote_fault(&clean_timeout, &hints, 1_000).is_none());
    let unknown_hints = FaultHints {
        side_effect_state: SideEffectState::Unknown {},
        ..FaultHints::default()
    };
    assert!(matches!(
        classify_remote_fault(&meta(Some(RATE_LIMITED), None), &unknown_hints, 1_000),
        Some(RemoteFaultKind::UnknownSideEffect { .. })
    ));
    let retry_env = test_meta(
        None,
        Some(RATE_LIMITED),
        &[("retry_after", "999999")],
        Termination::Ran,
        1,
    );
    assert!(matches!(
        classify_remote_fault(&retry_env, &hints, 1_000),
        Some(RemoteFaultKind::RateLimited {
            retry_after_ms: Some(MAX_COOLDOWN_MS)
        })
    ));
    let usage_hints = FaultHints {
        usage_fault: Some("quota_exhausted"),
        reset_at_ms: Some(50_000),
        ..FaultHints::default()
    };
    assert!(matches!(
        classify_remote_fault(&meta(None, Some(1)), &usage_hints, 1_000),
        Some(RemoteFaultKind::QuotaExhausted {
            reset_at_ms: Some(50_000)
        })
    ));
}
fn assert_retry_delay_and_cooldown() {
    assert_eq!(bounded_retry_delay_ms(0, None), 30_000);
    assert_eq!(bounded_retry_delay_ms(1, None), 30_000);
    assert_eq!(bounded_retry_delay_ms(2, None), 60_000);
    assert_eq!(bounded_retry_delay_ms(3, None), 120_000);
    assert_eq!(bounded_retry_delay_ms(4, None), 240_000);
    assert_eq!(bounded_retry_delay_ms(9, None), 300_000);
    assert_eq!(bounded_retry_delay_ms(1, Some(1)), MIN_RATE_LIMIT_MS);
    assert_eq!(bounded_retry_delay_ms(1, Some(i64::MAX)), MAX_COOLDOWN_MS);
    let rate = RemoteFaultKind::RateLimited {
        retry_after_ms: Some(5_000),
    };
    assert_eq!(cooldown_until_ms(&rate, 1_000), Some(6_000));
    let quota_default = RemoteFaultKind::QuotaExhausted { reset_at_ms: None };
    assert_eq!(
        cooldown_until_ms(&quota_default, 1_000),
        Some(1_000 + 1_800_000)
    );
    let quota_future = RemoteFaultKind::QuotaExhausted {
        reset_at_ms: Some(50_000),
    };
    assert_eq!(cooldown_until_ms(&quota_future, 1_000), Some(50_000));
    let quota_cap = RemoteFaultKind::QuotaExhausted {
        reset_at_ms: Some(i64::MAX),
    };
    assert_eq!(
        cooldown_until_ms(&quota_cap, 1_000),
        Some(1_000 + MAX_COOLDOWN_MS)
    );
    assert_eq!(
        cooldown_until_ms(&RemoteFaultKind::NodeDisconnect {}, 1_000),
        None
    );
}
fn failover_candidates() -> (PoolTracker, Vec<FailoverCandidate>, FailoverCandidate) {
    let pools = PoolTracker::with_cap(4);
    let fast = candidate(
        "preset-fast",
        "claude",
        "sonnet",
        "pool-a",
        SkillGrade::L3,
        2,
    );
    let cheaper = candidate("preset-z", "codex", "gpt", "pool-b", SkillGrade::L2, 1);
    let tried = candidate(
        "preset-tried",
        "claude",
        "sonnet",
        "pool-c",
        SkillGrade::L3,
        0,
    );
    let shared = candidate(
        "preset-shared",
        "claude",
        "sonnet",
        "pool-failed",
        SkillGrade::L3,
        0,
    );
    let mut unauthorized = candidate(
        "preset-unauth",
        "claude",
        "sonnet",
        "pool-d",
        SkillGrade::L3,
        0,
    );
    unauthorized.authorization = CandidateAuth::Unauthorized {};
    let weak = candidate(
        "preset-weak",
        "claude",
        "sonnet",
        "pool-e",
        SkillGrade::L1,
        0,
    );
    let mut costly = candidate(
        "preset-costly",
        "claude",
        "sonnet",
        "pool-f",
        SkillGrade::L3,
        0,
    );
    costly.price_per_mtok_micros = Some(3_000_000);
    let mut cooling = candidate(
        "preset-cool",
        "claude",
        "sonnet",
        "pool-g",
        SkillGrade::L3,
        0,
    );
    cooling.cooling_until_ms = Some(9_000);
    let candidates = vec![
        tried,
        shared,
        unauthorized,
        weak,
        costly,
        fast,
        cheaper,
        cooling.clone(),
    ];
    (pools, candidates, cooling)
}
fn assert_failover_primary_selection() {
    let (mut pools, candidates, cooling) = failover_candidates();
    match select_failover_candidate(&candidates, &requirements(), &pools, 1_000) {
        FailoverSelection::Selected { candidate, skipped } => {
            assert_eq!(candidate.preset_id, "preset-z");
            assert_eq!(skipped.len(), 6);
            assert!(skipped.iter().any(|s| s.preset_id == "preset-tried"));
            assert!(skipped.iter().any(|s| s.preset_id == "preset-costly"));
        }
        FailoverSelection::AllExhausted { skipped, .. } => {
            panic!("expected selected candidate, got exhausted: {skipped:?}")
        }
    }
    let tie = vec![
        candidate("preset-b", "claude", "sonnet", "pool-b", SkillGrade::L3, 1),
        candidate("preset-a", "claude", "sonnet", "pool-a", SkillGrade::L3, 1),
    ];
    match select_failover_candidate(&tie, &requirements(), &pools, 1_000) {
        FailoverSelection::Selected { candidate, .. } => {
            assert_eq!(candidate.preset_id, "preset-a");
        }
        FailoverSelection::AllExhausted { skipped, .. } => {
            panic!("expected tie-break selection, got exhausted: {skipped:?}")
        }
    }
    pools.apply(&QuotaPoolEvent::AuthFailed {
        pool_id: "pool-b".into(),
        cause: AuthFailureCause::Revoked {},
        at_ms: 1_000,
        reason: "revoked".into(),
    });
    let reauth_only = vec![candidate(
        "preset-b",
        "claude",
        "sonnet",
        "pool-b",
        SkillGrade::L3,
        1,
    )];
    match select_failover_candidate(&reauth_only, &requirements(), &pools, 1_000) {
        FailoverSelection::AllExhausted {
            earliest_recheck_at_ms,
            skipped,
        } => {
            assert_eq!(earliest_recheck_at_ms, None);
            assert!(matches!(
                skipped[0].reason,
                spawn_core::task_recovery::CandidateSkipReason::PoolReauthRequired { .. }
            ));
        }
        FailoverSelection::Selected { candidate, .. } => {
            panic!(
                "expected reauth exhaustion, got selected: {}",
                candidate.preset_id
            )
        }
    }
    let cooling_only = vec![cooling];
    match select_failover_candidate(&cooling_only, &requirements(), &pools, 1_000) {
        FailoverSelection::AllExhausted {
            earliest_recheck_at_ms,
            ..
        } => assert_eq!(earliest_recheck_at_ms, Some(9_000)),
        FailoverSelection::Selected { candidate, .. } => {
            panic!(
                "expected cooling exhaustion, got selected: {}",
                candidate.preset_id
            )
        }
    }
}
#[test]
fn recovery_fault_classification_retry_and_failover_behavior_oracle() {
    assert_fault_classification_basic();
    assert_retry_delay_and_cooldown();
    assert_failover_primary_selection();
}
#[rustfmt::skip]
fn attempt(attempt_no: u32, job_id: &str, at_ms: i64, outcome: AttemptOutcome) -> RecoveryAttemptRecord {
    RecoveryAttemptRecord {
        attempt: attempt_no,
        job_id: job_id.into(),
        at_ms,
        engine: Some("claude".into()),
        model: Some("sonnet".into()),
        preset_id: Some("preset-a".into()),
        quota_pool: Some("pool-a".into()),
        outcome,
        reason: "fault".into(),
        fallback_to_preset: Some("preset-b".into()),
        fallback_to_pool: Some("pool-b".into()),
        next_retry_at_ms: Some(5_000),
    }
}
#[rustfmt::skip]
#[test]
fn task_recovery_state_fold_and_at_most_once_wake_oracle() {
    let retry = TaskRecoveryEvent::RetryScheduled {
        task_id: 7,
        record: attempt(2, "job-2", 3_000, AttemptOutcome::RateLimited {}),
        max_attempts: 3,
        next_retry_at_ms: 5_000,
        wake_seq: 4,
        fault: RemoteFaultKind::RateLimited { retry_after_ms: None },
    };
    let mut state = TaskRecoveryState::fold([&retry]);
    assert_eq!(state.auto_retries, 2);
    assert_eq!(state.last_wake_seq, 4);
    assert_eq!(state.next_wake_seq(), 5);
    assert_eq!(state.attempts.len(), 1);
    assert!(state.handled_jobs.contains("job-2"));
    assert!(matches!(
        state.phase,
        RecoveryPhase::ScheduledRetry { attempt: 2, max_attempts: 3, next_retry_at_ms: 5_000, wake_seq: 4, .. }
    ));
    assert_eq!(state.due_wake_seq("delivered", true, 4_999), None);
    assert_eq!(state.due_wake_seq("delivered", false, 5_000), None);
    assert_eq!(state.due_wake_seq("cancelled", true, 5_000), None);
    assert_eq!(state.due_wake_seq("landed", true, 5_000), None);
    assert_eq!(state.due_wake_seq("accepted", true, 5_000), None);
    assert_eq!(state.due_wake_seq("delivered", true, 5_000), Some(4));
    let wake = TaskRecoveryEvent::WakeConsumed {
        task_id: 7,
        wake_seq: 4,
        new_job_id: "job-3".into(),
        at_ms: 5_000,
        preset_id: Some("preset-b".into()),
        quota_pool: Some("pool-b".into()),
    };
    state.apply(&wake);
    assert!(state.consumed_wakes.contains(&4));
    assert_eq!(state.phase, RecoveryPhase::Clear {});
    assert_eq!(state.attempts.len(), 2);
    assert_eq!(state.attempts[1].outcome, AttemptOutcome::ScheduledRetryWoken {});
    assert_eq!(state.due_wake_seq("delivered", true, 5_000), None);
    let failover = TaskRecoveryEvent::FailoverDispatched {
        task_id: 8,
        primary: attempt(1, "job-8a", 6_000, AttemptOutcome::QuotaExhausted {}),
        fallback_job_id: "job-8b".into(),
    };
    let failed_over = TaskRecoveryState::fold([&failover]);
    assert_eq!(failed_over.phase, RecoveryPhase::Clear {});
    assert_eq!(failed_over.attempts.len(), 2);
    assert!(failed_over.handled_jobs.contains("job-8a"));
    assert_eq!(failed_over.tried_pools, vec!["pool-a".to_string()]);
    assert_eq!(failed_over.attempts[1].outcome, AttemptOutcome::FailoverDispatched {});
    let escalated = TaskRecoveryEvent::Escalated {
        task_id: 7,
        record: attempt(3, "job-4", 7_000, AttemptOutcome::Escalated {}),
        max_attempts: 3,
        fault: RemoteFaultKind::QuotaExhausted { reset_at_ms: None },
    };
    state.apply(&escalated);
    assert_eq!(state.auto_retries, 3);
    assert!(matches!(state.phase, RecoveryPhase::Escalated { attempts: 3, max_attempts: 3, .. }));
    let reauth = TaskRecoveryEvent::ReauthRequired {
        task_id: 7,
        record: attempt(4, "job-5", 8_000, AttemptOutcome::AuthFailure {}),
        pool_id: "pool-a".into(),
        cause: AuthFailureCause::Revoked {},
    };
    state.apply(&reauth);
    assert!(matches!(state.phase, RecoveryPhase::ReauthRequired { ref pool_id, .. } if pool_id == "pool-a"));
    let verify = TaskRecoveryEvent::VerificationRequired {
        task_id: 7,
        record: attempt(5, "job-6", 9_000, AttemptOutcome::UnknownSideEffect {}),
    };
    state.apply(&verify);
    assert!(matches!(state.phase, RecoveryPhase::NeedsVerification { ref job_id, .. } if job_id == "job-6"));
    state.apply(&TaskRecoveryEvent::VerificationResolved {
        task_id: 7,
        job_id: "job-6".into(),
        by: "human".into(),
        note: "checked".into(),
        at_ms: 9_500,
    });
    assert_eq!(state.phase, RecoveryPhase::Clear {});
    state.apply(&TaskRecoveryEvent::ControlStopped {
        task_id: 7,
        stop_reason: RecoveryStopReason::Cancelled {},
        by: "human".into(),
        at_ms: 10_000,
        reason: "cancelled".into(),
    });
    assert!(matches!(state.phase, RecoveryPhase::StoppedByControl { ref by, .. } if by == "human"));
    state.apply(&TaskRecoveryEvent::AttemptSucceeded {
        task_id: 7,
        record: attempt(6, "job-7", 11_000, AttemptOutcome::Succeeded {}),
    });
    assert_eq!(state.phase, RecoveryPhase::Clear {});
    assert!(state.handled_jobs.contains("job-7"));
    assert_eq!(state.updated_at_ms, Some(11_000));
    assert_eq!(state.next_wake_seq(), 5);
    let json = serde_json::to_value(&state.attempts).expect("attempts json");
    assert_eq!(json.as_array().expect("array").len(), state.attempts.len());
}
#[rustfmt::skip]
fn assert_quota_recovery_source(root: &Path) {
    let rel = "crates/spawn-core/src/task_recovery.rs";
    assert_contains_all(
        &read_normalized(root, rel),
        rel,
        &[
            "entry.admitted = (entry.admitted / 2).max(1).min(entry.cap);",
            "entry.next_admit_at_ms = None;",
            "let next = at_ms.saturating_add(POOL_ADMISSION_SPACING_MS);",
            "entry.consecutive_401 = entry.consecutive_401.saturating_add(1);",
            "!already_triggered && entry.consecutive_401 >= CONSECUTIVE_401_REAUTH_THRESHOLD",
            "pub fn bounded_retry_delay_ms(attempt: u32, hint_ms: Option<i64>) -> i64 { if let Some(hint) = hint_ms { return hint.clamp(MIN_RATE_LIMIT_MS, MAX_COOLDOWN_MS); } match attempt { 0 | 1 => 30_000, 2 => 60_000, 3 => 120_000, 4 => 240_000, _ => 300_000, } }",
            "let delay = retry_after_ms .unwrap_or(DEFAULT_RATE_LIMIT_MS) .clamp(MIN_RATE_LIMIT_MS, MAX_COOLDOWN_MS);",
            "a.cost_rank .cmp(&b.cost_rank) .then_with(|| a.preset_id.cmp(&b.preset_id))",
            "if !mission_active_unpaused { return None; } if matches!(task_state, \"cancelled\" | \"landed\" | \"accepted\") { return None; }",
            "pub fn next_wake_seq(&self) -> u64 { self.last_wake_seq.saturating_add(1) }",
        ],
    );
    let rel = "crates/spawn-cli/src/agent_jobs/recovery.rs";
    assert_contains_all(
        &read_normalized(root, rel),
        rel,
        &[
            "pub(crate) fn max_auto_recovery_retries_from(lookup: &dyn Fn(&str) -> Option<String>) -> u32 { lookup(MAX_RECOVERY_RETRIES_ENV) .and_then(|raw| raw.trim().parse().ok()) .unwrap_or(DEFAULT_MAX_AUTO_RETRIES) }",
            "pub(crate) fn pool_admission_cap_from(lookup: &dyn Fn(&str) -> Option<String>) -> u32 { lookup(POOL_MAX_CONCURRENCY_ENV) .and_then(|raw| raw.trim().parse::<u32>().ok()) .filter(|cap| *cap > 0) .unwrap_or(DEFAULT_POOL_ADMISSION_CAP) .min(MAX_POOL_ADMISSION_CAP) }",
            "pub(crate) fn preset_quota_pool(preset: &GradedPreset, pool_override: Option<&str>) -> String { if let Some(explicit) = pool_override.map(str::trim).filter(|s| !s.is_empty()) { return explicit.to_string(); }",
        ],
    );
}
#[test]
fn quota_pool_recovery_source_contract() {
    assert_quota_recovery_source(&repo_root());
}
#[rustfmt::skip]
#[test]
fn quota_pool_and_recovery_refusal_contract() {
    let root = repo_root();
    assert_quota_recovery_source(&root);
    let mut tracker = PoolTracker::with_cap(4);
    tracker.apply(&cooled("pool-a", 10_000));
    assert!(matches!(tracker.admission("pool-a", 9_999, 0), PoolAdmission::Wait { reason: PoolWaitReason::Cooling {}, .. }));
    assert!(matches!(tracker.admission("pool-a", 10_000, 2), PoolAdmission::Wait { reason: PoolWaitReason::Concurrency {}, .. }));
    tracker.apply(&QuotaPoolEvent::Admitted { pool_id: "pool-a".into(), job_id: "j".into(), at_ms: 10_000 });
    assert!(matches!(tracker.admission("pool-a", 10_001, 0), PoolAdmission::Wait { reason: PoolWaitReason::Spacing {}, .. }));
    assert!(PoolTracker::default().get("missing").is_none());
    let auth = QuotaPoolEvent::AuthFailed {
        pool_id: "p".into(),
        cause: AuthFailureCause::Http401 {},
        at_ms: 1,
        reason: "401".into(),
    };
    let mut pool = PoolTracker::with_cap(4);
    assert_eq!(pool.apply(&auth), PoolEventOutcome::Updated {});
    assert!(matches!(pool.apply(&auth), PoolEventOutcome::TriggerReauthOnce { .. }));
    assert_eq!(pool.apply(&auth), PoolEventOutcome::Updated {});
    assert_ne!(bounded_retry_delay_ms(2, Some(1)), 1);
    assert_ne!(bounded_retry_delay_ms(2, Some(i64::MAX)), i64::MAX);
    assert_eq!(bounded_retry_delay_ms(2, None), 60_000);
    let hints = FaultHints::default();
    let meta = test_meta(None, Some(RATE_LIMITED), &[], Termination::Ran, 1);
    assert!(matches!(classify_remote_fault(&meta, &hints, 1_000), Some(RemoteFaultKind::RateLimited { .. })));
    let mut pools = PoolTracker::with_cap(4);
    let bad = candidate("preset-tried", "claude", "sonnet", "pool-a", SkillGrade::L3, 0);
    let req = requirements();
    match select_failover_candidate(&[bad], &req, &pools, 1_000) {
        FailoverSelection::AllExhausted { skipped, .. } => {
            assert!(matches!(skipped[0].reason, spawn_core::task_recovery::CandidateSkipReason::ExcludedPreset {}));
        }
        FailoverSelection::Selected { candidate, .. } => panic!("excluded preset must not be selected: {}", candidate.preset_id),
    }
    let wrong_engine = candidate("preset-x", "gemini", "sonnet", "pool-b", SkillGrade::L3, 0);
    assert!(matches!(
        select_failover_candidate(&[wrong_engine], &req, &pools, 1_000),
        FailoverSelection::AllExhausted { .. }
    ));
    pools.apply(&cooled("pool-c", 9_000));
    let cooling = candidate("preset-c", "claude", "sonnet", "pool-c", SkillGrade::L3, 0);
    match select_failover_candidate(&[cooling], &req, &pools, 1_000) {
        FailoverSelection::AllExhausted { earliest_recheck_at_ms, .. } => {
            assert_eq!(earliest_recheck_at_ms, Some(9_000));
        }
        FailoverSelection::Selected { candidate, .. } => panic!("cooling pool must not be selected: {}", candidate.preset_id),
    }
    let retry = TaskRecoveryEvent::RetryScheduled {
        task_id: 1,
        record: attempt(1, "job-1", 1, AttemptOutcome::RateLimited {}),
        max_attempts: 3,
        next_retry_at_ms: 2_000,
        wake_seq: 1,
        fault: RemoteFaultKind::RateLimited { retry_after_ms: None },
    };
    let mut state = TaskRecoveryState::fold([&retry]);
    assert_eq!(state.due_wake_seq("delivered", false, 2_000), None);
    assert_eq!(state.due_wake_seq("cancelled", true, 2_000), None);
    assert_eq!(state.due_wake_seq("delivered", true, 1_999), None);
    assert_eq!(state.due_wake_seq("delivered", true, 2_000), Some(1));
    state.apply(&TaskRecoveryEvent::WakeConsumed {
        task_id: 1,
        wake_seq: 1,
        new_job_id: "job-2".into(),
        at_ms: 2_000,
        preset_id: None,
        quota_pool: None,
    });
    assert_eq!(state.due_wake_seq("delivered", true, 2_001), None);
    assert_eq!(state.next_wake_seq(), 2);
    assert_eq!(DEFAULT_MAX_AUTO_RETRIES, 3);
    assert_eq!(DEFAULT_POOL_ADMISSION_CAP, 12);
}

// ===========================================================================
// Witness contract oracles
// ===========================================================================
#[rustfmt::skip]
#[test]
fn phase14_intent_spec_net_contract_oracle() {
    let root = repo_root();
    assert_topo_lock_guard_source(&root);
    assert_schema_topo_hoist();
    assert_migrated_dml_source(&root);
    assert_pgpass_hardening_source(&root);
    assert_session_counters_source();
    assert_fleet_board_counters_source(&root);
    assert_batched_recovery_source(&root);
    assert_interventions_view_source();
    assert_human_intent_index_source();
    assert_experience_interventions_source(&root);
    assert_quota_recovery_source(&root);
    let mut tracker = PoolTracker::with_cap(4);
    tracker.apply(&cooled("pool-a", 10_000));
    assert_eq!(tracker.get("pool-a").expect("pool").admitted, 2);
    assert_eq!(bounded_retry_delay_ms(3, None), 120_000);
    assert_eq!(bounded_retry_delay_ms(0, Some(1)), MIN_RATE_LIMIT_MS);
}
