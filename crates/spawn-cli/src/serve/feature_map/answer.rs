//! The whole answer of `GET /api/features` ([`feature_map`]): one store's
//! records read once, and one single-truth row per mission.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};
use spawn_postgres::SourceMovedEdge;

use crate::serve::{BAD_REQUEST, err, feature_missions, now_ms, open_store, parameter};

use super::ControlPlaneFallback;
use super::chain_proof::{
    SingleTruthContext, VerifyClock, VerifyEnv, attach_single_truth, merge_single_truth_into_graph,
    mission_release_evidence, verify_mission_tasks_crypto,
};
use super::graph::graph_summary;
use super::model::{Native, Source, Spec};
use super::sources::release_build_head;
use super::specs::specs_for_with_fallback;
use super::translate::TranslateService;

const MAX_MAIN_RED_FAILURES: usize = 5;

/// The first line of `text`, trimmed and at most 200 characters.
pub(super) fn first_line(text: &str) -> String {
    text.lines()
        .next()
        .unwrap_or_default()
        .trim()
        .chars()
        .take(200)
        .collect()
}

fn non_empty_trimmed(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn short_commit(commit: &Value) -> String {
    commit
        .as_str()
        .map(|s| s.chars().take(12).collect())
        .unwrap_or_default()
}

fn truth_rank(kind: &Value) -> u8 {
    match kind.as_str() {
        Some("undefined") => 0,
        Some("unproven") => 1,
        Some("verified") => 2,
        Some("live") => 3,
        Some("unverified_live_drift") => 4,
        _ => 5,
    }
}

/// `GET /api/features`: the feature map of every open Git mission, or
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
    let mut answer = read_map(&store, mission, limit)?;
    TranslateService::global().enrich_map_response(&mut answer);
    Ok(answer)
}

/// The answer from one store: the live anchor comes from the whole deploy
/// log (`live_deploy_fact`), not from the display window `deploy_facts(50)`
/// returns, so a burst of failures never hides the deploy that shipped the
/// source. The reads are separate so a test can drive this wiring with a
/// store the way `feature_map` does. Untranslated: pure reads, no thread.
pub(crate) fn read_map(
    store: &spawn_postgres::PostgresStore,
    mission: Option<i64>,
    limit: usize,
) -> Result<Value, String> {
    let mut missions = feature_missions(store)?;
    if let Some(wanted) = mission {
        missions.retain(|mission| mission["id"].as_i64() == Some(wanted));
    }
    missions.truncate(limit);
    let deployments = store.deploy_facts(50).map_err(|error| error.to_string())?;
    let live_anchor = store
        .live_deploy_fact()
        .map_err(|error| error.to_string())?;
    let blockers = store
        .mission_blockers()
        .map_err(|error| error.to_string())?;
    let sources: BTreeSet<&str> = missions.iter().filter_map(first_source).collect();
    let sources: Vec<&str> = sources.into_iter().collect();
    // The page missions are already loaded as full rows (the same
    // `mission_rows!` shape the old `source_missions` returned), so only the
    // siblings outside the page are re-fetched: closed/dropped missions and
    // open peers truncated out by `?mission=`/`?limit=`. They come back as a
    // lean landed-only projection. Excluding every loaded id is what keeps
    // both the full page and the filtered/truncated page exact.
    let exclude_ids: Vec<i64> = missions.iter().filter_map(|m| m["id"].as_i64()).collect();
    let extra_siblings = store.source_missions(&sources, &exclude_ids).map_err(err)?;
    let siblings: Vec<&Value> = missions
        .iter()
        .chain(extra_siblings.as_array().into_iter().flatten())
        .collect();
    let moves = store.source_moved_transitions(&sources).map_err(err)?;
    let fallback_registry = crate::config::feature_registry_override();
    let canonical_spawn_repo = crate::config::canonical_spawn_mission_repo();
    let release_head = release_build_head(&crate::serve::default_feature_coverage_source());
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
    let cas_dir = crate::coord_store::cas::ContextCas::locate(None)
        .ok()
        .filter(|dir| dir.join(spawn_cas::CAS_MARKER).is_file());
    let now = now_ms();
    let verify_env = VerifyEnv {
        cas_dir: cas_dir.as_deref(),
        trust: trust.as_ref(),
        config_error: trust_err.as_deref(),
        clock: VerifyClock::from_env(now),
    };
    let single_truth_by_mission: BTreeMap<i64, SingleTruthContext> = missions
        .iter()
        .filter_map(|m| {
            let id = m["id"].as_i64()?;
            let stream = shared_stream(m, &siblings, &moves);
            Some((
                id,
                verify_mission_tasks_crypto(
                    store,
                    m,
                    stream,
                    anchor_for(m, Some(&live_anchor), canonical_spawn_repo.as_deref()),
                    &verify_env,
                ),
            ))
        })
        .collect();
    Ok(build_map(
        &missions,
        &deployments,
        &live_anchor,
        &blockers,
        release_head.as_deref(),
        control_plane_fallback,
        canonical_spawn_repo.as_deref(),
        &single_truth_by_mission,
        now,
    ))
}

/// `mission`'s first source, the one its landings move.
fn first_source(mission: &Value) -> Option<&str> {
    mission["sources"][0].as_str().filter(|s| !s.is_empty())
}

/// The shared-source proof stream for one displayed mission: every sibling
/// row on its first source (the page's full rows plus the lean rows of
/// siblings outside the page), all of their landed tasks, the source's
/// recorded `source.moved` edges and the peer mission ids. This reproduces
/// exactly the view the former full `source_missions` fetch assembled, so
/// the lean extra projection cannot change verification.
pub(super) fn shared_stream<'a, 'm>(
    mission: &Value,
    siblings: &[&'a Value],
    moves: &'m BTreeMap<String, Vec<SourceMovedEdge>>,
) -> Option<(Vec<&'a Value>, &'m [SourceMovedEdge], Vec<i64>)> {
    let source = first_source(mission)?;
    let mut shared: Vec<&'a Value> = siblings
        .iter()
        .copied()
        .filter(|sibling| first_source(sibling) == Some(source))
        .collect();
    // The former `SOURCE_MISSIONS` aggregate ordered rows by mission id;
    // the page+extra concatenation is not globally sorted, so restore that
    // order (peer ids feed the baseline/attestation reads).
    shared.sort_by_key(|sibling| sibling["id"].as_i64().unwrap_or(i64::MAX));
    let landed: Vec<&'a Value> = shared
        .iter()
        .flat_map(|sibling| sibling["tasks"].as_array().into_iter().flatten())
        .filter(|task| task["state"] == "landed")
        .collect();
    let peers: Vec<i64> = shared
        .iter()
        .filter_map(|sibling| sibling["id"].as_i64())
        .collect();
    let move_slice: &[SourceMovedEdge] = moves.get(source).map_or(&[][..], Vec::as_slice);
    Some((landed, move_slice, peers))
}

/// `anchor` only for a Spawn mission: Spawn's deploys never anchor another project.
fn anchor_for<'a>(
    mission: &Value,
    anchor: Option<&'a Value>,
    canonical: Option<&std::path::Path>,
) -> Option<&'a Value> {
    anchor.filter(|_| super::is_spawn_repo_mission_with(mission, canonical))
}

#[cfg(test)]
pub(super) fn build(
    missions: &[Value],
    deployments: &Value,
    live_anchor: &Value,
    blockers: &Value,
    now: i64,
) -> Value {
    let empty_single_truth = BTreeMap::new();
    build_map(
        missions,
        deployments,
        live_anchor,
        blockers,
        None,
        None,
        Some(std::path::Path::new("/m/missions/spawn.git")),
        &empty_single_truth,
        now,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) fn build_with_fallback(
    missions: &[Value],
    deployments: &Value,
    live_anchor: &Value,
    blockers: &Value,
    release_head: Option<&str>,
    fallback: Option<ControlPlaneFallback<'_>>,
    single_truth_by_mission: &BTreeMap<i64, SingleTruthContext>,
    now: i64,
) -> Value {
    build_map(
        missions,
        deployments,
        live_anchor,
        blockers,
        release_head,
        fallback,
        fallback.and_then(|fallback| fallback.canonical_spawn_repo),
        single_truth_by_mission,
        now,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_map(
    missions: &[Value],
    deployments: &Value,
    live_anchor: &Value,
    blockers: &Value,
    release_head: Option<&str>,
    fallback: Option<ControlPlaneFallback<'_>>,
    canonical: Option<&std::path::Path>,
    single_truth_by_mission: &BTreeMap<i64, SingleTruthContext>,
    now: i64,
) -> Value {
    let deployments = deployments.as_array().map_or(&[][..], Vec::as_slice);
    let anchor = live_anchor.as_object().map(|_| live_anchor);
    let blockers = blockers.as_array().map_or(&[][..], Vec::as_slice);
    let rows: Vec<Value> = missions
        .iter()
        .map(|mission| {
            mission_row(
                mission,
                deployments,
                anchor_for(mission, anchor, canonical),
                blockers,
                fallback,
                single_truth_by_mission,
            )
        })
        .collect();
    // The commit this backend's feature data is bound to: the precomputed
    // release snapshot head on a snapshot host, else the newest successful
    // deploy's head on a live host. The web compares its baked client build
    // head against this field to prompt an update when a newer release lands.
    let server_build_head = release_head
        .map(str::trim)
        .filter(|head| !head.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            live_anchor
                .get("head")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|head| !head.is_empty())
                .map(str::to_owned)
        });
    json!({
        "generated_at_ms": now,
        "deploy": deployments.first().cloned().unwrap_or(Value::Null),
        "live_anchor": live_anchor.clone(),
        "server_build_head": server_build_head,
        "missions": rows,
    })
}

fn is_missing_backlog_error(error: Option<&str>) -> bool {
    let Some(msg) = error else {
        return false;
    };
    msg.contains("No such file or directory")
        || msg.contains("os error 2")
        || msg.contains("not found")
        // No mirror on this host, and no snapshot of the backlog yet.
        || msg.contains("not a mirror of its own")
}

fn backlog_display(
    mission: &Value,
    mapping: &Value,
    has_features: bool,
) -> (Value, &'static str, Value) {
    let fallback_active =
        mapping["fallback"].as_bool() == Some(true) || mapping["live"].as_bool() == Some(true);
    let suppress_missing_backlog = fallback_active
        && mapping["error"].is_null()
        && has_features
        && is_missing_backlog_error(mission["backlog_error"].as_str());
    let backlog_error = if suppress_missing_backlog {
        Value::Null
    } else {
        mission["backlog_error"].clone()
    };
    let backlog_mode = if mission["objectives"].is_null() {
        "none"
    } else if suppress_missing_backlog {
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

fn main_red_failures(value: &Value) -> (usize, Vec<String>) {
    let Some(items) = value.as_array() else {
        return (0, Vec::new());
    };
    let total = items.len();
    let mut names = Vec::with_capacity(total.min(MAX_MAIN_RED_FAILURES));
    for item in items {
        let label = non_empty_trimmed(item).or_else(|| non_empty_trimmed(&item["test"]));
        let Some(name) = label else {
            continue;
        };
        if !names.iter().any(|seen| seen == name) {
            names.push(name.to_string());
            if names.len() >= MAX_MAIN_RED_FAILURES {
                break;
            }
        }
    }
    (total, names)
}

fn blocker_for_mission(blocker: &Value, mission: &Value, anchor: Option<&Value>) -> Option<Value> {
    if blocker["halt"].is_object() {
        return Some(json!({
            "kind": "mission_halted",
            "reason": blocker["halt"]["reason"],
            "event": blocker["halt"]["event"],
            "at_ms": blocker["halt"]["at_ms"],
        }));
    }
    if blocker["paused"].is_object() {
        return Some(json!({
            "kind": "mission_paused",
            "reason": blocker["paused"]["reason"],
            "event": blocker["paused"]["event"],
            "at_ms": blocker["paused"]["at_ms"],
        }));
    }
    if blocker["main_red"].is_object() {
        let red = &blocker["main_red"];
        let red_main = non_empty_trimmed(&red["main"]);
        let red_ms = red["red_ms"].as_i64();
        let mission_baseline = non_empty_trimmed(&mission["baseline"]);
        let deployed_head = anchor.and_then(|anchor| {
            if anchor["ok"].as_bool() != Some(true) {
                return None;
            }
            let head = non_empty_trimmed(&anchor["head"])?;
            match (anchor["at_ms"].as_i64(), red_ms) {
                (Some(deployed_ms), Some(recorded_ms)) if deployed_ms > recorded_ms => Some(head),
                _ => None,
            }
        });
        let deploy_moved = red_main.is_some_and(|rm| deployed_head.is_some_and(|dh| dh != rm));
        let baseline_moved = red_main.is_some_and(|rm| mission_baseline.is_some_and(|mb| mb != rm));
        let stale = deploy_moved || baseline_moved;
        let current_main = if deploy_moved {
            deployed_head
        } else if baseline_moved {
            mission_baseline
        } else {
            mission_baseline.or(deployed_head)
        };
        let (failure_count, failures) = main_red_failures(&red["failures"]);
        return Some(json!({
            "kind": "main_red",
            "scenario": red["scenario"],
            "main": red_main.map_or(Value::Null, |m| json!(m)),
            "current_main": current_main.map_or(Value::Null, |m| json!(m)),
            "stale": stale,
            "since_ms": red["since_ms"],
            "red_ms": red["red_ms"],
            "probed_ms": red["probed_ms"],
            "failure_count": failure_count,
            "failures": failures,
        }));
    }
    None
}

fn source_linked(source: &Source, mission: &Value, deployments: &[Value]) -> bool {
    match &source.native {
        None | Some(Native::Verification { .. }) => false,
        Some(Native::Objective { objective, .. }) => mission["objectives"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|row| row["id"].as_u64() == Some(u64::from(*objective))),
        Some(Native::Mission(id)) => mission["id"].as_i64() == Some(*id),
        Some(Native::Task(task)) => mission["tasks"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|row| row["id"].as_i64() == Some(*task)),
        Some(Native::Deploy(event)) => deployments
            .iter()
            .any(|deploy| deploy["event"].as_i64() == Some(*event)),
    }
}

fn native_title(native: Option<&Native>, mission: &Value, deployments: &[Value]) -> Option<String> {
    match native? {
        Native::Objective { objective, .. } => mission["objectives"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|row| row["id"].as_u64() == Some(u64::from(*objective)))
            .and_then(|row| row["title"].as_str())
            .map(str::to_string),
        Native::Mission(id) if mission["id"].as_i64() == Some(*id) => {
            Some(first_line(mission["text"].as_str().unwrap_or_default()))
        }
        Native::Mission(id) => Some(format!("mission {id}")),
        Native::Task(task) => mission["tasks"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|row| row["id"].as_i64() == Some(*task))
            .map(|row| first_line(row["brief"].as_str().unwrap_or_default())),
        Native::Verification { .. } => None,
        Native::Deploy(event) => deployments
            .iter()
            .find(|deploy| deploy["event"].as_i64() == Some(*event))
            .map(|deploy| format!("deploys {}", short_commit(&deploy["head"]))),
    }
}

fn sources_json(spec: &Spec, mission: &Value, deployments: &[Value]) -> Vec<Value> {
    let mut out = Vec::with_capacity(spec.sources.len());
    let mut seen = BTreeSet::new();
    for source in &spec.sources {
        if !seen.insert(source.reference.clone()) {
            continue;
        }
        let linked = source_linked(source, mission, deployments);
        let title = source
            .title
            .clone()
            .or_else(|| native_title(source.native.as_ref(), mission, deployments));
        out.push(json!({
            "kind": source.kind,
            "ref": source.reference,
            "url": source.url,
            "title": title,
            "native": source.native.is_some(),
            "linked": linked,
        }));
    }
    out
}

/// A capability's `objective_rows`: each objective it names, bound to the
/// mission's row for it when the backlog holds one, and a row of nulls when
/// it does not (a stale id or a backlog this host cannot read).
fn objective_rows(spec: &Spec, mission: &Value) -> Vec<Value> {
    let by_id: BTreeMap<u64, &Value> = mission["objectives"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| row["id"].as_u64().map(|id| (id, row)))
        .collect();
    spec.objectives
        .iter()
        .map(|id| {
            let row = by_id.get(&u64::from(*id));
            let field = |name: &str| {
                row.and_then(|row| row.get(name))
                    .cloned()
                    .unwrap_or(Value::Null)
            };
            json!({
                "id": id,
                "title": field("title"),
                "status": field("status"),
                "adt_contract": field("adt_contract"),
            })
        })
        .collect()
}

fn spec_row(spec: &Spec, mission: &Value, deployments: &[Value]) -> Value {
    json!({
        "id": spec.id,
        "title": spec.title,
        "summary": spec.summary,
        "parent": spec.parent,
        "kind": spec.kind,
        "tags": spec.tags,
        "files": spec.files,
        "relations": spec.relations.iter().map(|rel| json!({
            "kind": rel.kind,
            "target": rel.target,
            "label": rel.label,
        })).collect::<Vec<_>>(),
        "objectives": spec.objectives,
        "objective_rows": objective_rows(spec, mission),
        "sources": sources_json(spec, mission, deployments),
        "verification": spec.verification,
        "derives_from": spec.derives_from,
    })
}

/// One mission's capabilities, single-truth verdicts, blocker and mapping.
fn mission_row(
    mission: &Value,
    deployments: &[Value],
    anchor: Option<&Value>,
    blockers: &[Value],
    fallback: Option<ControlPlaneFallback<'_>>,
    single_truth_by_mission: &BTreeMap<i64, SingleTruthContext>,
) -> Value {
    let id = mission["id"].as_i64().unwrap_or_default();
    let (specs, intent, mapping) = specs_for_with_fallback(mission, fallback);
    let truth_supported = mapping.get("kind").and_then(Value::as_str) == Some("file");
    let mut features: Vec<Value> = specs
        .iter()
        .map(|spec| spec_row(spec, mission, deployments))
        .collect();
    let default_ctx = SingleTruthContext::default();
    let truth_ctx = single_truth_by_mission.get(&id).unwrap_or(&default_ctx);
    let single_truth_summary = attach_single_truth(&specs, anchor, truth_ctx, &mut features);

    features.sort_by(|left, right| {
        truth_rank(&left["single_truth"]["kind"])
            .cmp(&truth_rank(&right["single_truth"]["kind"]))
            .then_with(|| {
                left["title"]
                    .as_str()
                    .unwrap_or_default()
                    .to_lowercase()
                    .cmp(&right["title"].as_str().unwrap_or_default().to_lowercase())
            })
            .then_with(|| {
                left["id"]
                    .as_str()
                    .unwrap_or_default()
                    .cmp(right["id"].as_str().unwrap_or_default())
            })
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
                    "adt_contract": objective.get("adt_contract").cloned().unwrap_or(Value::Null),
                })
            })
        })
        .collect();
    let blocker = blockers
        .iter()
        .find(|blocker| blocker["id"].as_i64() == Some(id))
        .and_then(|blocker| blocker_for_mission(blocker, mission, anchor));
    let release_evidence = mission_release_evidence(
        mission,
        anchor,
        truth_ctx,
        &single_truth_summary,
        blocker.as_ref(),
    );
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
        "backlog_error": backlog_error,
        "source": {
            "kind": "mission",
            "ref": format!("mission:{id}"),
            "url": Value::Null,
            "title": first_line(mission["text"].as_str().unwrap_or_default()),
            "native": true,
            "linked": true,
        },
        "mapping": mapping,
        "intent": intent,
        "truth_supported": truth_supported,
        "blocker": blocker,
        "release_evidence": release_evidence,
        "graph": merge_single_truth_into_graph(graph_summary(&specs), &single_truth_summary),
        "features": features,
        "unmapped": unmapped,
    })
}
