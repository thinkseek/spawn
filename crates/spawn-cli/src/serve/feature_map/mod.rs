//! Feature map (`GET /api/features` and `GET /api/features/truth`).

use std::path::Path;

mod answer;
#[rustfmt::skip]
pub mod baseline_ttl_fence_verified;
mod cairn_proof;
mod chain_proof;
#[rustfmt::skip]
pub mod feature_truth_rollup_verified;
mod fields;
mod graph;
mod mapping;
mod model;
mod provenance;
mod runtime_obs;
mod sources;
mod spawn_repo;
mod specs;
mod translate;
mod truth;
mod truth_target;

#[cfg(test)]
mod tests;

pub(crate) use answer::{feature_map, read_map};
pub(crate) use runtime_obs::{MAX_FUTURE_CLOCK_SKEW_MS, resolve_ca_proofs};
pub(super) use spawn_repo::is_spawn_repo_mission_with;
pub(super) use specs::resolve;
pub(crate) use specs::validate_file;
pub(crate) use truth::build_truth_payload;
pub(in crate::serve) use truth::feature_truth_answer;
#[cfg(test)]
pub(in crate::serve) use truth_target::with_test_default_project;

#[derive(Clone, Copy)]
pub(super) struct ControlPlaneFallback<'a> {
    pub(super) registry: &'a Path,
    pub(super) canonical_spawn_repo: Option<&'a Path>,
}

/// Unified proof-chain health for `evaluation.proof_chain`: Cairn kernels,
/// single-truth feature counts (aggregated from `chain_proof`), and the worst
/// baseline TTL state across the latest feature-map missions.
pub(crate) fn proof_chain_snapshot(store: &spawn_postgres::PostgresStore) -> serde_json::Value {
    use serde_json::{Value, json};
    let cairn = cairn_proof::summary();
    let (counts, missions, ttl_state, reanchor) = match answer::read_map(store, None, 10) {
        Ok(map) => aggregate_truth_health(&map),
        Err(_) => (Value::Null, 0u64, Value::Null, ReanchorSnapshot::default()),
    };
    json!({
        "cairn_kernels_verified": cairn["kernels_ok"],
        "cairn_kernels_total": cairn["kernels_total"],
        "cairn_verified_ok": cairn["verified_ok"],
        "feature_truth_counts": counts,
        "feature_missions": missions,
        "baseline_ttl_state": ttl_state,
        "blocking_task_id": reanchor.blocking_task_id,
        "baseline_signed": reanchor.baseline_signed,
        "remediation_hint": reanchor.remediation_hint,
    })
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ReanchorSnapshot {
    blocking_task_id: Option<i64>,
    baseline_signed: Option<bool>,
    remediation_hint: Option<String>,
}

fn reanchor_rank(blocking_task_id: Option<i64>, baseline_signed: Option<bool>) -> u8 {
    match (blocking_task_id.is_some(), baseline_signed) {
        (true, Some(false)) => 3,
        (true, _) => 2,
        (false, Some(false)) => 1,
        (false, Some(true) | None) => 0,
    }
}

fn ttl_rank(state: &str) -> u8 {
    match state {
        "expired" => 3,
        "missing_timestamp" => 2,
        "rollback_grace" => 1,
        _ => 0,
    }
}

fn aggregate_truth_health(
    map: &serde_json::Value,
) -> (serde_json::Value, u64, serde_json::Value, ReanchorSnapshot) {
    use serde_json::{Value, json};
    let missions = map["missions"].as_array().map_or(&[][..], Vec::as_slice);
    let (mut undefined, mut unproven, mut verified, mut live, mut drift) =
        (0u64, 0u64, 0u64, 0u64, 0u64);
    let mut worst: Option<&str> = None;
    let mut best_reanchor: Option<(u8, ReanchorSnapshot)> = None;
    for mission in missions {
        let counts = &mission["graph"]["single_truth_counts"];
        undefined += counts["undefined"].as_u64().unwrap_or(0);
        unproven += counts["unproven"].as_u64().unwrap_or(0);
        verified += counts["verified"].as_u64().unwrap_or(0);
        live += counts["live"].as_u64().unwrap_or(0);
        drift += counts["unverified_live_drift"].as_u64().unwrap_or(0);
        if let Some(state) = mission["release_evidence"]["baseline"]["ttl_state"].as_str()
            && worst.is_none_or(|cur| ttl_rank(state) > ttl_rank(cur))
        {
            worst = Some(state);
        }
        if let Some(reanchor) = mission["release_evidence"]["reanchor"].as_object() {
            let blocking_task_id = reanchor.get("blocking_task_id").and_then(Value::as_i64);
            let baseline_signed = reanchor.get("baseline_signed").and_then(Value::as_bool);
            let remediation_hint = reanchor
                .get("remediation_hint")
                .and_then(Value::as_str)
                .map(str::to_string);
            let rank = reanchor_rank(blocking_task_id, baseline_signed);
            if best_reanchor
                .as_ref()
                .is_none_or(|(cur_rank, _)| rank > *cur_rank)
            {
                best_reanchor = Some((
                    rank,
                    ReanchorSnapshot {
                        blocking_task_id,
                        baseline_signed,
                        remediation_hint,
                    },
                ));
            }
        }
    }
    let counts = if missions.is_empty() {
        Value::Null
    } else {
        json!({
            "undefined": undefined, "unproven": unproven, "verified": verified,
            "live": live, "unverified_live_drift": drift,
        })
    };
    let ttl = worst.map_or(Value::Null, |s| json!(s));
    let reanchor = best_reanchor.map_or_else(ReanchorSnapshot::default, |(_, r)| r);
    (counts, missions.len() as u64, ttl, reanchor)
}

#[cfg(test)]
mod reanchor_tests {
    use serde_json::json;

    use super::{ReanchorSnapshot, aggregate_truth_health};

    #[test]
    fn aggregate_truth_health_picks_worst_reanchor_diagnostics() {
        let sha = "c".repeat(40);
        let hint = format!("spawn features verify --commit {sha}");
        let map = json!({
            "missions": [
                {
                    "graph": {"single_truth_counts": {"live": 5}},
                    "release_evidence": {
                        "baseline": {"ttl_state": "fresh"},
                        "reanchor": {
                            "blocking_task_id": null,
                            "baseline_signed": true,
                            "remediation_hint": null
                        }
                    }
                },
                {
                    "graph": {"single_truth_counts": {"unproven": 53}},
                    "release_evidence": {
                        "baseline": {"ttl_state": "missing_timestamp"},
                        "reanchor": {
                            "blocking_task_id": 29,
                            "baseline_signed": false,
                            "remediation_hint": hint
                        }
                    }
                }
            ]
        });
        let (_, count, ttl, reanchor) = aggregate_truth_health(&map);
        assert_eq!(count, 2);
        assert_eq!(ttl, json!("missing_timestamp"));
        assert_eq!(
            reanchor,
            ReanchorSnapshot {
                blocking_task_id: Some(29),
                baseline_signed: Some(false),
                remediation_hint: Some(format!("spawn features verify --commit {sha}")),
            }
        );

        let healthy = json!({
            "missions": [{
                "graph": {"single_truth_counts": {"live": 53}},
                "release_evidence": {
                    "baseline": {"ttl_state": "fresh"},
                    "reanchor": {
                        "blocking_task_id": null,
                        "baseline_signed": true,
                        "remediation_hint": null
                    }
                }
            }]
        });
        let (_, count, ttl, reanchor) = aggregate_truth_health(&healthy);
        assert_eq!(count, 1);
        assert_eq!(ttl, json!("fresh"));
        assert_eq!(
            reanchor,
            ReanchorSnapshot {
                blocking_task_id: None,
                baseline_signed: Some(true),
                remediation_hint: None,
            }
        );
    }

    #[test]
    fn reanchor_diagnostics_reports_legacy_gap_and_healthy_states() {
        use std::collections::BTreeSet;

        use spawn_core::coord::{BaselineAttestationStatement, Sha256, Text};
        use spawn_core::id::CommitId;

        use super::chain_proof::{
            BaselineTtlState, SingleTruthContext, UnverifiedLandedTask, VerifiedBaseline,
            reanchor_diagnostics,
        };

        let target = "a".repeat(40);
        let older = "b".repeat(40);
        let make_baseline = |commit: &str| VerifiedBaseline {
            statement: BaselineAttestationStatement {
                commit: CommitId::new(commit).expect("commit"),
                registry_digest: Sha256::of(b"reg"),
                verifier_digest: Sha256::of(b"ver"),
                signer: Text::new("orb-gate").expect("signer"),
                issued_at_ms: Some(1_000),
                results: Vec::new(),
            },
            digest: Sha256::of(b"stmt"),
            at_ms: Some(1_000),
            ttl_state: BaselineTtlState::Fresh,
            expires_at_ms: 10_000,
        };
        let expected_hint = format!("spawn features verify --commit {target}");

        let gap_ctx = SingleTruthContext {
            mission_baseline: Some(target.clone()),
            blocking_task_id: Some(29),
            ..Default::default()
        };
        let gap = reanchor_diagnostics(&gap_ctx, Some(&target));
        assert_eq!(gap.blocking_task_id, Some(29));
        assert!(!gap.baseline_signed);
        assert_eq!(
            gap.remediation_hint.as_deref(),
            Some(expected_hint.as_str())
        );

        let unverified_ctx = SingleTruthContext {
            mission_baseline: Some(target.clone()),
            unverified_landed_tasks: vec![
                UnverifiedLandedTask {
                    task_id: 41,
                    objective: None,
                    touched_files_set: BTreeSet::new(),
                    commit: None,
                    landed_commit: None,
                },
                UnverifiedLandedTask {
                    task_id: 29,
                    objective: None,
                    touched_files_set: BTreeSet::new(),
                    commit: None,
                    landed_commit: None,
                },
            ],
            ..Default::default()
        };
        let inferred = reanchor_diagnostics(&unverified_ctx, Some(&target));
        assert_eq!(inferred.blocking_task_id, Some(29));
        assert!(!inferred.baseline_signed);
        assert_eq!(
            inferred.remediation_hint.as_deref(),
            Some(expected_hint.as_str())
        );

        let stale_anchor_ctx = SingleTruthContext {
            mission_baseline: Some(target.clone()),
            baseline: Some(make_baseline(&older)),
            blocking_task_id: Some(29),
            ..Default::default()
        };
        let stale = reanchor_diagnostics(&stale_anchor_ctx, Some(&target));
        assert_eq!(stale.blocking_task_id, Some(29));
        assert!(!stale.baseline_signed);
        assert_eq!(
            stale.remediation_hint.as_deref(),
            Some(expected_hint.as_str())
        );

        let no_target = reanchor_diagnostics(&SingleTruthContext::default(), None);
        assert_eq!(no_target.blocking_task_id, None);
        assert!(!no_target.baseline_signed);
        assert_eq!(no_target.remediation_hint, None);

        let healthy_direct_ctx = SingleTruthContext {
            mission_baseline: Some(target.clone()),
            baseline: Some(make_baseline(&target)),
            ..Default::default()
        };
        let healthy_direct = reanchor_diagnostics(&healthy_direct_ctx, Some(&target));
        assert_eq!(healthy_direct.blocking_task_id, None);
        assert!(healthy_direct.baseline_signed);
        assert_eq!(healthy_direct.remediation_hint, None);

        let carried_ctx = SingleTruthContext {
            mission_baseline: Some(target.clone()),
            baseline: Some(make_baseline(&older)),
            verified_chain_anchor: Some(older),
            verified_chain_head: Some(target.clone()),
            ..Default::default()
        };
        let carried = reanchor_diagnostics(&carried_ctx, Some(&target));
        assert_eq!(carried.blocking_task_id, None);
        assert!(carried.baseline_signed);
        assert_eq!(carried.remediation_hint, None);
    }
}
