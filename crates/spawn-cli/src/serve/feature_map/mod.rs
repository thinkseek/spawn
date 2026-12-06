//! The feature map: what Spawn's missions say they can do, and how far each
//! capability has actually got.
//!
//! A capability is a stable name (`id`) with one or more of a mission's
//! backlog objectives, and optionally the GitHub issues and pull requests
//! that carry it. The mapping is identities and links only: it never holds
//! a status. Every status is derived when the page reads, from the records
//! that already exist:
//!
//! - **planned**: no `task.landed` and no `objective.solved` record for any
//!   objective the capability names. A merged PR, an accepted task and a
//!   reviewed one are none of them a landing;
//! - **implemented**: a landing (or `objective.solved`: the objective's
//!   scenario passes at the base) exists. This is code on the source, not a
//!   product anybody has looked at;
//! - **verified**: after the newest landing of every landed objective, the
//!   newest `objective.verified` for that objective is `pass` (`spawn
//!   verify`'s rule, the same one `spawn verify list` and `/api/verifications`
//!   read);
//! - **live**: a `deploy.finished` with `ok` true was recorded after the
//!   capability's newest landing, on a mission whose source Spawn's own
//!   deploy ships. A mission no deploy ships (a product deployed outside
//!   Spawn) is never called live: the map says live is not observable
//!   instead of guessing.
//!
//! `state` is only as far as the least advanced objective the capability
//! names: every named objective must have landed before the capability is
//! implemented, and a landed objective without a pass after its newest
//! landing holds the capability at implemented. Each stage is evidence of a
//! different kind, and the four booleans are independent: a capability can
//! be live and never verified (the deploy shipped unverified work), and it
//! is shown as live with its verification evidence beside it. What the map
//! never does is call a landing, a merge or a review live.
//!
//! The mapping is a mission's `objectives.features`, an absolute path (or
//! one relative to the mission's backlog) to a JSON file. A capability
//! names provenance sources, native or external; an `objective` source is
//! what decides its state:
//!
//! ```json
//! {"features": [
//!   {"id": "feature-map", "title": "Feature map",
//!    "summary": "planned, implemented, verified and live capabilities",
//!    "sources": [
//!      {"kind": "objective", "objective": 488},
//!      {"kind": "issue", "ref": "63", "title": "a feature map",
//!       "url": "https://github.com/thinkseek/spawn/issues/63"},
//!      {"kind": "pr", "ref": "69",
//!       "url": "https://github.com/thinkseek/spawn/pull/69"},
//!      {"kind": "mission", "mission": 7},
//!      {"kind": "task", "task": 544},
//!      {"kind": "request", "ref": "owner-2026-11-21"}
//!    ]}
//! ]}
//! ```
//!
//! The native kinds (`objective`, `mission`, `task`, `verification`,
//! `deploy`) link the records Spawn already holds, by a stable reference
//! (`objective:4/488`, `mission:7`, `task:544`, `verification:4/488`,
//! `deploy:1234`); every other kind is an external reference with a stable
//! `ref` and an optional http(s) `url`. The page also adds the native
//! sources that exist whether or not the file names them: each objective,
//! each task a person assigned, each verification and the deploy that made
//! the capability live. Two sources with one reference are one source; an
//! objective belongs to one capability. A source is never a state: external
//! content, a merged PR or a person's request does not change what the
//! records prove.
//!
//! The mapping may also be the project's curated feature registry
//! (`docs/feature-map/registry.json`, `"schema_version": 1`): its nodes'
//! `parent`, `kind`, `files` and `relations` draw the hierarchy, and each
//! node's `provenance` lists become its sources. `"<mission>/<number>"`
//! objectives of this mission are native `objective` sources (a parent and
//! its child may share one); other objective names, non-numeric tasks and
//! deploys, agents, commits, tests, artifacts and discussions are links.
//!
//! Without a mapping, each backlog objective is a capability of its own.
//! A mapping that cannot be read falls back to the objectives and names the
//! error: the page stays useful, and the gap is visible.
//!
//! `GET /api/features[?mission=<id>][&limit=<missions>]` answers the map;
//! the Features view (`#/features`) draws it. Both are read-only.

use std::path::Path;

mod answer;
mod chain_proof;
mod evidence;
mod fields;
mod file_landing;
mod graph;
mod main_landings;
mod mapping;
mod model;
mod owner_landings;
mod provenance;
mod rollup;
mod row;
mod shipped;
mod source_rows;
mod sources;
mod spawn_repo;
mod specs;
mod stages;
mod translate;
mod truth;
mod truth_target;
mod values;

#[cfg(test)]
mod tests;

pub(crate) use answer::feature_map;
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
