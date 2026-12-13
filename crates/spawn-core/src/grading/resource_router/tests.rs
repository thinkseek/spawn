//! Unit tests and shared fixtures for deterministic resource routing (#737).

use super::super::{FrictionBucket, GradedPreset, PresetState, SkillGrade, TaskDifficulty};
use super::*;
use crate::event::ModelProfile;

pub(crate) const NOW_MS: i64 = 1_700_000_000_000;

pub(crate) fn preset(
    id: &str,
    engine: &str,
    model: &str,
    grade: SkillGrade,
    cost_rank: u32,
) -> GradedPreset {
    GradedPreset {
        preset_id: id.to_string(),
        engine_label: engine.to_string(),
        model_label: model.to_string(),
        model_profile: ModelProfile::Default,
        execution_profile: None,
        cost_rank,
        state: PresetState::Active,
        onboarded_grade: Some(grade),
        calibrated_grade: Some(grade),
        locked_grade: None,
        window_start_ms: 0,
        created_at_ms: 0,
        updated_at_ms: 0,
        last_event: 1,
        cooling_until_ms: None,
    }
}

pub(crate) fn node(name: &str, free_slots: u64, queue_wait_secs: u64) -> NodeResourceSnapshot {
    NodeResourceSnapshot {
        node_id: format!("node-{name}"),
        node_name: name.to_string(),
        health: NodeHealthState::Ready {},
        isolation: NodeIsolation::Namespace {},
        supported_engines: vec!["claude".to_string(), "agy".to_string(), "codex".to_string()],
        labels: vec!["linux".to_string(), "x86_64".to_string()],
        capacity_slots: 4,
        free_slots,
        active_queue_depth: u64::from(free_slots == 0),
        estimated_queue_wait_secs: queue_wait_secs,
        load1_milli: if free_slots == 0 { 8_000 } else { 500 },
        mem_available_mb: 32_768,
        warm_base: WarmBaseState::Warm {},
    }
}

pub(crate) fn stats(
    judged: u32,
    first_pass: u32,
    rework_rounds: u64,
    exec_secs: u64,
    rework_secs: u64,
) -> PeerTaskStats {
    PeerTaskStats {
        judged_samples: judged,
        first_pass_samples: first_pass,
        infra_fault_samples: 0,
        total_rework_rounds: rework_rounds,
        avg_queue_secs: 5,
        avg_prep_secs: 20,
        avg_exec_secs: exec_secs,
        avg_verify_secs: 30,
        avg_rework_secs_when_reworked: rework_secs,
    }
}

pub(crate) fn candidate(
    id: &str,
    preset: GradedPreset,
    billing: BillingSpec,
    node: NodeResourceSnapshot,
    peer_evidence: PeerTaskStats,
) -> ResourceCandidate {
    ResourceCandidate {
        candidate_id: id.to_string(),
        preset,
        permission: PermissionState::Authorized {},
        capabilities: ModelCapabilities {
            tags: vec!["tool_use".to_string(), "reasoning".to_string()],
            max_context_tokens: 200_000,
        },
        allowed_data_scopes: vec![DataScope::Public, DataScope::Internal],
        billing,
        node,
        peer_evidence,
    }
}

fn paid_candidate(id: &str, preset_id: &str, model: &str, cash: Option<u64>) -> ResourceCandidate {
    candidate(
        id,
        preset(preset_id, "claude", model, SkillGrade::L2, 10),
        BillingSpec::PayPerUse {
            per_pass_cash_micro_usd: cash,
        },
        node("n1", 2, 0),
        stats(10, 9, 1, 100, 80),
    )
}

fn rejected_fixture_set() -> Vec<ResourceCandidate> {
    let mut cooling = paid_candidate("c-cooling", "p-cool", "claude-opus", Some(50_000));
    cooling.preset.cooling_until_ms = Some(NOW_MS + 60_000);

    let mut denied = paid_candidate("c-denied", "p-denied", "claude-opus", Some(100_000));
    denied.permission = PermissionState::Denied {
        reason: "project revoked".to_string(),
    };

    let mut no_cap = paid_candidate("c-nocap", "p-nocap", "gemini-4", Some(100_000));
    no_cap.capabilities.tags = vec!["tool_use".to_string()];
    no_cap.capabilities.max_context_tokens = 32_000;

    let mut bad_scope = paid_candidate("c-scope", "p-scope", "claude-sonnet", Some(100_000));
    bad_scope.allowed_data_scopes = vec![DataScope::Public];

    let over_budget = paid_candidate("c-budget", "p-budget", "claude-fable", Some(500_000));
    let unpriced = paid_candidate("c-unpriced", "p-unpriced", "mystery", None);

    let mut bad_node = paid_candidate("c-node", "p-node", "claude-sonnet", Some(100_000));
    bad_node.node = node("n-bad", 0, 900);
    bad_node.node.health = NodeHealthState::Drained {};
    bad_node.node.mem_available_mb = 512;
    bad_node.node.isolation = NodeIsolation::Unisolated {};

    let shared_a = candidate(
        "c-shared-a",
        preset("p-sub-a", "claude", "claude-sonnet", SkillGrade::L2, 10),
        BillingSpec::Subscription {
            pool_id: "pool-shared".to_string(),
            unit_cost_units: 10,
            base_opportunity_micro_usd: 50_000,
        },
        node("n1", 2, 0),
        stats(10, 9, 1, 100, 80),
    );
    let shared_b = candidate(
        "c-shared-b",
        preset("p-sub-b", "claude", "claude-opus", SkillGrade::L2, 15),
        BillingSpec::Subscription {
            pool_id: "pool-shared".to_string(),
            unit_cost_units: 10,
            base_opportunity_micro_usd: 60_000,
        },
        node("n1", 2, 0),
        stats(10, 9, 1, 100, 80),
    );
    vec![
        denied,
        no_cap,
        bad_scope,
        over_budget,
        unpriced,
        bad_node,
        shared_a,
        shared_b,
        cooling,
    ]
}

#[test]
fn hard_filters_reject_permissions_locks_capabilities_scope_budget_node_and_shared_quota() {
    let pools = vec![SharedQuotaPool {
        pool_id: "pool-shared".to_string(),
        snapshot: QuotaSnapshotInput::Observed {
            remaining_units: 15,
            total_units: 100,
            reserved_units: 10,
            observed_at_ms: NOW_MS - 30_000,
            resets_at_ms: Some(NOW_MS + 3_600_000),
        },
        cooling_until_ms: None,
    }];
    let req = ResourceRoutingRequest {
        difficulty: TaskDifficulty::L2,
        required_capabilities: vec!["tool_use".to_string(), "reasoning".to_string()],
        min_context_tokens: 128_000,
        data_scope: DataScope::Internal,
        budget: BudgetConstraint {
            paid_mode: PaidMode::AllowPaidUpToCap {},
            max_incremental_cash_micro_usd: Some(250_000),
        },
        min_node_mem_mb: 4_096,
        sandbox: SandboxRequirement::UnattendedNamespace {},
        ..ResourceRoutingRequest::default()
    };

    let all = rejected_fixture_set();
    let decision = select_resource(&req, &all, &pools, NOW_MS);
    assert!(decision.selected.is_none());
    assert!(decision.zero_candidate_reason.is_some());
    assert_eq!(decision.rejected.len(), all.len());

    let has_code = |cid: &str, pred: fn(&FilterReason) -> bool| {
        decision
            .rejected
            .iter()
            .find(|r| r.candidate_id == cid)
            .unwrap()
            .reasons
            .iter()
            .any(pred)
    };
    assert!(has_code("c-denied", |r| matches!(
        r,
        FilterReason::PermissionDenied { .. }
    )));
    assert!(has_code("c-nocap", |r| matches!(
        r,
        FilterReason::MissingCapability { .. }
    )));
    assert!(has_code("c-scope", |r| matches!(
        r,
        FilterReason::DataScopeDisallowed { .. }
    )));
    assert!(has_code("c-budget", |r| matches!(
        r,
        FilterReason::OverBudget { .. }
    )));
    assert!(has_code("c-unpriced", |r| matches!(
        r,
        FilterReason::UnpricedPaidBlocked {}
    )));
    assert!(has_code("c-node", |r| matches!(
        r,
        FilterReason::NodeUnavailable { .. }
    )));
    assert!(has_code("c-shared-a", |r| matches!(
        r,
        FilterReason::QuotaPoolExhausted { .. }
    )));
    assert!(has_code("c-shared-b", |r| matches!(
        r,
        FilterReason::QuotaPoolExhausted { .. }
    )));
    assert!(has_code("c-cooling", |r| matches!(
        r,
        FilterReason::PresetCooling { .. }
    )));

    let locked_req = ResourceRoutingRequest {
        lock: Some(ResourceLock::Preset {
            preset_id: "only-this".to_string(),
        }),
        ..ResourceRoutingRequest::default()
    };
    let ok_cand = paid_candidate("c-other", "p-other", "claude-sonnet", Some(50_000));
    let lock_decision = select_resource(&locked_req, &[ok_cand], &[], NOW_MS);
    assert!(lock_decision.selected.is_none());
    assert!(matches!(
        lock_decision.rejected[0].reasons[0],
        FilterReason::LockedMismatch { .. }
    ));
}

#[test]
fn stale_quota_is_marked_unknown_and_never_assumed_full() {
    let stale_pool = SharedQuotaPool {
        pool_id: "pool-stale".to_string(),
        snapshot: QuotaSnapshotInput::Observed {
            remaining_units: 1_000,
            total_units: 1_000,
            reserved_units: 0,
            observed_at_ms: NOW_MS - 1_200_000,
            resets_at_ms: Some(NOW_MS + 600_000),
        },
        cooling_until_ms: None,
    };
    assert_eq!(
        stale_pool.resolve(NOW_MS, 300),
        QuotaFreshness::Unknown {
            stale_age_secs: Some(1_200)
        }
    );

    let fresh_pool = SharedQuotaPool {
        pool_id: "pool-fresh".to_string(),
        snapshot: QuotaSnapshotInput::Observed {
            remaining_units: 600,
            total_units: 1_000,
            reserved_units: 0,
            observed_at_ms: NOW_MS - 30_000,
            resets_at_ms: Some(NOW_MS + 86_400_000),
        },
        cooling_until_ms: None,
    };
    let c_stale = candidate(
        "c-stale",
        preset("p-stale", "agy", "gemini-4", SkillGrade::L2, 10),
        BillingSpec::Subscription {
            pool_id: "pool-stale".to_string(),
            unit_cost_units: 1,
            base_opportunity_micro_usd: 100_000,
        },
        node("n1", 4, 0),
        stats(10, 9, 1, 120, 60),
    );
    let c_fresh = candidate(
        "c-fresh",
        preset("p-fresh", "agy", "gemini-4", SkillGrade::L2, 10),
        BillingSpec::Subscription {
            pool_id: "pool-fresh".to_string(),
            unit_cost_units: 1,
            base_opportunity_micro_usd: 100_000,
        },
        node("n1", 4, 0),
        stats(10, 9, 1, 120, 60),
    );
    let req = ResourceRoutingRequest {
        policy: RoutingPolicy::SubscriptionFirst,
        quota_ttl_secs: 300,
        ..ResourceRoutingRequest::default()
    };
    let decision = select_resource(&req, &[c_stale, c_fresh], &[stale_pool, fresh_pool], NOW_MS);
    assert_eq!(decision.selected.unwrap().summary.candidate_id, "c-fresh");
    assert!(matches!(
        decision.alternatives[0].summary.quota,
        QuotaFreshness::Unknown { .. }
    ));
    assert!(
        decision.alternatives[0]
            .not_chosen_reason
            .contains("unknown/stale")
    );
}

#[test]
fn infra_faults_never_penalize_model_quality() {
    let base_obs = vec![
        PeerTaskObservation {
            preset_id: "p1".to_string(),
            difficulty: TaskDifficulty::L2,
            outcome: PeerOutcome::FirstPass {},
            queue_secs: 10,
            prep_secs: 20,
            exec_secs: 100,
            verify_secs: 30,
        };
        8
    ];
    let mut with_infra = base_obs.clone();
    for _ in 0..12 {
        with_infra.push(PeerTaskObservation {
            preset_id: "p1".to_string(),
            difficulty: TaskDifficulty::L2,
            outcome: PeerOutcome::InfraFault {
                bucket: FrictionBucket::ControllerHostFault {},
            },
            queue_secs: 600,
            prep_secs: 200,
            exec_secs: 900,
            verify_secs: 0,
        });
    }
    let clean = aggregate_peer_evidence(&base_obs);
    let noisy = aggregate_peer_evidence(&with_infra);
    let key = ("p1".to_string(), TaskDifficulty::L2);
    assert_eq!(clean[&key].first_pass_bps(), Some(10_000));
    assert_eq!(noisy[&key].first_pass_bps(), Some(10_000));
    assert_eq!(noisy[&key].judged_samples, 8);
    assert_eq!(noisy[&key].infra_fault_samples, 12);
    assert_eq!(noisy[&key].avg_exec_secs, clean[&key].avg_exec_secs);
}

fn policy_fixture_set() -> (Vec<ResourceCandidate>, Vec<SharedQuotaPool>) {
    let pools = vec![
        SharedQuotaPool {
            pool_id: "pool-near-reset".to_string(),
            snapshot: QuotaSnapshotInput::Observed {
                remaining_units: 80,
                total_units: 100,
                reserved_units: 0,
                observed_at_ms: NOW_MS - 10_000,
                resets_at_ms: Some(NOW_MS + 1_800_000),
            },
            cooling_until_ms: None,
        },
        SharedQuotaPool {
            pool_id: "pool-far-reset".to_string(),
            snapshot: QuotaSnapshotInput::Observed {
                remaining_units: 80,
                total_units: 100,
                reserved_units: 0,
                observed_at_ms: NOW_MS - 10_000,
                resets_at_ms: Some(NOW_MS + 172_800_000),
            },
            cooling_until_ms: None,
        },
    ];
    let all = vec![
        candidate(
            "cheap-rework@n-idle",
            preset("cheap-rework", "agy", "flash-cheap", SkillGrade::L2, 5),
            BillingSpec::PayPerUse {
                per_pass_cash_micro_usd: Some(50_000),
            },
            node("n-idle", 4, 0),
            stats(10, 3, 25, 110, 360),
        ),
        candidate(
            "quality-paid@n-idle",
            preset(
                "quality-paid",
                "claude",
                "claude-fable-5-2",
                SkillGrade::L3,
                30,
            ),
            BillingSpec::PayPerUse {
                per_pass_cash_micro_usd: Some(300_000),
            },
            node("n-idle", 4, 0),
            stats(20, 19, 1, 220, 120),
        ),
        candidate(
            "sub-near@n-idle",
            preset("sub-near", "agy", "gemini-4-neon", SkillGrade::L2, 20),
            BillingSpec::Subscription {
                pool_id: "pool-near-reset".to_string(),
                unit_cost_units: 5,
                base_opportunity_micro_usd: 150_000,
            },
            node("n-idle", 4, 0),
            stats(20, 18, 2, 130, 100),
        ),
        candidate(
            "sub-far@n-busy",
            preset("sub-far", "agy", "gemini-4-neon", SkillGrade::L2, 20),
            BillingSpec::Subscription {
                pool_id: "pool-far-reset".to_string(),
                unit_cost_units: 5,
                base_opportunity_micro_usd: 150_000,
            },
            node("n-busy", 0, 420),
            stats(20, 18, 2, 130, 100),
        ),
        candidate(
            "speed-fast@n-idle",
            preset("speed-fast", "codex", "gpt-fast", SkillGrade::L2, 15),
            BillingSpec::PayPerUse {
                per_pass_cash_micro_usd: Some(250_000),
            },
            node("n-idle", 4, 0),
            stats(20, 17, 3, 45, 40),
        ),
    ];
    (all, pools)
}

#[test]
fn four_policies_are_reproducible_and_cover_cheap_rework_near_reset_and_busy_node() {
    let (all, pools) = policy_fixture_set();
    for (policy, expected_winner) in [
        (RoutingPolicy::Auto, "sub-near@n-idle"),
        (RoutingPolicy::SubscriptionFirst, "sub-near@n-idle"),
        (RoutingPolicy::QualityFirst, "quality-paid@n-idle"),
        (RoutingPolicy::SpeedFirst, "speed-fast@n-idle"),
    ] {
        let req = ResourceRoutingRequest {
            policy,
            ..ResourceRoutingRequest::default()
        };
        let first = select_resource(&req, &all, &pools, NOW_MS);
        let second = select_resource(&req, &all, &pools, NOW_MS);
        assert_eq!(first, second, "policy {policy} must be deterministic");
        let selected = first.selected.expect("eligible winner");
        assert_eq!(
            selected.summary.candidate_id, expected_winner,
            "policy {policy}"
        );
        assert!(!selected.reasons.is_empty());
        assert_eq!(first.alternatives.len(), all.len() - 1);
        assert_ne!(selected.summary.candidate_id, "cheap-rework@n-idle");
    }

    let sub = select_resource(
        &ResourceRoutingRequest {
            policy: RoutingPolicy::SubscriptionFirst,
            ..ResourceRoutingRequest::default()
        },
        &all,
        &pools,
        NOW_MS,
    );
    let winner = sub.selected.unwrap();
    assert_eq!(winner.summary.estimate.cost.incremental_cash_micro_usd, 0);
    assert!(
        winner
            .summary
            .estimate
            .cost
            .subscription_opportunity_micro_usd
            > 0
    );
    let busy_alt = sub
        .alternatives
        .iter()
        .find(|a| a.summary.candidate_id == "sub-far@n-busy")
        .unwrap();
    assert!(
        busy_alt
            .summary
            .estimate
            .cost
            .subscription_opportunity_micro_usd
            > winner
                .summary
                .estimate
                .cost
                .subscription_opportunity_micro_usd
    );
    assert!(busy_alt.summary.estimate.time.queue_secs >= 420);
}

#[test]
fn cold_start_falls_back_to_trusted_grading() {
    let mut demoted = preset("p-demoted", "agy", "m1", SkillGrade::L2, 5);
    demoted.state = PresetState::Demoted;
    let all = vec![
        candidate(
            "c-demoted",
            demoted,
            BillingSpec::PayPerUse {
                per_pass_cash_micro_usd: Some(50_000),
            },
            node("n1", 4, 0),
            stats(2, 2, 0, 100, 0),
        ),
        candidate(
            "c-active-cheap",
            preset("p-active-cheap", "agy", "m2", SkillGrade::L2, 10),
            BillingSpec::PayPerUse {
                per_pass_cash_micro_usd: Some(100_000),
            },
            node("n1", 4, 0),
            stats(1, 0, 1, 100, 100),
        ),
        candidate(
            "c-active-l3",
            preset("p-active-l3", "claude", "m3", SkillGrade::L3, 30),
            BillingSpec::PayPerUse {
                per_pass_cash_micro_usd: Some(300_000),
            },
            node("n1", 4, 0),
            PeerTaskStats::default(),
        ),
    ];

    let auto_dec = select_resource(&ResourceRoutingRequest::default(), &all, &[], NOW_MS);
    assert!(matches!(
        auto_dec.evidence_mode,
        EvidenceMode::TrustedGradingFallback {
            min_samples: 5,
            max_observed_samples: 2
        }
    ));
    assert_eq!(
        auto_dec.selected.unwrap().summary.preset_id,
        "p-active-cheap"
    );

    let qual_dec = select_resource(
        &ResourceRoutingRequest {
            policy: RoutingPolicy::QualityFirst,
            ..ResourceRoutingRequest::default()
        },
        &all,
        &[],
        NOW_MS,
    );
    assert_eq!(qual_dec.selected.unwrap().summary.preset_id, "p-active-l3");
}
