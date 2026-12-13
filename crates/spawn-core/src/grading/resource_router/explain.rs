//! Deterministic candidate ranking and human-readable explanation builders for
//! [`super::select_resource`].

use std::cmp::Ordering;

use super::super::PresetState;
use super::{
    BPS_SCALE, CandidateEvidenceSource, EffectiveBilling, EvaluatedCandidate, EvidenceMode,
    NEAR_RESET_SECS, QuotaFreshness, RoutingPolicy, WarmBaseState, format_bps, format_usd,
};

pub(super) fn compare_candidates(
    policy: RoutingPolicy,
    cold_start: bool,
    a: &EvaluatedCandidate<'_>,
    b: &EvaluatedCandidate<'_>,
) -> Ordering {
    if cold_start {
        compare_cold_start(policy, a, b)
    } else {
        compare_empirical(policy, a, b)
    }
}

fn compare_cold_start(
    policy: RoutingPolicy,
    a: &EvaluatedCandidate<'_>,
    b: &EvaluatedCandidate<'_>,
) -> Ordering {
    let a_demoted = a.candidate.preset.state != PresetState::Active;
    let b_demoted = b.candidate.preset.state != PresetState::Active;
    let a_cold = !matches!(a.candidate.node.warm_base, WarmBaseState::Warm {});
    let b_cold = !matches!(b.candidate.node.warm_base, WarmBaseState::Warm {});
    let tie = || {
        a.candidate
            .preset
            .preset_id
            .cmp(&b.candidate.preset.preset_id)
            .then_with(|| a.candidate.candidate_id.cmp(&b.candidate.candidate_id))
    };
    match policy {
        RoutingPolicy::Auto => a
            .grade
            .cmp(&b.grade)
            .then(a_demoted.cmp(&b_demoted))
            .then(
                a.candidate
                    .preset
                    .cost_rank
                    .cmp(&b.candidate.preset.cost_rank),
            )
            .then(a.estimate.time.queue_secs.cmp(&b.estimate.time.queue_secs))
            .then(a_cold.cmp(&b_cold))
            .then(
                a.candidate
                    .node
                    .load1_milli
                    .cmp(&b.candidate.node.load1_milli),
            )
            .then_with(tie),
        RoutingPolicy::SubscriptionFirst => (a.estimate.cost.incremental_cash_micro_usd > 0)
            .cmp(&(b.estimate.cost.incremental_cash_micro_usd > 0))
            .then(
                a.estimate
                    .cost
                    .subscription_opportunity_micro_usd
                    .cmp(&b.estimate.cost.subscription_opportunity_micro_usd),
            )
            .then(a.grade.cmp(&b.grade))
            .then(a_demoted.cmp(&b_demoted))
            .then(
                a.candidate
                    .preset
                    .cost_rank
                    .cmp(&b.candidate.preset.cost_rank),
            )
            .then_with(tie),
        RoutingPolicy::QualityFirst => b
            .grade
            .cmp(&a.grade)
            .then(a_demoted.cmp(&b_demoted))
            .then(
                a.candidate
                    .preset
                    .cost_rank
                    .cmp(&b.candidate.preset.cost_rank),
            )
            .then(a.estimate.time.queue_secs.cmp(&b.estimate.time.queue_secs))
            .then_with(tie),
        RoutingPolicy::SpeedFirst => a
            .estimate
            .time
            .total_expected_secs
            .cmp(&b.estimate.time.total_expected_secs)
            .then(a.estimate.time.queue_secs.cmp(&b.estimate.time.queue_secs))
            .then(a_cold.cmp(&b_cold))
            .then(a.grade.cmp(&b.grade))
            .then(a_demoted.cmp(&b_demoted))
            .then(
                a.candidate
                    .preset
                    .cost_rank
                    .cmp(&b.candidate.preset.cost_rank),
            )
            .then_with(tie),
    }
}

fn compare_empirical(
    policy: RoutingPolicy,
    a: &EvaluatedCandidate<'_>,
    b: &EvaluatedCandidate<'_>,
) -> Ordering {
    let a_demoted = a.candidate.preset.state != PresetState::Active;
    let b_demoted = b.candidate.preset.state != PresetState::Active;
    let tie = || a.candidate.candidate_id.cmp(&b.candidate.candidate_id);
    match policy {
        RoutingPolicy::Auto => a
            .estimate
            .cost
            .auto_objective_micro_usd
            .cmp(&b.estimate.cost.auto_objective_micro_usd)
            .then(b.estimate.first_pass_bps.cmp(&a.estimate.first_pass_bps))
            .then(
                a.estimate
                    .time
                    .total_expected_secs
                    .cmp(&b.estimate.time.total_expected_secs),
            )
            .then(a_demoted.cmp(&b_demoted))
            .then_with(tie),
        RoutingPolicy::SubscriptionFirst => a
            .estimate
            .cost
            .incremental_cash_micro_usd
            .cmp(&b.estimate.cost.incremental_cash_micro_usd)
            .then(
                a.estimate
                    .cost
                    .subscription_opportunity_micro_usd
                    .cmp(&b.estimate.cost.subscription_opportunity_micro_usd),
            )
            .then(
                a.estimate
                    .time
                    .total_expected_secs
                    .cmp(&b.estimate.time.total_expected_secs),
            )
            .then(b.estimate.first_pass_bps.cmp(&a.estimate.first_pass_bps))
            .then_with(tie),
        RoutingPolicy::QualityFirst => b
            .estimate
            .first_pass_bps
            .cmp(&a.estimate.first_pass_bps)
            .then(b.grade.cmp(&a.grade))
            .then(a_demoted.cmp(&b_demoted))
            .then(
                a.estimate
                    .time
                    .total_expected_secs
                    .cmp(&b.estimate.time.total_expected_secs),
            )
            .then(
                a.estimate
                    .cost
                    .incremental_cash_micro_usd
                    .cmp(&b.estimate.cost.incremental_cash_micro_usd),
            )
            .then_with(tie),
        RoutingPolicy::SpeedFirst => a
            .estimate
            .time
            .total_expected_secs
            .cmp(&b.estimate.time.total_expected_secs)
            .then(a.estimate.time.queue_secs.cmp(&b.estimate.time.queue_secs))
            .then(b.estimate.first_pass_bps.cmp(&a.estimate.first_pass_bps))
            .then(
                a.estimate
                    .cost
                    .incremental_cash_micro_usd
                    .cmp(&b.estimate.cost.incremental_cash_micro_usd),
            )
            .then_with(tie),
    }
}

pub(super) fn explain_winner(
    policy: RoutingPolicy,
    evidence_mode: EvidenceMode,
    winner: &EvaluatedCandidate<'_>,
    others: &[EvaluatedCandidate<'_>],
) -> Vec<String> {
    let mut reasons = Vec::new();
    match evidence_mode {
        EvidenceMode::TrustedGradingFallback {
            min_samples,
            max_observed_samples,
        } => reasons.push(format!(
            "cold-start fallback to trusted grading (observed {max_observed_samples}/{min_samples} judged peer samples): grade {}, state {}, cost_rank {}",
            winner.grade, winner.candidate.preset.state, winner.candidate.preset.cost_rank
        )),
        EvidenceMode::EmpiricalPeerEvidence {} => reasons.push(format!(
            "policy {policy}: expected delivery {}s (queue {}s + prep {}s + exec {}s + verify {}s + rework {}s), first-pass {}",
            winner.estimate.time.total_expected_secs,
            winner.estimate.time.queue_secs,
            winner.estimate.time.prep_secs,
            winner.estimate.time.exec_secs,
            winner.estimate.time.verify_secs,
            winner.estimate.time.expected_rework_secs,
            format_bps(winner.estimate.first_pass_bps)
        )),
    }
    reasons.push(explain_billing_line(winner));
    let infra_excluded = match winner.estimate.evidence {
        CandidateEvidenceSource::PeerEmpirical {
            infra_fault_excluded,
            ..
        }
        | CandidateEvidenceSource::TrustedGradingPrior {
            infra_fault_excluded,
            ..
        } => infra_fault_excluded,
    };
    if infra_excluded > 0 {
        reasons.push(format!(
            "{infra_excluded} infrastructure fault(s) excluded from model quality"
        ));
    }
    if !others.is_empty() {
        reasons.push(format!(
            "ranked #1 among {} eligible candidate(s) on node {}",
            others.len() + 1,
            winner.candidate.node.node_name
        ));
    }
    reasons
}

fn explain_billing_line(winner: &EvaluatedCandidate<'_>) -> String {
    match &winner.billing {
        EffectiveBilling::Subscription { pool_id } => {
            let opp = format_usd(winner.estimate.cost.subscription_opportunity_micro_usd);
            let note = match winner.quota {
                QuotaFreshness::Fresh {
                    remaining_units,
                    total_units,
                    resets_in_secs: Some(secs),
                } if secs <= NEAR_RESET_SECS => format!(
                    "near quota reset ({secs}s left, {remaining_units}/{total_units} remaining -> discounted opportunity cost {opp})"
                ),
                QuotaFreshness::Fresh {
                    remaining_units,
                    total_units,
                    ..
                } => {
                    format!("fresh quota {remaining_units}/{total_units} (opportunity cost {opp})")
                }
                QuotaFreshness::Unknown { .. } => {
                    format!(
                        "quota status unknown/stale (never assumed full; conservative opportunity cost {opp})"
                    )
                }
                _ => "subscription pool".to_string(),
            };
            format!("subscription pool {pool_id}: $0.00 incremental cash; {note}")
        }
        EffectiveBilling::PayPerUse {} => {
            let passes = winner.estimate.expected_passes_bps;
            format!(
                "pay-per-use incremental cash {} (base {}/pass x {}.{:02} expected passes; $0.00 subscription opportunity cost)",
                format_usd(winner.estimate.cost.incremental_cash_micro_usd),
                format_usd(winner.estimate.cost.per_pass_cash_micro_usd),
                passes / BPS_SCALE,
                (passes % BPS_SCALE) / 100
            )
        }
        EffectiveBilling::PaidOverflow { pool_id } => format!(
            "paid overflow from exhausted pool {pool_id}: incremental cash {}",
            format_usd(winner.estimate.cost.incremental_cash_micro_usd)
        ),
    }
}

pub(super) fn explain_not_chosen(
    policy: RoutingPolicy,
    cold_start: bool,
    winner: &EvaluatedCandidate<'_>,
    alt: &EvaluatedCandidate<'_>,
) -> String {
    if cold_start {
        return explain_not_chosen_cold_start(policy, winner, alt);
    }
    match policy {
        RoutingPolicy::Auto => {
            if alt.estimate.cost.auto_objective_micro_usd
                > winner.estimate.cost.auto_objective_micro_usd
            {
                let diff = alt
                    .estimate
                    .cost
                    .auto_objective_micro_usd
                    .saturating_sub(winner.estimate.cost.auto_objective_micro_usd);
                format!(
                    "higher total delivery cost (+{}; cash {}, opp {}, {}s total, first-pass {})",
                    format_usd(diff),
                    format_usd(alt.estimate.cost.incremental_cash_micro_usd),
                    format_usd(alt.estimate.cost.subscription_opportunity_micro_usd),
                    alt.estimate.time.total_expected_secs,
                    format_bps(alt.estimate.first_pass_bps)
                )
            } else {
                format!("tie-break behind {}", winner.candidate.candidate_id)
            }
        }
        RoutingPolicy::SubscriptionFirst => {
            if alt.estimate.cost.incremental_cash_micro_usd
                > winner.estimate.cost.incremental_cash_micro_usd
            {
                format!(
                    "higher incremental cash spend ({} vs {})",
                    format_usd(alt.estimate.cost.incremental_cash_micro_usd),
                    format_usd(winner.estimate.cost.incremental_cash_micro_usd)
                )
            } else if alt.estimate.cost.subscription_opportunity_micro_usd
                > winner.estimate.cost.subscription_opportunity_micro_usd
            {
                let tag = if matches!(alt.quota, QuotaFreshness::Unknown { .. }) {
                    " (quota unknown/stale)"
                } else {
                    ""
                };
                format!(
                    "higher subscription opportunity cost ({} vs {}){tag}",
                    format_usd(alt.estimate.cost.subscription_opportunity_micro_usd),
                    format_usd(winner.estimate.cost.subscription_opportunity_micro_usd)
                )
            } else {
                format!(
                    "slower delivery ({}s vs {}s)",
                    alt.estimate.time.total_expected_secs, winner.estimate.time.total_expected_secs
                )
            }
        }
        RoutingPolicy::QualityFirst => {
            if alt.estimate.first_pass_bps < winner.estimate.first_pass_bps {
                format!(
                    "lower peer first-pass rate ({} vs {})",
                    format_bps(alt.estimate.first_pass_bps),
                    format_bps(winner.estimate.first_pass_bps)
                )
            } else if alt.grade < winner.grade {
                format!("lower trusted grade ({} vs {})", alt.grade, winner.grade)
            } else {
                format!(
                    "slower delivery ({}s vs {}s) at equal quality",
                    alt.estimate.time.total_expected_secs, winner.estimate.time.total_expected_secs
                )
            }
        }
        RoutingPolicy::SpeedFirst => {
            if alt.estimate.time.total_expected_secs > winner.estimate.time.total_expected_secs {
                let diff = alt
                    .estimate
                    .time
                    .total_expected_secs
                    .saturating_sub(winner.estimate.time.total_expected_secs);
                format!(
                    "slower expected delivery (+{diff}s: queue {}s, rework {}s vs {}s total)",
                    alt.estimate.time.queue_secs,
                    alt.estimate.time.expected_rework_secs,
                    winner.estimate.time.total_expected_secs
                )
            } else {
                format!("tie-break behind {}", winner.candidate.candidate_id)
            }
        }
    }
}

fn explain_not_chosen_cold_start(
    policy: RoutingPolicy,
    winner: &EvaluatedCandidate<'_>,
    alt: &EvaluatedCandidate<'_>,
) -> String {
    if matches!(policy, RoutingPolicy::SubscriptionFirst)
        && alt.estimate.cost.incremental_cash_micro_usd
            > winner.estimate.cost.incremental_cash_micro_usd
    {
        return format!(
            "requires incremental cash {} vs {} on subscription",
            format_usd(alt.estimate.cost.incremental_cash_micro_usd),
            format_usd(winner.estimate.cost.incremental_cash_micro_usd)
        );
    }
    if matches!(policy, RoutingPolicy::SpeedFirst)
        && alt.estimate.time.total_expected_secs > winner.estimate.time.total_expected_secs
    {
        let diff = alt
            .estimate
            .time
            .total_expected_secs
            .saturating_sub(winner.estimate.time.total_expected_secs);
        return format!(
            "slower expected delivery (+{diff}s; queue {}s vs {}s)",
            alt.estimate.time.queue_secs, winner.estimate.time.queue_secs
        );
    }
    if alt.grade != winner.grade {
        return format!(
            "trusted grading fallback: grade {} vs selected {}",
            alt.grade, winner.grade
        );
    }
    if alt.candidate.preset.state != winner.candidate.preset.state {
        return format!(
            "preset state {} trails selected {}",
            alt.candidate.preset.state, winner.candidate.preset.state
        );
    }
    if alt.candidate.preset.cost_rank > winner.candidate.preset.cost_rank {
        return format!(
            "higher trusted cost_rank {} vs {}",
            alt.candidate.preset.cost_rank, winner.candidate.preset.cost_rank
        );
    }
    if alt.estimate.time.queue_secs > winner.estimate.time.queue_secs {
        return format!(
            "busier node {} (queue wait {}s vs {}s)",
            alt.candidate.node.node_name,
            alt.estimate.time.queue_secs,
            winner.estimate.time.queue_secs
        );
    }
    format!(
        "deterministic tie-break behind {}",
        winner.candidate.candidate_id
    )
}
