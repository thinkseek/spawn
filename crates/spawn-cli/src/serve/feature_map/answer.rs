//! The whole answer of `GET /api/features` ([`feature_map`]): one store's
//! records read once, and one row per mission.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use crate::serve::{BAD_REQUEST, now_ms, objective_missions, open_store, parameter};

use super::ControlPlaneFallback;
use super::chain_proof::{
    SingleTruthContext, attach_chain_proofs, attach_single_truth, merge_into_graph,
    merge_single_truth_into_graph, verify_mission_tasks_crypto,
};
use super::evidence::blocker_for_mission;
use super::main_landings::{MainFacts, MainLandings};
use super::model::Facts;
use super::owner_landings::{GatedFileLanding, MAX_OWNER_PUSHES_READ, owner_file_landings_of};
use super::rollup::{graph_summary, roll_up_domains};
use super::row::derive;
use super::shipped::{shipped_by_deploy, with_deployed};
use super::specs::specs_for_with_fallback;
use super::translate::TranslateService;
use super::values::{counts, first_line, state_rank, text};

/// `GET /api/features`: the feature map of every open objective mission, or
/// of `?mission=<id>`, at most `?limit=<n>` missions (default 10, most 50).
pub(crate) fn feature_map(query: &str) -> Result<Value, String> {
    let mission = parameter(query, "mission")
        .map(|text| {
            text.parse::<i64>()
                .map_err(|_| format!("{BAD_REQUEST}bad mission {text}"))
        })
        .transpose()?;
    let limit = parameter(query, "limit")
        .map(|text| {
            text.parse::<usize>()
                .map_err(|_| format!("{BAD_REQUEST}bad limit {text}"))
        })
        .transpose()?
        .unwrap_or(10)
        .clamp(1, 50);
    let store = open_store()?;
    read_map(&store, mission, limit)
}

/// The answer from one store: the live anchor comes from the whole deploy
/// log (`live_deploy_fact`), not from the display window `deploy_facts(50)`
/// returns, so a burst of failures never hides the deploy that shipped the
/// source. The reads are separate so a test can drive this wiring with a
/// store the way `feature_map` does.
pub(super) fn read_map(
    store: &spawn_postgres::PostgresStore,
    mission: Option<i64>,
    limit: usize,
) -> Result<Value, String> {
    let mut missions = objective_missions(store)?;
    if let Some(wanted) = mission {
        missions.retain(|mission| mission["id"].as_i64() == Some(wanted));
    }
    missions.truncate(limit);
    let undeployed = store
        .scorecard_undeployed_missions()
        .map_err(|error| error.to_string())?;
    with_deployed(&mut missions, &undeployed);
    let verifications = store
        .verification_facts()
        .map_err(|error| error.to_string())?;
    let deployments = store.deploy_facts(50).map_err(|error| error.to_string())?;
    let live_anchor = store
        .live_deploy_fact()
        .map_err(|error| error.to_string())?;
    let blockers = store
        .mission_blockers()
        .map_err(|error| error.to_string())?;
    let owner_file_landings = owner_file_landings_of(&missions, |source| {
        store
            .source_pushes(source, None, MAX_OWNER_PUSHES_READ)
            .ok()
    });
    let fallback_registry = crate::config::feature_registry_override();
    let canonical_spawn_repo = crate::config::canonical_spawn_mission_repo();
    let main_landings = MainLandings::of(&crate::serve::default_feature_coverage_source());
    let main = MainFacts::of(&missions, &main_landings, canonical_spawn_repo.as_deref());
    let control_plane_fallback =
        fallback_registry
            .as_deref()
            .map(|registry| ControlPlaneFallback {
                registry,
                canonical_spawn_repo: canonical_spawn_repo.as_deref(),
            });
    let (trust, trust_err) = match crate::coord_cli::configured_trust_policy() {
        Ok(trust) => (trust, None),
        Err(err) => (None, Some(err)),
    };
    let (cas_dir, cas_err) = match crate::coord_store::cas::ContextCas::locate(None) {
        Ok(dir) => (Some(dir), None),
        Err(err) => (None, Some(err)),
    };
    let config_err = trust_err.or(cas_err);
    let single_truth_by_mission: BTreeMap<i64, SingleTruthContext> = missions
        .iter()
        .filter_map(|m| {
            let id = m["id"].as_i64()?;
            Some((
                id,
                verify_mission_tasks_crypto(
                    store,
                    m,
                    cas_dir.as_deref(),
                    trust.as_ref(),
                    config_err.as_deref(),
                ),
            ))
        })
        .collect();
    Ok(build_with_owner_landings_and_single_truth(
        &missions,
        &verifications,
        &deployments,
        &live_anchor,
        &blockers,
        &owner_file_landings,
        &main,
        control_plane_fallback,
        &single_truth_by_mission,
        now_ms(),
    ))
}

/// No mission's owner landings: the answer of a read without them.
#[cfg(test)]
pub(super) static NO_OWNER_FILE_LANDINGS: BTreeMap<i64, BTreeMap<String, GatedFileLanding>> =
    BTreeMap::new();

/// No release landings: the answer of a host that reads a source tree.
#[cfg(test)]
pub(super) static NO_MAIN_LANDINGS: MainLandings = MainLandings::NoRelease;

/// The whole answer, from already-read records: pure apart from the
/// mapping files `mission_row` reads.
#[cfg(test)]
pub(super) fn build(
    missions: &[Value],
    verification: &Value,
    deployments: &Value,
    live_anchor: &Value,
    blockers: &Value,
    now: i64,
) -> Value {
    build_with_owner_landings(
        missions,
        verification,
        deployments,
        live_anchor,
        blockers,
        &NO_OWNER_FILE_LANDINGS,
        now,
    )
}

#[cfg(test)]
pub(super) fn build_with_owner_landings(
    missions: &[Value],
    verification: &Value,
    deployments: &Value,
    live_anchor: &Value,
    blockers: &Value,
    owner_file_landings: &BTreeMap<i64, BTreeMap<String, GatedFileLanding>>,
    now: i64,
) -> Value {
    build_with_owner_landings_and_fallback(
        missions,
        verification,
        deployments,
        live_anchor,
        blockers,
        owner_file_landings,
        &MainFacts::of(missions, &NO_MAIN_LANDINGS, None),
        None,
        now,
    )
}

/// `build`, with each mission's gated owner landings per repo file, main's
/// release-built landings and an optional control-plane
/// `SPAWN_FEATURE_REGISTRY` read-only fallback.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) fn build_with_owner_landings_and_fallback(
    missions: &[Value],
    verification: &Value,
    deployments: &Value,
    live_anchor: &Value,
    blockers: &Value,
    owner_file_landings: &BTreeMap<i64, BTreeMap<String, GatedFileLanding>>,
    main: &MainFacts<'_>,
    fallback: Option<ControlPlaneFallback<'_>>,
    now: i64,
) -> Value {
    let empty_single_truth = BTreeMap::new();
    build_with_owner_landings_and_single_truth(
        missions,
        verification,
        deployments,
        live_anchor,
        blockers,
        owner_file_landings,
        main,
        fallback,
        &empty_single_truth,
        now,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_with_owner_landings_and_single_truth(
    missions: &[Value],
    verification: &Value,
    deployments: &Value,
    live_anchor: &Value,
    blockers: &Value,
    owner_file_landings: &BTreeMap<i64, BTreeMap<String, GatedFileLanding>>,
    main: &MainFacts<'_>,
    fallback: Option<ControlPlaneFallback<'_>>,
    single_truth_by_mission: &BTreeMap<i64, SingleTruthContext>,
    now: i64,
) -> Value {
    let facts = Facts {
        landings: verification["landings"]
            .as_array()
            .map_or(&[], Vec::as_slice),
        verifications: verification["verifications"]
            .as_array()
            .map_or(&[], Vec::as_slice),
        deployments: deployments.as_array().map_or(&[], Vec::as_slice),
        anchor: live_anchor.as_object().map(|_| live_anchor),
        blockers: blockers.as_array().map_or(&[], Vec::as_slice),
        owner_file_landings,
        main_landings: &main.by_mission,
    };
    let rows: Vec<Value> = missions
        .iter()
        .map(|mission| mission_row(mission, &facts, fallback, single_truth_by_mission))
        .collect();
    // The commit this backend's feature data is bound to: the verified
    // release landings head on a snapshot host, else the newest successful
    // deploy's head on a live host. The web injects its own build head and
    // prompts a PWA update when the two differ, so a new backend never keeps
    // serving a stale cached shell.
    let server_build_head = main.landings.build_head().map(str::to_owned).or_else(|| {
        live_anchor
            .get("head")
            .and_then(Value::as_str)
            .filter(|head| !head.is_empty())
            .map(str::to_owned)
    });
    let mut answer = json!({
        "generated_at_ms": now,
        // The newest deploy of any outcome (the display window), and the
        // newest successful one over the whole log (the live anchor), so the
        // page can say what it stands on.
        "deploy": facts.deployments.first().cloned().unwrap_or(Value::Null),
        "live_anchor": live_anchor.clone(),
        // The release-built landings of main the files-only capabilities
        // stand on, or why there are none.
        "main_landings": main.landings.json(),
        "server_build_head": server_build_head,
        "missions": rows,
    });
    TranslateService::global().enrich_map_response(&mut answer);
    answer
}

fn is_missing_backlog_error(error: Option<&str>) -> bool {
    let Some(msg) = error else {
        return false;
    };
    msg.contains("No such file or directory")
        || msg.contains("os error 2")
        || msg.contains("not found")
}

fn backlog_display(
    mission: &Value,
    mapping: &Value,
    has_features: bool,
) -> (Value, &'static str, Value) {
    let fallback_active = mapping["fallback"].as_bool() == Some(true);
    let suppress_missing_backlog = fallback_active
        && mapping["error"].is_null()
        && has_features
        && is_missing_backlog_error(mission["backlog_error"].as_str());
    let backlog_error = if suppress_missing_backlog {
        Value::Null
    } else {
        mission["backlog_error"].clone()
    };
    let backlog_mode = if suppress_missing_backlog {
        "control_plane_registry"
    } else if !backlog_error.is_null() {
        "error"
    } else if mission["backlog_fallback"].as_bool() == Some(true) {
        "local_fallback"
    } else {
        "local"
    };
    let backlog_configured_path = mission
        .get("backlog_configured_path")
        .filter(|value| !value.is_null())
        .cloned()
        .unwrap_or_else(|| {
            if suppress_missing_backlog {
                mission["backlog"].clone()
            } else {
                Value::Null
            }
        });
    (backlog_error, backlog_mode, backlog_configured_path)
}

/// One mission's capabilities, counts, blocker and mapping.
fn mission_row(
    mission: &Value,
    facts: &Facts,
    fallback: Option<ControlPlaneFallback<'_>>,
    single_truth_by_mission: &BTreeMap<i64, SingleTruthContext>,
) -> Value {
    let id = mission["id"].as_i64().unwrap_or_default();
    let (specs, mapping) = specs_for_with_fallback(mission, fallback);
    // A mission supports the dependency-truth enrichment exactly when its
    // mapping is a readable code feature registry/file (a configured
    // `objectives.features`, the main-mirror registry, or the control-plane
    // registry fallback). A plain objectives mapping — e.g. Mission #2's
    // non-code Media board, which names no `--features` registry — has no
    // `/api/features/truth?mission=<id>` target (the route answers 400
    // `no_features_registry`); the web uses this flag to render the clean
    // non-code state instead of fetching and showing the red error.
    let truth_supported = mapping.get("kind").and_then(Value::as_str) == Some("file");
    let mut features: Vec<Value> = specs
        .iter()
        .map(|spec| derive(spec, mission, facts))
        .collect();
    roll_up_domains(&specs, &mut features);
    let chain_summary = attach_chain_proofs(&specs, mission, &mut features);
    let default_ctx = SingleTruthContext::default();
    let truth_ctx = single_truth_by_mission.get(&id).unwrap_or(&default_ctx);
    let single_truth_summary = attach_single_truth(&specs, facts.anchor, truth_ctx, &mut features);
    // Planned first, then implemented, verified, live: the page's columns.
    features.sort_by(|left, right| {
        state_rank(&left["state"])
            .cmp(&state_rank(&right["state"]))
            .then_with(|| {
                text(&left["title"])
                    .to_lowercase()
                    .cmp(&text(&right["title"]).to_lowercase())
            })
            .then_with(|| text(&left["id"]).cmp(text(&right["id"])))
    });
    let covered: BTreeSet<u32> = specs
        .iter()
        .flat_map(|spec| spec.objectives.iter().copied())
        .collect();
    let unmapped: Vec<Value> = mission["objectives"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|objective| {
            let number = u32::try_from(objective["id"].as_u64()?).ok()?;
            (!covered.contains(&number)).then(|| {
                json!({
                    "id": number,
                    "objective": number,
                    "title": objective["title"],
                    "status": objective["status"],
                })
            })
        })
        .collect();
    let blocker = facts
        .blockers
        .iter()
        .find(|blocker| blocker["id"].as_i64() == Some(id))
        .and_then(|blocker| blocker_for_mission(blocker, mission, facts));
    let (backlog_error, backlog_mode, backlog_configured_path) =
        backlog_display(mission, &mapping, !features.is_empty());
    json!({
        "id": id,
        "text": mission["text"],
        "state": mission["state"],
        "halted": mission["halted"],
        "baseline": mission["baseline"],
        "sources": mission["sources"],
        "gate": mission["gate"],
        "accept": mission["accept"],
        "resident": mission["resident"],
        "gate_rejections": mission["gate_rejections"],
        "gate_aborts": mission["gate_aborts"],
        "backlog": mission["backlog"],
        "backlog_mode": backlog_mode,
        "backlog_configured_path": backlog_configured_path,
        // A backlog that cannot be read leaves the fallback empty: say so
        // rather than render four empty columns as "no capabilities". When
        // a read-only control-plane registry fallback supplies the mission's
        // capabilities cleanly on a host without that historical path, keep
        // the configured path metadata without flashing a false-alarm error.
        "backlog_error": backlog_error,
        // The mission is a person's request (origin `human`): the owner's
        // provenance for every capability inside it.
        "source": {"kind": "mission", "ref": format!("mission:{id}"),
                   "url": Value::Null, "title": first_line(text(&mission["text"])),
                   "native": true, "linked": true},
        "mapping": mapping,
        // Closed-union discriminator for the web's MissionFeatureModel:
        // false for non-code (objectives-only) missions that have no truth
        // registry to fetch. Older servers omit it; the web defaults to true.
        "truth_supported": truth_supported,
        "blocker": blocker,
        "shipped_by_deploy": shipped_by_deploy(mission),
        "counts": counts(&features),
        "graph": merge_single_truth_into_graph(
            merge_into_graph(graph_summary(&specs), &chain_summary),
            &single_truth_summary,
        ),
        "features": features,
        "unmapped": unmapped,
    })
}
