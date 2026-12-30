//! `GlobalEffectScorer` — core scoring kernel of `EffectFirstRouter` ([`super::RoutingPolicy::Auto`]).
//!
//! Combines three named effect terms: `clean_failure_penalty`, `urgency_sla_penalty`,
//! and `scarce_pool_shield` (preserving finite fast/L3 pools for interactive and L3 work).
//! All arithmetic and threshold logic delegates to the Cairn-verified zero-unsafe kernel
//! [`effect_scoring_verified`] (`spec/cairn/effect_scoring.ca`).

use super::super::{SkillGrade, TaskDifficulty, TaskUrgency};
use super::effect_scoring_verified::{
    SpawnEffectScoringCashClass, SpawnEffectScoringDifficulty, SpawnEffectScoringQuotaState,
    SpawnEffectScoringSkillGrade, SpawnEffectScoringTierCover, SpawnEffectScoringUrgency,
    spawn_effect_scoring_cash_tiebreak_penalty, spawn_effect_scoring_clean_failure_penalty,
    spawn_effect_scoring_is_zero_cash, spawn_effect_scoring_prior_uncertainty_penalty,
    spawn_effect_scoring_quota_is_scarce, spawn_effect_scoring_saturating_add_nonneg,
    spawn_effect_scoring_scarce_pool_shield, spawn_effect_scoring_tail_total_secs,
    spawn_effect_scoring_urgency_sla_penalty,
};
use super::{BillingSpec, EvaluatedCandidate, QuotaFreshness, ResourceRoutingRequest};

fn sat_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn to_verified_urgency(urgency: TaskUrgency) -> SpawnEffectScoringUrgency {
    match urgency {
        TaskUrgency::Interactive => SpawnEffectScoringUrgency::Interactive,
        TaskUrgency::Async => SpawnEffectScoringUrgency::Async,
    }
}

fn to_verified_difficulty(difficulty: TaskDifficulty) -> SpawnEffectScoringDifficulty {
    match difficulty {
        TaskDifficulty::L1 => SpawnEffectScoringDifficulty::DiffL1,
        TaskDifficulty::L2 => SpawnEffectScoringDifficulty::DiffL2,
        TaskDifficulty::L3 => SpawnEffectScoringDifficulty::DiffL3,
    }
}

fn to_verified_grade(grade: SkillGrade) -> SpawnEffectScoringSkillGrade {
    match grade {
        SkillGrade::L1 => SpawnEffectScoringSkillGrade::GradeL1,
        SkillGrade::L2 => SpawnEffectScoringSkillGrade::GradeL2,
        SkillGrade::L3 => SpawnEffectScoringSkillGrade::GradeL3,
    }
}

fn is_zero_cash(c: &EvaluatedCandidate<'_>) -> bool {
    let billing_priced = !matches!(
        c.candidate.billing,
        BillingSpec::PayPerUse {
            per_pass_cash_micro_usd: None
        } | BillingSpec::HybridOverflow {
            overflow_per_pass_cash_micro_usd: None,
            ..
        }
    );
    spawn_effect_scoring_is_zero_cash(
        billing_priced,
        sat_i64(c.estimate.cost.incremental_cash_micro_usd),
        sat_i64(c.estimate.cost.subscription_opportunity_micro_usd),
    )
}

fn quota_is_scarce(quota: QuotaFreshness) -> bool {
    match quota {
        QuotaFreshness::Fresh {
            remaining_units,
            total_units,
            ..
        } => {
            if let (Ok(rem), Ok(tot)) = (i64::try_from(remaining_units), i64::try_from(total_units))
            {
                spawn_effect_scoring_quota_is_scarce(rem, tot)
            } else {
                remaining_units < total_units.max(1).div_ceil(4)
            }
        }
        QuotaFreshness::Unknown { .. }
        | QuotaFreshness::Exhausted { .. }
        | QuotaFreshness::NotApplicable {} => false,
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
    let tier_cover = match (has_l1, has_l2) {
        (false, false) => SpawnEffectScoringTierCover::NoTierCover,
        (true, false) => SpawnEffectScoringTierCover::L1Cover,
        (false, true) => SpawnEffectScoringTierCover::L2Cover,
        (true, true) => SpawnEffectScoringTierCover::L1AndL2Cover,
    };
    let v_urgency = to_verified_urgency(request.urgency);
    let v_routed = to_verified_difficulty(routed);
    for cand in eligible.iter_mut() {
        let (stats, t) = (&cand.candidate.peer_evidence, &cand.estimate.time);
        let sufficient = stats.is_sufficient();
        let tail_total = spawn_effect_scoring_tail_total_secs(
            sat_i64(t.total_expected_secs),
            sat_i64(t.exec_secs),
            sufficient,
            sat_i64(stats.p80_exec_secs),
        );
        let fail_loss =
            spawn_effect_scoring_clean_failure_penalty(i64::from(cand.estimate.clean_pass_bps));
        let lat_loss = spawn_effect_scoring_urgency_sla_penalty(v_urgency, tail_total);
        let cash = if is_zero_cash(cand) {
            SpawnEffectScoringCashClass::ZeroCash
        } else {
            SpawnEffectScoringCashClass::Paid
        };
        let quota = if quota_is_scarce(cand.quota) {
            SpawnEffectScoringQuotaState::Scarce
        } else {
            SpawnEffectScoringQuotaState::Abundant
        };
        let shield = spawn_effect_scoring_scarce_pool_shield(
            cash,
            v_routed,
            v_urgency,
            to_verified_grade(cand.grade),
            has_hq_unlim,
            tier_cover,
            quota,
        );
        let prior_pen = spawn_effect_scoring_prior_uncertainty_penalty(sufficient);
        let cash_pen = spawn_effect_scoring_cash_tiebreak_penalty(sat_i64(
            cand.estimate.cost.incremental_cash_micro_usd,
        ));
        let acc = spawn_effect_scoring_saturating_add_nonneg(fail_loss, lat_loss);
        let acc = spawn_effect_scoring_saturating_add_nonneg(acc, shield);
        let acc = spawn_effect_scoring_saturating_add_nonneg(acc, prior_pen);
        let total_loss = spawn_effect_scoring_saturating_add_nonneg(acc, cash_pen);
        cand.estimate.cost.effect_loss = u64::try_from(total_loss).unwrap_or(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urgency_sla_cliffs_and_saturation_boundaries() {
        use SpawnEffectScoringUrgency::{Async, Interactive};
        // Interactive cliffs at >300 (+150_000) and >420 (+600_000).
        assert_eq!(spawn_effect_scoring_urgency_sla_penalty(Interactive, 0), 0);
        assert_eq!(
            spawn_effect_scoring_urgency_sla_penalty(Interactive, -10),
            0
        );
        assert_eq!(
            spawn_effect_scoring_urgency_sla_penalty(Interactive, 300),
            300 * 450
        );
        assert_eq!(
            spawn_effect_scoring_urgency_sla_penalty(Interactive, 301),
            301 * 450 + 150_000
        );
        assert_eq!(
            spawn_effect_scoring_urgency_sla_penalty(Interactive, 420),
            420 * 450 + 150_000
        );
        assert_eq!(
            spawn_effect_scoring_urgency_sla_penalty(Interactive, 421),
            421 * 450 + 600_000
        );
        assert_eq!(
            spawn_effect_scoring_urgency_sla_penalty(Interactive, 20_496_382_304_120_390),
            20_496_382_304_120_390_i64 * 450 + 600_000
        );
        assert_eq!(
            spawn_effect_scoring_urgency_sla_penalty(Interactive, 20_496_382_304_120_391),
            i64::MAX
        );
        assert_eq!(
            spawn_effect_scoring_urgency_sla_penalty(Interactive, i64::MAX),
            i64::MAX
        );

        // Async cliff at >820 (+400_000).
        assert_eq!(spawn_effect_scoring_urgency_sla_penalty(Async, 0), 0);
        assert_eq!(spawn_effect_scoring_urgency_sla_penalty(Async, -5), 0);
        assert_eq!(
            spawn_effect_scoring_urgency_sla_penalty(Async, 820),
            820 * 20
        );
        assert_eq!(
            spawn_effect_scoring_urgency_sla_penalty(Async, 821),
            821 * 20 + 400_000
        );
        assert_eq!(
            spawn_effect_scoring_urgency_sla_penalty(Async, 461_168_601_842_718_790),
            461_168_601_842_718_790_i64 * 20 + 400_000
        );
        assert_eq!(
            spawn_effect_scoring_urgency_sla_penalty(Async, 461_168_601_842_718_791),
            i64::MAX
        );
        assert_eq!(
            spawn_effect_scoring_urgency_sla_penalty(Async, i64::MAX),
            i64::MAX
        );
    }

    #[test]
    fn failure_prior_cash_and_shield_terms_match_spec() {
        use SpawnEffectScoringDifficulty::{DiffL1, DiffL2, DiffL3};
        use SpawnEffectScoringSkillGrade::{GradeL2, GradeL3};
        use SpawnEffectScoringUrgency::{Async, Interactive};

        assert_eq!(spawn_effect_scoring_clean_failure_penalty(-1), 12_000_000);
        assert_eq!(spawn_effect_scoring_clean_failure_penalty(0), 12_000_000);
        assert_eq!(spawn_effect_scoring_clean_failure_penalty(8_500), 1_800_000);
        assert_eq!(spawn_effect_scoring_clean_failure_penalty(10_000), 0);
        assert_eq!(spawn_effect_scoring_clean_failure_penalty(15_000), 0);

        assert_eq!(spawn_effect_scoring_prior_uncertainty_penalty(true), 0);
        assert_eq!(
            spawn_effect_scoring_prior_uncertainty_penalty(false),
            4_200_000
        );

        assert_eq!(spawn_effect_scoring_cash_tiebreak_penalty(-10), 0);
        assert_eq!(spawn_effect_scoring_cash_tiebreak_penalty(0), 0);
        assert_eq!(spawn_effect_scoring_cash_tiebreak_penalty(19_999), 0);
        assert_eq!(spawn_effect_scoring_cash_tiebreak_penalty(20_000), 1);
        assert_eq!(spawn_effect_scoring_cash_tiebreak_penalty(500_000), 25);

        assert_eq!(spawn_effect_scoring_saturating_add_nonneg(-5, -1), 0);
        assert_eq!(
            spawn_effect_scoring_saturating_add_nonneg(i64::MAX, 1),
            i64::MAX
        );
        assert_eq!(
            spawn_effect_scoring_saturating_add_nonneg(i64::MAX - 3, 10),
            i64::MAX
        );

        // Zero-cash and L3-routed suppress all shield terms.
        assert_eq!(
            spawn_effect_scoring_scarce_pool_shield(
                SpawnEffectScoringCashClass::ZeroCash,
                DiffL1,
                Async,
                GradeL3,
                true,
                SpawnEffectScoringTierCover::L1AndL2Cover,
                SpawnEffectScoringQuotaState::Scarce,
            ),
            0
        );
        assert_eq!(
            spawn_effect_scoring_scarce_pool_shield(
                SpawnEffectScoringCashClass::Paid,
                DiffL3,
                Async,
                GradeL3,
                true,
                SpawnEffectScoringTierCover::L1AndL2Cover,
                SpawnEffectScoringQuotaState::Scarce,
            ),
            0
        );
        // All three shield terms stack to 350_000 + 180_000 + 80_000 = 610_000.
        assert_eq!(
            spawn_effect_scoring_scarce_pool_shield(
                SpawnEffectScoringCashClass::Paid,
                DiffL1,
                Async,
                GradeL3,
                true,
                SpawnEffectScoringTierCover::L1AndL2Cover,
                SpawnEffectScoringQuotaState::Scarce,
            ),
            610_000
        );
        assert_eq!(
            spawn_effect_scoring_scarce_pool_shield(
                SpawnEffectScoringCashClass::Paid,
                DiffL2,
                Interactive,
                GradeL2,
                true,
                SpawnEffectScoringTierCover::L1AndL2Cover,
                SpawnEffectScoringQuotaState::Abundant,
            ),
            0
        );
        assert_eq!(
            spawn_effect_scoring_scarce_pool_shield(
                SpawnEffectScoringCashClass::Paid,
                DiffL2,
                Interactive,
                GradeL3,
                false,
                SpawnEffectScoringTierCover::L2Cover,
                SpawnEffectScoringQuotaState::Scarce,
            ),
            260_000
        );
    }

    #[test]
    fn quota_is_scarce_handles_edges_and_large_pools() {
        assert!(spawn_effect_scoring_quota_is_scarce(0, 0));
        assert!(!spawn_effect_scoring_quota_is_scarce(1, 0));
        assert!(spawn_effect_scoring_quota_is_scarce(0, 4));
        assert!(!spawn_effect_scoring_quota_is_scarce(1, 4));
        assert!(spawn_effect_scoring_quota_is_scarce(1, 5));
        assert!(!spawn_effect_scoring_quota_is_scarce(2, 5));
        assert!(spawn_effect_scoring_quota_is_scarce(24, 100));
        assert!(!spawn_effect_scoring_quota_is_scarce(25, 100));
        // Full huge pool must not falsely trigger scarcity via mul saturation.
        assert!(!spawn_effect_scoring_quota_is_scarce(i64::MAX, i64::MAX));
        assert!(!quota_is_scarce(QuotaFreshness::Fresh {
            remaining_units: u64::MAX,
            total_units: u64::MAX,
            resets_in_secs: None,
        }));
        assert!(quota_is_scarce(QuotaFreshness::Fresh {
            remaining_units: u64::MAX / 4 - 1,
            total_units: u64::MAX,
            resets_in_secs: None,
        }));
        assert!(!quota_is_scarce(QuotaFreshness::Unknown {
            stale_age_secs: None
        }));
        assert!(!quota_is_scarce(QuotaFreshness::Exhausted {
            resets_in_secs: None
        }));
    }

    #[test]
    fn tail_total_secs_saturates_and_respects_evidence() {
        assert_eq!(
            spawn_effect_scoring_tail_total_secs(200, 100, false, 500),
            200
        );
        assert_eq!(
            spawn_effect_scoring_tail_total_secs(200, 100, true, 500),
            600
        );
        assert_eq!(
            spawn_effect_scoring_tail_total_secs(200, 100, true, 50),
            200
        );
        assert_eq!(
            spawn_effect_scoring_tail_total_secs(i64::MAX, 0, true, i64::MAX),
            i64::MAX
        );
        assert_eq!(
            spawn_effect_scoring_tail_total_secs(i64::MAX, 1, true, i64::MAX),
            i64::MAX
        );
    }
}
