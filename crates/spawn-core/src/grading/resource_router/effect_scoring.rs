//! Global Effect-First (`R5d`) scoring kernel for [`RoutingPolicy::Auto`].
//!
//! Minimizes clean-delivery failure risk, urgency-aware tail latency, and
//! strategic scarce-pool depletion (never downgrading Interactive or L3 tasks
//! solely to save cash).

use super::super::{SkillGrade, TaskDifficulty, TaskUrgency};
use super::{BPS_SCALE, EvaluatedCandidate, QuotaFreshness, ResourceRoutingRequest};

/// Interactive SLA soft warning threshold in seconds (`300s`).
pub const INTERACTIVE_SLA_WARN_SECS: u64 = 300;
/// Interactive SLA cliff threshold in seconds (`420s`, before `480s` hard timeout).
pub const INTERACTIVE_SLA_CLIFF_SECS: u64 = 420;
/// Async batch timeout cliff threshold in seconds (`820s`).
pub const ASYNC_SLA_CLIFF_SECS: u64 = 820;
/// Clean first-pass quality floor (`85.0%`) for unlimited pools to shield scarce fast pools.
pub const UNLIMITED_SHIELD_CLEAN_BPS: u32 = 8_500;
/// Maximum queue wait (`600s`) for an unlimited pool to absorb async traffic cleanly.
pub const UNLIMITED_SHIELD_MAX_QUEUE_SECS: u64 = 600;

fn is_zero_cash_pool(c: &EvaluatedCandidate<'_>) -> bool {
    c.estimate.cost.incremental_cash_micro_usd == 0
        && c.estimate.cost.subscription_opportunity_micro_usd == 0
}

pub(super) fn apply_global_effect_loss(
    request: &ResourceRoutingRequest,
    routed_difficulty: TaskDifficulty,
    eligible: &mut [EvaluatedCandidate<'_>],
) {
    let has_hq_unlimited = eligible.iter().any(|c| {
        is_zero_cash_pool(c)
            && c.estimate.clean_pass_bps >= UNLIMITED_SHIELD_CLEAN_BPS
            && c.estimate.time.queue_secs <= UNLIMITED_SHIELD_MAX_QUEUE_SECS
    });
    let has_healthy_l2 = eligible.iter().any(|c| {
        c.grade == SkillGrade::L2
            && c.estimate.clean_pass_bps >= UNLIMITED_SHIELD_CLEAN_BPS
            && c.estimate.time.total_expected_secs <= INTERACTIVE_SLA_CLIFF_SECS
    });
    let has_healthy_l1 = eligible.iter().any(|c| {
        c.grade == SkillGrade::L1
            && c.estimate.clean_pass_bps >= UNLIMITED_SHIELD_CLEAN_BPS
            && c.estimate.time.total_expected_secs <= INTERACTIVE_SLA_WARN_SECS
    });

    for cand in eligible.iter_mut() {
        let stats = &cand.candidate.peer_evidence;
        let tail_exec = if stats.is_sufficient() && stats.p80_exec_secs > 0 {
            stats.p80_exec_secs.max(cand.estimate.time.exec_secs)
        } else {
            cand.estimate.time.exec_secs
        };
        let tail_total = cand
            .estimate
            .time
            .total_expected_secs
            .saturating_sub(cand.estimate.time.exec_secs)
            .saturating_add(tail_exec);

        // 1. Dominant: Failure / Timeout risk (1pp drop = 120_000 points; cash never overrides quality!)
        let fail_bps = BPS_SCALE.saturating_sub(u64::from(cand.estimate.clean_pass_bps));
        let fail_loss = fail_bps.saturating_mul(1_200);

        // 2. Urgency-aware tail latency + SLA cliff
        let lat_loss = match request.urgency {
            TaskUrgency::Interactive => {
                let cliff = if tail_total > INTERACTIVE_SLA_CLIFF_SECS {
                    600_000
                } else if tail_total > INTERACTIVE_SLA_WARN_SECS {
                    150_000
                } else {
                    0
                };
                tail_total.saturating_mul(450).saturating_add(cliff)
            }
            TaskUrgency::Async => {
                let cliff = if tail_total > ASYNC_SLA_CLIFF_SECS {
                    400_000
                } else {
                    0
                };
                tail_total.saturating_mul(20).saturating_add(cliff)
            }
        };

        // 3. Strategic Scarce-Pool Shield (strictly to protect future Interactive & L3 effect!)
        let scarce = !is_zero_cash_pool(cand);
        let mut pool_shield: u64 = 0;
        if scarce {
            if request.urgency == TaskUrgency::Async
                && routed_difficulty != TaskDifficulty::L3
                && has_hq_unlimited
            {
                pool_shield = pool_shield.saturating_add(350_000);
            }
            if routed_difficulty == TaskDifficulty::L1
                && cand.grade > SkillGrade::L1
                && has_healthy_l1
            {
                pool_shield = pool_shield.saturating_add(180_000);
            }
            if routed_difficulty != TaskDifficulty::L3
                && cand.grade == SkillGrade::L3
                && has_healthy_l2
            {
                pool_shield = pool_shield.saturating_add(180_000);
            }
            if let QuotaFreshness::Fresh {
                remaining_units,
                total_units,
                ..
            } = cand.quota
            {
                let rem_bps = remaining_units.saturating_mul(BPS_SCALE) / total_units.max(1);
                if rem_bps < 2_500 && routed_difficulty != TaskDifficulty::L3 {
                    pool_shield = pool_shield.saturating_add(80_000);
                }
            }
        }

        // 4. Tiny economic tie-breaker only ($1.00 = 50 points vs 1pp quality = 120_000 points)
        let cash_tie = cand.estimate.cost.incremental_cash_micro_usd / 20_000;
        cand.estimate.cost.effect_loss = fail_loss
            .saturating_add(lat_loss)
            .saturating_add(pool_shield)
            .saturating_add(cash_tie);
    }
}
