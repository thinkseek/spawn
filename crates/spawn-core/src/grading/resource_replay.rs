//! Sanitized historical replay evaluation comparing [`select_resource`] against
//! the recorded baseline router (issue #737).
//!
//! Strictly isolates counterfactual estimates (for tasks where the new router
//! switched resources) from observed production outcomes so estimated projections
//! never masquerade as realized gains.

use serde::{Deserialize, Serialize};

use super::FrictionBucket;
use super::resource_router::{
    ResourceCandidate, ResourceRoutingRequest, RoutingPolicy, SharedQuotaPool, rounded_bps,
    rounded_div, select_resource,
};

/// Observed terminal verdict on one sanitized historical task record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum ReplayVerdict {
    /// Passed first time with zero quality rejections.
    FirstPass {},
    /// Required quality-driven rework before closing or cancelling.
    QualityRework {
        /// Number of quality rework rounds recorded.
        rework_rounds: u32,
    },
    /// Failed/interrupted by infrastructure friction; excluded from model quality.
    InfraFault {
        /// Closed friction bucket.
        bucket: FrictionBucket,
    },
    /// Unjudged (e.g. cancelled cleanly or still in flight).
    Unjudged {},
}

/// Observed actual outcome recorded under the baseline router for one task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedTaskOutcome {
    /// Quality vs infrastructure verdict.
    pub verdict: ReplayVerdict,
    /// Observed wall-clock delivery time in seconds, if closed and measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_secs: Option<u64>,
    /// Observed incremental cash spend in micro-USD, if measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incremental_cash_micro_usd: Option<u64>,
}

/// One sanitized historical task input for [`evaluate_replay`].
/// Carries only opaque `task_key` (never raw briefs, secrets, or user PII).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SanitizedReplayRecord {
    /// Opaque sanitized task identifier (e.g. `task-0001`).
    pub task_key: String,
    /// Dispatch timestamp in Unix epoch milliseconds.
    pub dispatched_at_ms: i64,
    /// Preset originally selected by the baseline router.
    pub baseline_preset_id: String,
    /// Node originally selected by the baseline router, if recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_node_name: Option<String>,
    /// Observed production outcome under the baseline router.
    pub observed: ObservedTaskOutcome,
    /// Request constraints active at dispatch time (`policy` is overridden by `evaluate_replay`).
    pub request: ResourceRoutingRequest,
    /// Candidate set available at dispatch time.
    pub candidates: Vec<ResourceCandidate>,
    /// Shared quota pool snapshot available at dispatch time.
    #[serde(default)]
    pub pools: Vec<SharedQuotaPool>,
}

/// Nearest-rank delivery time quantiles in seconds (integer-only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeQuantiles {
    /// Number of measured samples contributing to these quantiles.
    pub count: u64,
    /// 50th percentile (median) in seconds.
    pub p50_secs: u64,
    /// 90th percentile in seconds.
    pub p90_secs: u64,
    /// 95th percentile in seconds.
    pub p95_secs: u64,
}

/// Compute exact nearest-rank `p50`, `p90`, `p95` over non-empty durations.
pub fn compute_time_quantiles(durations_secs: &[u64]) -> Option<TimeQuantiles> {
    if durations_secs.is_empty() {
        return None;
    }
    let mut sorted = durations_secs.to_vec();
    sorted.sort_unstable();
    let pick = |pct: usize| -> u64 {
        let rank = (sorted.len() * pct).div_ceil(100);
        sorted[rank.saturating_sub(1).min(sorted.len() - 1)]
    };
    Some(TimeQuantiles {
        count: u64::try_from(sorted.len()).unwrap_or(u64::MAX),
        p50_secs: pick(50),
        p90_secs: pick(90),
        p95_secs: pick(95),
    })
}

/// Sample coverage accounting for a historical replay run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaySampleCoverage {
    /// Total sanitized historical records replayed.
    pub total_records: u64,
    /// Records judged on model quality (infra faults and unjudged excluded).
    pub judged_records: u64,
    /// Records excluded from quality rate due to infrastructure faults.
    pub infra_fault_excluded: u64,
    /// Records where the new router selected an eligible candidate.
    pub evaluable_records: u64,
    /// Records where the new router had zero eligible candidates.
    pub zero_candidate_records: u64,
    /// Records where the new router agreed with baseline (directly observed outcome).
    pub same_choice_records: u64,
    /// Records where the new router switched resources (counterfactual estimate only).
    pub switched_choice_records: u64,
    /// Records with measured observed delivery time.
    pub delivery_time_measured: u64,
    /// Records with measured observed incremental cash spend.
    pub incremental_spend_measured: u64,
    /// Share of `total_records` that were evaluable, in basis points.
    pub coverage_bps: u32,
}

/// Strictly observed (factual) metrics over a set of historical records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedMetrics {
    /// Judged task count in this slice (infra faults excluded).
    pub judged_count: u64,
    /// First-pass task count in this slice.
    pub first_pass_count: u64,
    /// Observed first-pass rate in basis points (`None` if `judged_count == 0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_pass_bps: Option<u32>,
    /// Observed delivery time quantiles (`p50`/`p90`/`p95`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_time_quantiles: Option<TimeQuantiles>,
    /// Sum of observed incremental cash spend in micro-USD.
    pub total_incremental_cash_micro_usd: u64,
    /// Number of records with measured incremental cash spend.
    pub measured_spend_count: u64,
}

/// Counterfactual estimates strictly isolated from observed outcomes so model
/// projections can never masquerade as realized production gains.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CounterfactualEstimateSection {
    /// Explicit label stating these figures are counterfactual estimates, not observed outcomes.
    pub disclaimer: String,
    /// Number of tasks where the new router chose a different resource than baseline.
    pub switched_count: u64,
    /// What baseline actually achieved (observed) on those exact switched tasks.
    pub baseline_on_switched_observed: ObservedMetrics,
    /// Counterfactual estimated first-pass rate on switched tasks, in basis points.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_switched_first_pass_bps: Option<u32>,
    /// Counterfactual estimated delivery time quantiles on switched tasks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_switched_delivery_quantiles: Option<TimeQuantiles>,
    /// Counterfactual estimated incremental cash spend on switched tasks, in micro-USD.
    pub estimated_switched_incremental_cash_micro_usd: u64,
    /// Counterfactual estimated subscription opportunity cost on switched tasks, in micro-USD.
    pub estimated_switched_opportunity_micro_usd: u64,
    /// Share of all evaluable tasks whose outcome in a combined projection is counterfactual (bps).
    pub counterfactual_share_bps: u32,
}

/// Complete comparison report produced by [`evaluate_replay`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayEvaluationReport {
    /// Policy evaluated against baseline.
    pub policy: RoutingPolicy,
    /// Detailed sample coverage and matched-vs-switched counts.
    pub sample_coverage: ReplaySampleCoverage,
    /// Observed production metrics achieved by the baseline router across all records.
    pub baseline_observed: ObservedMetrics,
    /// Observed production metrics on records where the new router matched baseline (0% counterfactual).
    pub router_matched_observed: ObservedMetrics,
    /// Strictly isolated counterfactual estimates for records where the new router switched resources.
    pub counterfactual_estimates: CounterfactualEstimateSection,
}

#[derive(Default)]
struct ReplayAccum {
    baseline_obs: Vec<ObservedTaskOutcome>,
    matched_obs: Vec<ObservedTaskOutcome>,
    switched_baseline_obs: Vec<ObservedTaskOutcome>,
    judged_records: u64,
    infra_fault_excluded: u64,
    evaluable_records: u64,
    zero_candidate_records: u64,
    same_choice_records: u64,
    switched_choice_records: u64,
    delivery_time_measured: u64,
    incremental_spend_measured: u64,
    cf_fp_sum_bps: u64,
    cf_fp_count: u64,
    cf_durations: Vec<u64>,
    cf_cash_sum: u64,
    cf_opp_sum: u64,
}

/// Replay a batch of sanitized historical records under `policy` and compare
/// against the recorded baseline router. Observed metrics and counterfactual
/// estimates are kept in strictly separate fields.
pub fn evaluate_replay(
    records: &[SanitizedReplayRecord],
    policy: RoutingPolicy,
) -> ReplayEvaluationReport {
    let mut acc = ReplayAccum::default();
    for record in records {
        step_replay(&mut acc, record, policy);
    }
    let total_records = u64::try_from(records.len()).unwrap_or(u64::MAX);
    ReplayEvaluationReport {
        policy,
        sample_coverage: ReplaySampleCoverage {
            total_records,
            judged_records: acc.judged_records,
            infra_fault_excluded: acc.infra_fault_excluded,
            evaluable_records: acc.evaluable_records,
            zero_candidate_records: acc.zero_candidate_records,
            same_choice_records: acc.same_choice_records,
            switched_choice_records: acc.switched_choice_records,
            delivery_time_measured: acc.delivery_time_measured,
            incremental_spend_measured: acc.incremental_spend_measured,
            coverage_bps: rounded_bps(acc.evaluable_records, total_records).unwrap_or(0),
        },
        baseline_observed: summarize_observed(&acc.baseline_obs),
        router_matched_observed: summarize_observed(&acc.matched_obs),
        counterfactual_estimates: CounterfactualEstimateSection {
            disclaimer: "Counterfactual model estimates for tasks where the new router chose a different resource than baseline; never observed production outcomes.".to_string(),
            switched_count: acc.switched_choice_records,
            baseline_on_switched_observed: summarize_observed(&acc.switched_baseline_obs),
            estimated_switched_first_pass_bps: (acc.cf_fp_count > 0).then(|| {
                u32::try_from(rounded_div(acc.cf_fp_sum_bps, acc.cf_fp_count).min(10_000))
                    .unwrap_or(10_000)
            }),
            estimated_switched_delivery_quantiles: compute_time_quantiles(&acc.cf_durations),
            estimated_switched_incremental_cash_micro_usd: acc.cf_cash_sum,
            estimated_switched_opportunity_micro_usd: acc.cf_opp_sum,
            counterfactual_share_bps: rounded_bps(
                acc.switched_choice_records,
                acc.evaluable_records,
            )
            .unwrap_or(0),
        },
    }
}

fn step_replay(acc: &mut ReplayAccum, record: &SanitizedReplayRecord, policy: RoutingPolicy) {
    acc.baseline_obs.push(record.observed);
    match record.observed.verdict {
        ReplayVerdict::FirstPass {} | ReplayVerdict::QualityRework { .. } => {
            acc.judged_records = acc.judged_records.saturating_add(1);
        }
        ReplayVerdict::InfraFault { .. } => {
            acc.infra_fault_excluded = acc.infra_fault_excluded.saturating_add(1);
        }
        ReplayVerdict::Unjudged {} => {}
    }
    if record.observed.delivery_secs.is_some() {
        acc.delivery_time_measured = acc.delivery_time_measured.saturating_add(1);
    }
    if record.observed.incremental_cash_micro_usd.is_some() {
        acc.incremental_spend_measured = acc.incremental_spend_measured.saturating_add(1);
    }

    let mut req = record.request.clone();
    req.policy = policy;
    let decision = select_resource(
        &req,
        &record.candidates,
        &record.pools,
        record.dispatched_at_ms,
    );
    let Some(selected) = decision.selected else {
        acc.zero_candidate_records = acc.zero_candidate_records.saturating_add(1);
        return;
    };
    acc.evaluable_records = acc.evaluable_records.saturating_add(1);

    let same_preset = selected.summary.preset_id == record.baseline_preset_id;
    let same_node = record
        .baseline_node_name
        .as_deref()
        .is_none_or(|node| node == selected.summary.node_name);
    if same_preset && same_node {
        acc.same_choice_records = acc.same_choice_records.saturating_add(1);
        acc.matched_obs.push(record.observed);
    } else {
        acc.switched_choice_records = acc.switched_choice_records.saturating_add(1);
        acc.switched_baseline_obs.push(record.observed);
        acc.cf_fp_sum_bps = acc
            .cf_fp_sum_bps
            .saturating_add(u64::from(selected.summary.estimate.first_pass_bps));
        acc.cf_fp_count = acc.cf_fp_count.saturating_add(1);
        acc.cf_durations
            .push(selected.summary.estimate.time.total_expected_secs);
        acc.cf_cash_sum = acc
            .cf_cash_sum
            .saturating_add(selected.summary.estimate.cost.incremental_cash_micro_usd);
        acc.cf_opp_sum = acc.cf_opp_sum.saturating_add(
            selected
                .summary
                .estimate
                .cost
                .subscription_opportunity_micro_usd,
        );
    }
}

fn summarize_observed(outcomes: &[ObservedTaskOutcome]) -> ObservedMetrics {
    let mut judged = 0u64;
    let mut first_pass = 0u64;
    let mut durations = Vec::new();
    let mut cash_sum = 0u64;
    let mut spend_count = 0u64;

    for outcome in outcomes {
        match outcome.verdict {
            ReplayVerdict::FirstPass {} => {
                judged = judged.saturating_add(1);
                first_pass = first_pass.saturating_add(1);
            }
            ReplayVerdict::QualityRework { .. } => {
                judged = judged.saturating_add(1);
            }
            ReplayVerdict::InfraFault { .. } | ReplayVerdict::Unjudged {} => {}
        }
        if let Some(secs) = outcome.delivery_secs {
            durations.push(secs);
        }
        if let Some(cash) = outcome.incremental_cash_micro_usd {
            cash_sum = cash_sum.saturating_add(cash);
            spend_count = spend_count.saturating_add(1);
        }
    }

    ObservedMetrics {
        judged_count: judged,
        first_pass_count: first_pass,
        first_pass_bps: rounded_bps(first_pass, judged),
        delivery_time_quantiles: compute_time_quantiles(&durations),
        total_incremental_cash_micro_usd: cash_sum,
        measured_spend_count: spend_count,
    }
}

#[cfg(test)]
mod tests {
    use super::super::SkillGrade;
    use super::super::resource_router::BillingSpec;
    use super::super::resource_router::tests::{NOW_MS, candidate, node, preset, stats};
    use super::*;

    fn sample_replay_records() -> Vec<SanitizedReplayRecord> {
        let p_old = candidate(
            "old@n1",
            preset("old", "agy", "cheap-old", SkillGrade::L2, 5),
            BillingSpec::PayPerUse {
                per_pass_cash_micro_usd: Some(80_000),
            },
            node("n1", 4, 0),
            stats(10, 4, 15, 180, 260),
        );
        let p_new = candidate(
            "new@n1",
            preset("new", "claude", "reliable-new", SkillGrade::L2, 20),
            BillingSpec::PayPerUse {
                per_pass_cash_micro_usd: Some(120_000),
            },
            node("n1", 4, 0),
            stats(10, 9, 1, 120, 90),
        );
        let cands = vec![p_old, p_new];
        vec![
            SanitizedReplayRecord {
                task_key: "task-0001".to_string(),
                dispatched_at_ms: NOW_MS,
                baseline_preset_id: "old".to_string(),
                baseline_node_name: Some("n1".to_string()),
                observed: ObservedTaskOutcome {
                    verdict: ReplayVerdict::QualityRework { rework_rounds: 2 },
                    delivery_secs: Some(500),
                    incremental_cash_micro_usd: Some(240_000),
                },
                request: ResourceRoutingRequest::default(),
                candidates: cands.clone(),
                pools: Vec::new(),
            },
            SanitizedReplayRecord {
                task_key: "task-0002".to_string(),
                dispatched_at_ms: NOW_MS + 1_000,
                baseline_preset_id: "new".to_string(),
                baseline_node_name: Some("n1".to_string()),
                observed: ObservedTaskOutcome {
                    verdict: ReplayVerdict::FirstPass {},
                    delivery_secs: Some(160),
                    incremental_cash_micro_usd: Some(120_000),
                },
                request: ResourceRoutingRequest::default(),
                candidates: cands.clone(),
                pools: Vec::new(),
            },
            SanitizedReplayRecord {
                task_key: "task-0003".to_string(),
                dispatched_at_ms: NOW_MS + 2_000,
                baseline_preset_id: "old".to_string(),
                baseline_node_name: Some("n1".to_string()),
                observed: ObservedTaskOutcome {
                    verdict: ReplayVerdict::InfraFault {
                        bucket: FrictionBucket::ControllerHostFault {},
                    },
                    delivery_secs: Some(300),
                    incremental_cash_micro_usd: None,
                },
                request: ResourceRoutingRequest::default(),
                candidates: cands,
                pools: Vec::new(),
            },
        ]
    }

    #[test]
    fn replay_evaluation_reports_quantiles_coverage_and_isolates_counterfactuals() {
        let records = sample_replay_records();
        let report = evaluate_replay(&records, RoutingPolicy::Auto);
        assert_eq!(report.sample_coverage.total_records, 3);
        assert_eq!(report.sample_coverage.judged_records, 2);
        assert_eq!(report.sample_coverage.infra_fault_excluded, 1);
        assert_eq!(report.sample_coverage.evaluable_records, 3);
        assert_eq!(report.sample_coverage.same_choice_records, 1);
        assert_eq!(report.sample_coverage.switched_choice_records, 2);
        assert_eq!(report.sample_coverage.coverage_bps, 10_000);

        assert_eq!(report.baseline_observed.first_pass_bps, Some(5_000));
        let bq = report.baseline_observed.delivery_time_quantiles.unwrap();
        assert_eq!((bq.p50_secs, bq.p90_secs, bq.p95_secs), (300, 500, 500));
        assert_eq!(
            report.baseline_observed.total_incremental_cash_micro_usd,
            360_000
        );

        assert_eq!(report.router_matched_observed.judged_count, 1);
        assert_eq!(report.router_matched_observed.first_pass_bps, Some(10_000));
        assert_eq!(
            report
                .router_matched_observed
                .total_incremental_cash_micro_usd,
            120_000
        );

        assert_eq!(report.counterfactual_estimates.switched_count, 2);
        assert!(
            report
                .counterfactual_estimates
                .disclaimer
                .contains("never observed")
        );
        assert_eq!(
            report
                .counterfactual_estimates
                .estimated_switched_first_pass_bps,
            Some(9_000)
        );
        assert_eq!(
            report
                .counterfactual_estimates
                .baseline_on_switched_observed
                .first_pass_bps,
            Some(0)
        );
        assert_eq!(
            report.counterfactual_estimates.counterfactual_share_bps,
            6_667
        );
    }
}
