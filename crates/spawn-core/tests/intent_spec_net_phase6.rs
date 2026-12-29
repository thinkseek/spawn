//! Phase-6 executable `.intent` spec-net oracle tests for production invariants:
//! bridge-cursor-and-scoped-memory, host-cas-merkle-depth-and-gc-isolation,
//! and cli-mission-push-and-scratch-fencing.
//!
//! Verifies all 64 workspace `.intent` specifications through the real
//! `spawn-core` DSL compiler/verifier, asserts every witness anchors a real
//! test or gate check, enforces real `fn` test oracles for the new specs,
//! rejects adversarial mutations of the three new specs, and exercises their
//! invariants against real source contracts.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use spawn_core::coord::{
    Acceptance, IntentChain, IntentSpec, IntentViolation, NonEmpty, Text, TightnessCheck,
    TightnessCheckKind, Witness, WitnessOracle, contract_intent_violations, parse_intent_document,
    parse_intent_dsl, verify_intent_chain,
};

struct SpecSource {
    label: &'static str,
    node: &'static str,
    source: &'static str,
}

const ALL_SPECS: [(&str, &str); 64] = [
    (
        "spec/intent/delivery-conservation.intent",
        include_str!("../../../spec/intent/delivery-conservation.intent"),
    ),
    (
        "spec/intent/task-lifecycle.intent",
        include_str!("../../../spec/intent/task-lifecycle.intent"),
    ),
    (
        "spec/intent/quota-routing.intent",
        include_str!("../../../spec/intent/quota-routing.intent"),
    ),
    (
        "spec/intent/d6-cas-integrity.intent",
        include_str!("../../../spec/intent/d6-cas-integrity.intent"),
    ),
    (
        "spec/intent/integrate-land.intent",
        include_str!("../../../spec/intent/integrate-land.intent"),
    ),
    (
        "spec/intent/node-gateway-lease.intent",
        include_str!("../../../spec/intent/node-gateway-lease.intent"),
    ),
    (
        "spec/intent/backup-restore-drill.intent",
        include_str!("../../../spec/intent/backup-restore-drill.intent"),
    ),
    (
        "spec/intent/gateway-rate-limit-and-cas-quota.intent",
        include_str!("../../../spec/intent/gateway-rate-limit-and-cas-quota.intent"),
    ),
    (
        "spec/intent/serve-auth-and-attach-isolation.intent",
        include_str!("../../../spec/intent/serve-auth-and-attach-isolation.intent"),
    ),
    (
        "spec/intent/objective-frontier-and-budget.intent",
        include_str!("../../../spec/intent/objective-frontier-and-budget.intent"),
    ),
    (
        "spec/intent/ops-secret-and-backup-hygiene.intent",
        include_str!("../../../spec/intent/ops-secret-and-backup-hygiene.intent"),
    ),
    (
        "spec/intent/cas-merkle-and-gc-safety.intent",
        include_str!("../../../spec/intent/cas-merkle-and-gc-safety.intent"),
    ),
    (
        "spec/intent/serve-auth-and-attach-bounds.intent",
        include_str!("../../../spec/intent/serve-auth-and-attach-bounds.intent"),
    ),
    (
        "spec/intent/reissue-and-model-family-independence.intent",
        include_str!("../../../spec/intent/reissue-and-model-family-independence.intent"),
    ),
    (
        "spec/intent/d6-workspace-and-observe-only-isolation.intent",
        include_str!("../../../spec/intent/d6-workspace-and-observe-only-isolation.intent"),
    ),
    (
        "spec/intent/automations-cost-and-monitor-csrf.intent",
        include_str!("../../../spec/intent/automations-cost-and-monitor-csrf.intent"),
    ),
    (
        "spec/intent/bridge-cursor-and-scoped-memory.intent",
        include_str!("../../../spec/intent/bridge-cursor-and-scoped-memory.intent"),
    ),
    (
        "spec/intent/host-cas-merkle-depth-and-gc-isolation.intent",
        include_str!("../../../spec/intent/host-cas-merkle-depth-and-gc-isolation.intent"),
    ),
    (
        "spec/intent/cli-mission-push-and-scratch-fencing.intent",
        include_str!("../../../spec/intent/cli-mission-push-and-scratch-fencing.intent"),
    ),
    (
        "spec/intent/web-security-and-pty-bounds.intent",
        include_str!("../../../spec/intent/web-security-and-pty-bounds.intent"),
    ),
    (
        "spec/intent/cli-credential-and-verify-isolation.intent",
        include_str!("../../../spec/intent/cli-credential-and-verify-isolation.intent"),
    ),
    (
        "spec/intent/core-toml-producer-model-glob-and-lock-order.intent",
        include_str!("../../../spec/intent/core-toml-producer-model-glob-and-lock-order.intent"),
    ),
    (
        "spec/intent/serve-transport-ipc-rbac-gateway-bounds.intent",
        include_str!("../../../spec/intent/serve-transport-ipc-rbac-gateway-bounds.intent"),
    ),
    (
        "spec/intent/drift-unpause-producer-model-protected-boundaries.intent",
        include_str!(
            "../../../spec/intent/drift-unpause-producer-model-protected-boundaries.intent"
        ),
    ),
    (
        "spec/intent/ops-deploy-secret-scrub-relay-checkers.intent",
        include_str!("../../../spec/intent/ops-deploy-secret-scrub-relay-checkers.intent"),
    ),
    (
        "spec/intent/integrate-owner-and-loop-bounds.intent",
        include_str!("../../../spec/intent/integrate-owner-and-loop-bounds.intent"),
    ),
    (
        "spec/intent/automations-outbound-cas-and-spend-cap.intent",
        include_str!("../../../spec/intent/automations-outbound-cas-and-spend-cap.intent"),
    ),
    (
        "spec/intent/cli-push-ssrf-and-archive-safety.intent",
        include_str!("../../../spec/intent/cli-push-ssrf-and-archive-safety.intent"),
    ),
    (
        "spec/intent/serve-upgrade-ipc-and-raw-session-lock.intent",
        include_str!("../../../spec/intent/serve-upgrade-ipc-and-raw-session-lock.intent"),
    ),
    (
        "spec/intent/intent-signed-reviewer-and-env-hygiene.intent",
        include_str!("../../../spec/intent/intent-signed-reviewer-and-env-hygiene.intent"),
    ),
    (
        "spec/intent/automations-cancel-spend-and-sending-lease.intent",
        include_str!("../../../spec/intent/automations-cancel-spend-and-sending-lease.intent"),
    ),
    (
        "spec/intent/postgres-pgpass-lock-order-and-retry.intent",
        include_str!("../../../spec/intent/postgres-pgpass-lock-order-and-retry.intent"),
    ),
    (
        "spec/intent/ansi-dcs-bidi-protected-and-codegraph-caps.intent",
        include_str!("../../../spec/intent/ansi-dcs-bidi-protected-and-codegraph-caps.intent"),
    ),
    (
        "spec/intent/deploy-heredoc-git-config-and-push-hardening.intent",
        include_str!("../../../spec/intent/deploy-heredoc-git-config-and-push-hardening.intent"),
    ),
    (
        "spec/intent/serve-web-device-auth-upgrade-deadline-and-resize-clamp.intent",
        include_str!(
            "../../../spec/intent/serve-web-device-auth-upgrade-deadline-and-resize-clamp.intent"
        ),
    ),
    (
        "spec/intent/model-family-owner-automation-and-web-guard-invariants.intent",
        include_str!(
            "../../../spec/intent/model-family-owner-automation-and-web-guard-invariants.intent"
        ),
    ),
    (
        "spec/intent/web-storepoll-stable-clocks-and-slim-decoders.intent",
        include_str!("../../../spec/intent/web-storepoll-stable-clocks-and-slim-decoders.intent"),
    ),
    (
        "spec/intent/boundary-matcher-slash-normalization-and-wildcard-precedence.intent",
        include_str!(
            "../../../spec/intent/boundary-matcher-slash-normalization-and-wildcard-precedence.intent"
        ),
    ),
    (
        "spec/intent/discovered-terminal-metadata-redaction.intent",
        include_str!("../../../spec/intent/discovered-terminal-metadata-redaction.intent"),
    ),
    (
        "spec/intent/pool-idle-probe-home-store-reuse-and-preflight-fsmonitor.intent",
        include_str!(
            "../../../spec/intent/pool-idle-probe-home-store-reuse-and-preflight-fsmonitor.intent"
        ),
    ),
    (
        "spec/intent/postgres-topo-lock-guard-migrated-dml-and-session-counters.intent",
        include_str!(
            "../../../spec/intent/postgres-topo-lock-guard-migrated-dml-and-session-counters.intent"
        ),
    ),
    (
        "spec/intent/interventions-auto-recovery-exclusion-and-human-intent-index.intent",
        include_str!(
            "../../../spec/intent/interventions-auto-recovery-exclusion-and-human-intent-index.intent"
        ),
    ),
    (
        "spec/intent/quota-pool-aimd-recovery-and-failover-selection.intent",
        include_str!("../../../spec/intent/quota-pool-aimd-recovery-and-failover-selection.intent"),
    ),
    (
        "spec/intent/checkpoint-handoff-work-evidence-preservation.intent",
        include_str!("../../../spec/intent/checkpoint-handoff-work-evidence-preservation.intent"),
    ),
    (
        "spec/intent/ui-eval-origin-isolated-auth-and-commit-pinned-l15-ratchet.intent",
        include_str!(
            "../../../spec/intent/ui-eval-origin-isolated-auth-and-commit-pinned-l15-ratchet.intent"
        ),
    ),
    (
        "spec/intent/web-agents-two-screen-and-readonly-settings-contract.intent",
        include_str!(
            "../../../spec/intent/web-agents-two-screen-and-readonly-settings-contract.intent"
        ),
    ),
    (
        "spec/intent/controller-git-askpass-upstream-config-and-receive-pack-hooks.intent",
        include_str!(
            "../../../spec/intent/controller-git-askpass-upstream-config-and-receive-pack-hooks.intent"
        ),
    ),
    (
        "spec/intent/backup-r2-curl-utf8-shard-and-sync-dir-durability.intent",
        include_str!(
            "../../../spec/intent/backup-r2-curl-utf8-shard-and-sync-dir-durability.intent"
        ),
    ),
    (
        "spec/intent/fleet-rollout-loopback-https-and-sync-node-redaction.intent",
        include_str!(
            "../../../spec/intent/fleet-rollout-loopback-https-and-sync-node-redaction.intent"
        ),
    ),
    (
        "spec/intent/model-family-and-probe-segment-fail-closed-matching.intent",
        include_str!(
            "../../../spec/intent/model-family-and-probe-segment-fail-closed-matching.intent"
        ),
    ),
    (
        "spec/intent/ipc-pool-write-probe-and-terminal-metadata-sanitization.intent",
        include_str!(
            "../../../spec/intent/ipc-pool-write-probe-and-terminal-metadata-sanitization.intent"
        ),
    ),
    (
        "spec/intent/ttl-cache-singleflight-and-closed-adt-state-contracts.intent",
        include_str!(
            "../../../spec/intent/ttl-cache-singleflight-and-closed-adt-state-contracts.intent"
        ),
    ),
    (
        "spec/intent/redact-cow-fast-path-rules-and-policy-scopes.intent",
        include_str!("../../../spec/intent/redact-cow-fast-path-rules-and-policy-scopes.intent"),
    ),
    (
        "spec/intent/feature-priority-fatality-heat-blast-scoring.intent",
        include_str!("../../../spec/intent/feature-priority-fatality-heat-blast-scoring.intent"),
    ),
    (
        "spec/intent/postgres-assign-source-prelock-and-remote-return-lock-order.intent",
        include_str!(
            "../../../spec/intent/postgres-assign-source-prelock-and-remote-return-lock-order.intent"
        ),
    ),
    (
        "spec/intent/web-prototype-key-guard-and-own-dictionary-invariants.intent",
        include_str!(
            "../../../spec/intent/web-prototype-key-guard-and-own-dictionary-invariants.intent"
        ),
    ),
    (
        "spec/intent/feature-observe-bounded-parallel-probes-and-order-preservation.intent",
        include_str!(
            "../../../spec/intent/feature-observe-bounded-parallel-probes-and-order-preservation.intent"
        ),
    ),
    (
        "spec/intent/model-relay-pool-single-pass-json-and-circuit-breaker.intent",
        include_str!(
            "../../../spec/intent/model-relay-pool-single-pass-json-and-circuit-breaker.intent"
        ),
    ),
    (
        "spec/intent/serve-attach-tokenless-owner-uid-guard.intent",
        include_str!("../../../spec/intent/serve-attach-tokenless-owner-uid-guard.intent"),
    ),
    (
        "spec/intent/serve-answers-canonical-query-key-and-slot-cap.intent",
        include_str!("../../../spec/intent/serve-answers-canonical-query-key-and-slot-cap.intent"),
    ),
    (
        "spec/intent/handoff-checkpoint-exact-candidate-and-live-terminal-cache-budget.intent",
        include_str!(
            "../../../spec/intent/handoff-checkpoint-exact-candidate-and-live-terminal-cache-budget.intent"
        ),
    ),
    (
        "spec/intent/serve-multi-operator-control-lease-and-takeover.intent",
        include_str!("../../../spec/intent/serve-multi-operator-control-lease-and-takeover.intent"),
    ),
    (
        "spec/intent/postgres-hotpath-lock-order-and-cost-price-atomic.intent",
        include_str!(
            "../../../spec/intent/postgres-hotpath-lock-order-and-cost-price-atomic.intent"
        ),
    ),
    (
        "spec/intent/scorecard-friction-parity-and-ui-eval-dom-vetos.intent",
        include_str!("../../../spec/intent/scorecard-friction-parity-and-ui-eval-dom-vetos.intent"),
    ),
];

const NEW_SPECS: [SpecSource; 3] = [
    SpecSource {
        label: "spec/intent/bridge-cursor-and-scoped-memory.intent",
        node: "bridge-cursor-and-scoped-memory",
        source: include_str!("../../../spec/intent/bridge-cursor-and-scoped-memory.intent"),
    },
    SpecSource {
        label: "spec/intent/host-cas-merkle-depth-and-gc-isolation.intent",
        node: "host-cas-merkle-depth-and-gc-isolation",
        source: include_str!("../../../spec/intent/host-cas-merkle-depth-and-gc-isolation.intent"),
    },
    SpecSource {
        label: "spec/intent/cli-mission-push-and-scratch-fencing.intent",
        node: "cli-mission-push-and-scratch-fencing",
        source: include_str!("../../../spec/intent/cli-mission-push-and-scratch-fencing.intent"),
    },
];

struct RuleMap {
    rule: &'static str,
    positive: &'static [&'static str],
    counterexample: &'static [&'static str],
}

const BRIDGE_MEMORY_RULES: &[RuleMap] = &[
    RuleMap {
        rule: "Transcript replacement resets the line cursor while preserving native session identity, ending or unmounting executions fail closed on input and keys, and delivery marks normalize moved and retry suffixes to the base key",
        positive: &[
            "p_transcript_cursor",
            "p_gemini_cursor",
            "p_ending_input_guard",
            "p_delivery_mark_base_key",
            "p_behavioral_oracle",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Scoped memory reads accept only bounded regular UTF-8 notes while rejecting symlinks and FIFOs, and Bridge drop detaches hung mount workers after the bounded mount drain",
        positive: &["p_scoped_memory_regular_files", "p_bounded_mount_drain"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Resume a replaced transcript from a stale line cursor, accept input or keys on an ending execution, create suffixed delivery marks, read symlink FIFO or oversized notes, or hang Bridge drop on a stuck mount worker",
        positive: &[],
        counterexample: &[
            "c_transcript_stale_cursor",
            "c_ending_input_leak",
            "c_delivery_mark_suffix",
            "c_scoped_memory_special_file",
            "c_mount_drop_hang",
        ],
    },
];

const HOST_CAS_RULES: &[RuleMap] = &[
    RuleMap {
        rule: "The large-file trailer check scans bytes without panicking on UTF-8, Merkle walkers and git imports bound tree depth at 128 and git object bodies at CHUNK_MAX, and glob matching uses iterative DP with bounded ignore files",
        positive: &[
            "p_utf8_trailer",
            "p_merkle_depth_bound",
            "p_tree_mutation_depth",
            "p_git_import_bounds",
            "p_git_object_size_bound",
            "p_glob_dp_and_ignore_bounds",
            "p_behavioral_oracle",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Persistent GC protects the chunk index of blobs stored in the ephemeral artifacts namespace so cross-namespace sweeps never delete live chunk indices",
        positive: &["p_ephemeral_gc_protection"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Panic on UTF-8 trailer prefixes, bypass depth 128 or object size bounds, backtrack exponentially on glob stars, read unbounded ignore files, or garbage-collect a live ephemeral-namespace chunk index",
        positive: &[],
        counterexample: &[
            "c_utf8_trailer_panic",
            "c_merkle_depth_bypass",
            "c_oversized_git_object",
            "c_glob_backtracking",
            "c_ephemeral_chunk_gc",
        ],
    },
];

const CLI_FENCING_RULES: &[RuleMap] = &[
    RuleMap {
        rule: "mission push authenticates the source mission before mutating the source repository, disables repository hooks, withdraws pending requests on git failure, bounds wait, and mission moved accepts only canonical lowercase 40-hex commits",
        positive: &[
            "p_push_auth_before_mutation",
            "p_push_hooks_disabled",
            "p_push_withdraw_on_failure",
            "p_push_wait_bounded",
            "p_moved_canonical_sha",
            "p_behavioral_oracle",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "TempDirGuard creates fresh private 0700 random directories refusing pre-created symlinks, handoff goals preserve initial_prompt over legacy prompt and summary, and scratch owner claims serialize under an exclusive flock",
        positive: &[
            "p_temp_dir_guard_private",
            "p_handoff_goal_prompt",
            "p_scratch_owner_flock",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Mutate a source repository before authorization, run repo hooks, leak an unwithdrawn push request, accept non-canonical move commits or unbounded wait, follow pre-created temp symlinks, drop initial_prompt on handoff, or race concurrent scratch claims",
        positive: &[],
        counterexample: &[
            "c_push_pre_auth_mutation",
            "c_push_hook_execution",
            "c_push_request_leak",
            "c_moved_noncanonical_sha",
            "c_temp_dir_symlink_follow",
            "c_handoff_prompt_loss",
            "c_scratch_claim_race",
        ],
    },
];

fn rule_maps(label: &str) -> &'static [RuleMap] {
    match label {
        "spec/intent/bridge-cursor-and-scoped-memory.intent" => BRIDGE_MEMORY_RULES,
        "spec/intent/host-cas-merkle-depth-and-gc-isolation.intent" => HOST_CAS_RULES,
        "spec/intent/cli-mission-push-and-scratch-fencing.intent" => CLI_FENCING_RULES,
        other => panic!("unexpected spec {other}"),
    }
}

fn parse_chain(source: &str) -> IntentChain {
    parse_intent_dsl(source).expect("spec must parse as .intent DSL")
}

fn single_spec(chain: &IntentChain) -> IntentSpec {
    assert_eq!(chain.nodes.len(), 1);
    chain.nodes[0].clone()
}

fn chain_of(spec: IntentSpec) -> IntentChain {
    IntentChain {
        nodes: NonEmpty::new(vec![spec]).expect("non-empty nodes"),
        edges: Vec::new(),
    }
}

fn expect_violation(chain: &IntentChain, label: &str) -> Vec<IntentViolation> {
    verify_intent_chain(chain, true)
        .err()
        .unwrap_or_else(|| panic!("{label}: mutated spec must be rejected"))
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

fn real_rust_test_names(root: &Path) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut sources = Vec::new();
    collect_rust_sources(&root.join("crates"), &mut sources);
    let mut fns = BTreeSet::new();
    let mut targets = BTreeSet::new();
    for path in sources {
        let rel = path.strip_prefix(root).unwrap_or(&path);
        let rel_s = rel.to_string_lossy();
        let parts: Vec<&str> = rel_s.split('/').collect();
        if parts.len() == 4
            && parts[0] == "crates"
            && parts[2] == "tests"
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            targets.insert(stem.to_string());
        }
        let Ok(source) = fs::read_to_string(&path) else {
            continue;
        };
        let mut pending_test = false;
        for raw in source.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with("//") {
                continue;
            }
            if line.starts_with("#[") {
                if !line.contains("cfg(")
                    && (line.starts_with("#[test]") || line.contains("::test]"))
                {
                    pending_test = true;
                }
                continue;
            }
            if pending_test && let Some(after) = line.split("fn ").nth(1) {
                let name: String = after
                    .chars()
                    .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
                    .collect();
                if !name.is_empty() {
                    fns.insert(name);
                }
            }
            pending_test = false;
        }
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

fn assert_rule_map(spec: &SpecSource, node: &IntentSpec) {
    let witnesses: BTreeMap<&str, &Witness> = node
        .witnesses
        .iter()
        .map(|w| (w.id().as_str(), w))
        .collect();
    let rules = rule_maps(spec.label);
    let holds: BTreeSet<&str> = node.must_hold.iter().map(Text::as_str).collect();
    let must_nots: BTreeSet<&str> = node.must_not.iter().map(Text::as_str).collect();
    let hold_rules: BTreeSet<&str> = rules
        .iter()
        .filter(|r| !r.positive.is_empty())
        .map(|r| r.rule)
        .collect();
    let must_not_rules: BTreeSet<&str> = rules
        .iter()
        .filter(|r| !r.counterexample.is_empty())
        .map(|r| r.rule)
        .collect();
    assert_eq!(
        holds, hold_rules,
        "{}: must_hold rule map drift",
        spec.label
    );
    assert_eq!(
        must_nots, must_not_rules,
        "{}: must_not rule map drift",
        spec.label
    );

    let mut mapped = BTreeSet::new();
    for rule in rules {
        for id in rule.positive {
            let witness = witnesses
                .get(id)
                .unwrap_or_else(|| panic!("{}: missing positive witness '{id}'", spec.label));
            assert!(
                witness.is_positive(),
                "{}: witness '{id}' must be positive for rule '{}'",
                spec.label,
                rule.rule
            );
            mapped.insert(*id);
        }
        for id in rule.counterexample {
            let witness = witnesses
                .get(id)
                .unwrap_or_else(|| panic!("{}: missing counterexample witness '{id}'", spec.label));
            assert!(
                !witness.is_positive(),
                "{}: witness '{id}' must be a counterexample for rule '{}'",
                spec.label,
                rule.rule
            );
            mapped.insert(*id);
        }
    }
    assert_eq!(
        mapped,
        witnesses.keys().copied().collect::<BTreeSet<_>>(),
        "{}: every witness must anchor at least one rule",
        spec.label
    );
}

#[test]
fn phase6_all_19_specs_verify_strictly_and_anchor_real_oracles() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let (real_fns, real_targets) = real_rust_test_names(&root);
    let real_checks = real_check_names(&root);
    let mut real_tests = real_fns.clone();
    real_tests.extend(real_targets);
    assert!(
        real_fns.contains("phase6_intent_spec_net_contract_oracle"),
        "phase6 oracle test function must be discovered"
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
    let listed: BTreeSet<String> = ALL_SPECS
        .iter()
        .map(|(label, _)| (*label).to_string())
        .collect();
    assert_eq!(on_disk, listed, "workspace .intent inventory must match");
    for (label, source) in ALL_SPECS {
        let chain = parse_chain(source);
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
fn phase6_new_specs_verify_and_anchor_every_rule() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let (real_fns, _) = real_rust_test_names(&root);
    let real_checks = real_check_names(&root);
    for spec in &NEW_SPECS {
        let chain = parse_chain(spec.source);
        let receipt = verify_intent_chain(&chain, true)
            .unwrap_or_else(|violations| panic!("{}: verify: {violations:?}", spec.label));
        assert_eq!((receipt.node_count, receipt.edge_count), (1, 0));
        let node = single_spec(&chain);
        assert_eq!(node.id.as_str(), spec.node);
        let missing = missing_oracle_anchors(&node, &real_fns, &real_checks);
        assert!(
            missing.is_empty(),
            "{}: every witness must anchor a real #[test] fn, missing {missing:?}",
            spec.label
        );
        for witness in node.witnesses.iter() {
            assert!(
                matches!(witness.oracle(), Some(WitnessOracle::Test { .. })),
                "{}: witness '{}' must use a real test oracle",
                spec.label,
                witness.id().as_str()
            );
            if let Some(WitnessOracle::Test { name }) = witness.oracle() {
                assert!(
                    real_fns.contains(name.as_str()),
                    "{}: oracle '{}' must resolve to a real #[test] fn in the workspace",
                    spec.label,
                    name.as_str()
                );
            }
        }
        assert_rule_map(spec, &node);
    }
}

fn assert_witness_mutations(
    label: &str,
    spec: &IntentSpec,
    real_fns: &BTreeSet<String>,
    real_checks: &BTreeSet<String>,
) {
    for idx in 0..spec.witnesses.len() {
        let witness_id = spec.witnesses[idx].id().as_str().to_string();
        let mut unanchored = spec.clone();
        let mut ws = unanchored.witnesses.clone().into_inner();
        match &mut ws[idx] {
            Witness::Positive { oracle, .. } | Witness::Counterexample { oracle, .. } => {
                *oracle = None;
            }
        }
        unanchored.witnesses = NonEmpty::new(ws).expect("witnesses");
        let errs = expect_violation(
            &chain_of(unanchored),
            &format!("{label}: unanchored {witness_id}"),
        );
        assert!(
            errs.iter().any(|v| matches!(
                v,
                IntentViolation::UnanchoredWitness { witness_id: id, .. }
                    if id.as_str() == witness_id
            )),
            "{label}: unanchored '{witness_id}' produced {errs:?}"
        );

        let mut duplicated = spec.clone();
        let mut ws = duplicated.witnesses.clone().into_inner();
        ws.push(ws[idx].clone());
        duplicated.witnesses = NonEmpty::new(ws).expect("witnesses");
        let errs = expect_violation(
            &chain_of(duplicated),
            &format!("{label}: duplicate {witness_id}"),
        );
        assert!(
            errs.iter().any(|v| matches!(
                v,
                IntentViolation::DuplicateWitnessId { witness_id: id, .. }
                    if id.as_str() == witness_id
            )),
            "{label}: duplicate '{witness_id}' produced {errs:?}"
        );

        let mut tampered = spec.clone();
        let mut ws = tampered.witnesses.clone().into_inner();
        match &mut ws[idx] {
            Witness::Positive { oracle, .. } | Witness::Counterexample { oracle, .. } => {
                *oracle = Some(WitnessOracle::Test {
                    name: Text::new("tampered_nonexistent_oracle_test").expect("name"),
                });
            }
        }
        tampered.witnesses = NonEmpty::new(ws).expect("witnesses");
        assert!(
            verify_intent_chain(&chain_of(tampered.clone()), true).is_ok(),
            "{label}: tampered oracle stays structurally valid"
        );
        let missing = missing_oracle_anchors(&tampered, real_fns, real_checks);
        assert!(
            missing.contains(&witness_id),
            "{label}: tampered witness '{witness_id}' must fail real-test anchoring, got {missing:?}"
        );
    }
}

fn filter_witnesses(spec: &IntentSpec, keep: impl Fn(&Witness) -> bool) -> IntentChain {
    let ws: Vec<Witness> = spec.witnesses.iter().filter(|w| keep(w)).cloned().collect();
    chain_of(IntentSpec {
        witnesses: NonEmpty::new(ws).expect("filtered witnesses"),
        ..spec.clone()
    })
}

fn assert_boundary_mutations(label: &str, spec: &IntentSpec) {
    let missing_ce = filter_witnesses(spec, Witness::is_positive);
    let errs = expect_violation(&missing_ce, &format!("{label}: no counterexample"));
    assert!(
        errs.iter()
            .any(|v| matches!(v, IntentViolation::MissingCounterexampleWitness { .. })),
        "{label}: missing counterexample produced {errs:?}"
    );

    let missing_pos = filter_witnesses(spec, |w| !w.is_positive());
    let errs = expect_violation(&missing_pos, &format!("{label}: no positive"));
    assert!(
        errs.iter()
            .any(|v| matches!(v, IntentViolation::MissingPositiveWitness { .. })),
        "{label}: missing positive produced {errs:?}"
    );

    let mut overlap = spec.clone();
    let mut mn = overlap.must_not.clone().into_inner();
    let first_hold = overlap.must_hold[0].as_str().to_string();
    mn.push(Text::new(format!("{first_hold}!")).expect("overlap"));
    overlap.must_not = NonEmpty::new(mn).expect("must_not");
    let errs = expect_violation(&chain_of(overlap), &format!("{label}: overlap"));
    assert!(
        errs.iter()
            .any(|v| matches!(v, IntentViolation::BoundaryOverlap { .. })),
        "{label}: overlap produced {errs:?}"
    );
}

fn assert_tightness_mutations(label: &str, spec: &IntentSpec) {
    let known_ce = spec
        .witnesses
        .iter()
        .find(|w| !w.is_positive())
        .expect("counterexample")
        .id()
        .clone();
    let mut tight = spec.clone();
    tight.tightness_checks.push(TightnessCheck {
        kind: TightnessCheckKind::AdversarialSpecGaming {},
        author_id: Text::new("claude-3").expect("author"),
        reviewer_id: Text::new("gpt-4").expect("reviewer"),
        surviving_exploits: vec![known_ce],
    });
    verify_intent_chain(&chain_of(tight.clone()), true)
        .unwrap_or_else(|e| panic!("{label}: valid tightness failed: {e:?}"));

    let acceptance: Vec<Acceptance> = spec
        .witnesses
        .iter()
        .filter_map(|w| match w.oracle() {
            Some(WitnessOracle::Test { name }) => Some(Acceptance::Test { name: name.clone() }),
            _ => None,
        })
        .collect();
    let cross = contract_intent_violations(&tight, &acceptance, Some("claude-sonnet-4-5"));
    assert!(
        !cross
            .iter()
            .any(|v| matches!(v, IntentViolation::SelfReviewedTightness { .. })),
        "{label}: cross-family tightness must pass: {cross:?}"
    );
    let producer = contract_intent_violations(&tight, &acceptance, Some("openai/gpt-4o"));
    assert!(
        producer.iter().any(|v| matches!(
            v,
            IntentViolation::SelfReviewedTightness { actor_id, .. }
                if actor_id.as_str() == "gpt-4"
        )),
        "{label}: producer-family reviewer must fail: {producer:?}"
    );

    let mut self_review = tight.clone();
    self_review.tightness_checks[0].reviewer_id = Text::new("anthropic/claude-opus-4").expect("rv");
    let errs = expect_violation(&chain_of(self_review), &format!("{label}: self review"));
    assert!(
        errs.iter()
            .any(|v| matches!(v, IntentViolation::SelfReviewedTightness { .. })),
        "{label}: self review produced {errs:?}"
    );
    let mut unclosed = tight;
    unclosed.tightness_checks[0].surviving_exploits =
        vec![Text::new("c_unknown_exploit").expect("exploit")];
    let errs = expect_violation(&chain_of(unclosed), &format!("{label}: unclosed exploit"));
    assert!(
        errs.iter()
            .any(|v| matches!(v, IntentViolation::UnclosedExploit { .. })),
        "{label}: unclosed exploit produced {errs:?}"
    );

    let missing_reviewer = "node t\n  must_hold: holds\n  must_not: fails\n  positive p1 oracle=check:fmt: ok\n  counterexample c1 oracle=check:fmt: bad\n  tightness adversarial_spec_gaming author=deepseek-v3\n";
    let err = parse_intent_dsl(missing_reviewer)
        .expect_err("tightness missing a reviewer field must be rejected at parse");
    assert!(err.contains("tightness"), "{label}: {err}");
}

#[test]
fn phase6_specs_reject_adversarial_mutations_for_every_witness() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let (real_fns, _) = real_rust_test_names(&root);
    let real_checks = real_check_names(&root);
    for source in &NEW_SPECS {
        let chain = parse_chain(source.source);
        let spec = single_spec(&chain);
        assert_witness_mutations(source.label, &spec, &real_fns, &real_checks);
        assert_boundary_mutations(source.label, &spec);
        assert_tightness_mutations(source.label, &spec);
    }
}

fn normalized_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn read_normalized(root: &Path, rel: &str) -> String {
    normalized_ws(&fs::read_to_string(root.join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}")))
}

fn assert_contract(root: &Path, rel: &str, needles: &[&str]) {
    let source = read_normalized(root, rel);
    for needle in needles {
        assert!(
            source.contains(needle),
            "{rel} must contain contract anchor: {needle}"
        );
    }
}

#[test]
fn phase6_intent_spec_net_contract_oracle() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    assert_contract(
        &root,
        "crates/spawn-core/src/bridge/output.rs",
        &[
            "active.follow.cursor = LineCursor { native: active.follow.cursor.native.clone(), ..LineCursor::default() };",
        ],
    );
    assert_contract(
        &root,
        "crates/spawn-core/src/bridge/handling.rs",
        &["Settled::Ending(format!(", "input and keys cannot reach it"],
    );
    assert_contract(
        &root,
        "crates/spawn-cli/src/deliver/reports.rs",
        &["let mark = delivery_mark(delivery_base_key(&order.key));"],
    );
    assert_contract(
        &root,
        "crates/spawn-cli/src/deliver/scoped_memory.rs",
        &[
            "read_regular(root, &TreePath::from(relative.as_str()), limit)",
            "if truncated {",
        ],
    );
    assert_contract(
        &root,
        "crates/spawn-core/src/bridge/state.rs",
        &[
            "while !pending.handle.is_finished() && std::time::Instant::now() < deadline {",
            "left detached",
        ],
    );
    assert_contract(
        &root,
        "crates/spawn-host/src/cas_merkle.rs",
        &[
            "t.get(..pb.len()) .is_some_and(|p| p.eq_ignore_ascii_case(pb))",
            "const MAX_IGNORE_FILE_BYTES: u64 = 1 << 20;",
        ],
    );
    assert_contract(
        &root,
        "crates/spawn-host/src/merkle_merge.rs",
        &["let mut dp = vec![false; n + 1];"],
    );
    assert_contract(
        &root,
        "crates/spawn-cas/src/merkle.rs",
        &["pub const MAX_TREE_DEPTH: usize = 128;"],
    );
    assert_contract(
        &root,
        "crates/spawn-host/src/git_border.rs",
        &[
            "const MAX_GIT_OBJECT_BYTES: u64 = spawn_cas::CHUNK_MAX as u64;",
            "if size > MAX_GIT_OBJECT_BYTES {",
        ],
    );
    assert_contract(
        &root,
        "crates/spawn-cas/src/gc_fence.rs",
        &["let protection = if pinned.contains(&idx.digest) || ephemeral_hit {"],
    );
    assert_contract(
        &root,
        "crates/spawn-cli/src/missions.rs",
        &[
            "core.hooksPath=/dev/null",
            "withdraw(store, request)",
            "--{name} is a full commit id",
            "const PUSH_WAIT_MAX_SECS: u64 = 86_400;",
        ],
    );
    assert_contract(
        &root,
        "crates/spawn-cli/src/missions/task_land.rs",
        &["std::fs::DirBuilder::new().mode(0o700).create(&path)"],
    );
    assert_contract(
        &root,
        "crates/spawn-cli/src/remote_agent/handoff.rs",
        &["inputs[\"initial_prompt\"]"],
    );
    assert_contract(
        &root,
        "crates/spawn-cli/src/scratch_owner.rs",
        &["rustix::fs::flock(&file, FlockOperation::LockExclusive)"],
    );
}
