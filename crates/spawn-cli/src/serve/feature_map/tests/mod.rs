#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use serde_json::json;

use super::ControlPlaneFallback;
use super::answer::{MapOptions, build, build_with_fallback, read_map};
use super::graph::graph_summary;
use super::mapping::{parse_mapping, parse_mapping_declared};
use super::model::Native;
use super::provenance::Declared;
use super::specs::{fallback_specs, read_mapping, specs_for, specs_for_with_fallback};
use super::truth::{TruthCache, compute_or_get_truth_answer};
use super::truth_target::{resolve_truth_target, with_test_default_project};

mod baseline;
mod cairn_proof;
mod chain_proof_e2e;
mod contract;
mod control_plane;
mod graph;
mod mapping;
mod perf_p3_dedup;
mod records;
mod registry;
mod translate;
mod truth;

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
