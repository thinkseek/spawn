use super::*;
use crate::grading::{ModelProfile, PresetState};

fn sample_preset(id: &str, engine: &str, model: &str, grade: SkillGrade) -> GradedPreset {
    GradedPreset {
        preset_id: id.into(),
        engine_label: engine.into(),
        model_label: model.into(),
        model_profile: ModelProfile::Default,
        execution_profile: None,
        cost_rank: 10,
        state: PresetState::Active,
        onboarded_grade: Some(grade),
        calibrated_grade: Some(grade),
        locked_grade: Some(grade),
        window_start_ms: 0,
        cooling_until_ms: None,
        created_at_ms: 0,
        updated_at_ms: 0,
        last_event: 1,
        async_only: false,
    }
}

fn sample_candidate(preset: GradedPreset, node_name: &str, models: Vec<&str>) -> ResourceCandidate {
    let engine = preset.driver_id().driver.to_string();
    let mut engine_models = BTreeMap::new();
    if !models.is_empty() {
        engine_models.insert(
            engine.clone(),
            models.into_iter().map(str::to_string).collect(),
        );
    }
    ResourceCandidate {
        candidate_id: format!("{}@{node_name}", preset.preset_id),
        preset,
        permission: PermissionState::Authorized {},
        capabilities: ModelCapabilities {
            tags: vec!["tool_use".into()],
            max_context_tokens: 200_000,
        },
        allowed_data_scopes: vec![DataScope::Public, DataScope::Internal],
        billing: BillingSpec::PayPerUse {
            per_pass_cash_micro_usd: Some(50_000),
        },
        node: NodeResourceSnapshot {
            node_id: node_name.into(),
            node_name: node_name.into(),
            health: NodeHealthState::Ready {},
            isolation: NodeIsolation::Namespace {},
            supported_engines: vec![engine],
            engine_models,
            labels: Vec::new(),
            capacity_slots: 8,
            free_slots: 8,
            active_queue_depth: 0,
            estimated_queue_wait_secs: 0,
            load1_milli: 0,
            mem_available_mb: 65_536,
            warm_base: WarmBaseState::Warm {},
        },
        peer_evidence: PeerTaskStats::default(),
    }
}

#[test]
fn engine_models_allowlist_routes_only_to_authorized_compute_nodes() {
    let helium = sample_preset("agy-l1-helium", "agy", "gemini-helium-high", SkillGrade::L1);
    let kimi = sample_preset("n199-l2-kimi", "agy", "ark/kimi-k3.1-pro", SkillGrade::L2);
    let candidates = vec![
        sample_candidate(helium.clone(), "n199", vec!["ark/kimi-k3.1-pro"]),
        sample_candidate(helium, "n252", vec!["gemini-helium-high"]),
        sample_candidate(kimi, "n199", vec!["ark/kimi-k3.1-pro"]),
    ];
    let req = ResourceRoutingRequest {
        difficulty: TaskDifficulty::L1,
        policy: RoutingPolicy::Auto,
        ..ResourceRoutingRequest::default()
    };
    let decision = select_resource(&req, &candidates, &[], 1_000);
    let selected = decision.selected.expect("helium@n252 should be selected");
    assert_eq!(selected.summary.candidate_id, "agy-l1-helium@n252");
    let rejected = decision
        .rejected
        .iter()
        .find(|r| r.candidate_id == "agy-l1-helium@n199")
        .expect("helium@n199 must be rejected");
    assert!(
        rejected
            .summary
            .contains("does not serve agy model gemini-helium-high")
    );
    assert!(rejected.reasons.iter().any(|r| matches!(
        r,
        FilterReason::NodeUnavailable {
            reason: NodeBlockReason::ModelUnsupported { engine, model }
        } if engine == "agy" && model == "gemini-helium-high"
    )));
}

fn stats_from_obs(
    preset_id: &str,
    diff: TaskDifficulty,
    outcomes: &[(PeerOutcome, u64)],
) -> PeerTaskStats {
    let obs: Vec<PeerTaskObservation> = outcomes
        .iter()
        .map(|(outcome, exec_secs)| PeerTaskObservation {
            preset_id: preset_id.into(),
            difficulty: diff,
            outcome: *outcome,
            queue_secs: 0,
            prep_secs: 10,
            exec_secs: *exec_secs,
            verify_secs: 20,
        })
        .collect();
    aggregate_peer_evidence(&obs)
        .remove(&(preset_id.into(), diff))
        .unwrap_or_default()
}

fn with_evidence(
    mut cand: ResourceCandidate,
    billing: BillingSpec,
    stats: PeerTaskStats,
) -> ResourceCandidate {
    cand.billing = billing;
    cand.peer_evidence = stats;
    cand
}

#[test]
fn effect_first_auto_prefers_fast_high_clean_over_slow_free_on_interactive() {
    let ds_fast = with_evidence(
        sample_candidate(
            sample_preset("fw-ds-1214-ufast", "claude", "ds-ufast", SkillGrade::L2),
            "n252",
            vec!["ds-ufast"],
        ),
        BillingSpec::PayPerUse {
            per_pass_cash_micro_usd: Some(700_000),
        },
        stats_from_obs(
            "fw-ds-1214-ufast",
            TaskDifficulty::L2,
            &[(PeerOutcome::FirstPass {}, 55); 10],
        ),
    );
    let ssd_free = with_evidence(
        sample_candidate(
            sample_preset("seed-serving-dev", "claude", "ssd", SkillGrade::L2),
            "n252",
            vec!["ssd"],
        ),
        BillingSpec::PayPerUse {
            per_pass_cash_micro_usd: Some(0),
        },
        stats_from_obs(
            "seed-serving-dev",
            TaskDifficulty::L2,
            &[
                (PeerOutcome::FirstPass {}, 260),
                (PeerOutcome::FirstPass {}, 270),
                (PeerOutcome::FirstPass {}, 280),
                (PeerOutcome::FirstPass {}, 290),
                (PeerOutcome::FirstPass {}, 310),
                (PeerOutcome::FirstPass {}, 260),
                (PeerOutcome::FirstPass {}, 270),
                (PeerOutcome::FirstPass {}, 280),
                (PeerOutcome::FirstPass {}, 290),
                (
                    PeerOutcome::QualityRework {
                        rework_rounds: 1,
                        rework_secs: 200,
                    },
                    330,
                ),
            ],
        ),
    );
    let req = ResourceRoutingRequest {
        difficulty: TaskDifficulty::L2,
        policy: RoutingPolicy::Auto,
        urgency: TaskUrgency::Interactive,
        ..ResourceRoutingRequest::default()
    };
    let decision = select_resource(&req, &[ssd_free, ds_fast], &[], 1_000);
    assert_eq!(
        decision.selected.expect("selected").summary.preset_id,
        "fw-ds-1214-ufast"
    );
}

#[test]
fn effect_first_auto_shields_scarce_fast_pool_on_async_using_hq_unlimited() {
    let ds_fast = with_evidence(
        sample_candidate(
            sample_preset("fw-ds-1214-ufast", "claude", "ds-ufast", SkillGrade::L2),
            "n252",
            vec!["ds-ufast"],
        ),
        BillingSpec::PayPerUse {
            per_pass_cash_micro_usd: Some(700_000),
        },
        stats_from_obs(
            "fw-ds-1214-ufast",
            TaskDifficulty::L2,
            &[(PeerOutcome::FirstPass {}, 55); 10],
        ),
    );
    let ssd_free = with_evidence(
        sample_candidate(
            sample_preset("seed-serving-dev", "claude", "ssd", SkillGrade::L2),
            "n252",
            vec!["ssd"],
        ),
        BillingSpec::PayPerUse {
            per_pass_cash_micro_usd: Some(0),
        },
        stats_from_obs(
            "seed-serving-dev",
            TaskDifficulty::L2,
            &[(PeerOutcome::FirstPass {}, 260); 10],
        ),
    );
    let req = ResourceRoutingRequest {
        difficulty: TaskDifficulty::L2,
        policy: RoutingPolicy::Auto,
        urgency: TaskUrgency::Async,
        ..ResourceRoutingRequest::default()
    };
    let decision = select_resource(&req, &[ds_fast, ssd_free], &[], 1_000);
    assert_eq!(
        decision.selected.expect("selected").summary.preset_id,
        "seed-serving-dev"
    );
}

#[test]
fn clean_pass_and_p80_penalize_timeout_heavy_models_like_coze_and_kuka() {
    // 6 clean passes + 4 timeouts => 60% clean_pass_bps and 480s p80_exec_secs
    let mut coze_obs = vec![(PeerOutcome::FirstPass {}, 220); 6];
    coze_obs.extend(vec![(PeerOutcome::Timeout { exec_secs: 480 }, 480); 4]);
    let coze_stats = stats_from_obs("coze-2.2-turbo", TaskDifficulty::L2, &coze_obs);
    assert_eq!(coze_stats.timeout_samples, 4);
    assert_eq!(coze_stats.p80_exec_secs, 480);
    assert_eq!(coze_stats.clean_pass_bps(), Some(6_000));

    let coze = with_evidence(
        sample_candidate(
            sample_preset("coze-2.2-turbo", "claude", "coze", SkillGrade::L2),
            "n252",
            vec!["coze"],
        ),
        BillingSpec::PayPerUse {
            per_pass_cash_micro_usd: Some(600_000),
        },
        coze_stats,
    );
    let ssd = with_evidence(
        sample_candidate(
            sample_preset("seed-serving-dev", "claude", "ssd", SkillGrade::L2),
            "n252",
            vec!["ssd"],
        ),
        BillingSpec::PayPerUse {
            per_pass_cash_micro_usd: Some(0),
        },
        stats_from_obs(
            "seed-serving-dev",
            TaskDifficulty::L2,
            &[(PeerOutcome::FirstPass {}, 240); 10],
        ),
    );
    let req = ResourceRoutingRequest {
        difficulty: TaskDifficulty::L2,
        policy: RoutingPolicy::Auto,
        urgency: TaskUrgency::Interactive,
        ..ResourceRoutingRequest::default()
    };
    let decision = select_resource(&req, &[coze, ssd], &[], 1_000);
    let sel = decision.selected.expect("selected");
    assert_eq!(sel.summary.preset_id, "seed-serving-dev");
    assert_eq!(sel.summary.estimate.clean_pass_bps, 10_000);
}

#[test]
fn l3_tasks_never_downgrade_to_save_cash_and_urgency_classifier_handles_bilingual_cues() {
    use crate::grading::{classify_difficulty, classify_urgency};

    assert_eq!(
        classify_urgency("把全仓 25 个历史文档死链扫描一下，今晚跑完就行"),
        TaskUrgency::Async
    );
    assert_eq!(
        classify_urgency("Run overnight batch benchmark and post summary tomorrow"),
        TaskUrgency::Async
    );
    assert_eq!(
        classify_urgency("写一个字幕对齐器，今天之内合入就行"),
        TaskUrgency::Async
    );
    assert_eq!(
        classify_urgency("补一份回归报告，今日内发我就行"),
        TaskUrgency::Async
    );
    assert_eq!(
        classify_urgency("线上报警！立刻查一下昨晚批量任务为什么把配额打满了"),
        TaskUrgency::Interactive
    );
    assert_eq!(
        classify_difficulty("修复 bwrap 沙箱软链逃逸并补齐对抗安全测试").difficulty,
        TaskDifficulty::L3
    );
    assert_eq!(
        classify_difficulty("线上零停机升级线协议破坏性变更兼容修复").difficulty,
        TaskDifficulty::L3
    );

    // Backwards-compatible serde deserialization without new optional fields
    let legacy_req: ResourceRoutingRequest =
        serde_json::from_str(r#"{"difficulty":"l2"}"#).expect("legacy request json");
    assert_eq!(legacy_req.urgency, TaskUrgency::Interactive);
    assert_eq!(legacy_req.policy, RoutingPolicy::Auto);
}

#[test]
fn replay_counts_timeouts_and_isolates_empirical_switched_subset() {
    use crate::grading::resource_replay::{
        ObservedTaskOutcome, ReplayVerdict, SanitizedReplayRecord, evaluate_replay,
    };

    let base_preset = sample_preset("slow-base", "claude", "base", SkillGrade::L2);
    let prior_preset = sample_preset("cold-fast", "claude", "cold", SkillGrade::L2);
    let emp_preset = sample_preset("emp-fast", "claude", "emp", SkillGrade::L2);
    let mk_rec = |k: &str, verdict: ReplayVerdict, secs: u64, alt: ResourceCandidate| {
        SanitizedReplayRecord {
            task_key: k.into(),
            dispatched_at_ms: 1_000,
            baseline_preset_id: "slow-base".into(),
            baseline_node_name: Some("n252".into()),
            observed: ObservedTaskOutcome {
                verdict,
                delivery_secs: Some(secs),
                incremental_cash_micro_usd: Some(50_000),
            },
            request: ResourceRoutingRequest {
                difficulty: TaskDifficulty::L2,
                policy: RoutingPolicy::Auto,
                ..ResourceRoutingRequest::default()
            },
            candidates: vec![
                sample_candidate(base_preset.clone(), "n252", vec!["base"]),
                alt,
            ],
            pools: Vec::new(),
        }
    };
    let cold_alt = sample_candidate(prior_preset, "n252", vec!["cold"]);
    let cold_rep = evaluate_replay(
        &[mk_rec("t1", ReplayVerdict::Timeout {}, 500, cold_alt)],
        RoutingPolicy::Auto,
    );
    assert_eq!(cold_rep.baseline_observed.judged_count, 1);
    assert_eq!(cold_rep.baseline_observed.first_pass_bps, Some(0));
    assert_eq!(
        cold_rep.counterfactual_estimates.empirical_switched_count,
        0
    );
    assert!(
        cold_rep
            .counterfactual_estimates
            .baseline_on_empirical_switched_observed
            .is_none()
    );

    let emp_alt = with_evidence(
        sample_candidate(emp_preset, "n252", vec!["emp"]),
        BillingSpec::PayPerUse {
            per_pass_cash_micro_usd: Some(50_000),
        },
        stats_from_obs(
            "emp-fast",
            TaskDifficulty::L2,
            &[(PeerOutcome::FirstPass {}, 60); 6],
        ),
    );
    let recs: Vec<_> = (0..5)
        .map(|i| {
            mk_rec(
                &format!("e{i}"),
                ReplayVerdict::Timeout {},
                480,
                emp_alt.clone(),
            )
        })
        .collect();
    let emp_rep = evaluate_replay(&recs, RoutingPolicy::Auto);
    let cf = &emp_rep.counterfactual_estimates;
    assert_eq!(cf.empirical_switched_count, 5);
    assert_eq!(cf.prior_backed_switched_count, 0);
    assert_eq!(cf.empirical_switched_first_pass_bps, Some(10_000));
    assert_eq!(
        cf.baseline_on_empirical_switched_observed
            .unwrap()
            .first_pass_bps,
        Some(0)
    );
}

#[test]
fn replay_preserves_zero_clean_pass_bps() {
    use crate::grading::resource_replay::{
        ObservedTaskOutcome, ReplayVerdict, SanitizedReplayRecord, evaluate_replay,
    };

    // True 0% clean_pass_bps (100% timeouts) must never be masked by first_pass_bps.
    let zero_base = with_evidence(
        sample_candidate(
            sample_preset("slow-base", "claude", "base", SkillGrade::L2),
            "n252",
            vec!["base"],
        ),
        BillingSpec::PayPerUse {
            per_pass_cash_micro_usd: Some(50_000),
        },
        stats_from_obs(
            "slow-base",
            TaskDifficulty::L2,
            &[(PeerOutcome::Timeout { exec_secs: 600 }, 600); 6],
        ),
    );
    let mut zero_stats = stats_from_obs(
        "emp-zero",
        TaskDifficulty::L2,
        &[(PeerOutcome::Timeout { exec_secs: 60 }, 60); 6],
    );
    // Simulate conflicting first_pass_samples > 0 alongside 100% timeouts to pin
    // removal of the old `if clean_pass_bps > 0 { ... } else { first_pass_bps }` mask.
    zero_stats.first_pass_samples = 6;
    assert_eq!(zero_stats.first_pass_bps(), Some(10_000));
    assert_eq!(zero_stats.clean_pass_bps(), Some(0));
    let zero_emp = with_evidence(
        sample_candidate(
            sample_preset("emp-zero", "claude", "zero", SkillGrade::L2),
            "n252",
            vec!["zero"],
        ),
        BillingSpec::PayPerUse {
            per_pass_cash_micro_usd: Some(50_000),
        },
        zero_stats,
    );
    let record = SanitizedReplayRecord {
        task_key: "z0".into(),
        dispatched_at_ms: 1_000,
        baseline_preset_id: "slow-base".into(),
        baseline_node_name: Some("n252".into()),
        observed: ObservedTaskOutcome {
            verdict: ReplayVerdict::Timeout {},
            delivery_secs: Some(600),
            incremental_cash_micro_usd: Some(50_000),
        },
        request: ResourceRoutingRequest {
            difficulty: TaskDifficulty::L2,
            policy: RoutingPolicy::Auto,
            ..ResourceRoutingRequest::default()
        },
        candidates: vec![zero_base, zero_emp],
        pools: Vec::new(),
    };
    let report = evaluate_replay(&[record], RoutingPolicy::Auto);
    assert_eq!(
        report
            .counterfactual_estimates
            .empirical_switched_first_pass_bps,
        Some(0)
    );
}

fn stats_mix(
    id: &str,
    diff: TaskDifficulty,
    ok: usize,
    fail: usize,
    q: u64,
    e: u64,
    v: u64,
) -> PeerTaskStats {
    let mut obs = vec![
        PeerTaskObservation {
            preset_id: id.into(),
            difficulty: diff,
            outcome: PeerOutcome::FirstPass {},
            queue_secs: q,
            prep_secs: 10,
            exec_secs: e,
            verify_secs: v,
        };
        ok
    ];
    obs.extend(vec![
        PeerTaskObservation {
            preset_id: id.into(),
            difficulty: diff,
            outcome: PeerOutcome::QualityRework {
                rework_rounds: 1,
                rework_secs: 200,
            },
            queue_secs: q,
            prep_secs: 10,
            exec_secs: e,
            verify_secs: v,
        };
        fail
    ]);
    aggregate_peer_evidence(&obs)
        .remove(&(id.into(), diff))
        .unwrap_or_default()
}

#[test]
fn prior_uncertainty_penalty_prevents_cold_prior_hijack_but_escapes_broken_preset() {
    use crate::grading::resource_replay::{
        ObservedTaskOutcome, ReplayVerdict, SanitizedReplayRecord, evaluate_replay,
    };

    let free = BillingSpec::PayPerUse {
        per_pass_cash_micro_usd: Some(0),
    };
    let helium_l3 = with_evidence(
        sample_candidate(
            sample_preset("agy-helium-xhigh", "agy", "helium", SkillGrade::L3),
            "n252",
            vec!["helium"],
        ),
        free.clone(),
        stats_mix("agy-helium-xhigh", TaskDifficulty::L3, 9, 1, 300, 220, 230),
    );
    let cold_opus = sample_candidate(
        sample_preset("agy-claude-opus-5-5", "agy", "opus", SkillGrade::L3),
        "n252",
        vec!["opus"],
    );
    let neon_broken = with_evidence(
        sample_candidate(
            sample_preset("agy-l3-neon", "agy", "neon", SkillGrade::L3),
            "n252",
            vec!["neon"],
        ),
        free.clone(),
        stats_mix("agy-l3-neon", TaskDifficulty::L3, 3, 7, 100, 300, 120),
    );

    let l3_req = ResourceRoutingRequest {
        difficulty: TaskDifficulty::L3,
        policy: RoutingPolicy::Auto,
        urgency: TaskUrgency::Interactive,
        ..ResourceRoutingRequest::default()
    };
    let d1 = select_resource(&l3_req, &[cold_opus.clone(), helium_l3.clone()], &[], 1_000);
    assert_eq!(
        d1.selected.expect("l3 winner").summary.preset_id,
        "agy-helium-xhigh"
    );

    let recs: Vec<_> = (0..5)
        .map(|i| SanitizedReplayRecord {
            task_key: format!("r{i}"),
            dispatched_at_ms: 1_000,
            baseline_preset_id: "agy-l3-neon".into(),
            baseline_node_name: Some("n252".into()),
            observed: ObservedTaskOutcome {
                verdict: ReplayVerdict::QualityRework { rework_rounds: 1 },
                delivery_secs: Some(600),
                incremental_cash_micro_usd: Some(50_000),
            },
            request: l3_req.clone(),
            candidates: vec![neon_broken.clone(), helium_l3.clone(), cold_opus.clone()],
            pools: Vec::new(),
        })
        .collect();
    let cf = evaluate_replay(&recs, RoutingPolicy::Auto).counterfactual_estimates;
    assert_eq!(cf.empirical_switched_count, 5);
    assert_eq!(cf.prior_backed_switched_count, 0);

    let seed_l2 = with_evidence(
        sample_candidate(
            sample_preset("seed-serving-dev", "claude", "ssd", SkillGrade::L2),
            "n252",
            vec!["ssd"],
        ),
        free,
        stats_mix("seed-serving-dev", TaskDifficulty::L2, 7, 3, 0, 300, 60),
    );
    let cold_helium_l3 = sample_candidate(
        sample_preset("agy-helium-xhigh", "agy", "helium", SkillGrade::L3),
        "n252",
        vec!["helium"],
    );
    let l2_req = ResourceRoutingRequest {
        difficulty: TaskDifficulty::L2,
        policy: RoutingPolicy::Auto,
        urgency: TaskUrgency::Interactive,
        ..ResourceRoutingRequest::default()
    };
    let d2 = select_resource(&l2_req, &[cold_helium_l3, seed_l2], &[], 1_000);
    assert_eq!(
        d2.selected.expect("l2 winner").summary.preset_id,
        "seed-serving-dev"
    );

    let d3 = select_resource(&l3_req, &[neon_broken, cold_opus], &[], 1_000);
    assert_eq!(
        d3.selected.expect("escape winner").summary.preset_id,
        "agy-claude-opus-5-5"
    );
}

#[test]
fn median_timings_resist_outliers_and_is_zero_cash_rejects_unpriced() {
    let mut obs: Vec<PeerTaskObservation> = (0..9)
        .map(|_| PeerTaskObservation {
            preset_id: "ssd".into(),
            difficulty: TaskDifficulty::L2,
            outcome: PeerOutcome::FirstPass {},
            queue_secs: 10,
            prep_secs: 15,
            exec_secs: 200,
            verify_secs: 60,
        })
        .collect();
    obs.push(PeerTaskObservation {
        preset_id: "ssd".into(),
        difficulty: TaskDifficulty::L2,
        outcome: PeerOutcome::QualityRework {
            rework_rounds: 1,
            rework_secs: 180,
        },
        queue_secs: 9_999,
        prep_secs: 500,
        exec_secs: 17_278,
        verify_secs: 17_278,
    });
    let stats = aggregate_peer_evidence(&obs)
        .remove(&("ssd".into(), TaskDifficulty::L2))
        .expect("ssd stats");
    assert_eq!(stats.avg_queue_secs, 10);
    assert_eq!(stats.avg_prep_secs, 15);
    assert_eq!(stats.avg_exec_secs, 200);
    assert_eq!(stats.avg_verify_secs, 60);
    assert_eq!(stats.avg_rework_secs_when_reworked, 180);
}

#[test]
fn is_zero_cash_rejects_unpriced_and_accepts_zero_opp_sub() {
    let emp = stats_mix("p", TaskDifficulty::L2, 9, 1, 0, 200, 60);
    let scarce_paid = with_evidence(
        sample_candidate(
            sample_preset("paid", "claude", "paid", SkillGrade::L2),
            "n252",
            vec!["paid"],
        ),
        BillingSpec::PayPerUse {
            per_pass_cash_micro_usd: Some(500_000),
        },
        emp,
    );
    let unpriced = with_evidence(
        sample_candidate(
            sample_preset("unpriced", "claude", "unpriced", SkillGrade::L2),
            "n252",
            vec!["unpriced"],
        ),
        BillingSpec::PayPerUse {
            per_pass_cash_micro_usd: None,
        },
        emp,
    );
    let zero_sub = with_evidence(
        sample_candidate(
            sample_preset("zero-sub", "claude", "zero-sub", SkillGrade::L2),
            "n252",
            vec!["zero-sub"],
        ),
        BillingSpec::Subscription {
            pool_id: "included:zero-sub".into(),
            unit_cost_units: 1,
            base_opportunity_micro_usd: 0,
        },
        emp,
    );
    let async_req = ResourceRoutingRequest {
        difficulty: TaskDifficulty::L2,
        policy: RoutingPolicy::Auto,
        urgency: TaskUrgency::Async,
        budget: BudgetConstraint {
            paid_mode: PaidMode::AllowPaidUnbounded {},
            max_incremental_cash_micro_usd: None,
        },
        ..ResourceRoutingRequest::default()
    };
    let d_unpriced = select_resource(&async_req, &[unpriced, scarce_paid.clone()], &[], 1_000);
    assert_eq!(
        d_unpriced
            .selected
            .expect("unpriced wins tie")
            .summary
            .preset_id,
        "unpriced"
    );
    let base_paid = d_unpriced
        .alternatives
        .iter()
        .find(|a| a.summary.preset_id == "paid")
        .expect("paid alt")
        .summary
        .estimate
        .cost
        .effect_loss;
    let d_zero = select_resource(&async_req, &[zero_sub, scarce_paid], &[], 1_000);
    assert_eq!(
        d_zero.selected.expect("zero wins").summary.preset_id,
        "zero-sub"
    );
    let paid_with_unlim = d_zero
        .alternatives
        .iter()
        .find(|a| a.summary.preset_id == "paid")
        .expect("paid alt")
        .summary
        .estimate
        .cost
        .effect_loss;
    assert_eq!(paid_with_unlim - base_paid, 350_000);
}

#[test]
fn unpriced_hybrid_overflow_is_not_treated_as_zero_cash_hq_unlimited() {
    let emp = stats_from_obs(
        "p",
        TaskDifficulty::L2,
        &[(PeerOutcome::FirstPass {}, 60); 10],
    );
    let cand = |id: &str, billing: BillingSpec| {
        with_evidence(
            sample_candidate(
                sample_preset(id, "claude", id, SkillGrade::L2),
                "n252",
                vec![id],
            ),
            billing,
            emp,
        )
    };
    let paid = cand(
        "paid",
        BillingSpec::PayPerUse {
            per_pass_cash_micro_usd: Some(500_000),
        },
    );
    let hybrid = cand(
        "hybrid-unpriced",
        BillingSpec::HybridOverflow {
            pool_id: "pool-u".into(),
            unit_cost_units: 1,
            base_opportunity_micro_usd: 0,
            overflow_per_pass_cash_micro_usd: None,
        },
    );
    let zero_sub = cand(
        "zero-sub",
        BillingSpec::Subscription {
            pool_id: "included:zero-sub".into(),
            unit_cost_units: 1,
            base_opportunity_micro_usd: 0,
        },
    );
    let req = ResourceRoutingRequest {
        difficulty: TaskDifficulty::L2,
        policy: RoutingPolicy::Auto,
        urgency: TaskUrgency::Async,
        budget: BudgetConstraint {
            paid_mode: PaidMode::AllowPaidUnbounded {},
            max_incremental_cash_micro_usd: None,
        },
        ..ResourceRoutingRequest::default()
    };
    let pool_map = BTreeMap::new();
    let mut with_hybrid = vec![
        evaluate_candidate(&req, &hybrid, &pool_map, SkillGrade::L2, 1_000).expect("eligible"),
        evaluate_candidate(&req, &paid, &pool_map, SkillGrade::L2, 1_000).expect("eligible"),
    ];
    super::effect_scoring::apply_global_effect_loss(&req, TaskDifficulty::L2, &mut with_hybrid);
    let mut with_sub = vec![
        evaluate_candidate(&req, &zero_sub, &pool_map, SkillGrade::L2, 1_000).expect("eligible"),
        evaluate_candidate(&req, &paid, &pool_map, SkillGrade::L2, 1_000).expect("eligible"),
    ];
    super::effect_scoring::apply_global_effect_loss(&req, TaskDifficulty::L2, &mut with_sub);
    assert_eq!(
        with_sub[1].estimate.cost.effect_loss - with_hybrid[1].estimate.cost.effect_loss,
        350_000
    );
}

#[test]
fn peer_evidence_accumulator_matches_batch_aggregation() {
    let obs = vec![
        PeerTaskObservation {
            preset_id: "p-a".into(),
            difficulty: TaskDifficulty::L2,
            outcome: PeerOutcome::FirstPass {},
            queue_secs: 30,
            prep_secs: 15,
            exec_secs: 200,
            verify_secs: 40,
        },
        PeerTaskObservation {
            preset_id: "p-a".into(),
            difficulty: TaskDifficulty::L2,
            outcome: PeerOutcome::QualityRework {
                rework_rounds: 2,
                rework_secs: 120,
            },
            queue_secs: 10,
            prep_secs: 15,
            exec_secs: 90,
            verify_secs: 60,
        },
        PeerTaskObservation {
            preset_id: "p-a".into(),
            difficulty: TaskDifficulty::L2,
            outcome: PeerOutcome::Timeout { exec_secs: 480 },
            queue_secs: 50,
            prep_secs: 15,
            exec_secs: 300,
            verify_secs: 25,
        },
        PeerTaskObservation {
            preset_id: "p-a".into(),
            difficulty: TaskDifficulty::L2,
            outcome: PeerOutcome::InfraFault {
                bucket: crate::grading::FrictionBucket::ControllerHostFault {},
            },
            queue_secs: 99,
            prep_secs: 99,
            exec_secs: 99,
            verify_secs: 99,
        },
        PeerTaskObservation {
            preset_id: "p-a".into(),
            difficulty: TaskDifficulty::L2,
            outcome: PeerOutcome::FirstPass {},
            queue_secs: 5,
            prep_secs: 15,
            exec_secs: 140,
            verify_secs: 30,
        },
        PeerTaskObservation {
            preset_id: "p-b".into(),
            difficulty: TaskDifficulty::L1,
            outcome: PeerOutcome::Timeout { exec_secs: 150 },
            queue_secs: 0,
            prep_secs: 10,
            exec_secs: 220,
            verify_secs: 20,
        },
    ];
    let mut acc = PeerEvidenceAccumulator::default();
    for item in &obs {
        acc.push(item);
    }
    let expected = aggregate_peer_evidence(&obs);
    for ((preset, diff), stats) in &expected {
        assert_eq!(acc.stats(preset, *diff), Some(*stats));
    }
    assert_eq!(acc.stats("missing", TaskDifficulty::L2), None);
    assert_eq!(acc.into_stats_map(), expected);
}

#[test]
fn select_resource_winner_matches_select_resource_across_policies() {
    let free = BillingSpec::PayPerUse {
        per_pass_cash_micro_usd: Some(0),
    };
    let fast = with_evidence(
        sample_candidate(
            sample_preset("p-fast", "agy", "fast", SkillGrade::L2),
            "n1",
            vec!["fast"],
        ),
        free.clone(),
        stats_mix("p-fast", TaskDifficulty::L2, 8, 2, 10, 90, 20),
    );
    let solid = with_evidence(
        sample_candidate(
            sample_preset("p-solid", "claude", "solid", SkillGrade::L3),
            "n2",
            vec!["solid"],
        ),
        BillingSpec::PayPerUse {
            per_pass_cash_micro_usd: Some(120_000),
        },
        stats_mix("p-solid", TaskDifficulty::L2, 10, 0, 20, 180, 30),
    );
    let sub = with_evidence(
        sample_candidate(
            sample_preset("p-sub", "codex", "sub", SkillGrade::L2),
            "n1",
            vec!["sub"],
        ),
        BillingSpec::Subscription {
            pool_id: "pool-1".into(),
            unit_cost_units: 1,
            base_opportunity_micro_usd: 50_000,
        },
        stats_mix("p-sub", TaskDifficulty::L2, 9, 1, 15, 150, 25),
    );
    let pools = vec![SharedQuotaPool {
        pool_id: "pool-1".into(),
        snapshot: QuotaSnapshotInput::Observed {
            remaining_units: 50,
            total_units: 100,
            reserved_units: 0,
            observed_at_ms: 1_000,
            resets_at_ms: None,
        },
        cooling_until_ms: None,
    }];
    for policy in RoutingPolicy::ALL {
        let req = ResourceRoutingRequest {
            difficulty: TaskDifficulty::L2,
            policy,
            ..ResourceRoutingRequest::default()
        };
        let full = select_resource(
            &req,
            &[fast.clone(), solid.clone(), sub.clone()],
            &pools,
            1_000,
        );
        let winner = select_resource_winner(
            &req,
            &[fast.clone(), solid.clone(), sub.clone()],
            &pools,
            1_000,
        );
        assert_eq!(winner, full.selected.map(|s| s.summary));
    }
    let impossible = ResourceRoutingRequest {
        difficulty: TaskDifficulty::L3,
        policy: RoutingPolicy::Auto,
        required_capabilities: vec!["nonexistent".into()],
        ..ResourceRoutingRequest::default()
    };
    assert_eq!(
        select_resource_winner(&impossible, &[fast, solid, sub], &pools, 1_000),
        None
    );
    assert_eq!(
        select_resource_winner(&impossible, &[], &pools, 1_000),
        None
    );
}

#[test]
fn hybrid_overflow_unknown_quota_is_paid_and_obeys_subscription_only_and_cap() {
    let candidate = with_evidence(
        sample_candidate(
            sample_preset("hybrid", "claude", "hybrid", SkillGrade::L2),
            "n252",
            vec!["hybrid"],
        ),
        BillingSpec::HybridOverflow {
            pool_id: "pool-hybrid".into(),
            unit_cost_units: 1,
            base_opportunity_micro_usd: 0,
            overflow_per_pass_cash_micro_usd: Some(500_000),
        },
        stats_from_obs(
            "hybrid",
            TaskDifficulty::L2,
            &[(PeerOutcome::FirstPass {}, 60); 6],
        ),
    );
    let pools = vec![SharedQuotaPool {
        pool_id: "pool-hybrid".into(),
        snapshot: QuotaSnapshotInput::Unavailable {},
        cooling_until_ms: None,
    }];
    let sub_only = ResourceRoutingRequest {
        difficulty: TaskDifficulty::L2,
        policy: RoutingPolicy::Auto,
        budget: BudgetConstraint {
            paid_mode: PaidMode::SubscriptionOnly {},
            max_incremental_cash_micro_usd: None,
        },
        ..ResourceRoutingRequest::default()
    };
    let decision = select_resource(&sub_only, std::slice::from_ref(&candidate), &pools, 1_000);
    assert!(decision.selected.is_none());
    assert!(
        decision.rejected[0]
            .reasons
            .iter()
            .any(|reason| matches!(reason, FilterReason::PaidDisallowed {}))
    );

    let capped = ResourceRoutingRequest {
        budget: BudgetConstraint {
            paid_mode: PaidMode::AllowPaidUpToCap {},
            max_incremental_cash_micro_usd: Some(100_000),
        },
        ..sub_only
    };
    let decision = select_resource(&capped, &[candidate], &pools, 1_000);
    assert!(decision.selected.is_none());
    assert!(
        decision.rejected[0]
            .reasons
            .iter()
            .any(|reason| matches!(reason, FilterReason::OverBudget { .. }))
    );
}

#[test]
fn subscription_pool_checks_expected_passes_not_single_pass() {
    let stats = stats_from_obs(
        "rework-heavy",
        TaskDifficulty::L2,
        &[
            (PeerOutcome::FirstPass {}, 60),
            (PeerOutcome::FirstPass {}, 60),
            (PeerOutcome::FirstPass {}, 60),
            (
                PeerOutcome::QualityRework {
                    rework_rounds: 1,
                    rework_secs: 30,
                },
                60,
            ),
            (
                PeerOutcome::QualityRework {
                    rework_rounds: 1,
                    rework_secs: 30,
                },
                60,
            ),
        ],
    );
    assert_eq!(
        estimate_quality(&stats, SkillGrade::L2, PresetState::Active).2,
        14_000
    );
    let subscription = with_evidence(
        sample_candidate(
            sample_preset("rework-heavy", "claude", "rework", SkillGrade::L2),
            "n252",
            vec!["rework"],
        ),
        BillingSpec::Subscription {
            pool_id: "pool-rework".into(),
            unit_cost_units: 1,
            base_opportunity_micro_usd: 0,
        },
        stats,
    );
    let pool = |remaining_units| {
        vec![SharedQuotaPool {
            pool_id: "pool-rework".into(),
            snapshot: QuotaSnapshotInput::Observed {
                remaining_units,
                total_units: 10,
                reserved_units: 0,
                observed_at_ms: 1_000,
                resets_at_ms: None,
            },
            cooling_until_ms: None,
        }]
    };
    let req = ResourceRoutingRequest {
        difficulty: TaskDifficulty::L2,
        policy: RoutingPolicy::Auto,
        ..ResourceRoutingRequest::default()
    };
    let only_one_pass_left =
        select_resource(&req, std::slice::from_ref(&subscription), &pool(1), 1_000);
    assert!(only_one_pass_left.selected.is_none());
    assert!(
        only_one_pass_left.rejected[0]
            .reasons
            .iter()
            .any(|reason| matches!(reason, FilterReason::QuotaPoolExhausted { .. }))
    );
    let enough_for_expected_passes = select_resource(&req, &[subscription], &pool(2), 1_000);
    assert!(enough_for_expected_passes.selected.is_some());

    let hybrid = with_evidence(
        sample_candidate(
            sample_preset("rework-heavy", "claude", "rework", SkillGrade::L2),
            "n252",
            vec!["rework"],
        ),
        BillingSpec::HybridOverflow {
            pool_id: "pool-rework".into(),
            unit_cost_units: 1,
            base_opportunity_micro_usd: 0,
            overflow_per_pass_cash_micro_usd: Some(100_000),
        },
        stats,
    );
    let overflow = select_resource(&req, &[hybrid], &pool(1), 1_000);
    let selected = overflow.selected.expect("paid overflow selected");
    assert_eq!(
        selected.summary.billing,
        EffectiveBilling::PaidOverflow {
            pool_id: "pool-rework".into()
        }
    );
    assert_eq!(
        selected.summary.estimate.cost.incremental_cash_micro_usd,
        140_000
    );
}

#[test]
fn async_only_preset_skipped_for_interactive_but_eligible_for_async() {
    let mut slow_cheap = sample_preset("slow-cheap", "claude", "slow-m", SkillGrade::L2);
    slow_cheap.cost_rank = 1;
    slow_cheap.async_only = true;
    let mut fast_backup = sample_preset("fast-backup", "claude", "fast-m", SkillGrade::L2);
    fast_backup.cost_rank = 20;

    let candidates = vec![
        sample_candidate(slow_cheap.clone(), "n252", vec!["slow-m"]),
        sample_candidate(fast_backup, "n252", vec!["fast-m"]),
    ];

    // Interactive routing skips the cheaper async_only preset and records the reason.
    let interactive_req = ResourceRoutingRequest {
        difficulty: TaskDifficulty::L2,
        policy: RoutingPolicy::Auto,
        urgency: TaskUrgency::Interactive,
        ..ResourceRoutingRequest::default()
    };
    let decision = select_resource(&interactive_req, &candidates, &[], 1_000);
    assert_eq!(
        decision.selected.as_ref().unwrap().summary.preset_id,
        "fast-backup"
    );
    assert_eq!(
        select_resource_winner(&interactive_req, &candidates, &[], 1_000)
            .unwrap()
            .preset_id,
        "fast-backup"
    );
    let rej = decision
        .rejected
        .iter()
        .find(|r| r.preset_id == "slow-cheap")
        .expect("async_only preset must be rejected for interactive");
    assert!(rej.reasons.contains(&FilterReason::AsyncOnlyRestricted {}));
    assert!(rej.summary.contains("async-only"));

    // Even an explicit lock cannot route an async_only preset onto an interactive task.
    let locked_req = ResourceRoutingRequest {
        lock: Some(ResourceLock::Preset {
            preset_id: "slow-cheap".into(),
        }),
        ..interactive_req.clone()
    };
    let locked_decision = select_resource(&locked_req, &candidates, &[], 1_000);
    assert!(locked_decision.selected.is_none());
    assert!(
        locked_decision
            .zero_candidate_reason
            .unwrap_or_default()
            .contains("async-only")
    );

    // Async routing keeps the async_only preset eligible and picks it as cheaper.
    let async_req = ResourceRoutingRequest {
        urgency: TaskUrgency::Async,
        ..interactive_req
    };
    let async_decision = select_resource(&async_req, &candidates, &[], 1_000);
    assert_eq!(
        async_decision.selected.as_ref().unwrap().summary.preset_id,
        "slow-cheap"
    );
    assert_eq!(
        select_resource_winner(&async_req, &candidates, &[], 1_000)
            .unwrap()
            .preset_id,
        "slow-cheap"
    );
    assert!(async_decision.rejected.is_empty());

    // Single async_only preset yields zero candidates for interactive.
    let only_async = vec![sample_candidate(slow_cheap, "n252", vec!["slow-m"])];
    let none = select_resource(&ResourceRoutingRequest::default(), &only_async, &[], 1_000);
    assert!(none.selected.is_none());
    assert_eq!(
        none.rejected[0].reasons,
        vec![FilterReason::AsyncOnlyRestricted {}]
    );
}
