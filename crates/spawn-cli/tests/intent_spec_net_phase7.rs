//! Phase-7 executable `.intent` spec-net oracle tests for production invariants:
//! web-security-and-pty-bounds, cli-credential-and-verify-isolation, and
//! core-toml-producer-model-glob-and-lock-order.
//!
//! Verifies all 64 workspace `.intent` specifications through the real
//! `spawn-core` DSL compiler/verifier, asserts every witness anchors a real
//! test or gate check, enforces real `fn` test oracles for the new specs,
//! rejects adversarial mutations of the three new specs, and exercises their
//! invariants against real web and source contracts.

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

#[rustfmt::skip]
const ALL_SPECS: [(&str, &str); 64] = [
    ("spec/intent/delivery-conservation.intent", include_str!("../../../spec/intent/delivery-conservation.intent")),
    ("spec/intent/task-lifecycle.intent", include_str!("../../../spec/intent/task-lifecycle.intent")),
    ("spec/intent/quota-routing.intent", include_str!("../../../spec/intent/quota-routing.intent")),
    ("spec/intent/d6-cas-integrity.intent", include_str!("../../../spec/intent/d6-cas-integrity.intent")),
    ("spec/intent/integrate-land.intent", include_str!("../../../spec/intent/integrate-land.intent")),
    ("spec/intent/node-gateway-lease.intent", include_str!("../../../spec/intent/node-gateway-lease.intent")),
    ("spec/intent/backup-restore-drill.intent", include_str!("../../../spec/intent/backup-restore-drill.intent")),
    ("spec/intent/gateway-rate-limit-and-cas-quota.intent", include_str!("../../../spec/intent/gateway-rate-limit-and-cas-quota.intent")),
    ("spec/intent/serve-auth-and-attach-isolation.intent", include_str!("../../../spec/intent/serve-auth-and-attach-isolation.intent")),
    ("spec/intent/objective-frontier-and-budget.intent", include_str!("../../../spec/intent/objective-frontier-and-budget.intent")),
    ("spec/intent/ops-secret-and-backup-hygiene.intent", include_str!("../../../spec/intent/ops-secret-and-backup-hygiene.intent")),
    ("spec/intent/cas-merkle-and-gc-safety.intent", include_str!("../../../spec/intent/cas-merkle-and-gc-safety.intent")),
    ("spec/intent/serve-auth-and-attach-bounds.intent", include_str!("../../../spec/intent/serve-auth-and-attach-bounds.intent")),
    ("spec/intent/reissue-and-model-family-independence.intent", include_str!("../../../spec/intent/reissue-and-model-family-independence.intent")),
    ("spec/intent/d6-workspace-and-observe-only-isolation.intent", include_str!("../../../spec/intent/d6-workspace-and-observe-only-isolation.intent")),
    ("spec/intent/automations-cost-and-monitor-csrf.intent", include_str!("../../../spec/intent/automations-cost-and-monitor-csrf.intent")),
    ("spec/intent/bridge-cursor-and-scoped-memory.intent", include_str!("../../../spec/intent/bridge-cursor-and-scoped-memory.intent")),
    ("spec/intent/host-cas-merkle-depth-and-gc-isolation.intent", include_str!("../../../spec/intent/host-cas-merkle-depth-and-gc-isolation.intent")),
    ("spec/intent/cli-mission-push-and-scratch-fencing.intent", include_str!("../../../spec/intent/cli-mission-push-and-scratch-fencing.intent")),
    ("spec/intent/web-security-and-pty-bounds.intent", include_str!("../../../spec/intent/web-security-and-pty-bounds.intent")),
    ("spec/intent/cli-credential-and-verify-isolation.intent", include_str!("../../../spec/intent/cli-credential-and-verify-isolation.intent")),
    ("spec/intent/core-toml-producer-model-glob-and-lock-order.intent", include_str!("../../../spec/intent/core-toml-producer-model-glob-and-lock-order.intent")),
    ("spec/intent/serve-transport-ipc-rbac-gateway-bounds.intent", include_str!("../../../spec/intent/serve-transport-ipc-rbac-gateway-bounds.intent")),
    ("spec/intent/drift-unpause-producer-model-protected-boundaries.intent", include_str!("../../../spec/intent/drift-unpause-producer-model-protected-boundaries.intent")),
    ("spec/intent/ops-deploy-secret-scrub-relay-checkers.intent", include_str!("../../../spec/intent/ops-deploy-secret-scrub-relay-checkers.intent")),
    ("spec/intent/integrate-owner-and-loop-bounds.intent", include_str!("../../../spec/intent/integrate-owner-and-loop-bounds.intent")),
    ("spec/intent/automations-outbound-cas-and-spend-cap.intent", include_str!("../../../spec/intent/automations-outbound-cas-and-spend-cap.intent")),
    ("spec/intent/cli-push-ssrf-and-archive-safety.intent", include_str!("../../../spec/intent/cli-push-ssrf-and-archive-safety.intent")),
    ("spec/intent/serve-upgrade-ipc-and-raw-session-lock.intent", include_str!("../../../spec/intent/serve-upgrade-ipc-and-raw-session-lock.intent")),
    ("spec/intent/intent-signed-reviewer-and-env-hygiene.intent", include_str!("../../../spec/intent/intent-signed-reviewer-and-env-hygiene.intent")),
    ("spec/intent/automations-cancel-spend-and-sending-lease.intent", include_str!("../../../spec/intent/automations-cancel-spend-and-sending-lease.intent")),
    ("spec/intent/postgres-pgpass-lock-order-and-retry.intent", include_str!("../../../spec/intent/postgres-pgpass-lock-order-and-retry.intent")),
    ("spec/intent/ansi-dcs-bidi-protected-and-codegraph-caps.intent", include_str!("../../../spec/intent/ansi-dcs-bidi-protected-and-codegraph-caps.intent")),
    ("spec/intent/deploy-heredoc-git-config-and-push-hardening.intent", include_str!("../../../spec/intent/deploy-heredoc-git-config-and-push-hardening.intent")),
    ("spec/intent/serve-web-device-auth-upgrade-deadline-and-resize-clamp.intent", include_str!("../../../spec/intent/serve-web-device-auth-upgrade-deadline-and-resize-clamp.intent")),
    ("spec/intent/model-family-owner-automation-and-web-guard-invariants.intent", include_str!("../../../spec/intent/model-family-owner-automation-and-web-guard-invariants.intent")),
    ("spec/intent/web-storepoll-stable-clocks-and-slim-decoders.intent", include_str!("../../../spec/intent/web-storepoll-stable-clocks-and-slim-decoders.intent")),
    ("spec/intent/boundary-matcher-slash-normalization-and-wildcard-precedence.intent", include_str!("../../../spec/intent/boundary-matcher-slash-normalization-and-wildcard-precedence.intent")),
    ("spec/intent/discovered-terminal-metadata-redaction.intent", include_str!("../../../spec/intent/discovered-terminal-metadata-redaction.intent")),
    ("spec/intent/pool-idle-probe-home-store-reuse-and-preflight-fsmonitor.intent", include_str!("../../../spec/intent/pool-idle-probe-home-store-reuse-and-preflight-fsmonitor.intent")),
    ("spec/intent/postgres-topo-lock-guard-migrated-dml-and-session-counters.intent", include_str!("../../../spec/intent/postgres-topo-lock-guard-migrated-dml-and-session-counters.intent")),
    ("spec/intent/interventions-auto-recovery-exclusion-and-human-intent-index.intent", include_str!("../../../spec/intent/interventions-auto-recovery-exclusion-and-human-intent-index.intent")),
    ("spec/intent/quota-pool-aimd-recovery-and-failover-selection.intent", include_str!("../../../spec/intent/quota-pool-aimd-recovery-and-failover-selection.intent")),
    ("spec/intent/checkpoint-handoff-work-evidence-preservation.intent", include_str!("../../../spec/intent/checkpoint-handoff-work-evidence-preservation.intent")),
    ("spec/intent/ui-eval-origin-isolated-auth-and-commit-pinned-l15-ratchet.intent", include_str!("../../../spec/intent/ui-eval-origin-isolated-auth-and-commit-pinned-l15-ratchet.intent")),
    ("spec/intent/web-agents-two-screen-and-readonly-settings-contract.intent", include_str!("../../../spec/intent/web-agents-two-screen-and-readonly-settings-contract.intent")),    ("spec/intent/controller-git-askpass-upstream-config-and-receive-pack-hooks.intent", include_str!("../../../spec/intent/controller-git-askpass-upstream-config-and-receive-pack-hooks.intent")),
    ("spec/intent/backup-r2-curl-utf8-shard-and-sync-dir-durability.intent", include_str!("../../../spec/intent/backup-r2-curl-utf8-shard-and-sync-dir-durability.intent")),
    ("spec/intent/fleet-rollout-loopback-https-and-sync-node-redaction.intent", include_str!("../../../spec/intent/fleet-rollout-loopback-https-and-sync-node-redaction.intent")),
    ("spec/intent/model-family-and-probe-segment-fail-closed-matching.intent", include_str!("../../../spec/intent/model-family-and-probe-segment-fail-closed-matching.intent")),
    ("spec/intent/ipc-pool-write-probe-and-terminal-metadata-sanitization.intent", include_str!("../../../spec/intent/ipc-pool-write-probe-and-terminal-metadata-sanitization.intent")),
    ("spec/intent/ttl-cache-singleflight-and-closed-adt-state-contracts.intent", include_str!("../../../spec/intent/ttl-cache-singleflight-and-closed-adt-state-contracts.intent")),
    ("spec/intent/redact-cow-fast-path-rules-and-policy-scopes.intent", include_str!("../../../spec/intent/redact-cow-fast-path-rules-and-policy-scopes.intent")),
    ("spec/intent/feature-priority-fatality-heat-blast-scoring.intent", include_str!("../../../spec/intent/feature-priority-fatality-heat-blast-scoring.intent")),
    ("spec/intent/postgres-assign-source-prelock-and-remote-return-lock-order.intent", include_str!("../../../spec/intent/postgres-assign-source-prelock-and-remote-return-lock-order.intent")),
    ("spec/intent/web-prototype-key-guard-and-own-dictionary-invariants.intent", include_str!("../../../spec/intent/web-prototype-key-guard-and-own-dictionary-invariants.intent")),
    ("spec/intent/feature-observe-bounded-parallel-probes-and-order-preservation.intent", include_str!("../../../spec/intent/feature-observe-bounded-parallel-probes-and-order-preservation.intent")),
    ("spec/intent/model-relay-pool-single-pass-json-and-circuit-breaker.intent", include_str!("../../../spec/intent/model-relay-pool-single-pass-json-and-circuit-breaker.intent")),
    ("spec/intent/serve-attach-tokenless-owner-uid-guard.intent", include_str!("../../../spec/intent/serve-attach-tokenless-owner-uid-guard.intent")),
    ("spec/intent/serve-answers-canonical-query-key-and-slot-cap.intent", include_str!("../../../spec/intent/serve-answers-canonical-query-key-and-slot-cap.intent")),
    ("spec/intent/handoff-checkpoint-exact-candidate-and-live-terminal-cache-budget.intent", include_str!("../../../spec/intent/handoff-checkpoint-exact-candidate-and-live-terminal-cache-budget.intent")),
    ("spec/intent/serve-multi-operator-control-lease-and-takeover.intent", include_str!("../../../spec/intent/serve-multi-operator-control-lease-and-takeover.intent")),
    ("spec/intent/postgres-hotpath-lock-order-and-cost-price-atomic.intent", include_str!("../../../spec/intent/postgres-hotpath-lock-order-and-cost-price-atomic.intent")),
    ("spec/intent/scorecard-friction-parity-and-ui-eval-dom-vetos.intent", include_str!("../../../spec/intent/scorecard-friction-parity-and-ui-eval-dom-vetos.intent")),
];

const NEW_SPECS: [SpecSource; 3] = [
    SpecSource {
        label: "spec/intent/web-security-and-pty-bounds.intent",
        node: "web-security-and-pty-bounds",
        source: include_str!("../../../spec/intent/web-security-and-pty-bounds.intent"),
    },
    SpecSource {
        label: "spec/intent/cli-credential-and-verify-isolation.intent",
        node: "cli-credential-and-verify-isolation",
        source: include_str!("../../../spec/intent/cli-credential-and-verify-isolation.intent"),
    },
    SpecSource {
        label: "spec/intent/core-toml-producer-model-glob-and-lock-order.intent",
        node: "core-toml-producer-model-glob-and-lock-order",
        source: include_str!(
            "../../../spec/intent/core-toml-producer-model-glob-and-lock-order.intent"
        ),
    },
];

struct RuleMap {
    rule: &'static str,
    positive: &'static [&'static str],
    counterexample: &'static [&'static str],
}

const WEB_RULES: &[RuleMap] = &[
    RuleMap {
        rule: "Auth session refresh retries only transient failures (network, 408, 425, 429, 5xx, invalid_payload) with bounded 500ms to 8000ms exponential backoff capped at five retries, keeps 401 unauthorized-gated, and exposes pending state plus online and visibility refresh listeners",
        positive: &["p_auth_session_retry", "p_behavioral_oracle"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Terminal geometry clamps PTY grids to at least 2x2 columns and rows with maximum 500x200, computeInteractiveGrid returns safe 80x24 defaults for zero or non-positive dimensions, and AgentObserveViewport initializes from those constants",
        positive: &["p_pty_grid_clamp"],
        counterexample: &[],
    },
    RuleMap {
        rule: "TerminalInputWriter buffers input while the transport is unavailable up to the 64 KiB attach input cap with UTF-8 boundary truncation, flushes buffered chunks once interactive attach is live, aborts cleared input on non-interactive transitions, and closes an open paste before sending Ctrl-C",
        positive: &["p_input_buffer"],
        counterexample: &[],
    },
    RuleMap {
        rule: "FeatureInspector renders external source links only after isSafeHttpUrl accepts absolute http or https URLs with a host and no whitespace or control bytes, using rel=noopener noreferrer",
        positive: &["p_safe_http_url"],
        counterexample: &[],
    },
    RuleMap {
        rule: "normalizeAutomationsBoard decodes every automation, timeline, deliverable, decision, trigger, state, auth, target, and outbound state item fail-safely with readMapped dropping malformed entries and defaulting unknown enums instead of trusting raw casts",
        positive: &["p_automations_normalizer"],
        counterexample: &[],
    },
    RuleMap {
        rule: "useTerminalSnapshot bypasses the snapshot ETag cache only when snapshotRefreshBypass sees the same address with an incremented refreshSeq, so switching terminals starts fresh without an unneeded bypass",
        positive: &["p_etag_bypass_scope"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Retry 401 or permanent auth session failures, spin unbounded retries, hide the auth pending state, or stop refreshing on online and visibility events",
        positive: &[],
        counterexample: &["c_auth_retry_401"],
    },
    RuleMap {
        rule: "Return unbounded or zero-sized interactive grids, skip the 2x2 clamp, or initialize the observe viewport from mismatched 80x24 literals",
        positive: &[],
        counterexample: &["c_pty_zero_grid"],
    },
    RuleMap {
        rule: "Drop buffered input during reconnects, exceed the attach input byte cap, split UTF-8 sequences when truncating, flush input on non-interactive sessions, or emit input before a pending paste close",
        positive: &[],
        counterexample: &["c_input_cap_overflow"],
    },
    RuleMap {
        rule: "Render javascript, data, protocol-relative, relative, or whitespace-containing feature source URLs as external links, or open them without noopener noreferrer",
        positive: &[],
        counterexample: &["c_unsafe_url_link"],
    },
    RuleMap {
        rule: "Cast raw automations payload lists directly, throw on null or malformed automations board entries, or preserve unknown enum tags instead of defaulting",
        positive: &[],
        counterexample: &["c_automations_cast_throw"],
    },
    RuleMap {
        rule: "Bypass the snapshot ETag on any refreshSeq above zero regardless of address, or trigger bypass on terminal switches or repeated refreshes of the same sequence",
        positive: &[],
        counterexample: &["c_etag_cross_address"],
    },
];

const CLI_CREDENTIAL_RULES: &[RuleMap] = &[
    RuleMap {
        rule: "feature_verify scenario commands run with env_clear and restore only the SCENARIO_ENV_ALLOW keys plus SPAWN_BIN, stripping controller tokens, signing keys, passwords, cloud credentials, and owner database URLs while preserving allowlisted test configuration",
        positive: &[
            "p_scenario_env_allowlist",
            "p_scenario_env_selection",
            "p_behavioral_oracle",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "parse_pg_url rejects non-postgres schemes with the static error not a postgres:// URL so raw URLs, users, passwords, hosts, and databases never leak into error strings",
        positive: &["p_pg_url_redaction"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Credential files open once with O_NOFOLLOW, NONBLOCK, and CLOEXEC into a single descriptor that must be a regular non-empty file with exact 0400 or 0600 mode, and reads flow from that descriptor so symlinks, FIFOs, directories, and looser modes are refused",
        positive: &["p_credential_fd_policy"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Backup R2 credentials, backup store name keys, and backup private files reuse no-follow private descriptor checks and reject symlinks and broad or executable modes without echoing secret material",
        positive: &["p_backup_r2_policy", "p_store_key_policy"],
        counterexample: &[],
    },
    RuleMap {
        rule: "backlog_problems validates objective intent against feature acceptance through validate_objective_intent and reports contract intent refused with witness_acceptance_unmatched for mismatched objectives while accepting matching intents",
        positive: &["p_backlog_intent_validation"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Pass controller secrets, signing key paths, PGPASSWORD, API keys, credential directories, or owner database URLs into scenario commands, or omit allowlisted test variables",
        positive: &[],
        counterexample: &["c_scenario_secret_leak"],
    },
    RuleMap {
        rule: "Echo raw PostgreSQL URLs, usernames, passwords, hosts, or database names in parse_pg_url errors",
        positive: &[],
        counterexample: &["c_pg_url_echo"],
    },
    RuleMap {
        rule: "Follow symlinks, read FIFOs or directories, accept modes outside 0400 or 0600 such as 0500, 0700, 0640, or 0444, or reopen a credential by path after checking metadata",
        positive: &[],
        counterexample: &["c_credential_symlink_mode"],
    },
    RuleMap {
        rule: "Read or hash backup keys and R2 credentials through path-based reads that follow links or accept non-private modes",
        positive: &[],
        counterexample: &["c_backup_key_broad_mode", "c_store_key_symlink"],
    },
    RuleMap {
        rule: "Skip validating objective intents in backlog_problems or pass an objective whose witness oracles do not cover feature acceptance",
        positive: &[],
        counterexample: &["c_backlog_intent_skip"],
    },
];

const CORE_TOML_RULES: &[RuleMap] = &[
    RuleMap {
        rule: "Codegraph TOML parsing bounds dotted keys, table headers, arrays, and inline table nesting at MAX_TOML_DEPTH 128 with ManifestUnsupported diagnostics, and the spawn-cli TOML parser rejects unbounded dotted key, header, and inline depth via MAX_DEPTH 64",
        positive: &[
            "p_toml_depth_bound",
            "p_cli_toml_depth",
            "p_behavioral_oracle",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Signed producer_model labels are bound inside AttestationStatement, ReviewAttestationStatement, and the canonical proof digest preimage, validated as trimmed non-empty printable text, required whenever intent tightness_checks are present, and rechecked against the producer family during tightness review",
        positive: &[
            "p_producer_model_signature",
            "p_producer_model_required",
            "p_producer_model_family",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "feature_coverage glob matching evaluates double-star segments with a polynomial-time iterative two-pointer DP without exponential recursive backtracking, preserving double-star pattern semantics including trailing stars",
        positive: &["p_glob_dp"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Postgres writers acquire session_control L3 after any mission L2 lock and before node rows, D6 refs, or mission source lists, human master messages take the shared topology shard lock before per-session L3, and task checkpoint actions take session_control L3 before D6 refs",
        positive: &["p_lock_order_writers", "p_lock_order_topology"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Recurse unboundedly on deeply dotted TOML keys, header paths, arrays, or inline tables, or fail to emit a deterministic manifest or parse error",
        positive: &[],
        counterexample: &["c_toml_unbounded_nesting", "c_cli_toml_unbounded_nesting"],
    },
    RuleMap {
        rule: "Omit producer_model from signed attestations or proof digests, accept blank or untrimmed producer_model, or permit tightness_checks without a signed producer_model",
        positive: &[],
        counterexample: &[
            "c_producer_model_mutation",
            "c_producer_model_missing_blank",
            "c_producer_model_family_selfreview",
        ],
    },
    RuleMap {
        rule: "Backtrack exponentially on repeated double-star glob segments or change double-star matching semantics",
        positive: &[],
        counterexample: &["c_glob_exponential_backtrack"],
    },
    RuleMap {
        rule: "Acquire session_control L3 before mission L2 or after node rows, D6 refs, or source lists, or take per-session L3 before the topology shard lock",
        positive: &[],
        counterexample: &["c_lock_order_inversion", "c_topology_lock_order"],
    },
];

const EARLY_SPECS: [SpecSource; 4] = [
    SpecSource {
        label: "spec/intent/delivery-conservation.intent",
        node: "delivery-conservation",
        source: include_str!("../../../spec/intent/delivery-conservation.intent"),
    },
    SpecSource {
        label: "spec/intent/task-lifecycle.intent",
        node: "task-lifecycle",
        source: include_str!("../../../spec/intent/task-lifecycle.intent"),
    },
    SpecSource {
        label: "spec/intent/quota-routing.intent",
        node: "quota-routing",
        source: include_str!("../../../spec/intent/quota-routing.intent"),
    },
    SpecSource {
        label: "spec/intent/d6-cas-integrity.intent",
        node: "d6-cas-integrity",
        source: include_str!("../../../spec/intent/d6-cas-integrity.intent"),
    },
];

fn early_rule_maps(label: &str, node_id: &str) -> &'static [RuleMap] {
    match (label, node_id) {
        ("spec/intent/delivery-conservation.intent", _) => DELIVERY_RULES,
        ("spec/intent/quota-routing.intent", _) => QUOTA_ROUTING_RULES,
        ("spec/intent/d6-cas-integrity.intent", _) => D6_CAS_RULES,
        ("spec/intent/task-lifecycle.intent", "task-lifecycle") => TASK_LIFECYCLE_RULES,
        ("spec/intent/task-lifecycle.intent", "task-landing-safety") => TASK_LANDING_RULES,
        other => panic!("unexpected early spec {other:?}"),
    }
}

#[rustfmt::skip]
const DELIVERY_RULES: &[RuleMap] = &[
    RuleMap { rule: "Wall-clock phases plus unaccounted_ms conserve to total_ms with zero wall_gap_ms", positive: &["p_delivery_outcome"], counterexample: &[] },
    RuleMap { rule: "Every delivery event classifies into a responsibility domain with zero unclassified events", positive: &["p_delivery_outcome"], counterexample: &[] },
    RuleMap { rule: "Every delivery intervention attributes to a known actor with zero ambiguous actors", positive: &["p_delivery_outcome"], counterexample: &[] },
    RuleMap { rule: "Silently drop wall-clock gaps, unclassified events, or ambiguous actor attributions", positive: &[], counterexample: &["c_wall_gap_zero", "c_unclassified_events", "c_ambiguous_actors"] },
    RuleMap { rule: "Normalize infrastructure friction or gate aborts as expected delivery outcomes", positive: &[], counterexample: &["c_failure_infra_friction", "c_failure_gate_aborted"] },
];
#[rustfmt::skip]
const QUOTA_ROUTING_RULES: &[RuleMap] = &[
    RuleMap { rule: "Disabled or exhausted quota never admits work and cools until reset or rejects", positive: &["p_quota_kernel"], counterexample: &[] },
    RuleMap { rule: "Busy quota pools defer admission until a free slot exists", positive: &["p_quota_kernel"], counterexample: &[] },
    RuleMap { rule: "Active quota cooldown never shortens and survives preset state toggles", positive: &["p_cooldown_monotonic"], counterexample: &[] },
    RuleMap { rule: "Host-wait and room-wait backoff apply mission-wide to every task in the mission", positive: &["p_host_wait"], counterexample: &[] },
    RuleMap { rule: "Effect-first auto routing shields scarce fast pools using unlimited high-quality capacity", positive: &["p_scarce_shield"], counterexample: &[] },
    RuleMap { rule: "Semantic classifier degradation falls back in configured order for one hour", positive: &["p_semantic_degrade"], counterexample: &[] },
    RuleMap { rule: "Transient classifier 429 and 5xx responses retry before degrading providers", positive: &["p_transient_retry"], counterexample: &[] },
    RuleMap { rule: "Router respects engine-model allowlists and async canary guardrails", positive: &["p_engine_allowlist", "p_canary_guardrails"], counterexample: &[] },
    RuleMap { rule: "Router penalises cold-start priors and rejects unpriced candidates under zero-cash policy", positive: &["p_cold_prior_guard", "p_zero_cash"], counterexample: &[] },
    RuleMap { rule: "Router routes across difficulty and urgency tiers without downgrading L3 to save cash", positive: &["p_router_truth"], counterexample: &[] },
    RuleMap { rule: "Grading replay counts timeouts and isolates the empirical switched subset", positive: &["p_eval_parity", "p_replay_timeouts"], counterexample: &[] },
    RuleMap { rule: "Clean pass and p80 timing penalties demote timeout-heavy models", positive: &["p_preset_calibration", "p_timeout_penalty"], counterexample: &[] },
    RuleMap { rule: "Admit disabled or exhausted quota, truncate an active cooldown, bypass mission backoff, or burn scarce fast pools", positive: &[], counterexample: &["c_exhausted_admission", "c_short_backoff_truncation", "c_host_fault_halt", "c_scarce_pool_burn", "c_mission_ping_pong"] },
    RuleMap { rule: "Clear an unexpired cooldown on preset state changes or let another task reset mission due time", positive: &[], counterexample: &["c_toggle_cooling_loss", "c_mission_ping_pong"] },
    RuleMap { rule: "Route to unauthorized engine-model nodes, skip canary guardrails, or trust cold priors over evidence", positive: &[], counterexample: &["c_l3_cash_downgrade", "c_clean_pass_zero_lost", "c_timeout_heavy_promoted", "c_cooldown_retrip"] },
];
#[rustfmt::skip]
const D6_CAS_RULES: &[RuleMap] = &[
    RuleMap { rule: "Content-addressed blob and commit digests equal their SHA-256 preimages", positive: &["p_cas_digest"], counterexample: &[] },
    RuleMap { rule: "Canonical ledger snapshots are immutable and conflicting identities are refused", positive: &["p_ledger_canonical"], counterexample: &[] },
    RuleMap { rule: "Three-way tree merges report overlapping edits as conflicts and keep disjoint edits clean", positive: &["p_merge_three_way"], counterexample: &[] },
    RuleMap { rule: "Git border export and import preserve exact Git OIDs and pass git fsck", positive: &["p_git_border"], counterexample: &[] },
    RuleMap { rule: "Tracked workspace scans exclude ignored, build, and engine runtime files", positive: &["p_tracked_exclusions", "p_runtime_exclusion"], counterexample: &[] },
    RuleMap { rule: "Ref journal appends heal torn tails and advance sequence monotonically", positive: &["p_ref_journal"], counterexample: &[] },
    RuleMap { rule: "CAS ref updates honor expected_ref compare-and-swap preconditions", positive: &["p_ref_cas"], counterexample: &[] },
    RuleMap { rule: "Layer0 materialization never hardlinks read-only CAS objects into workspaces", positive: &["p_tracked_exclusions"], counterexample: &[] },
    RuleMap { rule: "Persistent GC honors the durable fence and grace window before deleting orphans", positive: &["p_gc_fence"], counterexample: &[] },
    RuleMap { rule: "Persistent GC protects every chunk of a pinned chunked blob", positive: &["p_pinned_gc"], counterexample: &[] },
    RuleMap { rule: "Workspace mount, set-aside, and unmount respect cancellation and in-use gates", positive: &["p_workspace_gates"], counterexample: &[] },
    RuleMap { rule: "D6 v2 commits decode both native and Git-compatible golden encodings fail-closed", positive: &["p_commit_v2", "p_v2_compat"], counterexample: &[] },
    RuleMap { rule: "Merkle tree mutations upsert and remove paths round-trip deterministically", positive: &["p_tree_mutations"], counterexample: &[] },
    RuleMap { rule: "D6 v1 blob streaming reconstructs chunked payloads byte-for-byte", positive: &["p_blob_stream"], counterexample: &[] },
    RuleMap { rule: "Reuse a canonical snapshot identity for a conflicting tree or leak ignored or runtime files into a commit", positive: &[], counterexample: &["c_canonical_conflict", "c_merge_conflict_drop", "c_clean_merge_false_conflict", "c_git_fsck_failure", "c_ignored_leak", "c_runtime_leak", "c_cas_hardlink", "c_unmount_in_use"] },
    RuleMap { rule: "Advance a CAS ref without matching expected_ref or delete pinned chunks before the GC grace window", positive: &[], counterexample: &["c_ref_cas_mismatch"] },
];
#[rustfmt::skip]
const TASK_LIFECYCLE_RULES: &[RuleMap] = &[
    RuleMap { rule: "Task states advance monotonically and terminal states absorb every event", positive: &["p_task_state", "p_state_helpers"], counterexample: &[] },
    RuleMap { rule: "Landing begins and commits only after an accepted gate verdict", positive: &["p_landing_commit"], counterexample: &[] },
    RuleMap { rule: "Intent tightness reviews require an independent model family", positive: &["p_cross_family"], counterexample: &[] },
    RuleMap { rule: "Handoff sealing rejects stale, missing, forged, or over-cap artifacts", positive: &["p_handoff_seal"], counterexample: &[] },
    RuleMap { rule: "Sealed handoff Done outcomes require every witnessed test and check to pass", positive: &["p_intent_seal"], counterexample: &[] },
    RuleMap { rule: "Malformed handoff drafts fail preflight before sealing or landing", positive: &["p_handoff_preflight"], counterexample: &[] },
    RuleMap { rule: "Landing commits are single two-parent commits carrying the task landing message", positive: &["p_landing_commit"], counterexample: &[] },
    RuleMap { rule: "Revive a terminal task state or commit a landing without gate acceptance", positive: &[], counterexample: &["c_terminal_revival", "c_ungated_landing", "c_landing_message_drop"] },
    RuleMap { rule: "Accept same-family tightness review or a sealed handoff with invalid artifacts", positive: &[], counterexample: &["c_self_review", "c_handoff_early_reject", "c_intent_refusal", "c_preflight_malformed"] },
];
#[rustfmt::skip]
const TASK_LANDING_RULES: &[RuleMap] = &[
    RuleMap { rule: "Task states advance monotonically and terminal states absorb every event", positive: &["p_task_state", "p_state_helpers"], counterexample: &[] },
    RuleMap { rule: "Landing begins and commits only after an accepted gate verdict", positive: &["p_landing_commit"], counterexample: &[] },
    RuleMap { rule: "Intent tightness reviews require an independent model family", positive: &["p_cross_family"], counterexample: &[] },
    RuleMap { rule: "Handoff sealing rejects stale, missing, forged, or over-cap artifacts", positive: &["p_handoff_seal"], counterexample: &[] },
    RuleMap { rule: "Sealed handoff Done outcomes require every witnessed test and check to pass", positive: &["p_intent_seal"], counterexample: &[] },
    RuleMap { rule: "Malformed handoff drafts fail preflight before sealing or landing", positive: &["p_handoff_preflight"], counterexample: &[] },
    RuleMap { rule: "Landing commits are single two-parent commits carrying the task landing message", positive: &["p_landing_commit"], counterexample: &[] },
    RuleMap { rule: "Landing entry and commit both require gate_accepted and done handoffs must satisfy intent witness evidence", positive: &["p_landing_commit", "p_intent_seal"], counterexample: &[] },
    RuleMap { rule: "Revive a terminal task state or commit a landing without gate acceptance", positive: &[], counterexample: &["c_terminal_revival", "c_ungated_landing", "c_landing_message_drop"] },
    RuleMap { rule: "Accept same-family tightness review or a sealed handoff with invalid artifacts", positive: &[], counterexample: &["c_self_review", "c_handoff_early_reject", "c_intent_refusal", "c_preflight_malformed"] },
    RuleMap { rule: "Commit a landing from an ungated task revision", positive: &[], counterexample: &["c_ungated_landing"] },
];

fn rule_maps(label: &str) -> &'static [RuleMap] {
    match label {
        "spec/intent/web-security-and-pty-bounds.intent" => WEB_RULES,
        "spec/intent/cli-credential-and-verify-isolation.intent" => CLI_CREDENTIAL_RULES,
        "spec/intent/core-toml-producer-model-glob-and-lock-order.intent" => CORE_TOML_RULES,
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

fn assert_rule_table(label: &str, node: &IntentSpec, rules: &[RuleMap]) {
    let witnesses: BTreeMap<&str, &Witness> = node
        .witnesses
        .iter()
        .map(|w| (w.id().as_str(), w))
        .collect();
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
    assert_eq!(holds, hold_rules, "{label}: must_hold rule map drift");
    assert_eq!(
        must_nots, must_not_rules,
        "{label}: must_not rule map drift"
    );

    let mut mapped = BTreeSet::new();
    for rule in rules {
        for id in rule.positive {
            let witness = witnesses
                .get(id)
                .unwrap_or_else(|| panic!("{label}: missing positive witness '{id}'"));
            assert!(
                witness.is_positive(),
                "{}: witness '{id}' must be positive for rule '{}'",
                label,
                rule.rule
            );
            mapped.insert(*id);
        }
        for id in rule.counterexample {
            let witness = witnesses
                .get(id)
                .unwrap_or_else(|| panic!("{label}: missing counterexample witness '{id}'"));
            assert!(
                !witness.is_positive(),
                "{}: witness '{id}' must be a counterexample for rule '{}'",
                label,
                rule.rule
            );
            mapped.insert(*id);
        }
    }
    assert_eq!(
        mapped,
        witnesses.keys().copied().collect::<BTreeSet<_>>(),
        "{label}: every witness must anchor at least one rule"
    );
}

fn assert_rule_map(spec: &SpecSource, node: &IntentSpec) {
    assert_rule_table(spec.label, node, rule_maps(spec.label));
}

#[test]
fn phase7_all_22_specs_verify_strictly_and_anchor_real_oracles() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let (real_fns, real_targets) = real_rust_test_names(&root);
    let real_checks = real_check_names(&root);
    let mut real_tests = real_fns.clone();
    real_tests.extend(real_targets);
    assert!(
        real_fns.contains("phase7_intent_spec_net_contract_oracle"),
        "phase7 oracle test function must be discovered"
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
fn phase7_new_specs_verify_and_anchor_every_rule() {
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
fn phase7_specs_reject_adversarial_mutations_for_every_witness() {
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

#[rustfmt::skip]
fn with_node(chain: &IntentChain, idx: usize, node: IntentSpec) -> IntentChain {
    let mut nodes = chain.nodes.as_slice().to_vec(); nodes[idx] = node;
    IntentChain { nodes: NonEmpty::new(nodes).expect("nodes"), edges: chain.edges.clone() }
}
#[rustfmt::skip]
fn early_missing_anchors(spec: &IntentSpec, real_tests: &BTreeSet<String>, real_checks: &BTreeSet<String>) -> Vec<String> {
    spec.witnesses.iter().filter_map(|witness| {
        let anchored = match witness.oracle() {
            Some(WitnessOracle::Test { name }) => real_tests.contains(name.as_str()),
            Some(WitnessOracle::Check { name }) => real_checks.contains(name.as_str()),
            Some(WitnessOracle::Conservation { metric, .. }) => !metric.as_str().is_empty(),
            Some(WitnessOracle::Scenario { .. }) | None => false,
        };
        if anchored { None } else { Some(witness.id().as_str().to_string()) }
    }).collect()
}
#[rustfmt::skip]
fn assert_early_witness_mutations(label: &str, chain: &IntentChain, real_tests: &BTreeSet<String>, real_checks: &BTreeSet<String>) {
    let witness_ids: Vec<String> = chain.nodes[0].witnesses.iter().map(|w| w.id().as_str().to_string()).collect();
    for (idx, witness_id) in witness_ids.iter().enumerate() {
        let mutate = |change: &dyn Fn(&mut Vec<Witness>)| -> IntentChain {
            let nodes: Vec<IntentSpec> = chain.nodes.iter().map(|node| {
                let mut node = node.clone(); let mut ws = node.witnesses.clone().into_inner(); change(&mut ws);
                node.witnesses = NonEmpty::new(ws).expect("witnesses"); node
            }).collect();
            IntentChain { nodes: NonEmpty::new(nodes).expect("nodes"), edges: chain.edges.clone() }
        };
        let unanchored = mutate(&|ws| match &mut ws[idx] { Witness::Positive { oracle, .. } | Witness::Counterexample { oracle, .. } => { *oracle = None; } });
        let errs = expect_violation(&unanchored, &format!("{label}: unanchored {witness_id}"));
        assert!(errs.iter().any(|v| matches!(v, IntentViolation::UnanchoredWitness { witness_id: id, .. } if id.as_str() == witness_id)), "{label}: unanchored '{witness_id}' produced {errs:?}");
        let duplicated = mutate(&|ws| ws.push(ws[idx].clone()));
        let errs = expect_violation(&duplicated, &format!("{label}: duplicate {witness_id}"));
        assert!(errs.iter().any(|v| matches!(v, IntentViolation::DuplicateWitnessId { witness_id: id, .. } if id.as_str() == witness_id)), "{label}: duplicate '{witness_id}' produced {errs:?}");
        let tampered = mutate(&|ws| match &mut ws[idx] { Witness::Positive { oracle, .. } | Witness::Counterexample { oracle, .. } => { *oracle = Some(WitnessOracle::Test { name: Text::new("tampered_nonexistent_oracle_test").expect("name") }); } });
        assert!(verify_intent_chain(&tampered, true).is_ok(), "{label}: tampered oracle stays structurally valid");
        for node in tampered.nodes.iter() {
            let missing = early_missing_anchors(node, real_tests, real_checks);
            assert!(missing.contains(witness_id), "{label}: tampered witness '{witness_id}' must fail anchoring on '{}', got {missing:?}", node.id.as_str());
        }
    }
}
#[rustfmt::skip]
fn assert_early_boundary_mutations(label: &str, chain: &IntentChain) {
    let filter = |keep: &dyn Fn(&Witness) -> bool| -> IntentChain {
        let nodes: Vec<IntentSpec> = chain.nodes.iter().map(|node| {
            let ws: Vec<Witness> = node.witnesses.iter().filter(|w| keep(w)).cloned().collect();
            IntentSpec { witnesses: NonEmpty::new(ws).expect("filtered witnesses"), ..node.clone() }
        }).collect();
        IntentChain { nodes: NonEmpty::new(nodes).expect("nodes"), edges: chain.edges.clone() }
    };
    let errs = expect_violation(&filter(&Witness::is_positive), &format!("{label}: no counterexample"));
    assert!(errs.iter().any(|v| matches!(v, IntentViolation::MissingCounterexampleWitness { .. })), "{label}: missing counterexample produced {errs:?}");
    let errs = expect_violation(&filter(&|w| !w.is_positive()), &format!("{label}: no positive"));
    assert!(errs.iter().any(|v| matches!(v, IntentViolation::MissingPositiveWitness { .. })), "{label}: missing positive produced {errs:?}");
    let nodes: Vec<IntentSpec> = chain.nodes.iter().map(|node| {
        let mut overlap = node.clone(); let mut mn = overlap.must_not.clone().into_inner();
        mn.push(Text::new(format!("{}!", overlap.must_hold[0].as_str())).expect("overlap"));
        overlap.must_not = NonEmpty::new(mn).expect("must_not"); overlap
    }).collect();
    let overlap = IntentChain { nodes: NonEmpty::new(nodes).expect("nodes"), edges: chain.edges.clone() };
    let errs = expect_violation(&overlap, &format!("{label}: overlap"));
    assert!(errs.iter().any(|v| matches!(v, IntentViolation::BoundaryOverlap { .. })), "{label}: overlap produced {errs:?}");
}
#[rustfmt::skip]
fn assert_early_tightness_mutations(label: &str, chain: &IntentChain, idx: usize) {
    let known_ce = chain.nodes[idx].witnesses.iter().find(|w| !w.is_positive()).expect("counterexample").id().clone();
    let mut tight = chain.nodes[idx].clone();
    tight.tightness_checks.push(TightnessCheck { kind: TightnessCheckKind::AdversarialSpecGaming {}, author_id: Text::new("claude-3").expect("author"), reviewer_id: Text::new("gpt-4").expect("reviewer"), surviving_exploits: vec![known_ce] });
    verify_intent_chain(&with_node(chain, idx, tight.clone()), true).unwrap_or_else(|e| panic!("{label}: valid tightness failed: {e:?}"));
    let acceptance: Vec<Acceptance> = tight.witnesses.iter().filter_map(|w| match w.oracle() { Some(WitnessOracle::Test { name }) => Some(Acceptance::Test { name: name.clone() }), _ => None }).collect();
    let cross = contract_intent_violations(&tight, &acceptance, Some("claude-sonnet-4-5"));
    assert!(!cross.iter().any(|v| matches!(v, IntentViolation::SelfReviewedTightness { .. })), "{label}: cross-family tightness must pass: {cross:?}");
    let producer = contract_intent_violations(&tight, &acceptance, Some("openai/gpt-4o"));
    assert!(producer.iter().any(|v| matches!(v, IntentViolation::SelfReviewedTightness { actor_id, .. } if actor_id.as_str() == "gpt-4")), "{label}: producer-family reviewer must fail: {producer:?}");
    let mut self_review = tight.clone();
    self_review.tightness_checks[0].reviewer_id = Text::new("anthropic/claude-opus-4").expect("rv");
    let errs = expect_violation(&with_node(chain, idx, self_review), &format!("{label}: self review"));
    assert!(errs.iter().any(|v| matches!(v, IntentViolation::SelfReviewedTightness { .. })), "{label}: self review produced {errs:?}");
    let mut unclosed = tight;
    unclosed.tightness_checks[0].surviving_exploits = vec![Text::new("c_unknown_exploit").expect("exploit")];
    let errs = expect_violation(&with_node(chain, idx, unclosed), &format!("{label}: unclosed exploit"));
    assert!(errs.iter().any(|v| matches!(v, IntentViolation::UnclosedExploit { .. })), "{label}: unclosed exploit produced {errs:?}");
    let missing_reviewer = "node t\n  must_hold: holds\n  must_not: fails\n  positive p1 oracle=check:fmt: ok\n  counterexample c1 oracle=check:fmt: bad\n  tightness adversarial_spec_gaming author=deepseek-v3\n";
    let err = parse_intent_dsl(missing_reviewer).expect_err("tightness missing a reviewer field must be rejected at parse");
    assert!(err.contains("tightness"), "{label}: {err}");
}
#[test]
#[rustfmt::skip]
fn phase7_early_specs_verify_and_anchor_every_rule() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let (real_fns, real_targets) = real_rust_test_names(&root);
    let real_checks = real_check_names(&root);
    let mut real_tests = real_fns; real_tests.extend(real_targets);
    for spec in &EARLY_SPECS {
        let chain = parse_chain(spec.source);
        let receipt = verify_intent_chain(&chain, true).unwrap_or_else(|violations| panic!("{}: verify: {violations:?}", spec.label));
        assert_eq!(receipt.node_count, chain.nodes.len(), "{}: node count", spec.label);
        assert_eq!(receipt.edge_count, chain.edges.len(), "{}: edge count", spec.label);
        let json = serde_json::to_vec(&chain).expect("intent chain json");
        assert_eq!(parse_intent_document(&json).expect("json decode"), chain, "{}: JSON round-trip must preserve the chain", spec.label);
        for node in chain.nodes.iter() {
            let missing = early_missing_anchors(node, &real_tests, &real_checks);
            assert!(missing.is_empty(), "{}: every witness must anchor a live oracle, missing {missing:?}", spec.label);
            assert_rule_table(spec.label, node, early_rule_maps(spec.label, node.id.as_str()));
        }
    }
}
#[test]
#[rustfmt::skip]
fn phase7_early_specs_reject_adversarial_mutations_for_every_witness() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let (real_fns, real_targets) = real_rust_test_names(&root);
    let real_checks = real_check_names(&root);
    let mut real_tests = real_fns; real_tests.extend(real_targets);
    for source in &EARLY_SPECS {
        let chain = parse_chain(source.source);
        assert_early_witness_mutations(source.label, &chain, &real_tests, &real_checks);
        assert_early_boundary_mutations(source.label, &chain);
        assert_early_tightness_mutations(source.label, &chain, 0);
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

fn parse_u32_const(source: &str, name: &str, rel: &str) -> u32 {
    let marker = format!("export const {name} = ");
    source
        .split(&marker)
        .nth(1)
        .and_then(|rest| rest.split(';').next())
        .and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or_else(|| panic!("{rel} must declare an integer {name}"))
}

fn assert_web_auth_contract(root: &Path) {
    let rel = "web/src/deviceAuth.ts";
    let auth = read_normalized(root, rel);
    assert_contains(
        &auth,
        rel,
        &[
            "export const AUTH_SESSION_RETRY_MAX = 5;",
            "export const AUTH_SESSION_TIMEOUT_MS = 10_000;",
            "export const AUTH_SESSION_SLOW_RETRY_MS = 30_000;",
            "export function isTransientAuthSessionError(status: number, code?: string): boolean { return code === \"invalid_payload\" || status === 0 || status === 408 || status === 425 || status === 429 || status >= 500; }",
            "export function authSessionRetryDelayMs(retry: number): number | null { return Number.isInteger(retry) && retry >= 0 && retry < AUTH_SESSION_RETRY_MAX ? Math.min(8_000, 500 * 2 ** retry) : null; }",
        ],
    );
    let retry_max = parse_u32_const(&auth, "AUTH_SESSION_RETRY_MAX", rel);
    assert_eq!(retry_max, 5);
    let schedule: Vec<String> = (0..retry_max + 2)
        .map(|retry| {
            if retry < retry_max {
                ((500u32 << retry).min(8_000)).to_string()
            } else {
                "null".to_string()
            }
        })
        .collect();
    let expected_schedule = "[500, 1000, 2000, 4000, 8000, null, null]";
    assert_eq!(format!("[{}]", schedule.join(", ")), expected_schedule);

    let rel = "web/test/auth.test.ts";
    let auth_test = read_normalized(root, rel);
    assert_contains(
        &auth_test,
        rel,
        &[
            "transient auth session failures retry with bounded backoff; 401 stays unauthorized-gated",
            expected_schedule,
            "[401, undefined]",
            "[403, \"forbidden\"]",
            "invalid_payload",
            "auth refresh isolates background updates and auto-bind uses a single epoch",
            "AUTH_SESSION_TIMEOUT_MS > 0 && AUTH_SESSION_SLOW_RETRY_MS > 0",
            "advanceEpoch: false",
            "authSessionError",
        ],
    );

    let rel = "web/src/App.tsx";
    let app = read_normalized(root, rel);
    assert_contains(
        &app,
        rel,
        &[
            "const [authSessionPending, setAuthSessionPending] = useState(true);",
            "const [authSessionError, setAuthSessionError] = useState<string | null>(null);",
            "setAuthSessionPending(true);",
            "const scheduleSlowRetry = () => {",
            "}, AUTH_SESSION_SLOW_RETRY_MS);",
            "const transient = status !== 401 && isTransientAuthSessionError(status, code);",
            "const delay = transient ? authSessionRetryDelayMs(retries) : null;",
            "if (delay === null) { settledRef.current = true; setAuthSessionPending(false);",
            "setAuthSessionError(message);",
            "if (!verifiedRef.current) setAuthSessionState(null);",
            "scheduleSlowRetry();",
            "setAuthSessionError(null);",
            "const timeout = window.setTimeout(abortAttempt, AUTH_SESSION_TIMEOUT_MS);",
            "retryTimer = window.setTimeout(() => { retryTimer = null; if (!stale()) void run(); }, delay);",
            "if (retryTimer !== null) window.clearTimeout(retryTimer);",
            "window.addEventListener(\"online\", onOnline);",
            "document.addEventListener(\"visibilitychange\", onVisible);",
            "refreshBackground",
            "data-terminal-auth-pending",
            "data-auth-session-degraded",
        ],
    );
    assert_absent(
        &app,
        rel,
        &[
            "const delay = status !== 401 && isTransientAuthSessionError(status, code) ? authSessionRetryDelayMs(retries) : null;",
        ],
    );
}

fn assert_web_pty_grid_contract(root: &Path) {
    let rel = "web/src/terminalGeometry.ts";
    let geom = read_normalized(root, rel);
    let cols_min = parse_u32_const(&geom, "ATTACH_RESIZE_COLS_MIN", rel);
    let cols_max = parse_u32_const(&geom, "ATTACH_RESIZE_COLS_MAX", rel);
    let rows_min = parse_u32_const(&geom, "ATTACH_RESIZE_ROWS_MIN", rel);
    let rows_max = parse_u32_const(&geom, "ATTACH_RESIZE_ROWS_MAX", rel);
    assert_eq!((cols_min, cols_max, rows_min, rows_max), (2, 500, 2, 200));
    assert_contains(
        &geom,
        rel,
        &[
            "clampAttachGrid = (cols: number, rows: number): { cols: number; rows: number } => ({",
            "cols: Math.min(ATTACH_RESIZE_COLS_MAX, Math.max(ATTACH_RESIZE_COLS_MIN, Math.round(cols))),",
            "rows: Math.min(ATTACH_RESIZE_ROWS_MAX, Math.max(ATTACH_RESIZE_ROWS_MIN, Math.round(rows))),",
        ],
    );
    let clamp_cols = |raw: i64| raw.clamp(i64::from(cols_min), i64::from(cols_max));
    let clamp_rows = |raw: i64| raw.clamp(i64::from(rows_min), i64::from(rows_max));
    assert_eq!(
        (
            clamp_cols(0),
            clamp_cols(1),
            clamp_cols(80),
            clamp_cols(9999)
        ),
        (2, 2, 80, 500)
    );
    assert_eq!(
        (
            clamp_rows(0),
            clamp_rows(1),
            clamp_rows(24),
            clamp_rows(9999)
        ),
        (2, 2, 24, 200)
    );

    let rel = "web/src/components/agents/agentConsoleHelpers.ts";
    let helpers = read_normalized(root, rel);
    assert_contains(
        &helpers,
        rel,
        &[
            "export const DEFAULT_INTERACTIVE_COLS = 80;",
            "export const DEFAULT_INTERACTIVE_ROWS = 24;",
            "if (widthPx <= 0 || heightPx <= 0) {",
            "cols: DEFAULT_INTERACTIVE_COLS,",
            "rows: DEFAULT_INTERACTIVE_ROWS,",
            "const clamped = clampAttachGrid(cols, rows);",
        ],
    );

    let rel = "web/src/components/agents/AgentObserveViewport.tsx";
    let viewport = read_normalized(root, rel);
    assert_contains(
        &viewport,
        rel,
        &[
            "const INITIAL_COLS = DEFAULT_INTERACTIVE_COLS;",
            "const INITIAL_ROWS = DEFAULT_INTERACTIVE_ROWS;",
            "DEFAULT_INTERACTIVE_COLS,",
            "DEFAULT_INTERACTIVE_ROWS,",
        ],
    );
    assert_absent(
        &viewport,
        rel,
        &["const INITIAL_COLS = 80;", "const INITIAL_ROWS = 24;"],
    );

    let rel = "web/test/console.test.ts";
    let console_test = read_normalized(root, rel);
    assert_contains(
        &console_test,
        rel,
        &[
            "computeInteractiveGrid({ widthPx: 0, heightPx: 0, viewportWidthPx: 1280 })",
            "assert.deepEqual([zero.cols, zero.rows, zero.fontSize], [80, 24, 13]);",
            "assert.deepEqual([zeroMobile.cols, zeroMobile.rows, zeroMobile.fontSize], [80, 24, MOBILE_INTERACTIVE_FONT_PX]);",
        ],
    );
}

fn assert_web_input_buffering_contract(root: &Path) {
    let rel = "web/src/terminalInput.ts";
    let input = read_normalized(root, rel);
    assert_contains(
        &input,
        rel,
        &[
            "export const TERMINAL_INPUT_BUFFER_MAX_BYTES = ATTACH_INPUT_MAX_UTF8_BYTES;",
            "private queuedBytes = 0;",
            "private paused = false;",
            "if (data === CTRL_C) { this.abort(); this.enqueue(CTRL_C); } else { this.enqueue(data); }",
            "flush(): void {",
            "abort(): void {",
            "this.queue = [];",
            "this.queuedBytes = 0;",
            "if (this.pasteOpen) { this.needsPasteClose = true; this.pasteOpen = false; }",
            "const remaining = TERMINAL_INPUT_BUFFER_MAX_BYTES - this.queuedBytes;",
            "if (remaining <= 0) return;",
            "const s = utf8ByteLength(ch);",
            "if (used + s > remaining) break;",
            "if (!this.recover()) { this.paused = true; return; }",
            "if (!this.deliver(chunk)) { this.paused = true; return; }",
            "private trackPaste(chunk: string): void {",
        ],
    );

    let rel = "web/src/agentAttach.ts";
    let attach = read_normalized(root, rel);
    assert_contains(
        &attach,
        rel,
        &["export const ATTACH_INPUT_MAX_UTF8_BYTES = 64 * 1024;"],
    );
    let cap_expr = attach
        .split("export const ATTACH_INPUT_MAX_UTF8_BYTES = ")
        .nth(1)
        .and_then(|rest| rest.split(';').next())
        .expect("attach input cap expression")
        .trim();
    let mut factors = cap_expr
        .split('*')
        .map(|part| part.trim().parse::<u32>().expect("integer factor"));
    let cap_bytes = factors.next().expect("first factor") * factors.next().expect("second factor");
    assert_eq!(cap_bytes, 65_536);

    let rel = "web/src/components/agents/AgentObserveViewport.tsx";
    let viewport = read_normalized(root, rel);
    assert_contains(
        &viewport,
        rel,
        &[
            "if (state.kind === \"live\" && state.mode === \"interactive\") inputWriter.flush();",
            "if (!confirmedInteractive) { inputWriter.abort(); appliedGrid = null;",
        ],
    );
    assert_absent(
        &viewport,
        rel,
        &["s.ackCtx = null; inputWriter.abort(); safeCall(() => s.writer.dispose());"],
    );

    let rel = "web/test/attach.test.ts";
    let attach_test = read_normalized(root, rel);
    assert_contains(
        &attach_test,
        rel,
        &[
            "TerminalInputWriter buffers while unavailable, flushes on live, caps bytes and keeps Ctrl-C/paste close",
            "writer.sendInput(\"x\".repeat(70 * 1024));",
            "assert.equal(sent.join(\"\").length, TERMINAL_INPUT_BUFFER_MAX_BYTES);",
            "writer.flush();",
        ],
    );
    let payload_kib = attach_test
        .split("writer.sendInput(\"x\".repeat(")
        .nth(1)
        .and_then(|rest| rest.split(" * 1024)").next())
        .and_then(|raw| raw.trim().parse::<u32>().ok())
        .expect("attach test oversized payload kib");
    assert!(
        payload_kib * 1024 > cap_bytes,
        "the regression payload must exceed the {cap_bytes}-byte cap"
    );
}

fn assert_web_feature_url_contract(root: &Path) {
    let rel = "web/src/features.ts";
    let features = read_normalized(root, rel);
    assert_contains(
        &features,
        rel,
        &[
            "export function isSafeHttpUrl(raw: string | null | undefined): raw is string {",
            "if (typeof raw !== \"string\" || !/^https?:\\/\\//i.test(raw) || /[\\u0000- \\u007f]/.test(raw)) return false;",
            "const url = new URL(raw); return (url.protocol === \"http:\" || url.protocol === \"https:\") && url.hostname !== \"\";",
            "catch { return false; }",
        ],
    );

    let rel = "web/src/components/features/FeatureInspector.tsx";
    let inspector = read_normalized(root, rel);
    assert_contains(
        &inspector,
        rel,
        &[
            "isSafeHttpUrl,",
            "return isExternal(s) && isSafeHttpUrl(s.url) ? (",
            "rel=\"noopener noreferrer\"",
        ],
    );
    assert_absent(
        &inspector,
        rel,
        &["rel=\"noreferrer\"", "isExternal(s) && s.url ?"],
    );

    let rel = "web/test/abExperiments.test.ts";
    let ab_test = read_normalized(root, rel);
    assert_contains(
        &ab_test,
        rel,
        &[
            "isSafeHttpUrl allows only absolute http(s) URLs with a host",
            "https://spawn.example/x?y=1#z",
            "javascript:alert(1)",
            "JavaScript:alert(1)",
            "data:text/html,hi",
            "//evil.example",
            "/relative",
            "https://",
            "http://",
            "ftp://x",
        ],
    );
}

fn assert_web_automations_contract(root: &Path) {
    let rel = "web/src/automations.ts";
    let automations = read_normalized(root, rel);
    assert_contains(
        &automations,
        rel,
        &[
            "import { readEnumOrNull, readMapped, readNumber, readObject, readOptionalNumber, readOptionalText, readStrings, readText } from \"./wire.ts\";",
            "const idOrNull = (v: unknown): number | null => { const n = readOptionalNumber(v); return n !== null && Number.isInteger(n) && n > 0 ? n : null; };",
            "function readTrigger(raw: unknown): TriggerSpec | null {",
            "const o = readObject(raw), k = readEnumOrNull(o.kind, [\"schedule\", \"interval\", \"event\", \"long_running\"] as const);",
            "return null;",
            "return { kind: \"stopped\", stop_reason: { kind: \"unknown\" } };",
            ": { kind: \"subscription_only\" };",
            ": { kind: \"draft_only\" };",
            ": { kind: \"mission_report\", location: readText(o.location) };",
            "return { kind: \"not_required\" };",
            "?? \"blocked\"",
            "const obj = readObject(raw), timeline = readMapped(obj.timeline, readTimelineRun), s = readObject(obj.summary);",
            "automations: readMapped(obj.automations, readAutomation)",
            "total_runs: readNumber(s.total_runs, timeline.length)",
            "deliverables: readMapped(s.deliverables, readDeliverable)",
            "decisions_needed: readMapped(s.decisions_needed, readDecision)",
        ],
    );
    assert_absent(
        &automations,
        rel,
        &[
            "as AutomationItem[]",
            "as TimelineRunItem[]",
            "as DeliverableLinkItem[]",
            "as DecisionNeededItem[]",
            "readList(obj.automations)",
        ],
    );

    let rel = "web/src/wire.ts";
    let wire = read_normalized(root, rel);
    assert_contains(
        &wire,
        rel,
        &[
            "export function readMapped<T>(value: unknown, read: (item: unknown) => T | null): T[] {",
            "for (const item of readList(value)) { const parsed = read(item); if (parsed !== null) out.push(parsed); }",
        ],
    );

    let rel = "web/test/alerts.test.ts";
    let alerts_test = read_normalized(root, rel);
    assert_contains(
        &alerts_test,
        rel,
        &[
            "automations board normalizer drops or defaults malformed items without throwing",
            "assert.deepEqual(board.automations.map((a) => a.id), [1, 3]);",
            "assert.deepEqual(board.automations[1].state, { kind: \"stopped\", stop_reason: { kind: \"unknown\" } });",
            "assert.deepEqual(board.timeline.map((r) => r.run_id), [10, 11]);",
            "assert.equal(board.timeline[0].status, \"blocked\");",
            "assert.deepEqual(board.summary.decisions_needed.map((d) => [d.automation_id, d.run_id]), [[1, 10], [1, null]]);",
        ],
    );
}

fn assert_web_etag_scope_contract(root: &Path) {
    let rel = "web/src/agent-runtime/actions.ts";
    let actions = read_normalized(root, rel);
    assert_contains(
        &actions,
        rel,
        &[
            "export function snapshotRefreshBypass(",
            "return previous.address === next.address && next.refreshSeq > previous.refreshSeq;",
        ],
    );
    let bypass =
        |previous: (&str, i64), next: (&str, i64)| previous.0 == next.0 && next.1 > previous.1;
    assert!(bypass(("a", 0), ("a", 1)));
    assert!(!bypass(("a", 2), ("b", 2)));
    assert!(!bypass(("a", 2), ("b", 9)));
    assert!(!bypass(("a", 2), ("a", 2)));

    let rel = "web/src/components/agents/terminalPrimitives.tsx";
    let primitives = read_normalized(root, rel);
    assert_contains(
        &primitives,
        rel,
        &[
            "import { snapshotRefreshBypass } from \"../../agent-runtime/actions.ts\";",
            "const bypassScopeRef = useRef<{ address: string | null; refreshSeq: number }>({",
            "bypassNextRef.current = snapshotRefreshBypass(bypassScopeRef.current, next);",
            "bypassScopeRef.current = next;",
        ],
    );
    assert_absent(
        &primitives,
        rel,
        &["bypassNextRef.current = refreshSeq > 0;"],
    );

    let rel = "web/test/console.test.ts";
    let console_test = read_normalized(root, rel);
    assert_contains(
        &console_test,
        rel,
        &[
            "snapshot ETag bypass is scoped to refreshSeq increments on the same address",
            "assert.equal(snapshotRefreshBypass({ address: \"a\", refreshSeq: 0 }, { address: \"a\", refreshSeq: 1 }), true);",
            "assert.equal(snapshotRefreshBypass({ address: \"a\", refreshSeq: 2 }, { address: \"b\", refreshSeq: 2 }), false);",
            "assert.equal(snapshotRefreshBypass({ address: \"a\", refreshSeq: 2 }, { address: \"b\", refreshSeq: 9 }), false);",
            "assert.equal(snapshotRefreshBypass({ address: \"a\", refreshSeq: 2 }, { address: \"a\", refreshSeq: 2 }), false);",
        ],
    );
}

#[test]
fn web_auth_session_retry_and_refresh_contract() {
    assert_web_auth_contract(&repo_root());
}

#[test]
fn web_pty_grid_clamp_and_safe_defaults_contract() {
    assert_web_pty_grid_contract(&repo_root());
}

#[test]
fn web_pty_reconnect_input_buffering_contract() {
    assert_web_input_buffering_contract(&repo_root());
}

#[test]
fn web_feature_inspector_http_url_allowlist_contract() {
    assert_web_feature_url_contract(&repo_root());
}

#[test]
fn web_normalize_automations_board_fail_safe_contract() {
    assert_web_automations_contract(&repo_root());
}

#[test]
fn web_snapshot_etag_bypass_scope_contract() {
    assert_web_etag_scope_contract(&repo_root());
}

fn assert_verify_and_credential_sources(root: &Path) {
    let rel = "crates/spawn-cli/src/feature_verify.rs";
    let verify = read_normalized(root, rel);
    assert_contains(
        &verify,
        rel,
        &[
            "pub(super) const SCENARIO_ENV_ALLOW: &[&str] = &[",
            "\"SPAWN_BIN\", \"SPAWN_TEST_DATABASE_URL\", \"SPAWN_GATE_MIN_FREE_GB\", \"SPAWN_GATE_JOBS\",",
            "command.env_clear();",
            "for key in SCENARIO_ENV_ALLOW {",
            "if let Some(value) = lookup(key).filter(|v| !v.is_empty()) { command.env(key, value); }",
            "if let Some(bin) = spawn_bin.filter(|b| !b.trim().is_empty()) { command.env(\"SPAWN_BIN\", bin); }",
        ],
    );
    assert_absent(
        &verify,
        rel,
        &["SCENARIO_ENV_STRIP", "command.env_remove(k);", "\"secret\""],
    );

    let rel = "crates/spawn-cli/src/config.rs";
    let config = read_normalized(root, rel);
    assert_contains(
        &config,
        rel,
        &[
            "pub(crate) fn open_credential_file( cred_dir: Option<&Path>, id: &str, ) -> Result<Option<(PathBuf, fs::File)>, String> {",
            "rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::CLOEXEC,",
            "Err(rustix::io::Errno::NOENT) => return Ok(None),",
            "Err(rustix::io::Errno::LOOP) => { return Err(format!(\"credential {id} must be a regular file\")); }",
            "let meta = file .metadata() .map_err(|e| format!(\"credential {id}: {e}\"))?;",
            "if !meta.file_type().is_file() { return Err(format!(\"credential {id} must be a regular file\")); }",
            "if !matches!(mode, 0o400 | 0o600) {",
            "Ok(Some((path, file)))",
            "let Some((_, mut file)) = open_credential_file(cred_dir, id)? else { return Ok(None); };",
            "let bytes = read_capped(&mut file, &format!(\"credential {id}\"))?;",
            "reader .by_ref() .take(MAX_CREDENTIAL_BYTES as u64 + 1) .read_to_end(&mut bytes)",
        ],
    );
    assert_absent(&config, rel, &["meta.file_type().is_symlink()"]);

    let rel = "crates/spawn-cli/src/backup.rs";
    let backup = read_normalized(root, rel);
    assert_contains(
        &backup,
        rel,
        &[
            "pub(crate) fn parse_pg_url(url: &str) -> Result<PgUrl, String> {",
            ".ok_or_else(|| \"not a postgres:// URL\".to_string())?;",
            "fn private_file(path: &Path, what: &str) -> Result<File, String> {",
            "OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,",
            "ensure_ok(matches!(mode, 0o400 | 0o600), || {",
            "if let Some((_, mut opened)) = crate::config::open_credential_file(cred_dir, CRED_R2)? {",
            "let bytes = crate::config::read_capped(&mut opened, &format!(\"credential {CRED_R2}\"))?;",
            "let bytes = crate::config::read_capped(private_file(&f, \"the R2 environment\")?, &what)?;",
        ],
    );
    assert_absent(&backup, rel, &["format!(\"{url:?}"]);

    let rel = "crates/spawn-cli/src/backup/store.rs";
    let store = read_normalized(root, rel);
    assert_contains(
        &store,
        rel,
        &[
            "fn name_key_of(file: &Path) -> Result<[u8; 32], String> {",
            "let secret = crate::config::read_capped( super::private_file(file, \"the backup key\")?, &format!(\"the backup key {}\", file.display()), )?;",
            "Ok(Sha256::new() .chain_update(b\"spawn store: segment names\\0\") .chain_update(&secret) .finalize() .into())",
        ],
    );
}

fn assert_objectives_backlog_intent_source(root: &Path) {
    let rel = "crates/spawn-cli/src/objectives.rs";
    let objectives = read_normalized(root, rel);
    assert_contains(
        &objectives,
        rel,
        &[
            "if let (Some(feature), Some(intent)) = (task.feature.as_deref(), task.intent.as_ref())",
            "&& let Err(e) = validate_objective_intent(",
            "task.id.cast_signed(),",
            "&s.acceptance,",
            "problems.push(format!(\"{at}: {e}\"));",
            "crate::coord_cli::intent_cmd::validate_intent_spec(intent, acceptance)",
        ],
    );
}

fn sql_body<'a>(schema: &'a str, name: &str) -> &'a str {
    schema
        .split("create or replace function ")
        .skip(1)
        .find_map(|function| {
            function
                .split('(')
                .next()
                .filter(|candidate| *candidate == name)
                .map(|_| function.split("$$;").next().unwrap_or(""))
        })
        .unwrap_or_else(|| panic!("function {name} must exist in SQL"))
}

fn assert_toml_depth_sources(root: &Path) {
    let rel = "crates/spawn-codegraph/src/manifest.rs";
    let manifest = read_normalized(root, rel);
    assert_contains(
        &manifest,
        rel,
        &[
            "const MAX_TOML_DEPTH: usize = 128;",
            "if current.len() + keys.len() > MAX_TOML_DEPTH {",
            "if keys.len() >= MAX_TOML_DEPTH {",
            "if depth > MAX_TOML_DEPTH {",
            "if depth + keys.len() > MAX_TOML_DEPTH {",
            "let val = this.value(depth + keys.len())?;",
            "keys nest past {MAX_TOML_DEPTH} levels",
            "values nest past {MAX_TOML_DEPTH} levels",
            "inline tables nest past {MAX_TOML_DEPTH} levels",
        ],
    );

    let rel = "crates/spawn-cli/src/toml_parser.rs";
    let parser = read_normalized(root, rel);
    assert_contains(
        &parser,
        rel,
        &[
            "const MAX_DEPTH: usize = 64;",
            "if self.depth + segments.len() >= MAX_DEPTH {",
            "if self.depth >= MAX_DEPTH {",
            "maximum nesting depth ({MAX_DEPTH}) exceeded",
        ],
    );
}

fn assert_producer_model_sources(root: &Path) {
    let rel = "crates/spawn-core/src/coord/chain.rs";
    let chain = read_normalized(root, rel);
    assert_eq!(
        chain
            .matches("pub producer_model: Option<Text<200>>,")
            .count(),
        3,
        "AttestationStatement, ReviewAttestationStatement, and ChainLink must carry producer_model"
    );
    assert_contains(
        &chain,
        rel,
        &[
            "pub producer_model: Option<&'a Text<200>>,",
            "producer_model: link.producer_model.as_ref(),",
            "producer_model: input.producer_model,",
            "producer_model: self.link.producer_model.clone(),",
            "fn verify_producer_model(index: usize, link: &ChainLink, violations: &mut Vec<ChainViolation>) {",
            "reason: \"producer_model must be trimmed non-empty printable text\".into(),",
            "reason: \"tightness_checks require a signed producer_model\".into(),",
            "verify_producer_model(index, link, violations);",
            "link.producer_model.as_ref(),",
        ],
    );
    assert_eq!(
        chain
            .matches("producer_model: self.link.producer_model.clone(),")
            .count(),
        2,
        "gate and review attestation labels must both bind producer_model"
    );

    let rel = "crates/spawn-cli/src/integrate.rs";
    let integrate = read_normalized(root, rel);
    assert_contains(
        &integrate,
        rel,
        &[
            "let producer_model = ctx .producer_model .as_deref() .map(|raw| { Text::new(raw).map_err(|e| format!(\"task {task_id} producer model {raw:?}: {e}\")) }) .transpose()?;",
            "producer_model,",
        ],
    );

    let rel = "crates/spawn-cli/src/missions/assignment.rs";
    let assignment = read_normalized(root, rel);
    assert_contains(
        &assignment,
        rel,
        &[
            "let producer_model = ctx .producer_model .as_deref() .map(|raw| Text::new(raw).map_err(|e| format!(\"producer model {raw:?}: {e}\"))) .transpose()?;",
            "producer_model,",
        ],
    );
    assert!(
        assignment.matches("producer_model,").count() >= 2,
        "review attestation must bind producer_model for both gate and review statements"
    );
}

fn assert_glob_dp_sources(root: &Path) {
    let rel = "crates/spawn-core/src/feature_coverage.rs";
    let coverage = read_normalized(root, rel);
    assert_contains(
        &coverage,
        rel,
        &[
            "fn match_segments(pat: &[&str], path: &[&str]) -> bool {",
            "let (mut pi, mut ti) = (0usize, 0usize);",
            "let mut star: Option<(usize, usize)> = None;",
            "if pi < pat.len() && pat[pi] == \"**\" {",
            "star = Some((pi, ti));",
            "} else if let Some((sp, st)) = star {",
            "pi = sp + 1;",
            "ti = st + 1;",
            "star = Some((sp, ti));",
            "while pi < pat.len() && pat[pi] == \"**\" {",
            "pi == pat.len()",
        ],
    );
    assert_absent(
        &coverage,
        rel,
        &[
            "match_segments(&pat[1..], path)",
            "match_segments(pat, &path[1..])",
        ],
    );
}

fn assert_pg_lock_order_sources(root: &Path) {
    let rel = "crates/spawn-postgres/sql/schema.sql";
    let schema = read_normalized(root, rel);
    let l3 = "perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));";
    let master = sql_body(&schema, "spawn_human_master_message");
    let l0 = master
        .find("perform spawn_lock_migrate_shared();")
        .expect("master message locks L0");
    let shard = master
        .find("perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));")
        .expect("master message locks topology shard");
    let master_l3 = master
        .find("perform pg_advisory_xact_lock(1399957401, hashtext(v_session));")
        .expect("master message locks session L3");
    assert!(
        l0 < shard && shard < master_l3,
        "master message order L0 {l0}, shard {shard}, L3 {master_l3}"
    );
    for name in [
        "spawn_node_gw_enroll",
        "spawn_node_gw_beat",
        "spawn_node_gw_result",
        "spawn_node_gw_checkpoint",
        "spawn_node_gw_spec",
        "spawn_node_admin",
        "spawn_node_sweep",
        "spawn_node_auto_undegrade",
        "spawn_remote_job_recover",
        "spawn_remote_job_fault",
        "spawn_node_gw_runtime",
        "spawn_source_moved",
        "spawn_integrator_record",
    ] {
        let body = sql_body(&schema, name);
        let at = body
            .find(l3)
            .unwrap_or_else(|| panic!("{name} must acquire session_control L3"));
        for marker in [
            "for update",
            "for share",
            "pg_advisory_xact_lock(1399957360)",
            "from mission_missions",
        ] {
            if let Some(pos) = body.find(marker) {
                assert!(
                    at < pos,
                    "{name}: L3 ({at}) must precede `{marker}` ({pos})"
                );
            }
        }
    }
    let runtime = sql_body(&schema, "spawn_node_gw_runtime");
    let runtime_l2 = runtime
        .find("pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_mission))")
        .expect("runtime locks mission L2");
    let runtime_l3 = runtime.find(l3).expect("runtime locks session L3");
    assert!(runtime_l2 < runtime_l3, "runtime must order L2 before L3");
    let fault = sql_body(&schema, "spawn_remote_job_fault");
    let fault_l2 = fault
        .find("pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission))")
        .expect("fault locks mission L2");
    let fault_l3 = fault.find(l3).expect("fault locks session L3");
    assert!(fault_l2 < fault_l3, "fault must order L2 before L3");

    let rel = "crates/spawn-postgres/sql/checkpoints.sql";
    let checkpoints = read_normalized(root, rel);
    let checkpoint = sql_body(&checkpoints, "spawn_human_task_checkpoint_action");
    let checkpoint_l3 = checkpoint
        .find(l3)
        .expect("checkpoint locks session_control L3");
    let d6_pos = checkpoint
        .find("pg_advisory_xact_lock(1399957360)")
        .expect("checkpoint locks D6 refs");
    assert!(
        checkpoint_l3 < d6_pos,
        "checkpoint must order L3 before D6 refs"
    );
}

#[test]
fn phase7_intent_spec_net_contract_oracle() {
    let root = repo_root();
    assert_web_auth_contract(&root);
    assert_web_pty_grid_contract(&root);
    assert_web_input_buffering_contract(&root);
    assert_web_feature_url_contract(&root);
    assert_web_automations_contract(&root);
    assert_web_etag_scope_contract(&root);
    assert_verify_and_credential_sources(&root);
    assert_objectives_backlog_intent_source(&root);
    assert_toml_depth_sources(&root);
    assert_producer_model_sources(&root);
    assert_glob_dp_sources(&root);
    assert_pg_lock_order_sources(&root);
}

#[test]
fn audit95_witness_scanner_raw_boundary_attributes_and_ignore_whitespace() {
    for prefix in ["foo_r", "foo_br", "foo_cr"] {
        let src = format!("let s = {prefix}#\"x\"; /* #[test] fn hidden() {{}} */\n");
        assert!(!strip_block_comments(&src).contains("hidden"), "{prefix}");
    }
    let mut fns = BTreeSet::new();
    scan_rust_test_fns(
        "#[cfg( any() )]\n#[test]\nfn spaced_cfg() {}\n#[cfg(\n any()\n)]\n#[test]\nfn multiline_cfg() {}\n#[cfg_attr(feature = \"x\", cfg(any()))]\n#[test]\nfn cfg_attr_any() {}\n# [ignore]\n#[test]\nfn spaced_ignore() {}\n#[test]\nfn visible_test() {}\n",
        &mut fns,
    );
    assert_eq!(fns, BTreeSet::from(["visible_test".to_string()]));
}
#[test]
#[rustfmt::skip]
fn audit95_model_family_aliases_effort_qualifiers_and_clause_cap() {
    use spawn_core::coord::{RepoPath, find_test_env_in_production, same_model_family};
    use std::fmt::Write as _;
    for (a, b) in [("gpt-4o", "chatgpt-4o-latest"), ("gpt-4o", "chatgpt-4o"), ("claude-sonnet-4", "sonnet-4"), ("model-a", "model-a-v2-fast")] { assert!(same_model_family(a, b), "{a} vs {b}"); }
    let (sh, sql) = (RepoPath::new("scripts/x.sh").expect("path"), RepoPath::new("db/q.sql").expect("path"));
    assert_eq!(find_test_env_in_production(&sh, r"x=`echo \` # \``; export SPAWN_GATE_TEST_DB=1").as_deref(), Some("SPAWN_GATE_TEST_DB"));
    assert_eq!(find_test_env_in_production(&sql, "SELECT $$--$$ AS x; SELECT SPAWN_GATE_TEST_DB FROM t;\n").as_deref(), Some("SPAWN_GATE_TEST_DB"));
    assert_eq!(find_test_env_in_production(&sql, "SELECT $tag$--$tag$; SELECT SPAWN_GATE_TEST_DB FROM t;\n").as_deref(), Some("SPAWN_GATE_TEST_DB"));
    let mut dsl = String::from("node root\n  must_hold: g\n");
    for i in 0..256 { let _ = writeln!(dsl, "  must_not: root clause {i}"); }
    dsl.push_str("  positive p1: ok\n  counterexample c1: bad\n");
    for i in 0..1023 { let _ = write!(dsl, "node c{i}\n  must_hold: g\n  inherit root\n  positive p1: ok\n  counterexample c1: bad\n"); }
    assert!(parse_intent_dsl(&dsl).expect_err("clause amplification must be rejected").contains("clause"));
    let must_not: Vec<Text<400>> = (0..17).map(|i| Text::new(format!("n{i}")).expect("clause")).collect();
    let witnesses = NonEmpty::new(vec![Witness::Positive { id: Text::new("p").expect("id"), claim: Text::new("ok").expect("claim"), oracle: None }, Witness::Counterexample { id: Text::new("c").expect("id"), claim: Text::new("bad").expect("claim"), oracle: None }]).expect("witnesses");
    let nodes: Vec<IntentSpec> = (0..1024).map(|i| IntentSpec { id: Text::new(format!("n{i}")).expect("id"), must_hold: NonEmpty::new(vec![Text::new("g").expect("hold")]).expect("holds"), must_not: NonEmpty::new(must_not.clone()).expect("nots"), witnesses: witnesses.clone(), tightness_checks: vec![] }).collect();
    let chain = IntentChain { nodes: NonEmpty::new(nodes).expect("nodes"), edges: vec![] };
    let errs = verify_intent_chain(&chain, false).expect_err("chain clause cap must fail");
    assert!(errs.iter().any(|v| matches!(v, IntentViolation::StructuralLimit { scope, .. } if scope == "clauses")));
}
#[test]
#[rustfmt::skip]
fn audit95_bridge_control_sgr_and_remote_inventory_redaction() {
    use spawn_core::port::AgentStatus;
    use spawn_core::tui::{RawStyledSnapshot, SnapshotObservation, TerminalLiveState, TerminalOrigin, TuiSnapshot};
    use spawn_node_proto::terminal_bridge::{BridgeOscStatus, NodeTerminalSummary, RemoteRawSnapshot};
    let osc = BridgeOscStatus { state: "working".into(), kind: None, progress: None, app: "x\u{1b}]52;c;ZGF0YQ==\u{7}".into(), title: String::new(), msg: String::new() };
    assert!(osc.validate().is_err(), "OSC 52 control in app must fail");
    let summary = NodeTerminalSummary { structured_driver: false, driver_kind: None, local: "t1".into(), name: None, origin: TerminalOrigin::External {}, state: TerminalLiveState::Live { pid: None }, cwd: "/tmp".into(), title: "title".into(), argv: vec![], labels: BTreeMap::new(), cols: 80, rows: 24, agent: Some("claude\u{1b}x".into()), agent_status: AgentStatus::Unknown, agent_phase: None, current_activity: None, screen_preview: None, session: None, telemetry: None, turn: 0, keep: false };
    assert!(summary.validate().is_err(), "ESC in agent must fail");
    let raw = RemoteRawSnapshot { local: "t1".into(), origin: TerminalOrigin::External {}, state: TerminalLiveState::Live { pid: None }, cols: 80, rows: 24, title: None, raw_vt: None, raw_text: None, how: Some("screen\u{7}".into()), complete: true, why: None, osc_status: None, agent: None, agent_status: AgentStatus::Unknown, agent_phase: None, turn: 0, t3_json: None };
    assert!(raw.validate().is_err(), "BEL in how must fail");
    let snap = TuiSnapshot::from_styled_vt(RawStyledSnapshot { address: "t1", cols: 80, rows: 24, live_state: TerminalLiveState::Live { pid: None }, title: Some("t"), raw_vt: "\u{1b}[31\u{7}mA\u{1b}[1;32mB\u{1b}[31\u{9b}mC" }, SnapshotObservation { agent: Some("claude\u{1b}]52;c;x\u{7}".into()), agent_status: AgentStatus::Working, rule: Some("run sk-ant-0123456789abcdef".into()), blocker_visible: false });
    let styled = snap.styled_lines().expect("styled lines");
    assert!(styled.iter().all(|l| !l.contains('\u{7}') && !l.contains('\u{9b}')), "{styled:?}");
    assert!(styled.iter().any(|l| l.contains("\u{1b}[1;32m")), "{styled:?}");
    assert_eq!(snap.agent(), Some("claude"));
    assert!(snap.rule().is_some_and(|r| r.contains("[redacted]") && !r.contains("sk-ant-")));
    let secret = NodeTerminalSummary { structured_driver: false, driver_kind: None, local: "t2".into(), name: None, origin: TerminalOrigin::External {}, state: TerminalLiveState::Live { pid: None }, cwd: "/tmp".into(), title: "title sk-ant-0123456789abcdef".into(), argv: vec![], labels: BTreeMap::new(), cols: 80, rows: 24, agent: Some("claude sk-ant-0123456789abcdef".into()), agent_status: AgentStatus::Working, agent_phase: None, current_activity: Some("act sk-ant-0123456789abcdef".into()), screen_preview: Some(vec!["screen sk-ant-0123456789abcdef".into()]), session: None, telemetry: None, turn: 0, keep: false };
    assert!(secret.validate().is_ok());
    let encoded = serde_json::to_string(&secret.to_discovered("n1")).expect("json");
    assert!(!encoded.contains("sk-ant-") && encoded.contains("[redacted]"), "{encoded}");
}
