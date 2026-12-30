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
