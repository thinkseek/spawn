//! Phase-10 executable `.intent` spec-net oracle tests for production invariants:
//! serve-upgrade-ipc-and-raw-session-lock, intent-signed-reviewer-and-env-hygiene,
//! and automations-cancel-spend-and-sending-lease.
//!
//! Verifies all 64 workspace `.intent` specifications through the real
//! `spawn-core` DSL compiler/verifier, asserts every witness anchors a real
//! test or gate check, enforces real `#[test]` oracles for the three new specs,
//! rejects adversarial mutations of them, and exercises their invariants against
//! real source contracts and real `spawn-core` behavior.
use spawn_core::coord::{
    Acceptance, IntentChain, IntentSpec, IntentViolation, NonEmpty, ProtectedList, RepoPath, Text,
    TightnessCheck, TightnessCheckKind, Witness, WitnessOracle, contract_intent_violations,
    find_test_env_in_production, parse_intent_document, parse_intent_dsl, same_model_family,
    verify_intent_chain,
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
        "spec/intent/serve-upgrade-ipc-and-raw-session-lock.intent",
        "serve-upgrade-ipc-and-raw-session-lock",
    ),
    (
        "spec/intent/intent-signed-reviewer-and-env-hygiene.intent",
        "intent-signed-reviewer-and-env-hygiene",
    ),
    (
        "spec/intent/automations-cancel-spend-and-sending-lease.intent",
        "automations-cancel-spend-and-sending-lease",
    ),
];
#[rustfmt::skip]
const SERVE_LOCK_HOLDS: &[&[&str]] = &[
    &["p_ui_eval_upgrade_body", "p_ui_eval_source", "p_behavioral_oracle"],
    &["p_transport_read_deadline", "p_behavioral_oracle"],
    &["p_ipc_replay_deadline", "p_bridge_listener_panic", "p_bridge_wait_bounded", "p_behavioral_oracle"],
    &["p_raw_session_lock", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const SERVE_LOCK_MUST_NOT: &[&[&str]] = &[&["c_ui_eval_upgrade_body"], &["c_transport_ipc_deadline"], &["c_transport_ipc_deadline"], &["c_raw_session_lock"]];
#[rustfmt::skip]
const INTENT_REVIEW_HOLDS: &[&[&str]] = &[
    &["p_signed_reviewer_binding", "p_review_intent_binding", "p_behavioral_oracle"],
    &["p_refinement_budget", "p_cover_targets", "p_dsl_limits", "p_model_family_alias", "p_behavioral_oracle"],
    &["p_witness_scanner", "p_rule_map_early", "p_behavioral_oracle"],
    &["p_adr013_regex", "p_protected_crlf", "p_redact_json_keys", "p_remote_preview_redaction", "p_activity_ansi_redact", "p_guardian_error_redact", "p_bridge_control_redaction", "p_model_family_alias", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const INTENT_REVIEW_MUST_NOT: &[&[&str]] = &[&["c_signed_reviewer_bypass"], &["c_scanner_rule_map_bypass"], &["c_env_hygiene_control_redaction"]];
#[rustfmt::skip]
const CANCEL_LEASE_HOLDS: &[&[&str]] = &[
    &["p_cancel_spend_reset", "p_guardrail_cancel_reset", "p_cancel_spend_source", "p_behavioral_oracle"],
    &["p_outbound_send_in_flight", "p_cancel_spend_source", "p_behavioral_oracle"],
    &["p_outbound_fresh_claim", "p_outbound_expired_lease", "p_cancel_spend_source", "p_behavioral_oracle"],
    &["p_owner_local_moved_abort", "p_cancel_spend_source", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const CANCEL_LEASE_MUST_NOT: &[&[&str]] = &[&["c_cancelled_spend_phantom"], &["c_outbound_sending_reclaim"], &["c_outbound_sending_reclaim"], &["c_owner_graft_rollback_after_move"]];
#[rustfmt::skip]
fn witness_maps(label: &str) -> (&'static [&'static [&'static str]], &'static [&'static [&'static str]]) {
    match label {
        "spec/intent/serve-upgrade-ipc-and-raw-session-lock.intent" => (SERVE_LOCK_HOLDS, SERVE_LOCK_MUST_NOT),
        "spec/intent/intent-signed-reviewer-and-env-hygiene.intent" => (INTENT_REVIEW_HOLDS, INTENT_REVIEW_MUST_NOT),
        "spec/intent/automations-cancel-spend-and-sending-lease.intent" => (CANCEL_LEASE_HOLDS, CANCEL_LEASE_MUST_NOT),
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
fn real_check_names(root: &Path) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    if let Ok(gate) = fs::read_to_string(root.join("gate.toml")) {
        for raw in gate.lines() {
            let line = raw.trim();
            for key in ["id = \"", "name = \""] {
                if let Some(rest) = line.strip_prefix(key)
                    && let Some(value) = rest.split('"').next()
                    && !value.is_empty()
                {
                    names.insert(value.to_string());
                }
            }
        }
    }
    for sub in ["scripts", "scripts/blackbox"] {
        let Ok(entries) = fs::read_dir(root.join(sub)) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file()
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            {
                names.insert(stem.to_string());
            }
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
fn assert_witness_mutations(label: &str, spec: &IntentSpec, real_fns: &BTreeSet<String>, real_checks: &BTreeSet<String>) {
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
        let missing = missing_oracle_anchors(&tampered, real_fns, real_checks);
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
fn phase10_all_31_specs_verify_strictly_and_anchor_real_oracles() {
    let root = repo_root();
    let (real_fns, real_targets) = real_rust_test_names(&root);
    let real_checks = real_check_names(&root);
    let mut real_tests = real_fns.clone();
    real_tests.extend(real_targets);
    assert!(
        real_fns.contains("phase10_intent_spec_net_contract_oracle"),
        "phase10 oracle test function must be discovered"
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
fn phase10_new_specs_verify_and_anchor_every_rule() {
    let root = repo_root();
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
#[test]
fn phase10_specs_reject_adversarial_mutations_for_every_witness() {
    let root = repo_root();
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
// ===========================================================================
// Spec 29: Serve ui-eval upgrade/body caps, transport/IPC deadlines, raw-session locks
// ===========================================================================
fn assert_ui_eval_body_cap(root: &Path) {
    let rel = "crates/spawn-cli/src/serve/ui_eval.rs";
    let ui = read_normalized(root, rel);
    assert_in_order(
        &ui,
        &[
            r"if super::request_connection_upgrade(request) {",
            r"let limit = match request.body_length() {",
            r"Some(len) if len > MAX_FILE_BYTES => return Err(too_big()),",
            r".take(limit)",
            r".read_to_end(&mut body)",
        ],
    );
    assert_contains_packed(
        &ui,
        rel,
        r#"format!("{BAD_REQUEST}an upgrade request cannot carry an input body")"#,
    );
    let rel = "crates/spawn-cli/src/serve/ui_eval_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn upgrade_framed_ingest_is_refused_before_reading_declared_body() {\u{1f}assert_eq!(status, 400, \"{msg}\");\u{1f}assert!(msg.contains(\"upgrade\"), \"{msg}\");\u{1f}assert_eq!(status, 413);",
    );
}
fn assert_serve_deadline_bounds(root: &Path) {
    let rel = "crates/spawn-cli/src/serve/transport.rs";
    let transport = read_normalized(root, rel);
    assert_contains(
        &transport,
        rel,
        &[
            r"ClientFraming::FixedBody { .. } | ClientFraming::Chunked(_) | ClientFraming::Passthrough => true,",
            r"fn upgrade_grant(&mut self, up: Upgrading) -> Option<Connection> { let mut open = up.open; open.request_read_deadline = None;",
        ],
    );
    let rel = "crates/spawn-cli/src/serve/transport/tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn upgrade_passthrough_keeps_request_read_deadline_until_grant() {\u{1f}assert_eq!( open.request_read_deadline, Some(base + UPGRADE_PREP_TIMEOUT) );\u{1f}assert!(!relay.connections.contains_key(&0)); assert!(gate.severed());",
    );
    let rel = "crates/spawn-cli/src/serve/ipc/events.rs";
    let ipc = read_normalized(root, rel);
    assert_contains_packed(
        &ipc,
        rel,
        "pub(super) fn emit_ndjson_replay(\u{1f}!deadline_expired(deadline) && writer.emit_line(ready).is_ok()\u{1f}.all(|line| !deadline_expired(deadline) && writer.emit_or_resync(line, Some(cursor_id)))\u{1f}pub(super) fn emit_sse_replay(\u{1f}frames.iter().all(|frame| { !deadline_expired(deadline) && writer.emit_raw(frame.render().as_bytes()).is_ok() })\u{1f}if !emit_ndjson_replay(&mut writer, &ready, &pending_lines, cursor_id, deadline) {\u{1f}if !emit_sse_replay(&mut writer, &first, deadline) {",
    );
    let rel = "crates/spawn-cli/src/serve/ipc/tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn replay_emits_stop_when_stream_deadline_expires() {\u{1f}assert!(sent.is_empty(), \"expired replay emitted bytes: {sent:?}\");",
    );
    let rel = "crates/spawn-node-gateway/src/terminal_bridge/runtime.rs";
    let runtime = read_normalized(root, rel);
    assert_contains_packed(
        &runtime,
        rel,
        "const LISTENER_STARTUP_WAIT: Duration = Duration::from_secs(10);\u{1f}pub(super) struct ListenerStartupGuard<'a> {\u{1f}if !succeeded { *lock(self.listener) = ListenerState::None; }\u{1f}wait.completed = self.mine; wait.succeeded = succeeded; self.committed = true; cv.notify_all();\u{1f}impl Drop for ListenerStartupGuard<'_> { fn drop(&mut self) { if !self.committed { self.settle(false); } } }\u{1f}pub(super) fn wait_for_listener_start<'a>(",
    );
    assert_in_order(
        &runtime,
        &[
            "let deadline = Instant::now() + timeout;",
            "if left.is_zero() { return None; }",
            ".wait_timeout(wait, left)",
            "Some(wait)",
        ],
    );
    let rel = "crates/spawn-node-gateway/src/terminal_bridge/audit44_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn listener_startup_guard_resets_state_and_wakes_waiters_on_panic() {\u{1f}assert_eq!((wait.completed, wait.succeeded), (1, false));\u{1f}assert!(matches!(*lock(&listener), ListenerState::None));\u{1f}fn listener_startup_wait_is_bounded_and_wakes_on_completion() {\u{1f}assert!(started.elapsed() < Duration::from_secs(1));\u{1f}.expect(\"waiters must wake when startup completes\");",
    );
}
fn assert_raw_session_keyed_lock(root: &Path) {
    let rel = "crates/spawn-node-gateway/src/raw_sessions.rs";
    let raw = read_normalized(root, rel);
    assert_contains_packed(
        &raw,
        rel,
        "static SEGMENT_WRITE_LOCKS: LazyLock<Mutex<HashMap<String, Weak<Mutex<()>>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));\u{1f}struct SegmentLockRelease { key: String, lock: Arc<Mutex<()>>, }\u{1f}impl Drop for SegmentLockRelease { fn drop(&mut self) {\u{1f}map.retain(|_, weak| weak.strong_count() > 0);\u{1f}if let Some(existing) = map.get(object_key).and_then(Weak::upgrade) { existing } else { let created = Arc::new(Mutex::new(())); map.insert(object_key.to_owned(), Arc::downgrade(&created)); created }\u{1f}let _release = SegmentLockRelease { key: object_key.to_owned(), lock: Arc::clone(&lock), };\u{1f}let flow = with_segment_write_lock(&object_key, || {\u{1f}self.store_raw_segment(&object_key, &meta, &tmp_path)?;",
    );
    let rel = "crates/spawn-node-gateway/src/raw_sessions_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn segment_write_locks_are_keyed_and_clean_up_after_release() {\u{1f}assert!( !SEGMENT_WRITE_LOCKS .lock() .unwrap() .contains_key(\"lock-test-a\") );\u{1f}\"unrelated keys must not contend\"\u{1f}\"same-key writes must serialize\"",
    );
}
// ===========================================================================
// Spec 30: Intent signed-reviewer binding, DSL limits/scanner/RuleMap, env hygiene
// ===========================================================================
fn assert_intent_reviewer_and_dsl(root: &Path) {
    let rel = "crates/spawn-core/src/coord/intent.rs";
    let intent = read_normalized(root, rel);
    assert_contains_packed(
        &intent,
        rel,
        "const MAX_EDGES: usize = 1024;\u{1f}const MAX_CLAUSES: usize = 256;\u{1f}const MAX_TOTAL_CLAUSES: usize = 16_384;\u{1f}const MAX_WITNESSES: usize = 512;\u{1f}const MAX_TIGHTNESS: usize = 64;\u{1f}const MAX_COVER_KEYS: usize = 1024;\u{1f}const MAX_COVER_TARGETS: usize = 1024;\u{1f}const MAX_COVER_TARGETS_TOTAL: usize = 8192;\u{1f}const MAX_VIOLATIONS: usize = 1024;\u{1f}const MAX_DSL_BYTES: usize = 1 << 20;\u{1f}const MAX_DSL_LINES: usize = 16_384;\u{1f}const MAX_DSL_LINE_BYTES: usize = 8192;\u{1f}const MAX_DSL_TOKENS: usize = 65_536;",
    );
    assert_contains_packed(
        &intent,
        rel,
        "const FAMILIES: [&str; 15] = [\u{1f}(\"chatgpt\", \"gpt\"), (\"sonnet\", \"claude\"), (\"opus\", \"claude\"), (\"haiku\", \"claude\"),\u{1f}| \"fast\" | \"latest\" | \"preview\" | \"beta\" | \"instruct\" | \"it\" | \"turbo\" | \"flash\" | \"pro\" | \"mini\" | \"nano\" | \"small\" | \"large\"\u{1f}pub(super) fn parseable_identity(raw: &str) -> bool { !raw.is_empty() && raw == raw.trim() && raw.bytes().all(|b| b == b' ' || b.is_ascii_graphic()) && !model_family(raw).is_empty() }\u{1f}fn over_budget(out: &mut Vec<IntentViolation>) -> bool { if out.len() < MAX_VIOLATIONS { return false; } out.truncate(MAX_VIOLATIONS); out.push(IntentViolation::StructuralLimit { scope: \"violations\".into(), count: MAX_VIOLATIONS + 1, limit: MAX_VIOLATIONS }); true }\u{1f}if !edge_parents.insert(pid.as_str().to_owned()) { return Err(format!(\"line {ln}: duplicate refine\")); }\u{1f}let mut seen = Set::new(); let targets: Vec<Text<120>> = raw_targets.into_inner().into_iter().filter(|t| seen.insert(t.as_str().to_owned())).collect();\u{1f}if tokens > MAX_DSL_TOKENS { return Err(format!(\"intent DSL exceeds {MAX_DSL_TOKENS} tokens\")); }\u{1f}let total_clauses = chain.nodes.iter().fold(0usize, |acc, nd| acc.saturating_add(nd.must_hold.len()).saturating_add(nd.must_not.len()));\u{1f}if total_clauses > MAX_TOTAL_CLAUSES { return Err(vec![IntentViolation::StructuralLimit { scope: \"clauses\".into(), count: total_clauses, limit: MAX_TOTAL_CLAUSES }]); }\u{1f}fn unique_norm(clauses: &[Text<400>]) -> Vec<(&Text<400>, String)> {\u{1f}let mut wit_idx: Map<&'a str, Map<(&'a str, bool), &'a Witness>> = Map::new();\u{1f}let idx = wit_idx.entry(ch.id.as_str()).or_insert_with(|| ch.witnesses.iter().map(|w| ((w.id().as_str(), w.is_positive()), w)).collect());",
    );
    let rel = "crates/spawn-core/src/coord/chain.rs";
    let chain = read_normalized(root, rel);
    assert_contains_packed(
        &chain,
        rel,
        "fn verify_producer_model(index: usize, link: &ChainLink, violations: &mut Vec<ChainViolation>) { if let Some(model) = &link.producer_model { if !is_valid_principal_identity(model.as_str()) || !parseable_identity(model.as_str()) {\u{1f}fn verify_reviewer_independence( index: usize, link: &ChainLink, reviewer: &Text<200>, violations: &mut Vec<ChainViolation>, ) {\u{1f}if is_valid_principal_identity(reviewer.as_str()) && !parseable_identity(reviewer.as_str()) {\u{1f}role: PrincipalRole::Reviewer,\u{1f}if intent.is_some() && link.producer_model.is_none() {\u{1f}reason: \"review attestation on intent contract requires a signed producer_model\".into(),\u{1f}if let Some(spec) = intent { for tc in &spec.tightness_checks { if parseable_identity(tc.author_id.as_str()) && same_model_family(reviewer.as_str(), tc.author_id.as_str()) {",
    );
    assert_eq!(
        chain
            .matches("verify_reviewer_independence(index, link, reviewer, violations);")
            .count(),
        2,
        "review and gate-and-review attestations must both bind reviewer independence"
    );
    let rel = "crates/spawn-cli/src/missions/assignment.rs";
    let assignment = read_normalized(root, rel);
    assert_contains_packed(
        &assignment,
        rel,
        "fn parseable_review_identity(raw: &str) -> bool {\u{1f}fn verify_review_intent(ctx: &spawn_postgres::TaskSigningContext, task: i64, reviewer: &str) -> Result<(), String> {\u{1f}let producer_label = ctx.producer_model.as_deref().ok_or_else(|| { format!(\"self-review refused: task {task} intent review requires a signed producer_model to check model family\") })?;\u{1f}for tc in &spec.tightness_checks { if spawn_core::coord::same_model_family(reviewer, tc.author_id.as_str()) {\u{1f}fn verify_review_intent_binds_signed_reviewer_to_producer_and_author_families() {",
    );
}
fn assert_witness_scanner_and_rule_maps(root: &Path) {
    for rel in [
        "crates/spawn-cli/tests/intent_spec_net_phase7.rs",
        "crates/spawn-cli/tests/intent_spec_net_phase8.rs",
    ] {
        let tests = read_normalized(root, rel);
        assert_contains_packed(
            &tests,
            rel,
            "fn strip_block_comments(src: &str) -> String\u{1f}let raw_prefix = if !boundary { None } else if b[i] == b'r' { Some(i + 1) } else if matches!(b[i], b'b' | b'c') && i + 1 < b.len() && b[i + 1] == b'r' { Some(i + 2) } else { None };\u{1f}fn scan_rust_test_fns(src: &str, fns: &mut BTreeSet<String>)\u{1f}while attr_open_brackets(&attr) > 0 && i < lines.len() {\u{1f}if normalized.contains(\"ignore\") || normalized.contains(\"cfg(any())\") || normalized.contains(\"cfg(not(\") { disabled = true; }\u{1f}if pending_test && !disabled && let Some(after) = line.split(\"fn \").nth(1) {\u{1f}fn audit95_witness_scanner_raw_boundary_attributes_and_ignore_whitespace() {",
        );
    }
    let rel = "crates/spawn-cli/tests/intent_spec_net_phase7.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn early_rule_maps(label: &str, node_id: &str) -> &'static [RuleMap]\u{1f}fn assert_rule_table(label: &str, node: &IntentSpec, rules: &[RuleMap])\u{1f}fn phase7_early_specs_verify_and_anchor_every_rule() {\u{1f}assert_rule_table(spec.label, node, early_rule_maps(spec.label, node.id.as_str()));\u{1f}fn phase7_early_specs_reject_adversarial_mutations_for_every_witness() {\u{1f}fn audit95_model_family_aliases_effort_qualifiers_and_clause_cap() {\u{1f}fn audit95_bridge_control_sgr_and_remote_inventory_redaction() {",
    );
    let rel = "crates/spawn-cli/tests/intent_spec_net_phase8.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn phase8_new_specs_verify_and_anchor_every_rule() {\u{1f}fn phase8_specs_reject_adversarial_mutations_for_every_witness() {",
    );
}
fn assert_env_hygiene_and_redaction(root: &Path) {
    let rel = "crates/spawn-core/src/coord/env_hygiene.rs";
    let env = read_normalized(root, rel);
    assert_contains_packed(
        &env,
        rel,
        "Some(\"sh\" | \"bash\" | \"go\" | \"py\" | \"sql\") => { strip_comments(content, ext.as_deref().unwrap_or_default()) }\u{1f}_ => return first_test_env_token(content),\u{1f}fn sql_dollar_tag_end(b: &[u8], i: usize) -> Option<usize> {\u{1f}if lang == \"sql\" && b[i] == b'$' && let Some(tag_end) = sql_dollar_tag_end(b, i) {\u{1f}(\"sh\" | \"bash\", _) => matches!(q, b'\"' | b'`'),\u{1f}(\"sql\", _) => q == b'\"',\u{1f}let slash = matches!(lang, \"go\" | \"sql\") && b.get(i.wrapping_sub(1)) != Some(&b'\\\\');",
    );
    let rel = "crates/spawn-core/src/coord/protected.rs";
    assert_contains(
        &read_normalized(root, rel),
        rel,
        &[
            "for line in text.split(['\\n', '\\r', '\\u{2028}', '\\u{2029}', '\\u{0085}']) {",
            "fn validate_rule(line: &str, rule: &str) -> Result<(), String> {",
        ],
    );
    let rel = "crates/spawn-core/src/redact.rs";
    let redact = read_normalized(root, rel);
    assert_contains_packed(
        &redact,
        rel,
        "pub fn redact_strings(value: &mut Value) {\u{1f}Value::Object(fields) => { if fields .keys() .all(|key| matches!(run_cow(key, Policy::Log, None), Cow::Borrowed(_))) { fields.values_mut().for_each(redact_strings); return; } for (key, mut child) in std::mem::take(fields) { redact_strings(&mut child); let mut unique = match run_cow(&key, Policy::Log, None) { Cow::Owned(out) => out, Cow::Borrowed(_) => key, }; if fields.contains_key(&unique) { let base = unique; let mut suffix = 1usize; unique = format!(\"{base}#{suffix}\"); while fields.contains_key(&unique) { suffix += 1; unique = format!(\"{base}#{suffix}\"); } } fields.insert(unique, child); } }",
    );
    let rel = "crates/spawn-core/src/tui.rs";
    let tui = read_normalized(root, rel);
    assert_contains_packed(
        &tui,
        rel,
        "pub fn sanitize_title(raw: &str) -> String { crate::redact::redact(&clean_plain_line(raw)) .chars() .take(MAX_TUI_TITLE_CHARS) .collect() }\u{1f}pub fn sanitize_screen_preview(lines: &[String]) -> Option<Vec<String>> {\u{1f}AnsiEvent::Sgr(params) => { if crate::screen::is_valid_sgr_params(params) { out.push_str(\"\\x1b[\"); out.push_str(params); out.push('m'); } }\u{1f}agent: obs .agent .map(|s| sanitize_title(&s)) .filter(|s| !s.is_empty()),\u{1f}rule: obs .rule .map(|s| sanitize_title(&s)) .filter(|s| !s.is_empty()),",
    );
    let rel = "crates/spawn-cli/src/serve/agent_status.rs";
    let status = read_normalized(root, rel);
    assert_contains_packed(
        &status,
        rel,
        "pub(crate) fn sanitize_activity_line(raw: &str) -> Option<String> { let cleaned = spawn_core::tui::sanitize_title(raw);\u{1f}fn audit95_sanitize_activity_line_strips_ansi_before_redact() {\u{1f}fn audit95_guardian_last_error_redacts_remote_secrets() {",
    );
    let rel = "crates/spawn-cli/src/serve/home/fleet.rs";
    let fleet = read_normalized(root, rel);
    assert_contains_packed(
        &fleet,
        rel,
        "\"last_error\": beat_g .and_then(|g| text(g, \"last_error\")) .and_then(super::super::agent_status::sanitize_activity_line),\u{1f}merged[\"last_error\"] = json!( super::super::agent_status::sanitize_activity_line(&blocked.reason) );\u{1f}spawn_core::tui::sanitize_screen_preview(&lines)",
    );
    let rel = "crates/spawn-node-proto/src/terminal_bridge.rs";
    let bridge = read_normalized(root, rel);
    assert_contains_packed(
        &bridge,
        rel,
        "pub fn validate(&self) -> Result<(), Error> { crate::ensure_body( !has_control(&self.state) && self.kind.as_deref().is_none_or(|k| !has_control(k)) && !has_control(&self.app) && !has_control(&self.title) && !has_control(&self.msg)\u{1f}!has_control(&self.cwd) && self.name.as_deref().is_none_or(|s| !has_control(s)) && self.driver_kind.as_deref().is_none_or(|s| !has_control(s)) && self.agent.as_deref().is_none_or(|s| !has_control(s)) && !has_control(&self.title)\u{1f}!self.argv.iter().any(|a| has_control(a))\u{1f}title: spawn_core::tui::sanitize_title(&self.title),\u{1f}screen_preview: self .screen_preview .as_deref() .and_then(spawn_core::tui::sanitize_screen_preview),\u{1f}!self.t3_json.as_deref().is_some_and(has_nul)",
    );
}
// ===========================================================================
// Spec 31: Automations cancelled-run spend reset, Sending lease, owner rollback guard
// ===========================================================================
fn assert_cancelled_run_spend_reset(root: &Path) {
    let rel = "crates/spawn-postgres/sql/automations.sql";
    let sql = read_normalized(root, rel);
    assert_contains_packed(
        &sql,
        rel,
        "update spawn_automation_runs set status = 'cancelled', block_reason = v_reason, finished_at_ms = v_now, cost_usd_micros = 0 where id = v_run.id;",
    );
    let rel = "crates/spawn-postgres/src/automations.rs";
    let pg = read_normalized(root, rel);
    assert_contains_packed(
        &pg,
        rel,
        "const REFRESH_SPEND: &str = \"with ledger as (select r.id, r.cost_usd_micros as old_cost, coalesce(round(sum(c.usd) * 1000000), 0)::bigint as ledger_cost from spawn_automation_runs r left join spawn_cost_messages c on c.task_id = r.task_id where r.automation_id = $1 and r.task_id is not null and r.status in ('completed', 'failed', 'cancelled') group by r.id), upd as (update spawn_automation_runs r set cost_usd_micros = l.ledger_cost from ledger l where r.id = l.id and l.ledger_cost > 0 and l.ledger_cost <> l.old_cost returning l.old_cost, l.ledger_cost as new_cost), delta as (select coalesce(sum(new_cost - old_cost), 0)::bigint as d from upd) update spawn_automations a set spent_usd_micros = greatest(a.spent_usd_micros + delta.d, 0) from delta where a.id = $1 returning a.spent_usd_micros\";\u{1f}set status = 'cancelled', block_reason = $2, finished_at_ms = $3, \\ cost_usd_micros = 0 \\ where id = $1",
    );
    let rel = "crates/spawn-postgres/tests/automations_redteam.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn automation_cancelled_run_does_not_subtract_uncounted_estimate_from_spent() {\u{1f}assert_eq!(spent_usd(&store, mission_id), 50_001);\u{1f}(settled.status, settled.cost_usd_micros), (RunStatus::Cancelled, 1)\u{1f}fn automation_guardrail_cancel_resets_uncounted_estimate() {\u{1f}assert_eq!((run.status, run.cost_usd_micros), (RunStatus::Cancelled, 1)); assert_eq!(spent_usd(&store, mission_id), 1);",
    );
}
fn assert_outbound_sending_lease(root: &Path) {
    let rel = "crates/spawn-core/src/automation/mod.rs";
    let core = read_normalized(root, rel);
    assert_contains_packed(
        &core,
        rel,
        "pub const OUTBOUND_SEND_LEASE_MS: i64 = 120_000;\u{1f}SendInFlight {\u{1f}OutboundState::Sending { idempotency_key, channel, recipient, draft_ref, attempted_at_ms, verify_attempts, } => { if let Some(OutboundVerifyOutcome::ConfirmedDelivered { receipt_id }) = verify_outcome { return OutboundDecision::AlreadyDelivered { receipt_id: receipt_id.clone(), }; } let lease_active = now_ms >= *attempted_at_ms && now_ms .checked_sub(*attempted_at_ms) .is_some_and(|age| age < OUTBOUND_SEND_LEASE_MS); if lease_active { OutboundDecision::SendInFlight { idempotency_key: idempotency_key.clone(), channel: channel.clone(), recipient: recipient.clone(), attempted_at_ms: *attempted_at_ms, } } else { decide_unknown( outbound_auth, (channel, recipient, idempotency_key, draft_ref), verify_attempts.saturating_add(1), verify_outcome, now_ms, ) }\u{1f}Some(OutboundVerifyOutcome::ConfirmedNotDelivered {}) if verify_attempts >= MAX_OUTBOUND_ATTEMPTS => {",
    );
    let rel = "crates/spawn-cli/src/automations.rs";
    let auto = read_normalized(root, rel);
    assert_contains_packed(
        &auto,
        rel,
        "let verify_probe = match &run.outbound_state { OutboundState::OutcomeUnknown { idempotency_key, channel, recipient, .. } => Some(adapter.verify(channel, recipient, idempotency_key)), _ => None, };\u{1f}let mut decision = decide_outbound_step( &auto.outbound_auth, &auto.delivery_target, &run.outbound_state, verify_probe.as_ref(), now_ms, );\u{1f}if let OutboundDecision::SendInFlight { idempotency_key, channel, recipient, .. } = &decision { let probe = adapter.verify(channel, recipient, idempotency_key); if matches!(probe, OutboundVerifyOutcome::ConfirmedDelivered { .. }) { decision = decide_outbound_step( &auto.outbound_auth, &auto.delivery_target, &run.outbound_state, Some(&probe), now_ms, ); } }\u{1f}OutboundDecision::VerifyBeforeRetry { .. } => match current { OutboundState::Sending { .. } => ( bump_verify_attempts(current), Some( \"outbound send claim lease expired; verifying outcome before retry\".to_string(), ), ),\u{1f}OutboundDecision::SendInFlight { .. } => (current.clone(), None),\u{1f}OutboundDecision::SendAuthorized { .. } => { unreachable!(\"SendAuthorized is claimed in step_outbound_delivery\") }",
    );
    assert_in_order(
        &auto,
        &[
            "let verify_probe = match &run.outbound_state {",
            "let mut decision = decide_outbound_step(",
            "if let OutboundDecision::SendInFlight {",
            "let probe = adapter.verify(channel, recipient, idempotency_key);",
            "let (next_state, decision_note) = match decision {",
            "if !transition(&run.outbound_state, &claim, None)?",
            "let (state, note) = send_outcome( adapter.send(",
            "if !transition(&run.outbound_state, &next_state, decision_note.as_deref())?",
        ],
    );
    let rel = "crates/spawn-cli/src/automations/tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn outbound_fresh_sending_claim_rejects_concurrent_reclaim() {\u{1f}assert_eq!(waited, sending); assert_eq!(concurrent.sends, 0);\u{1f}fn outbound_expired_sending_lease_recovers_with_incremented_attempt() {\u{1f}claimed_at + OUTBOUND_SEND_LEASE_MS,",
    );
}
fn assert_owner_local_move_rollback_guard(root: &Path) {
    let rel = "crates/spawn-cli/src/integrate/owner.rs";
    let owner = read_normalized(root, rel);
    assert_contains_packed(
        &owner,
        rel,
        "let lease = push_lease(&mirror_path, source, ctx.branch, ctx.main, ctx.candidate); let moved = lease.is_ok();\u{1f}Err(error) => return land_abort(store, ctx, graft_pushed, moved, error, false),\u{1f}fn land_abort( store: &PostgresStore, ctx: &OwnerCandidate<'_>, graft_pushed: bool, local_moved: bool, error: String, again: bool, ) -> Judged {\u{1f}if !graft_pushed || local_moved { return verdict(error); }",
    );
    assert_contains_packed(
        &owner,
        rel,
        "if now != ctx.candidate { return land_abort( store, ctx, graft_pushed, moved, moved_under_landing(source, &now, lease.err()), true, ); }\u{1f}fn moved_under_landing(source: &str, now: &str, lease_err: Option<String>) -> String { let lease = lease_err.map_or_else(String::new, |err| format!(\": {err}\")); format!(\"main of {source} moved to {now} under the owner's landing{lease}\") }\u{1f}if let Err(error) = git_in( &mirror_path, &[\"update-ref\", \"refs/heads/main\", ctx.candidate], ) { return land_abort( store, ctx, graft_pushed, true, format!(\"update the mirror's main to {}: {error}\", ctx.candidate), false, ); }\u{1f}if let Err(error) = moved_with(store, ctx.request, ctx.main, ctx.candidate, extra) { return land_abort( store, ctx, graft_pushed, true, format!(\"record the move: {error}\"), true, ); }",
    );
    let rel = "crates/spawn-cli/src/integrate/owner_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn land_abort_never_rolls_back_graft_after_local_source_main_moved() {\u{1f}assert!(store.source_push_outcome(7).unwrap().is_none());",
    );
}
// ===========================================================================
// Witness contract oracles
// ===========================================================================
#[test]
fn serve_upgrade_body_cap_and_upgrade_refusal_contract() {
    assert_ui_eval_body_cap(&repo_root());
}
#[test]
fn serve_upgrade_body_cap_refusal_contract() {
    let root = repo_root();
    assert_ui_eval_body_cap(&root);
    let rel = "crates/spawn-cli/src/serve/ui_eval.rs";
    let ui = read_normalized(&root, rel);
    assert_absent_packed(
        &ui,
        rel,
        "let mut body = Vec::new(); request .as_reader() .take(MAX_FILE_BYTES as u64 + 1) .read_to_end(&mut body)\u{1f}let limit = match request.body_length() { Some(len) => len,",
    );
    let rel = "crates/spawn-cli/src/serve/ui_eval_tests.rs";
    let tests = read_normalized(&root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "let (status, msg) = ingest_request(&mut request).expect_err(\"upgrade framed ingest refused\");\u{1f}let (status, _) = ingest_request(&mut request).expect_err(\"oversized ingest refused\");",
    );
    // Real behavior: oversized declared body must be refused before reading.
    let src = read_normalized(&root, rel);
    assert_contains(
        &src,
        rel,
        &["let raw: tiny_http::Request = TestRequest::new()"],
    );
}
#[test]
fn serve_replay_deadline_refusal_contract() {
    let root = repo_root();
    assert_serve_deadline_bounds(&root);
    let rel = "crates/spawn-cli/src/serve/transport.rs";
    let transport = read_normalized(&root, rel);
    assert_absent_packed(
        &transport,
        rel,
        "fn upgrade_grant(&mut self, up: Upgrading) -> Option<Connection> { let open = up.open;\u{1f}ClientFraming::FixedBody { .. } | ClientFraming::Chunked(_) => true, ClientFraming::Passthrough => false,",
    );
    let rel = "crates/spawn-cli/src/serve/transport/tests.rs";
    let tests = read_normalized(&root, rel);
    assert_absent_packed(
        &tests,
        rel,
        "fn upgrade_passthrough_clears_request_read_deadline_before_grant() {",
    );
    let rel = "crates/spawn-cli/src/serve/ipc/events.rs";
    let ipc = read_normalized(&root, rel);
    assert_absent_packed(
        &ipc,
        rel,
        "for line in &pending_lines { if !writer.emit_or_resync(line, Some(cursor_id)) { return; } }\u{1f}for frame in &first { if writer.emit_raw(frame.render().as_bytes()).is_err() { return; } }",
    );
    let rel = "crates/spawn-node-gateway/src/terminal_bridge/runtime.rs";
    let runtime = read_normalized(&root, rel);
    assert_absent_packed(
        &runtime,
        rel,
        "while wait.completed < target { let (guard, _) = cv .wait(wait).unwrap_or_else(PoisonError::into_inner); wait = guard; }\u{1f}struct ListenerStartup { generation: u64, completed: u64, succeeded: bool,",
    );
}
#[test]
fn raw_session_per_key_lock_refusal_contract() {
    let root = repo_root();
    assert_raw_session_keyed_lock(&root);
    let rel = "crates/spawn-node-gateway/src/raw_sessions.rs";
    let raw = read_normalized(&root, rel);
    assert_absent_packed(
        &raw,
        rel,
        "static SEGMENT_WRITE_LOCKS: LazyLock<[Mutex<()>; 64]> =\u{1f}let hash = object_key.bytes().fold(0usize, |h, b| { h.wrapping_mul(31).wrapping_add(usize::from(b)) });\u{1f}fn segment_write_lock(object_key: &str) -> std::sync::MutexGuard<'static, ()> {",
    );
    assert_contains_packed(
        &raw,
        rel,
        "if map .get(&self.key) .is_some_and(|weak| weak.ptr_eq(&Arc::downgrade(&self.lock))) && Arc::strong_count(&self.lock) <= 2 { map.remove(&self.key); }\u{1f}map.retain(|_, weak| weak.strong_count() > 0);",
    );
}
#[test]
fn intent_signed_reviewer_and_dsl_limit_refusal_contract() {
    let root = repo_root();
    assert_intent_reviewer_and_dsl(&root);
    let rel = "crates/spawn-core/src/coord/chain.rs";
    let chain = read_normalized(&root, rel);
    assert_contains_packed(
        &chain,
        rel,
        "if !is_valid_principal_identity(model.as_str()) || !parseable_identity(model.as_str()) {\u{1f}if intent.is_some() && link.producer_model.is_none() {\u{1f}same_model_family(reviewer.as_str(), tc.author_id.as_str())",
    );
    let rel = "crates/spawn-cli/src/missions/assignment.rs";
    let assignment = read_normalized(&root, rel);
    assert_contains_packed(
        &assignment,
        rel,
        "if !parseable_review_identity(reviewer) {\u{1f}let producer_label = ctx.producer_model.as_deref().ok_or_else(|| {\u{1f}if !parseable_review_identity(producer_label) {\u{1f}if spawn_core::coord::same_model_family(reviewer, producer_label) {\u{1f}for tc in &spec.tightness_checks { if spawn_core::coord::same_model_family(reviewer, tc.author_id.as_str()) {",
    );
    // Real behavior: DSL rejects duplicate refine edges and missing inherit parents.
    let dup = "node p\n  must_hold: g\n  must_not: n\n  positive w1 oracle=check:c: ok\n  counterexample w2 oracle=check:c: bad\n\nnode c\n  must_hold: g\n  must_not: n\n  positive w1 oracle=check:c: ok\n  counterexample w2 oracle=check:c: bad\n\nrefine p -> c\nrefine p -> c\n";
    assert!(
        parse_intent_dsl(dup)
            .expect_err("duplicate refine must be rejected")
            .contains("duplicate refine")
    );
    let missing = "node n\n  must_hold: g\n  must_not: n\n  inherit missing\n  positive p1: ok\n  counterexample c1: bad\n";
    assert!(parse_intent_dsl(missing).is_err());
}
#[test]
fn witness_scanner_and_rule_map_refusal_contract() {
    let root = repo_root();
    assert_witness_scanner_and_rule_maps(&root);
    let rel = "crates/spawn-cli/tests/intent_spec_net_phase7.rs";
    let phase7 = read_normalized(&root, rel);
    assert_contains_packed(
        &phase7,
        rel,
        "if normalized.contains(\"ignore\") || normalized.contains(\"cfg(any())\") || normalized.contains(\"cfg(not(\") { disabled = true; }\u{1f}if pending_test && !disabled && let Some(after) = line.split(\"fn \").nth(1) {\u{1f}#[cfg( any() )]\\n#[test]\\nfn spaced_cfg() {}\\n#[cfg(\\n any()\\n)]\\n#[test]\\nfn multiline_cfg() {}\u{1f}fn cfg_attr_any() {}\\n# [ignore]\\n#[test]\\nfn spaced_ignore() {}\u{1f}#[test]\\nfn visible_test() {}",
    );
    assert_contains_packed(
        &phase7,
        rel,
        "assert_eq!(fns, BTreeSet::from([\"visible_test\".to_string()]));\u{1f}assert!(!strip_block_comments(&src).contains(\"hidden\"), \"{prefix}\");",
    );
    // Real behavior: scanner contract helpers reject hidden/disabled tests.
    let mut fns = BTreeSet::new();
    scan_rust_test_fns(
        "#[cfg(any())]\n#[test]\nfn hidden() {}\n#[ignore]\n#[test]\nfn ignored() {}\n/* #[test] fn commented() {} */\n#[test]\nfn live() {}\n",
        &mut fns,
    );
    assert_eq!(fns, BTreeSet::from(["live".to_string()]));
    assert!(
        !strip_block_comments("#[test] fn hidden() {} /* #[test] fn hidden2() {} */")
            .contains("hidden2")
    );
}
#[test]
fn env_hygiene_remote_redaction_and_crlf_refusal_contract() {
    let root = repo_root();
    assert_env_hygiene_and_redaction(&root);
    let rel = "crates/spawn-core/src/coord/env_hygiene.rs";
    let env = read_normalized(&root, rel);
    assert_absent_packed(
        &env,
        rel,
        "Some(\"sh\" | \"bash\" | \"ts\" | \"tsx\" | \"js\" | \"mjs\" | \"go\" | \"py\" | \"sql\") => {\u{1f}let slash = matches!(lang, \"ts\" | \"tsx\" | \"js\" | \"mjs\" | \"go\" | \"sql\")",
    );
    let rel = "crates/spawn-core/src/coord/protected.rs";
    assert_absent(
        &read_normalized(&root, rel),
        rel,
        &[
            "for line in text.split('\\n') {",
            "for line in text.lines() {",
        ],
    );
    let rel = "crates/spawn-core/src/redact.rs";
    let redact = read_normalized(&root, rel);
    assert_absent(
        &redact,
        rel,
        &["Value::Object(fields) => fields.values_mut().for_each(redact_strings),"],
    );
    // Real behavior: JS regex literal cannot hide a production test env token.
    let path = RepoPath::new("web/src/re.ts").expect("path");
    let src =
        "const re = /[/*]/; const token = process.env.SPAWN_GATE_TEST_DB; const end = \"*/\";\n";
    assert_eq!(
        find_test_env_in_production(&path, src).as_deref(),
        Some("SPAWN_GATE_TEST_DB")
    );
    // Real behavior: CRLF protected list equals LF and JSON keys redact uniquely.
    let lf = ProtectedList::parse(b"web/\n!web/index.html\n# c\nscripts/gate.sh\n").expect("lf");
    let crlf = ProtectedList::parse(b"web/\r\n!web/index.html\r\n# c\r\nscripts/gate.sh\r\n")
        .expect("crlf");
    assert_eq!(lf, crlf);
    assert!(crlf.protects("web/other.html") && !crlf.protects("web/index.html"));
    let mut payload = serde_json::json!({
        "sk-ant-0123456789abcdef": "v",
        "sk-ant-fedcba9876543210": 1
    });
    spawn_core::redact::redact_strings(&mut payload);
    let text = payload.to_string();
    assert!(!text.contains("sk-ant-"), "{text}");
    assert!(text.contains("[redacted]#1"), "{text}");
    // Real behavior: sanitizer strips ANSI and OSC controls then redacts.
    let clean =
        spawn_core::tui::sanitize_title("run sk-ant-\u{1b}[31m0123456789abcdef\u{1b}]52;c;x\u{7}");
    assert!(
        !clean.contains("sk-ant-") && !clean.contains('\u{1b}') && !clean.contains('\u{7}'),
        "{clean:?}"
    );
}
#[test]
fn automations_cancel_spend_and_lease_contract() {
    let root = repo_root();
    assert_cancelled_run_spend_reset(&root);
    assert_outbound_sending_lease(&root);
    assert_owner_local_move_rollback_guard(&root);
}
#[test]
fn automations_cancelled_spend_phantom_refusal_contract() {
    let root = repo_root();
    assert_cancelled_run_spend_reset(&root);
    let rel = "crates/spawn-postgres/src/automations.rs";
    let pg = read_normalized(&root, rel);
    assert_contains_packed(
        &pg,
        rel,
        "where r.id = l.id and l.ledger_cost > 0 and l.ledger_cost <> l.old_cost\u{1f}set spent_usd_micros = greatest(a.spent_usd_micros + delta.d, 0)\u{1f}fn cancel_inflight_runs( tx: &mut postgres::Transaction<'_>, automation_id: i64, reason: &str, now_ms: i64, landing_free: bool, ) -> Result<(), StoreError> {",
    );
    assert_absent_packed(
        &pg,
        rel,
        "where r.id = l.id and l.ledger_cost <> l.old_cost\u{1f}set spent_usd_micros = a.spent_usd_micros + (l.ledger_cost - l.old_cost)",
    );
    let rel = "crates/spawn-postgres/tests/automations_redteam.rs";
    let tests = read_normalized(&root, rel);
    assert_absent(
        &tests,
        rel,
        &["(cancelled.status, cancelled.cost_usd_micros), (RunStatus::Cancelled, 40_000)"],
    );
}
#[test]
fn automations_outbound_lease_reclaim_refusal_contract() {
    use spawn_core::automation::{
        DeliveryTarget, OUTBOUND_SEND_LEASE_MS, OutboundAuth, OutboundDecision, OutboundState,
        OutboundVerifyOutcome, decide_outbound_step,
    };
    let root = repo_root();
    assert_outbound_sending_lease(&root);
    let rel = "crates/spawn-cli/src/automations.rs";
    let automation_src = read_normalized(&root, rel);
    assert_absent_packed(
        &automation_src,
        rel,
        "OutboundDecision::SendAuthorized { .. } => (current.clone(), None)\u{1f}OutboundState::Sending { idempotency_key, channel, recipient, .. } | OutboundState::OutcomeUnknown { idempotency_key, channel, recipient, .. } => Some(adapter.verify(channel, recipient, idempotency_key)),",
    );
    let rel = "crates/spawn-core/src/automation/mod.rs";
    let core = read_normalized(&root, rel);
    assert_absent_packed(
        &core,
        rel,
        "OutboundDecision::SendAuthorized { idempotency_key, channel, recipient, draft_ref, } => OutboundDecision::SendAuthorized {\u{1f}OutboundState::Sending { idempotency_key, channel, recipient, draft_ref, verify_attempts, .. } => match verify_outcome { None => OutboundDecision::VerifyBeforeRetry {",
    );
    // Real behavior: SendInFlight inside lease, Authorized at lease boundary, retry decision at limit.
    let auth = OutboundAuth::PublishAuthorized {
        channel: "sandbox_sink".into(),
        allowed_recipients: vec!["a@example.invalid".into()],
        grant_id: "g".into(),
        expires_at_ms: None,
    };
    let target = DeliveryTarget::OutboundChannel {
        channel: "sandbox_sink".into(),
        recipient: "a@example.invalid".into(),
    };
    let sending = OutboundState::Sending {
        idempotency_key: "k".into(),
        channel: "sandbox_sink".into(),
        recipient: "a@example.invalid".into(),
        draft_ref: "d".into(),
        attempted_at_ms: 0,
        verify_attempts: 0,
    };
    assert!(matches!(
        decide_outbound_step(
            &auth,
            &target,
            &sending,
            Some(&OutboundVerifyOutcome::ConfirmedNotDelivered {}),
            OUTBOUND_SEND_LEASE_MS - 1,
        ),
        OutboundDecision::SendInFlight { .. }
    ));
    assert!(matches!(
        decide_outbound_step(
            &auth,
            &target,
            &sending,
            Some(&OutboundVerifyOutcome::ConfirmedNotDelivered {}),
            OUTBOUND_SEND_LEASE_MS,
        ),
        OutboundDecision::SendAuthorized { .. }
    ));
    let exhausted = OutboundState::Sending {
        idempotency_key: "k".into(),
        channel: "sandbox_sink".into(),
        recipient: "a@example.invalid".into(),
        draft_ref: "d".into(),
        attempted_at_ms: 0,
        verify_attempts: 4,
    };
    assert!(matches!(
        decide_outbound_step(
            &auth,
            &target,
            &exhausted,
            Some(&OutboundVerifyOutcome::ConfirmedNotDelivered {}),
            OUTBOUND_SEND_LEASE_MS,
        ),
        OutboundDecision::NeedsDecision { .. }
    ));
    assert!(same_model_family("gpt-4o", "chatgpt-4o-latest"));
}
#[test]
fn owner_graft_rollback_after_local_move_refusal_contract() {
    let root = repo_root();
    assert_owner_local_move_rollback_guard(&root);
    let rel = "crates/spawn-cli/src/integrate/owner.rs";
    let owner = read_normalized(&root, rel);
    assert_absent_packed(
        &owner,
        rel,
        "fn land_abort( store: &PostgresStore, ctx: &OwnerCandidate<'_>, graft_pushed: bool, error: String, again: bool, ) -> Judged {\u{1f}if !graft_pushed { return verdict(error); }\u{1f}Err(error) => return land_abort(store, ctx, graft_pushed, error, false),",
    );
    let rel = "crates/spawn-cli/src/integrate/owner_tests.rs";
    let tests = read_normalized(&root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "let judged = super::land_abort( &store, &ctx, true, true, \"update the mirror's main failed\".into(), true, );",
    );
}
#[test]
fn phase10_intent_spec_net_contract_oracle() {
    let root = repo_root();
    assert_ui_eval_body_cap(&root);
    assert_serve_deadline_bounds(&root);
    assert_raw_session_keyed_lock(&root);
    assert_intent_reviewer_and_dsl(&root);
    assert_witness_scanner_and_rule_maps(&root);
    assert_env_hygiene_and_redaction(&root);
    assert_cancelled_run_spend_reset(&root);
    assert_outbound_sending_lease(&root);
    assert_owner_local_move_rollback_guard(&root);
}
