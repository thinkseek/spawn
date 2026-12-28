//! `GlobalEffectScorer` — core scoring kernel of `EffectFirstRouter` ([`super::RoutingPolicy::Auto`]).
//!
//! Combines three named effect terms: `clean_failure_penalty`, `urgency_sla_penalty`,
//! and `scarce_pool_shield` (preserving finite fast/L3 pools for interactive and L3 work).

use super::super::{SkillGrade, TaskDifficulty, TaskUrgency};
use super::{BPS_SCALE, BillingSpec, EvaluatedCandidate, QuotaFreshness, ResourceRoutingRequest};

/// LCB risk discount against unproven `< 5`-sample priors competing with empirical peers.
const PRIOR_UNCERTAINTY_PENALTY: u64 = 4_200_000;

fn is_zero_cash(c: &EvaluatedCandidate<'_>) -> bool {
    !matches!(
        c.candidate.billing,
        BillingSpec::PayPerUse {
            per_pass_cash_micro_usd: None
        } | BillingSpec::HybridOverflow {
            overflow_per_pass_cash_micro_usd: None,
            ..
        }
    ) && c.estimate.cost.incremental_cash_micro_usd == 0
        && c.estimate.cost.subscription_opportunity_micro_usd == 0
}

fn latency_loss(urgency: TaskUrgency, tail_total: u64) -> u64 {
    match urgency {
        TaskUrgency::Interactive => {
            let cliff = if tail_total > 420 {
                600_000
            } else if tail_total > 300 {
                150_000
            } else {
                0
            };
            tail_total.saturating_mul(450).saturating_add(cliff)
        }
        TaskUrgency::Async => tail_total
            .saturating_mul(20)
            .saturating_add(if tail_total > 820 { 400_000 } else { 0 }),
    }
}

pub(super) fn apply_global_effect_loss(
    request: &ResourceRoutingRequest,
    routed: TaskDifficulty,
    eligible: &mut [EvaluatedCandidate<'_>],
) {
    let has_hq_unlim = eligible.iter().any(|c| {
        c.candidate.peer_evidence.is_sufficient()
            && is_zero_cash(c)
            && c.estimate.clean_pass_bps >= 8_500
            && c.estimate.time.queue_secs <= 600
    });
    let has_ok = |g: SkillGrade, max_s: u64| {
        eligible.iter().any(|c| {
            c.candidate.peer_evidence.is_sufficient()
                && c.grade == g
                && c.estimate.clean_pass_bps >= 8_500
                && c.estimate.time.total_expected_secs <= max_s
        })
    };
    let (has_l1, has_l2) = (has_ok(SkillGrade::L1, 300), has_ok(SkillGrade::L2, 420));
    for cand in eligible.iter_mut() {
        let (stats, t) = (&cand.candidate.peer_evidence, &cand.estimate.time);
        let tail_exec = if stats.is_sufficient() {
            stats.p80_exec_secs.max(t.exec_secs)
        } else {
            t.exec_secs
        };
        let tail_total = t
            .total_expected_secs
            .saturating_sub(t.exec_secs)
            .saturating_add(tail_exec);
        let fail_loss = BPS_SCALE
            .saturating_sub(u64::from(cand.estimate.clean_pass_bps))
            .saturating_mul(1_200);
        let mut shield: u64 = 0;
        if !is_zero_cash(cand) && routed != TaskDifficulty::L3 {
            if request.urgency == TaskUrgency::Async && has_hq_unlim {
                shield += 350_000;
            }
            if (routed == TaskDifficulty::L1 && cand.grade > SkillGrade::L1 && has_l1)
                || (cand.grade == SkillGrade::L3 && has_l2)
            {
                shield += 180_000;
            }
            if let QuotaFreshness::Fresh {
                remaining_units,
                total_units,
                ..
            } = cand.quota
                && remaining_units.saturating_mul(BPS_SCALE) / total_units.max(1) < 2_500
            {
                shield += 80_000;
            }
        }
        let prior_pen = if stats.is_sufficient() {
            0
        } else {
            PRIOR_UNCERTAINTY_PENALTY
        };
        cand.estimate.cost.effect_loss = fail_loss
            .saturating_add(latency_loss(request.urgency, tail_total))
            .saturating_add(shield)
            .saturating_add(prior_pen)
            .saturating_add(cand.estimate.cost.incremental_cash_micro_usd / 20_000);
    }
}
