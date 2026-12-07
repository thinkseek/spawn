#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use serde_json::{Value, json};

use super::ControlPlaneFallback;
use super::answer::{
    NO_MAIN_LANDINGS, NO_OWNER_FILE_LANDINGS, build, build_with_owner_landings,
    build_with_owner_landings_and_fallback, read_map,
};
use super::main_landings::{MainFacts, MainLandings, MissionMain};
use super::mapping::{parse_mapping, parse_mapping_declared};
use super::model::{Facts, Native, Source, Spec};
use super::owner_landings::{
    FirstParentCommit, GatedFileLanding, GatedLandingWindow, applied_gated_windows,
    attribute_gated_file_landings, cached_file_landings, first_parent_log, owner_file_landings_of,
    parse_first_parent_log, source_file_landings,
};
use super::provenance::Declared;
use super::rollup::graph_summary;
use super::row::derive;
use super::shipped::{shipped_by_deploy, with_deployed};
use super::specs::{fallback_specs, read_mapping, specs_for, specs_for_with_fallback};
use super::truth::{TruthCache, TruthCacheKey, compute_or_get_truth_answer};
use super::truth_target::{resolve_truth_target, with_test_default_project};

mod chain_proof_e2e;
mod contract;
mod control_plane;
mod deploys;
mod first_parent;
mod graph;
mod main_landings;
mod mapping;
mod owner_landings;
mod records;
mod registry;
mod rollup;
mod states;
mod translate;
mod truth;
mod verifications;

fn spec(id: &str, objectives: &[u32]) -> Spec {
    Spec {
        id: id.to_string(),
        title: format!("Feature {id}"),
        summary: None,
        parent: None,
        kind: "capability".to_string(),
        tags: Vec::new(),
        files: Vec::new(),
        relations: Vec::new(),
        objectives: objectives.to_vec(),
        sources: objectives
            .iter()
            .map(|objective| Source {
                kind: "objective".to_string(),
                reference: format!("objective:4/{objective:03}"),
                url: None,
                title: None,
                native: Some(Native::Objective {
                    mission: 4,
                    objective: *objective,
                }),
            })
            .collect(),
        verification: None,
    }
}

fn mission() -> serde_json::Value {
    json!({
        "id": 4, "text": "Spawn RSI", "state": "active", "sources": ["/m/missions/spawn.git"],
        "gate": "/g", "accept": "gate", "halted": null, "baseline": "b",
        "features_file": null, "backlog": "/backlog",
        "objectives": [
            {"id": 1, "title": "One", "status": "open", "landings": [], "solved_on_base": null},
            {"id": 2, "title": "Two", "status": "solved", "landings": [],
             "solved_on_base": null},
            {"id": 3, "title": "Three", "status": "solved", "landings": [],
             "solved_on_base": null},
            {"id": 4, "title": "Four", "status": "solved", "landings": [],
             "solved_on_base": null},
            {"id": 5, "title": "Five", "status": "open", "landings": [], "solved_on_base": null},
        ],
        "tasks": [
            {"id": 20, "state": "landed", "kind": "ephemeral", "agent_id": "a20",
             "session_id": "s20", "objective": 2, "revisions": 0, "candidate": "c2",
             "base": "b2", "updated_at_ms": 100, "review_note": null, "gates": [],
             "created_by": "spawn-integrate", "brief": "objective 2"},
            {"id": 30, "state": "landed", "kind": "ephemeral", "agent_id": "a30",
             "session_id": "s30", "objective": 3, "revisions": 0, "candidate": "c3",
             "base": "b3", "updated_at_ms": 200, "review_note": null, "gates": [],
             "created_by": "spawn-integrate", "brief": "objective 3"},
            {"id": 40, "state": "landed", "kind": "ephemeral", "agent_id": "a40",
             "session_id": "s40", "objective": 4, "revisions": 0, "candidate": "c4",
             "base": "b4", "updated_at_ms": 300, "review_note": null, "gates": [],
             "created_by": "human", "brief": "the owner asked for feature four"},
            {"id": 50, "state": "accepted", "kind": "ephemeral", "agent_id": "a50",
             "session_id": "s50", "objective": 5, "revisions": 1, "candidate": null,
             "base": null, "updated_at_ms": 400, "review_note": "ok", "gates": [],
             "created_by": "spawn_supervisor", "brief": "objective 5"},
        ],
    })
}

/// No mission's release landings.
static NO_MAIN_BY_MISSION: std::collections::BTreeMap<i64, MissionMain<'static>> =
    std::collections::BTreeMap::new();

/// The main landings of a host that serves no release.
fn no_main() -> MainFacts<'static> {
    MainFacts::of(&[], &NO_MAIN_LANDINGS, None)
}

fn facts_of<'a>(
    landings: &'a [serde_json::Value],
    verifications: &'a [serde_json::Value],
    deployments: &'a [serde_json::Value],
    blockers: &'a [serde_json::Value],
) -> Facts<'a> {
    // The anchor is the newest success in the list, unless a test says
    // otherwise (`facts_anchored`).
    let anchor = deployments.iter().find(|deploy| deploy["ok"] == true);
    Facts {
        landings,
        verifications,
        deployments,
        anchor,
        blockers,
        owner_file_landings: &NO_OWNER_FILE_LANDINGS,
        main_landings: &NO_MAIN_BY_MISSION,
    }
}

/// [`facts_of`] with a live anchor that the display window does not
/// hold: what the store reads over the whole deploy log.
fn facts_anchored<'a>(
    landings: &'a [serde_json::Value],
    verifications: &'a [serde_json::Value],
    deployments: &'a [serde_json::Value],
    anchor: &'a serde_json::Value,
    blockers: &'a [serde_json::Value],
) -> Facts<'a> {
    Facts {
        landings,
        verifications,
        deployments,
        anchor: Some(anchor),
        blockers,
        owner_file_landings: &NO_OWNER_FILE_LANDINGS,
        main_landings: &NO_MAIN_BY_MISSION,
    }
}

/// The gated owner landing 453cc1413 as the live store recorded it:
/// `source.moved` at 1795494391336, `deploy.finished` at 1795494516507.
const OWNER_LANDED_AT_MS: i64 = 1_795_494_391_336;
const OWNER_DEPLOYED_AT_MS: i64 = 1_795_494_516_507;
const OWNER_LANDED_COMMIT: &str = "453cc14134a1bd51459f0358bbc131eaf225a3bb";

fn owner_landing_at(
    path: &str,
) -> std::collections::BTreeMap<i64, std::collections::BTreeMap<String, GatedFileLanding>> {
    let landing = GatedFileLanding {
        event: 230_404,
        at_ms: OWNER_LANDED_AT_MS,
        commit: OWNER_LANDED_COMMIT.to_string(),
        request: Some(230_398),
        reason: Some("Fix GitHub Issue #75".to_string()),
    };
    let files = std::collections::BTreeMap::from([(path.to_string(), landing)]);
    std::collections::BTreeMap::from([(4, files)])
}

fn deploy_at(at_ms: i64) -> Value {
    json!({"event": 230_500, "at_ms": at_ms, "ok": true, "head": OWNER_LANDED_COMMIT,
           "by": "landing", "reason": ""})
}
