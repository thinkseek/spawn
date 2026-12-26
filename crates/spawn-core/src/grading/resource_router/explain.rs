//! Deterministic candidate ranking and human-readable explanation builders for

use std::cmp::{Ordering, Reverse};

use super::super::PresetState;
use super::{
    BPS_SCALE, CandidateEvidenceSource, EffectiveBilling, EvaluatedCandidate, EvidenceMode,
    NEAR_RESET_SECS, QuotaFreshness, RoutingPolicy, WarmBaseState, format_bps, format_usd,
};

pub(super) fn compare_candidates<'a>(
    policy: RoutingPolicy,
    cold_start: bool,
    a: &EvaluatedCandidate<'a>,
    b: &EvaluatedCandidate<'a>,
) -> Ordering {
    let demoted = |c: &EvaluatedCandidate<'a>| c.candidate.preset.state != PresetState::Active;
    let cold =
        |c: &EvaluatedCandidate<'a>| !matches!(c.candidate.node.warm_base, WarmBaseState::Warm {});
    let id = |c: &EvaluatedCandidate<'a>| c.candidate.candidate_id.as_str();
    let tie = |c: &EvaluatedCandidate<'a>| (c.candidate.preset.preset_id.as_str(), id(c));
    macro_rules! cmp_by {
        ($f:expr) => {
            ($f)(a).cmp(&($f)(b))
        };
    }
    if cold_start {
        return match policy {
            RoutingPolicy::Auto => cmp_by!(|c: &EvaluatedCandidate<'a>| (
                c.grade,
                demoted(c),
                c.candidate.preset.cost_rank,
                c.estimate.time.queue_secs,
                cold(c),
                c.candidate.node.load1_milli,
                tie(c),
            )),
            RoutingPolicy::SubscriptionFirst => cmp_by!(|c: &EvaluatedCandidate<'a>| (
                c.estimate.cost.incremental_cash_micro_usd > 0,
                c.estimate.cost.subscription_opportunity_micro_usd,
                c.grade,
                demoted(c),
                c.candidate.preset.cost_rank,
                tie(c),
            )),
            RoutingPolicy::QualityFirst => cmp_by!(|c: &EvaluatedCandidate<'a>| (
                Reverse(c.grade),
                demoted(c),
                c.candidate.preset.cost_rank,
                c.estimate.time.queue_secs,
                tie(c),
            )),
            RoutingPolicy::SpeedFirst => cmp_by!(|c: &EvaluatedCandidate<'a>| (
                c.estimate.time.total_expected_secs,
                c.estimate.time.queue_secs,
                cold(c),
                c.grade,
                demoted(c),
                c.candidate.preset.cost_rank,
                tie(c),
            )),
        };
    }
    match policy {
        RoutingPolicy::Auto => cmp_by!(|c: &EvaluatedCandidate<'a>| (
            c.estimate.cost.effect_loss,
            Reverse(c.estimate.clean_pass_bps),
            c.estimate.time.total_expected_secs,
            demoted(c),
            id(c),
        )),
        RoutingPolicy::SubscriptionFirst => cmp_by!(|c: &EvaluatedCandidate<'a>| (
            c.estimate.cost.incremental_cash_micro_usd,
            c.estimate.cost.subscription_opportunity_micro_usd,
            c.estimate.time.total_expected_secs,
            Reverse(c.estimate.clean_pass_bps),
            id(c),
        )),
        RoutingPolicy::QualityFirst => cmp_by!(|c: &EvaluatedCandidate<'a>| (
            Reverse(c.estimate.clean_pass_bps),
            Reverse(c.grade),
            demoted(c),
            c.estimate.time.total_expected_secs,
            c.estimate.cost.incremental_cash_micro_usd,
            id(c),
        )),
        RoutingPolicy::SpeedFirst => cmp_by!(|c: &EvaluatedCandidate<'a>| (
            c.estimate.time.total_expected_secs,
            c.estimate.time.queue_secs,
            Reverse(c.estimate.clean_pass_bps),
            c.estimate.cost.incremental_cash_micro_usd,
            id(c),
        )),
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
        EvidenceMode::EmpiricalPeerEvidence {} if policy == RoutingPolicy::Auto => {
            let p80 = winner.candidate.peer_evidence.p80_exec_secs.max(winner.estimate.time.exec_secs);
            reasons.push(format!(
                "EffectFirstRouter (auto): clean-pass {}, expected {}s (p80 {}s), effect_loss {}",
                format_bps(winner.estimate.clean_pass_bps),
                winner.estimate.time.total_expected_secs, p80, winner.estimate.cost.effect_loss,
            ));
        }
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
            if alt.estimate.cost.effect_loss > winner.estimate.cost.effect_loss {
                let diff = alt
                    .estimate
                    .cost
                    .effect_loss
                    .saturating_sub(winner.estimate.cost.effect_loss);
                format!(
                    "higher global effect loss (+{diff}: clean-pass {}, {}s total, cash {})",
                    format_bps(alt.estimate.clean_pass_bps),
                    alt.estimate.time.total_expected_secs,
                    format_usd(alt.estimate.cost.incremental_cash_micro_usd)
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
