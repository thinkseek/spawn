//! The feature map (`GET /api/features` and `GET /api/features/truth`):
//! single-truth capability statuses derived strictly from the curated registry
//! (`docs/feature-map/registry.json`), cryptographic `verify_chain` proofs over
//! PG + D6 CAS + Ed25519 trust anchors, and the live deploy anchor.

use std::path::Path;

mod answer;
mod chain_proof;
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
pub(super) use spawn_repo::is_spawn_repo_mission_with;
pub(super) use specs::resolve;
pub(crate) use specs::validate_file;
/// The exact `/api/features/truth` payload builder, reused by the
/// `spawn features truth` release-packaging CLI so the staged
/// `feature-truth.json` matches the route schema.
pub(crate) use truth::build_truth_payload;
pub(in crate::serve) use truth::feature_truth_answer;
#[cfg(test)]
pub(in crate::serve) use truth_target::with_test_default_project;

/// Control-plane read-only fallback configuration: the release registry path
/// and the deployment's canonical Spawn mission bare repository path.
#[derive(Clone, Copy)]
pub(super) struct ControlPlaneFallback<'a> {
    pub(super) registry: &'a Path,
    pub(super) canonical_spawn_repo: Option<&'a Path>,
}
