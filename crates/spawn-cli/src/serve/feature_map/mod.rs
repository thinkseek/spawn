//! Feature map (`GET /api/features` and `GET /api/features/truth`).

use std::path::Path;

mod answer;
mod baseline_ttl_fence_verified;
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
    let (counts, missions, ttl_state) = match answer::read_map(store, None, 10) {
        Ok(map) => aggregate_truth_health(&map),
        Err(_) => (Value::Null, 0u64, Value::Null),
    };
    json!({
        "cairn_kernels_verified": cairn["kernels_ok"],
        "cairn_kernels_total": cairn["kernels_total"],
        "cairn_verified_ok": cairn["verified_ok"],
        "feature_truth_counts": counts,
        "feature_missions": missions,
        "baseline_ttl_state": ttl_state,
    })
}

fn ttl_rank(state: &str) -> u8 {
    match state {
        "expired" => 3,
        "missing_timestamp" => 2,
        "rollback_grace" => 1,
        _ => 0,
    }
}

fn aggregate_truth_health(map: &serde_json::Value) -> (serde_json::Value, u64, serde_json::Value) {
    use serde_json::{Value, json};
    let missions = map["missions"].as_array().map_or(&[][..], Vec::as_slice);
    let (mut undefined, mut unproven, mut verified, mut live, mut drift) =
        (0u64, 0u64, 0u64, 0u64, 0u64);
    let mut worst: Option<&str> = None;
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
    (counts, missions.len() as u64, ttl)
}
