//! Phase-3 executable `.intent` spec-net oracle tests for production invariants:
//! gateway-rate-limit-and-cas-quota, serve-auth-and-attach-isolation, and
//! objective-frontier-and-budget.
//!
//! Every rule is paired with positive and adversarial witnesses anchored to real
//! Rust tests; spec mutations prove the compiler rejects unanchored, duplicated,
//! overlapping, self-reviewed, and unclosed specs.

#[path = "common/intent_spec_net.rs"]
mod intent_spec_net;

use intent_spec_net::{RuleMap, SpecSource, assert_phase_mutations, verify_phase_specs};
use spawn_core::coord::{delivery_conservation_metrics, same_model_family};

const SPECS: [SpecSource; 3] = [
    SpecSource {
        label: "spec/intent/gateway-rate-limit-and-cas-quota.intent",
        node: "gateway-rate-limit-and-cas-quota",
        source: include_str!("../../../spec/intent/gateway-rate-limit-and-cas-quota.intent"),
    },
    SpecSource {
        label: "spec/intent/serve-auth-and-attach-isolation.intent",
        node: "serve-auth-and-attach-isolation",
        source: include_str!("../../../spec/intent/serve-auth-and-attach-isolation.intent"),
    },
    SpecSource {
        label: "spec/intent/objective-frontier-and-budget.intent",
        node: "objective-frontier-and-budget",
        source: include_str!("../../../spec/intent/objective-frontier-and-budget.intent"),
    },
];

const GATEWAY_RULES: &[RuleMap] = &[
    RuleMap {
        rule: "Pre-auth rate limits debit only the source address so unauthenticated or invalid-signature requests never debit a victim node bucket",
        positive: &["p_pre_auth_source_limit", "p_limiter_buckets"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Post-auth node rate limits apply only after signature verification and isolate distinct node buckets",
        positive: &["p_limiter_buckets", "p_pre_auth_source_limit"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Snapshot encoding and decoding reject duplicate or excess parent digests before any lineage or ancestor read",
        positive: &["p_snapshot_parent_bounds", "p_checkpoint_bad_lineage"],
        counterexample: &[],
    },
    RuleMap {
        rule: "CAS checkpoint parent_snapshot must decode as a valid snapshot or commit envelope so blobs and trees never poison GC roots",
        positive: &["p_checkpoint_blob_parent", "p_checkpoint_bad_lineage"],
        counterexample: &[],
    },
    RuleMap {
        rule: "batch-put pre-validates framing, digests, and ChunkIndex chunks before writing any entry or reserving upload slots",
        positive: &["p_batch_prevalidate", "p_scb1_pre_auth"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Mid-batch failure commits accounting only for already-written digests and never leaves uncharged stored objects",
        positive: &["p_batch_accounting"],
        counterexample: &[],
    },
    RuleMap {
        rule: "cas/have deduplicates digest probes while preserving request ordering and duplicate results in the response",
        positive: &["p_have_dedupe", "p_have_probe_once"],
        counterexample: &[],
    },
    RuleMap {
        rule: "TreeWalker memoizes shared chunked blob expansion once while keeping the exact authorized graph",
        positive: &["p_tree_walker_memo"],
        counterexample: &[],
    },
    RuleMap {
        rule: "CAS staging caps reject oversized batches without mutation and SCB1 batch endpoints enforce pre-auth framing bounds",
        positive: &["p_scb1_pre_auth", "p_batch_accounting"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Fenced CAS checkpoints reject stale lease epochs and cross-job CAS reads stay isolated",
        positive: &["p_cas_fence", "p_batch_accounting"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Debit a victim node rate bucket from an unauthenticated or spoofed node_id request before signature verification",
        positive: &[],
        counterexample: &["c_spoof_bucket_drain"],
    },
    RuleMap {
        rule: "Accept duplicate, oversized, blob, or tree parent references that poison checkpoint lineage or GC roots",
        positive: &[],
        counterexample: &[
            "c_duplicate_parents",
            "c_blob_parent_snapshot",
            "c_malformed_lineage",
        ],
    },
    RuleMap {
        rule: "Write or leave uncharged CAS objects after batch-put prevalidation or mid-batch failure",
        positive: &[],
        counterexample: &["c_batch_prevalidate_mutation", "c_staging_overcap"],
    },
    RuleMap {
        rule: "Issue duplicate cas/have probes or re-expand a shared chunked blob into a divergent graph",
        positive: &[],
        counterexample: &["c_have_duplicate_probes", "c_tree_walker_reexpand"],
    },
    RuleMap {
        rule: "Accept stale lease epochs, malformed SCB1 frames, or over-cap batches on CAS sync routes",
        positive: &[],
        counterexample: &[
            "c_stale_epoch_checkpoint",
            "c_scb1_bad_frame",
            "c_staging_overcap",
        ],
    },
];

const SERVE_RULES: &[RuleMap] = &[
    RuleMap {
        rule: "Unauthorized, expired, tampered, or cross-origin requests fail closed before any write or side effect",
        positive: &[
            "p_auth_fail_closed",
            "p_write_guards",
            "p_viewer_token_verify",
            "p_device_principal_deadlines",
            "p_viewer_rbac",
            "p_ticket_replay_race",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Viewer tokens are read-only and cannot escalate to interactive PTY input or mutation endpoints",
        positive: &[
            "p_viewer_token_mint",
            "p_viewer_token_verify",
            "p_viewer_rbac",
            "p_ticket_authz_assistant",
            "p_viewer_token_cli",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Attach tickets are terminal-bound, single-use under concurrent redemption, and bounded by capacity and expiry",
        positive: &[
            "p_ticket_map",
            "p_ticket_replay_race",
            "p_attach_protocol",
            "p_ws_decoder",
            "p_ticket_wire_guards",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Observe-mode attach rejects client input and never relays input frames while interactive sessions relay input, resize, and close",
        positive: &[
            "p_observe_rejects_input",
            "p_attach_protocol",
            "p_gateway_bridge_scope",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Two-screen #/agents keeps Screen 1 semantic swarm status separate from the standalone Screen 2 terminal surface",
        positive: &[
            "p_structured_queue_no_screen",
            "p_agent_queue_guard",
            "p_agent_http_rbac",
            "p_gateway_bridge_scope",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Read-only settings and subscriptions surfaces expose zero write mutations and leak no credentials",
        positive: &[
            "p_subscriptions_read_only",
            "p_subscriptions_no_cred",
            "p_mask_account",
            "p_extra_quotas_surface",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Device cookies bind origin, CSRF, and revocation boundaries with strict same-origin checks",
        positive: &["p_device_auth_origin", "p_device_cookie_bind"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Master and agent queue writes enforce principal, target-session, and replay guards while viewer requests are refused",
        positive: &[
            "p_agent_queue_guard",
            "p_agent_http_rbac",
            "p_human_input_idempotent",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Allow unauthorized, expired, or cross-origin requests to mutate state or escalate a viewer token to interactive input",
        positive: &[],
        counterexample: &[
            "c_unauth_mutation",
            "c_expired_token",
            "c_origin_guard",
            "c_viewer_escalation",
            "c_cookie_csrf_revoke",
            "c_queue_guard_refusal",
        ],
    },
    RuleMap {
        rule: "Accept a replayed, cross-terminal, or expired attach ticket or relay observe-mode input to a PTY",
        positive: &[],
        counterexample: &[
            "c_ticket_replay",
            "c_ticket_capacity_expiry",
            "c_observe_input_relay",
        ],
    },
    RuleMap {
        rule: "Expose write mutation routes, raw credentials, or mixed terminal UI on read-only settings and agents surfaces",
        positive: &[],
        counterexample: &[
            "c_settings_write_route",
            "c_credential_leak",
            "c_queue_raw_screen",
        ],
    },
];

const FRONTIER_RULES: &[RuleMap] = &[
    RuleMap {
        rule: "Frontier planning dispatches at most one planner task per source with exclusive leases and halts deferred or paused missions",
        positive: &[
            "p_frontier_dispatch_guards",
            "p_stuck_planner_guard",
            "p_selection_limits",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Stuck planner alerts open once per head, clear on gate checks, pause, close, or head move, and refire only on a new head",
        positive: &["p_frontier_alert_cycle"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Repair planning names broken objectives whose check the gate lacks and yields their tasks until the gate check exists",
        positive: &[
            "p_repair_verifier",
            "p_gate_gap_yields",
            "p_backlog_problems",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Frontier snapshots stay within the snapshot cap, respect ordering and root intent bounds, and render conservation drift without double-counting",
        positive: &["p_snapshot_ordering", "p_snapshot_drift_cap"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Delivery outcome conservation counts unclassified events as the max of cohort and activity window so overlapping windows never double-count",
        positive: &[
            "p_delivery_six_axes",
            "p_delivery_activity_window",
            "p_delivery_axes_quality",
            "p_scorecard_delivery_cli",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Scorecard delivery reports truthful window modes and conserves failure, actor, compute, and quality axes",
        positive: &[
            "p_delivery_axes_quality",
            "p_delivery_actors",
            "p_delivery_compute_axis",
            "p_delivery_quality_routing",
            "p_delivery_keeps_quality",
            "p_scorecard_delivery_cli",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Cross-model sign-off requires a distinct model family and a reviewer outside the producer family before tightness is accepted",
        positive: &["p_model_family_review"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Atomic budget reservations and daily caps fail closed so concurrent spend never oversubscribes or silently overruns",
        positive: &[
            "p_budget_reserve_concurrency",
            "p_budget_daily_cap",
            "p_budget_grant_once",
            "p_budget_outbound_replay",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Over-budget outcomes are recorded as explicit over_budget task failures that close or continue by attempt policy rather than silently succeeding",
        positive: &["p_over_budget_accounting", "p_attempts_over_budget"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Delivery conservation drift flows back into frontier snapshots and the built-in delivery-conservation intent evaluates zero-tolerance metrics",
        positive: &["p_snapshot_drift_cap", "p_delivery_six_axes"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Dispatch duplicate planner tasks or alerts for one source or head, or bypass paused, halted, in-flight, or missing gate-check guards",
        positive: &[],
        counterexample: &[
            "c_planner_duplicate_dispatch",
            "c_planner_missing_gate_check",
            "c_gate_gap_task_unheld",
            "c_stuck_alert_refire",
        ],
    },
    RuleMap {
        rule: "Double-count overlapping cohort and activity unclassified events or report unclassified delivery drift as clean",
        positive: &[],
        counterexample: &[
            "c_unclassified_double_count",
            "c_unclassified_overlap_metrics",
        ],
    },
    RuleMap {
        rule: "Accept self-reviewed or same-family sign-off or admit work that exceeds an atomic budget cap or daily spend limit",
        positive: &[],
        counterexample: &[
            "c_same_family_signoff",
            "c_budget_oversubscribe",
            "c_daily_cap_overrun",
            "c_budget_replay_overrun",
        ],
    },
    RuleMap {
        rule: "Misreport delivery axes, actor attribution, or quality routing, or silently retire over-budget work",
        positive: &[],
        counterexample: &[
            "c_delivery_axis_double_count",
            "c_delivery_quality_misroute",
            "c_over_budget_silent",
        ],
    },
];

fn rule_maps(label: &str) -> &'static [RuleMap] {
    match label {
        "spec/intent/gateway-rate-limit-and-cas-quota.intent" => GATEWAY_RULES,
        "spec/intent/serve-auth-and-attach-isolation.intent" => SERVE_RULES,
        "spec/intent/objective-frontier-and-budget.intent" => FRONTIER_RULES,
        other => panic!("unexpected spec {other}"),
    }
}

#[test]
fn phase3_specs_verify_strictly_and_anchor_every_rule() {
    verify_phase_specs(&SPECS, rule_maps, false);
}

#[test]
fn phase3_specs_reject_adversarial_mutations_for_every_witness() {
    assert_phase_mutations(&SPECS);
}

#[test]
fn model_family_and_unclassified_max_traces() {
    assert!(same_model_family("claude-opus-4", "claude-sonnet-4"));
    assert!(!same_model_family("claude-opus-4", "gpt-5"));
    assert!(same_model_family("model-a", "model-a-v2"));
    assert!(!same_model_family("model-a", "model-b"));
    assert!(!same_model_family("", "model-a"));

    let overlap = serde_json::json!({
        "overall": { "events": { "unclassified": { "task.x": 3 } } },
        "activity_window": { "events": { "unclassified": { "task.x": 3 } } }
    });
    assert_eq!(
        delivery_conservation_metrics(&overlap)
            .get("unclassified_events")
            .copied(),
        Some(3)
    );
    let activity_only = serde_json::json!({
        "overall": { "events": { "unclassified": {} } },
        "activity_window": { "events": { "unclassified": { "task.y": 2 } } }
    });
    assert_eq!(
        delivery_conservation_metrics(&activity_only)
            .get("unclassified_events")
            .copied(),
        Some(2)
    );
    let cohort_only = serde_json::json!({
        "overall": { "events": { "unclassified": { "task.z": 5 } } },
        "activity_window": { "events": { "unclassified": { "task.y": 1 } } }
    });
    assert_eq!(
        delivery_conservation_metrics(&cohort_only)
            .get("unclassified_events")
            .copied(),
        Some(5)
    );
}
