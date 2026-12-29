//! `GET /api/features` ([`feature_map`]): one store read, one single-truth row per mission.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use serde_json::{Value, json};
use spawn_core::coord::Sha256;
use spawn_core::feature_coverage::EffectProbe;
use spawn_core::feature_priority::{
    CapabilityInput, CapabilityPriority, ChainTier, EffectProbeState, GitChurn, LiveSignals,
    PriorityBand, score_capabilities,
};
use spawn_postgres::{SourceMovedEdge, TaskFriction};

use crate::objectives::cached_git_churn;

use crate::serve::{
    BAD_REQUEST, err, feature_missions_for, now_ms, open_store, parameter, trimmed,
};

use super::ControlPlaneFallback;
use super::chain_proof::{
    AttestationCache, LivePromotionPolicy, SingleTruthContext, VerifyClock, VerifyEnv,
    attach_single_truth, merge_single_truth_into_graph, mission_release_evidence, short_commit,
    trust_policy_digest, verify_mission_tasks_crypto,
};
use super::graph::graph_summary;
use super::model::{Native, Spec};
use super::sources::release_build_head;
use super::specs::specs_for_with_fallback;
use super::translate::TranslateService;

const MAX_MAIN_RED_FAILURES: usize = 5;

#[derive(Clone, Copy)]
pub(super) struct MapOptions<'a> {
    pub(super) release_head: Option<&'a str>,
    pub(super) fallback: Option<ControlPlaneFallback<'a>>,
    pub(super) canonical: Option<&'a Path>,
    pub(super) single_truth: &'a BTreeMap<i64, SingleTruthContext>,
    pub(super) now: i64,
}

pub(super) fn first_line(text: &str) -> String {
    text.lines()
        .next()
        .unwrap_or_default()
        .trim()
        .chars()
        .take(200)
        .collect()
}

fn mission_items<'a>(mission: &'a Value, key: &str) -> &'a [Value] {
    mission[key].as_array().map_or(&[][..], Vec::as_slice)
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

fn parse_param<T: std::str::FromStr>(query: &str, name: &str) -> Result<Option<T>, String> {
    parameter(query, name)
        .map(|text| {
            text.parse::<T>()
                .map_err(|_| format!("{BAD_REQUEST}bad {name} {text}"))
        })
        .transpose()
}

pub(crate) fn feature_map(query: &str) -> Result<Value, String> {
    let mission: Option<i64> = parse_param(query, "mission")?;
    let limit = parse_param::<usize>(query, "limit")?
        .unwrap_or(10)
        .clamp(1, 50);
    let store = open_store()?;
    let mut answer = read_map(&store, mission, limit)?;
    TranslateService::global().enrich_map_response(&mut answer);
    Ok(answer)
}

fn mission_input_digests<'a>(
    cache: &'a mut BTreeMap<String, Option<BTreeMap<String, Sha256>>>,
    source: &crate::config::FeatureCoverageSource,
    mission: &Value,
    anchor: Option<&Value>,
) -> Option<&'a BTreeMap<String, Sha256>> {
    let head = anchor
        .and_then(|a| super::chain_proof::parse_live_anchor(Some(a)))
        .map(|a| a.head)
        .or_else(|| trimmed(&mission["baseline"]).map(str::to_string))?;
    cache
        .entry(head.clone())
        .or_insert_with(|| super::truth::load_feature_input_digests(source, &head))
        .as_ref()
}

pub(crate) fn read_map(
    store: &spawn_postgres::PostgresStore,
    mission: Option<i64>,
    limit: usize,
) -> Result<Value, String> {
    let mut missions = feature_missions_for(store, mission)?;
    missions.truncate(limit);
    let deployments = store.deploy_facts(50).map_err(err)?;
    let live_anchor = store.live_deploy_fact().map_err(err)?;
    let blockers = store.mission_blockers().map_err(err)?;
    let sources: Vec<&str> = missions
        .iter()
        .filter_map(first_source)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let exclude_ids: Vec<i64> = missions.iter().filter_map(|m| m["id"].as_i64()).collect();
    let extra_siblings = store.source_missions(&sources, &exclude_ids).map_err(err)?;
    let siblings: Vec<&Value> = missions
        .iter()
        .chain(extra_siblings.as_array().into_iter().flatten())
        .collect();
    let moves = store.source_moved_transitions(&sources).map_err(err)?;
    let fallback_registry = crate::config::feature_registry_override();
    let canonical_spawn_repo = crate::config::canonical_spawn_mission_repo();
    let coverage_source = crate::serve::default_feature_coverage_source();
    let release_head = release_build_head(&coverage_source);
    let fallback = fallback_registry
        .as_deref()
        .map(|registry| ControlPlaneFallback {
            registry,
            canonical_spawn_repo: canonical_spawn_repo.as_deref(),
        });
    let (trust, trust_err) = match crate::coord_cli::configured_trust_policy() {
        Ok(trust) => (trust, None),
        Err(error) => (None, Some(error)),
    };
    let cas_dir = crate::coord_store::cas::ContextCas::locate(None)
        .ok()
        .filter(|dir| dir.join(spawn_cas::CAS_MARKER).is_file());
    let now = now_ms();
    let trust_digest = trust.as_ref().map(trust_policy_digest);
    let all_mission_ids: Vec<i64> = siblings
        .iter()
        .filter_map(|m| m["id"].as_i64())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let prefetched_probes = store
        .feature_runtime_probes_get(&all_mission_ids)
        .map_err(err)?;
    let prefetched_source_reds = store.feature_source_reds(&sources).map_err(err)?;
    let attestation_cache = AttestationCache::default();
    let verify_env = VerifyEnv {
        cas_dir: cas_dir.as_deref(),
        trust: trust.as_ref(),
        trust_digest: trust_digest.as_deref(),
        config_error: trust_err.as_deref(),
        clock: VerifyClock::from_env(now),
        prefetched_probes: prefetched_probes.as_array().map(Vec::as_slice),
        prefetched_source_reds: Some(&prefetched_source_reds),
        current_input_digests: None,
        attestation_cache: Some(&attestation_cache),
    };
    let mut digest_cache: BTreeMap<String, Option<BTreeMap<String, Sha256>>> = BTreeMap::new();
    let single_truth: BTreeMap<i64, SingleTruthContext> = missions
        .iter()
        .filter_map(|m| {
            let id = m["id"].as_i64()?;
            let stream = shared_stream(m, &siblings, &moves);
            let anchor = live_policy_for(m, Some(&live_anchor), canonical_spawn_repo.as_deref())
                .anchor()
                .copied();
            let mission_env = VerifyEnv {
                current_input_digests: mission_input_digests(
                    &mut digest_cache,
                    &coverage_source,
                    m,
                    anchor,
                ),
                ..verify_env
            };
            Some((
                id,
                verify_mission_tasks_crypto(store, m, stream, anchor, &mission_env),
            ))
        })
        .collect();
    let frictions = store
        .grading_frictions(now.saturating_sub(14 * 86_400_000))
        .unwrap_or_default();
    Ok(build_map(
        &missions,
        &deployments,
        &live_anchor,
        &blockers,
        &frictions,
        MapOptions {
            release_head: release_head.as_deref(),
            fallback,
            canonical: canonical_spawn_repo.as_deref(),
            single_truth: &single_truth,
            now,
        },
    ))
}

fn first_source(mission: &Value) -> Option<&str> {
    mission["sources"][0].as_str().filter(|s| !s.is_empty())
}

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
    shared.sort_by_key(|sibling| sibling["id"].as_i64().unwrap_or(i64::MAX));
    let landed = shared
        .iter()
        .flat_map(|sibling| mission_items(sibling, "tasks"))
        .filter(|task| task["state"] == "landed")
        .collect();
    let peers = shared
        .iter()
        .filter_map(|sibling| sibling["id"].as_i64())
        .collect();
    Some((
        landed,
        moves.get(source).map_or(&[][..], Vec::as_slice),
        peers,
    ))
}

fn live_policy_for<'a>(
    mission: &Value,
    anchor: Option<&'a Value>,
    canonical: Option<&Path>,
) -> LivePromotionPolicy<&'a Value> {
    if super::is_spawn_repo_mission_with(mission, canonical) {
        LivePromotionPolicy::SpawnDeployAnchor { anchor }
    } else {
        LivePromotionPolicy::CrossRepoRuntimeProbe {}
    }
}

#[cfg(test)]
pub(super) fn build(
    missions: &[Value],
    deployments: &Value,
    live_anchor: &Value,
    blockers: &Value,
    now: i64,
) -> Value {
    let empty = BTreeMap::new();
    build_map(
        missions,
        deployments,
        live_anchor,
        blockers,
        &[],
        MapOptions {
            release_head: None,
            fallback: None,
            canonical: Some(Path::new("/m/missions/spawn.git")),
            single_truth: &empty,
            now,
        },
    )
}

#[cfg(test)]
pub(super) fn build_with_fallback(
    missions: &[Value],
    deployments: &Value,
    live_anchor: &Value,
    blockers: &Value,
    opts: MapOptions<'_>,
) -> Value {
    build_map(missions, deployments, live_anchor, blockers, &[], opts)
}

fn build_map(
    missions: &[Value],
    deployments: &Value,
    live_anchor: &Value,
    blockers: &Value,
    frictions: &[TaskFriction],
    opts: MapOptions<'_>,
) -> Value {
    let deployments = deployments.as_array().map_or(&[][..], Vec::as_slice);
    let anchor = live_anchor.as_object().map(|_| live_anchor);
    let blockers = blockers.as_array().map_or(&[][..], Vec::as_slice);
    let rows: Vec<Value> = missions
        .iter()
        .map(|m| {
            mission_row(
                m,
                deployments,
                live_policy_for(m, anchor, opts.canonical),
                blockers,
                frictions,
                opts.fallback,
                opts.single_truth,
            )
        })
        .collect();
    let server_build_head = opts
        .release_head
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .or_else(|| live_anchor.get("head").and_then(trimmed))
        .map(str::to_owned);
    json!({
        "generated_at_ms": opts.now, "server_build_head": server_build_head,
        "deploy": deployments.first().cloned().unwrap_or(Value::Null),
        "live_anchor": live_anchor.clone(), "cairn_proof": super::cairn_proof::summary(),
        "missions": rows,
    })
}

fn is_missing_backlog_error(error: Option<&str>) -> bool {
    error.is_some_and(|msg| {
        msg.contains("No such file or directory")
            || msg.contains("os error 2")
            || msg.contains("not found")
            || msg.contains("not a mirror of its own")
    })
}

fn backlog_display(
    mission: &Value,
    mapping: &Value,
    has_features: bool,
) -> (Value, &'static str, Value) {
    let fallback_active =
        mapping["fallback"].as_bool() == Some(true) || mapping["live"].as_bool() == Some(true);
    let suppress = fallback_active
        && mapping["error"].is_null()
        && has_features
        && is_missing_backlog_error(mission["backlog_error"].as_str());
    let backlog_error = if suppress {
        Value::Null
    } else {
        mission["backlog_error"].clone()
    };
    let backlog_mode = if mission["objectives"].is_null() {
        "none"
    } else if suppress {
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
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| {
            if suppress {
                mission["backlog"].clone()
            } else {
                Value::Null
            }
        });
    (backlog_error, backlog_mode, backlog_configured_path)
}

pub(super) fn main_red_failures(value: &Value) -> (usize, Vec<String>) {
    let Some(items) = value.as_array() else {
        return (0, Vec::new());
    };
    let mut names = Vec::with_capacity(items.len().min(MAX_MAIN_RED_FAILURES));
    for item in items {
        let Some(name) = trimmed(item).or_else(|| trimmed(&item["test"])) else {
            continue;
        };
        if !names.iter().any(|seen| seen == name) {
            names.push(name.to_string());
            if names.len() >= MAX_MAIN_RED_FAILURES {
                break;
            }
        }
    }
    (items.len(), names)
}

fn blocker_for_mission(blocker: &Value, mission: &Value, anchor: Option<&Value>) -> Option<Value> {
    for (field, kind) in [("halt", "mission_halted"), ("paused", "mission_paused")] {
        if blocker[field].is_object() {
            return Some(json!({
                "kind": kind, "reason": blocker[field]["reason"],
                "event": blocker[field]["event"], "at_ms": blocker[field]["at_ms"],
            }));
        }
    }
    if blocker["main_red"].is_object() {
        let red = &blocker["main_red"];
        let (red_main, red_ms) = (trimmed(&red["main"]), red["red_ms"].as_i64());
        let mission_baseline = trimmed(&mission["baseline"]);
        let deployed_head = anchor.and_then(|a| {
            let head = (a["ok"].as_bool() == Some(true))
                .then(|| trimmed(&a["head"]))
                .flatten()?;
            match (a["at_ms"].as_i64(), red_ms) {
                (Some(d), Some(r)) if d > r => Some(head),
                _ => None,
            }
        });
        let deploy_moved = red_main.is_some_and(|rm| deployed_head.is_some_and(|dh| dh != rm));
        let baseline_moved = red_main.is_some_and(|rm| mission_baseline.is_some_and(|mb| mb != rm));
        let current_main = if deploy_moved {
            deployed_head
        } else {
            mission_baseline.or(deployed_head)
        };
        let (failure_count, failures) = main_red_failures(&red["failures"]);
        return Some(json!({
            "kind": "main_red", "scenario": red["scenario"],
            "main": red_main.map_or(Value::Null, |m| json!(m)),
            "current_main": current_main.map_or(Value::Null, |m| json!(m)),
            "stale": deploy_moved || baseline_moved,
            "since_ms": red["since_ms"], "red_ms": red["red_ms"], "probed_ms": red["probed_ms"],
            "failure_count": failure_count, "failures": failures,
        }));
    }
    None
}

struct MissionIndex<'a> {
    objectives: HashMap<u64, &'a Value>,
    tasks: HashMap<i64, &'a Value>,
    deploys: HashMap<i64, &'a Value>,
}

impl<'a> MissionIndex<'a> {
    fn new(mission: &'a Value, deployments: &'a [Value]) -> Self {
        let objectives = mission_items(mission, "objectives")
            .iter()
            .filter_map(|row| row["id"].as_u64().map(|id| (id, row)))
            .collect();
        let tasks = mission_items(mission, "tasks")
            .iter()
            .filter_map(|row| row["id"].as_i64().map(|id| (id, row)))
            .collect();
        let deploys = deployments
            .iter()
            .filter_map(|deploy| deploy["event"].as_i64().map(|id| (id, deploy)))
            .collect();
        Self {
            objectives,
            tasks,
            deploys,
        }
    }
}

fn resolve_native(
    native: Option<&Native>,
    mission: &Value,
    index: &MissionIndex<'_>,
) -> (bool, Option<String>) {
    match native {
        None | Some(Native::Verification { .. }) => (false, None),
        Some(Native::Objective { objective, .. }) => {
            let row = index.objectives.get(&u64::from(*objective)).copied();
            (
                row.is_some(),
                row.and_then(|r| r["title"].as_str()).map(str::to_string),
            )
        }
        Some(Native::Mission(id)) if mission["id"].as_i64() == Some(*id) => (
            true,
            Some(first_line(mission["text"].as_str().unwrap_or_default())),
        ),
        Some(Native::Mission(id)) => (false, Some(format!("mission {id}"))),
        Some(Native::Task(task)) => {
            let row = index.tasks.get(task).copied();
            (
                row.is_some(),
                row.map(|r| first_line(r["brief"].as_str().unwrap_or_default())),
            )
        }
        Some(Native::Deploy(event)) => {
            let row = index.deploys.get(event).copied();
            (
                row.is_some(),
                row.map(|d| {
                    format!(
                        "deploys {}",
                        d["head"].as_str().map(short_commit).unwrap_or_default()
                    )
                }),
            )
        }
    }
}

fn sources_json(spec: &Spec, mission: &Value, index: &MissionIndex<'_>) -> Vec<Value> {
    let mut out = Vec::with_capacity(spec.sources.len());
    let mut seen = BTreeSet::new();
    for source in &spec.sources {
        if !seen.insert(source.reference.as_str()) {
            continue;
        }
        let (linked, resolved_title) = resolve_native(source.native.as_ref(), mission, index);
        out.push(json!({
            "kind": source.kind, "ref": source.reference, "url": source.url,
            "title": source.title.clone().or(resolved_title),
            "native": source.native.is_some(), "linked": linked,
        }));
    }
    out
}

fn objective_rows(spec: &Spec, index: &MissionIndex<'_>) -> Vec<Value> {
    spec.objectives
        .iter()
        .map(|id| {
            let row = index.objectives.get(&u64::from(*id)).copied();
            let field = |name: &str| {
                row.and_then(|r| r.get(name))
                    .cloned()
                    .unwrap_or(Value::Null)
            };
            json!({
                "id": id, "title": field("title"),
                "status": field("status"), "adt_contract": field("adt_contract"),
            })
        })
        .collect()
}

// Associations explain the task trail only. Proofs come exclusively from chain_proof.
fn task_evidence(spec: &Spec, mission: &Value) -> Vec<Value> {
    let files: BTreeSet<_> = spec.files.iter().map(String::as_str).collect();
    mission_items(mission, "tasks")
        .iter()
        .filter_map(|task| {
            let id = task["id"].as_i64()?;
            let linked = spec
                .sources
                .iter()
                .any(|s| s.native == Some(Native::Task(id)))
                || task["contract_goal"]
                    .as_str()
                    .and_then(crate::scorecard::extract_feature_from_goal)
                    .as_deref()
                    == Some(&spec.id)
                || task["objective"]
                    .as_u64()
                    .is_some_and(|o| spec.objectives.iter().any(|&n| u64::from(n) == o))
                || mission_items(&task["chain"], "touched")
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|p| {
                        files.contains(p.trim_start_matches("./"))
                            && !spawn_core::feature_deps::is_test_only_path(p)
                    });
            let gates = mission_items(task, "gates");
            let last_gate = gates.last().cloned().unwrap_or(Value::Null);
            let state = task["state"].as_str().unwrap_or_default();
            let sent_back = matches!(
                last_gate["verdict"].as_str(),
                Some("rejected" | "conflict" | "incompatible")
            );
            let accepted = matches!(state, "accepted" | "landing" | "landed")
                || last_gate["verdict"].as_str() == Some("accepted");
            linked.then(|| {
                json!({
                    "id": id,
                    "state": task["state"],
                    "kind": task["kind"],
                    "agent_id": task["agent_id"],
                    "session_id": task["session_id"],
                    "objective": task["objective"],
                    "revisions": task["revisions"].as_u64().unwrap_or(0),
                    "candidate": task["candidate"],
                    "base": task["base"],
                    "landed_commit": task["landed_commit"],
                    "updated_at_ms": task["updated_at_ms"],
                    "gate_gap": task["gate_gap"],
                    "gates": gates,
                    "review": {
                        "note": task["review_note"],
                        "accepted": accepted,
                        "sent_back": sent_back,
                        "last_gate": last_gate,
                    },
                })
            })
        })
        .collect()
}

fn spec_row(spec: &Spec, mission: &Value, index: &MissionIndex<'_>) -> Value {
    let tasks = task_evidence(spec, mission);
    json!({
        "evidence": {"tasks_total": tasks.len(), "tasks": tasks},
        "id": spec.id, "title": spec.title, "summary": spec.summary, "parent": spec.parent,
        "kind": spec.kind, "tags": spec.tags, "files": spec.files,
        "relations": spec.relations.iter().map(|rel| json!({
            "kind": rel.kind, "target": rel.target, "label": rel.label,
        })).collect::<Vec<_>>(),
        "objectives": spec.objectives, "objective_rows": objective_rows(spec, index),
        "sources": sources_json(spec, mission, index),
        "verification": spec.verification, "derives_from": spec.derives_from,
        "effect_probe": spec.effect_probe,
    })
}

fn mission_friction_hits(
    mission: &Value,
    specs: &[Spec],
    frictions: &[TaskFriction],
) -> HashMap<String, usize> {
    let mut obj_to_cap: HashMap<u32, &str> = HashMap::new();
    for spec in specs.iter().filter(|s| s.kind == "capability") {
        for &obj in &spec.objectives {
            obj_to_cap.insert(obj, spec.id.as_str());
        }
    }
    let mission_id = mission["id"].as_i64().unwrap_or_default();
    let task_obj: HashMap<i64, u32> = mission_items(mission, "tasks")
        .iter()
        .filter_map(|t| {
            Some((
                t["id"].as_i64()?,
                u32::try_from(t["objective"].as_u64()?).ok()?,
            ))
        })
        .collect();
    let mut hits: HashMap<String, usize> = HashMap::new();
    for f in frictions
        .iter()
        .filter(|f| f.mission_id == Some(mission_id))
    {
        if let Some(obj) = task_obj.get(&f.task_id)
            && let Some(&cap_id) = obj_to_cap.get(obj)
        {
            *hits.entry(cap_id.to_string()).or_insert(0) += 1;
        }
    }
    hits
}

fn attach_priority(
    mission: &Value,
    specs: &[Spec],
    frictions: &[TaskFriction],
    features: &mut [Value],
) -> Value {
    let mut fan_in: HashMap<&str, usize> = HashMap::new();
    for spec in specs {
        for rel in &spec.relations {
            if matches!(
                rel.kind.as_str(),
                "depends_on" | "uses" | "verified_by" | "implements" | "extends"
            ) {
                *fan_in.entry(rel.target.as_str()).or_insert(0) += 1;
            }
        }
    }
    let inputs: Vec<CapabilityInput<'_>> = specs
        .iter()
        .filter(|s| s.kind == "capability")
        .map(|s| CapabilityInput {
            id: s.id.as_str(),
            domain: s.parent.as_deref().unwrap_or("unknown"),
            chain_tier: s.chain_tier.unwrap_or(ChainTier::Support),
            has_verification_spec: s.verification.is_some(),
            effect_state: match &s.effect_probe {
                None => EffectProbeState::NotDeclared {},
                Some(EffectProbe::ParkedUntilConsumer { .. }) => EffectProbeState::Parked {},
                Some(_) => EffectProbeState::Active {},
            },
            files: &s.files,
            tags: &s.tags,
            fan_in: fan_in.get(s.id.as_str()).copied().unwrap_or(0),
        })
        .collect();
    let truth_kinds: HashMap<&str, &str> = features
        .iter()
        .filter_map(|item| Some((item["id"].as_str()?, item["single_truth"]["kind"].as_str()?)))
        .collect();
    let repo_dir = mission["backlog_mirror"]
        .as_str()
        .or_else(|| first_source(mission))
        .map(Path::new)
        .filter(|p| p.is_dir());
    let churn = repo_dir.map_or_else(GitChurn::default, |dir| {
        cached_git_churn(dir, trimmed(&mission["baseline"]), 30)
    });
    let report = score_capabilities(
        &inputs,
        &churn,
        &LiveSignals {
            truth_kinds,
            friction_hits: mission_friction_hits(mission, specs, frictions),
        },
    );
    let by_id: HashMap<&str, &CapabilityPriority> = report
        .capabilities
        .iter()
        .map(|c| (c.id.as_str(), c))
        .collect();
    for item in features.iter_mut() {
        if let Some(id) = item["id"].as_str()
            && let Some(p) = by_id.get(id)
            && let Some(obj) = item.as_object_mut()
        {
            obj.insert("priority".to_string(), json!(p));
        }
    }
    let count_band = |b| report.capabilities.iter().filter(|c| c.band == b).count();
    json!({
        "window_days": 30,
        "p0_count": count_band(PriorityBand::P0),
        "p1_count": count_band(PriorityBand::P1),
        "p2_count": count_band(PriorityBand::P2),
        "chains": report.chains,
        "top_hotspots": report.top_hotspots,
    })
}

fn mission_row(
    mission: &Value,
    deployments: &[Value],
    live_policy: LivePromotionPolicy<&Value>,
    blockers: &[Value],
    frictions: &[TaskFriction],
    fallback: Option<ControlPlaneFallback<'_>>,
    single_truth_by_mission: &BTreeMap<i64, SingleTruthContext>,
) -> Value {
    let anchor = live_policy.anchor().copied();
    let id = mission["id"].as_i64().unwrap_or_default();
    let (specs, intent, mapping) = specs_for_with_fallback(mission, fallback);
    let truth_supported = mapping.get("kind").and_then(Value::as_str) == Some("file")
        && (mission["features_file"]
            .as_str()
            .is_some_and(|path| !path.trim().is_empty())
            || mapping.get("fallback").and_then(Value::as_bool) == Some(true));
    let index = MissionIndex::new(mission, deployments);
    let mut features: Vec<Value> = specs
        .iter()
        .map(|spec| spec_row(spec, mission, &index))
        .collect();
    let default_ctx = SingleTruthContext::default();
    let truth_ctx = single_truth_by_mission.get(&id).unwrap_or(&default_ctx);
    let single_truth_summary = attach_single_truth(&specs, live_policy, truth_ctx, &mut features);
    let priority_summary = attach_priority(mission, &specs, frictions, &mut features);
    features.sort_by_cached_key(|item| {
        (
            truth_rank(&item["single_truth"]["kind"]),
            item["title"].as_str().unwrap_or_default().to_lowercase(),
            item["id"].as_str().unwrap_or_default().to_string(),
        )
    });
    let covered: BTreeSet<u32> = specs
        .iter()
        .flat_map(|s| s.objectives.iter().copied())
        .collect();
    let unmapped: Vec<Value> = mission_items(mission, "objectives")
        .iter()
        .filter_map(|objective| {
            let number = u32::try_from(objective["id"].as_u64()?).ok()?;
            (!covered.contains(&number)).then(|| {
                json!({
                    "id": number, "objective": number,
                    "title": objective["title"], "status": objective["status"],
                    "adt_contract": objective.get("adt_contract").cloned().unwrap_or(Value::Null),
                })
            })
        })
        .collect();
    let blocker = blockers
        .iter()
        .find(|b| b["id"].as_i64() == Some(id))
        .and_then(|b| blocker_for_mission(b, mission, anchor));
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
        "id": id, "text": mission["text"], "state": mission["state"],
        "halted": mission["halted"], "baseline": mission["baseline"], "sources": mission["sources"],
        "gate": mission["gate"], "accept": mission["accept"], "resident": mission["resident"],
        "gate_rejections": mission["gate_rejections"], "gate_aborts": mission["gate_aborts"],
        "backlog": mission["backlog"], "backlog_mode": backlog_mode,
        "backlog_configured_path": backlog_configured_path, "backlog_error": backlog_error,
        "source": {
            "kind": "mission", "ref": format!("mission:{id}"), "url": Value::Null,
            "title": first_line(mission["text"].as_str().unwrap_or_default()),
            "native": true, "linked": true,
        },
        "mapping": mapping, "intent": intent, "truth_supported": truth_supported,
        "blocker": blocker, "release_evidence": release_evidence,
        "graph": merge_single_truth_into_graph(graph_summary(&specs), &single_truth_summary),
        "priority_summary": priority_summary,
        "features": features, "unmapped": unmapped,
    })
}
