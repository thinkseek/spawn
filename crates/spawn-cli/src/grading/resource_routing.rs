//! Live store adapter, CLI commands (`spawn grade route`, `spawn grade replay`),
//! assignment integration (`spawn task assign --policy`), and `/api/grading`
//! payload builder for deterministic resource routing (#737).

use std::collections::BTreeMap;

use serde_json::{Value, json};
use spawn_core::control::{ControlRecordKind, EpisodeOutcome, TaskEpisode};
use spawn_core::grading::resource_replay::{
    ObservedTaskOutcome, ReplayEvaluationReport, ReplayVerdict, SanitizedReplayRecord,
    evaluate_replay,
};
use spawn_core::grading::resource_router::{
    BillingSpec, BudgetConstraint, BusyNodePolicy, DataScope, ModelCapabilities, NodeHealthState,
    NodeIsolation, NodeResourceSnapshot, PaidMode, PeerOutcome, PeerTaskObservation,
    PermissionState, QuotaGuard, ResourceCandidate, ResourceLock, ResourceRoutingRequest,
    ResourceSelectionDecision, RoutingPolicy, SandboxRequirement, SharedQuotaPool, WarmBaseState,
    aggregate_peer_evidence, format_bps, format_usd, select_resource,
};
use spawn_core::grading::{
    AttemptFailureKind, FrictionBucket, GradedPreset, RoutingDecision, TaskDifficulty,
    classify_difficulty,
};
use spawn_postgres::{DEFAULT_NODE_LOST_MS, NodeStatus, NodeV1, PostgresStore};

use crate::model_prices::Prices;
use crate::{Flags, open_store};

/// Reference token footprint for one standard coding-task pass
/// (`[input, output, cache_write, cache_read]`) used to estimate per-pass cash
/// spend from `SPAWN_MODEL_PRICES`.
const STANDARD_PASS_TOKENS: [u64; 4] = [40_000, 8_000, 20_000, 120_000];

const ROUTE_FLAGS: &[&str] = &[
    "input",
    "policy",
    "difficulty",
    "brief",
    "rework",
    "lock-preset",
    "lock-model",
    "lock-engine",
    "lock-node",
    "budget-usd",
    "data-scope",
    "require-cap",
    "min-context",
    "min-mem-mb",
    "max-queue-secs",
    "quota-ttl-secs",
];

#[derive(serde::Deserialize)]
struct FixedRouteSnapshot {
    candidates: Vec<ResourceCandidate>,
    #[serde(default)]
    pools: Vec<SharedQuotaPool>,
    #[serde(default)]
    now_ms: Option<i64>,
}

const REPLAY_FLAGS: &[&str] = &["policy", "input"];

/// `spawn grade route [--input <snapshot.json>] [--policy ...] [--difficulty ...] [--json]`
pub(crate) fn route_command(rest: &[String]) -> Result<(), String> {
    let flags = Flags::parse_with_switches(
        rest,
        &[
            "json",
            "subscription-only",
            "require-free-slot",
            "require-fresh-quota",
        ],
    )?;
    super::only(&flags, ROUTE_FLAGS)?;
    let request = parse_route_request(&flags)?;
    let decision = if let Some(path) = flags.get("input") {
        let text =
            std::fs::read_to_string(&path).map_err(|error| format!("read {path}: {error}"))?;
        let snap: FixedRouteSnapshot = serde_json::from_str(&text)
            .map_err(|error| format!("parse route snapshot {path}: {error}"))?;
        let now_ms = snap.now_ms.unwrap_or_else(super::now_ms);
        select_resource(&request, &snap.candidates, &snap.pools, now_ms)
    } else {
        let store = open_store()?;
        evaluate_live_route(&store, &request, super::now_ms())?
    };
    if flags.switch("json") {
        super::print(&json!(decision));
    } else {
        println!("{}", format_decision_text(&decision));
    }
    Ok(())
}

/// `spawn grade replay [--policy ...] [--input <sanitized.json>] [--json]`
pub(crate) fn replay_command(rest: &[String]) -> Result<(), String> {
    let flags = Flags::parse_with_switches(rest, &["json"])?;
    super::only(&flags, REPLAY_FLAGS)?;
    let policy = parse_policy_flag(&flags)?;
    let records = if let Some(path) = flags.get("input") {
        let text =
            std::fs::read_to_string(&path).map_err(|error| format!("read {path}: {error}"))?;
        serde_json::from_str::<Vec<SanitizedReplayRecord>>(&text)
            .map_err(|error| format!("parse sanitized replay {path}: {error}"))?
    } else {
        let store = open_store()?;
        let live = load_live_routing_inputs(&store, true)?;
        build_sanitized_replay(&live.catalog, &live.nodes, &live.episodes, &live.prices)
    };
    let report = evaluate_replay(&records, policy);
    if flags.switch("json") {
        super::print(&json!(report));
    } else {
        println!("{}", format_replay_text(&report));
    }
    Ok(())
}

struct LiveRoutingInputs {
    catalog: Vec<GradedPreset>,
    nodes: Vec<NodeV1>,
    episodes: Vec<TaskEpisode>,
    prices: Prices,
}

fn load_live_routing_inputs(
    store: &PostgresStore,
    strict_episodes: bool,
) -> Result<LiveRoutingInputs, String> {
    let catalog = store.grading_catalog().map_err(|e| e.to_string())?;
    let nodes = store.nodes_v1().unwrap_or_default();
    let episodes = match store.episode_parity_report(None, false) {
        Ok((eps, _, _, _)) => eps,
        Err(error) if strict_episodes => return Err(error.to_string()),
        Err(_) => Vec::new(),
    };
    let prices = Prices::from_env()?;
    Ok(LiveRoutingInputs {
        catalog,
        nodes,
        episodes,
        prices,
    })
}

/// Evaluate a live routing request against PostgreSQL catalog, nodes, prices,
/// and historical episodes.
pub(crate) fn evaluate_live_route(
    store: &PostgresStore,
    request: &ResourceRoutingRequest,
    now_ms: i64,
) -> Result<ResourceSelectionDecision, String> {
    let live = load_live_routing_inputs(store, false)?;
    let routed_difficulty = request.difficulty.for_rework(request.quality_rejections);
    let (candidates, pools) = build_live_candidates(
        &live.catalog,
        &live.nodes,
        &live.episodes,
        &live.prices,
        routed_difficulty,
        now_ms,
    );
    Ok(select_resource(request, &candidates, &pools, now_ms))
}

/// Wire policy-driven resource routing directly into `spawn task assign --policy`.
pub(crate) fn route_for_assignment(
    store: &PostgresStore,
    difficulty: TaskDifficulty,
    policy: RoutingPolicy,
    explicit_preset: Option<&str>,
    now_ms: i64,
) -> Result<(RoutingDecision, ResourceSelectionDecision), String> {
    let live = load_live_routing_inputs(store, false)?;
    let request = ResourceRoutingRequest {
        difficulty,
        policy,
        lock: explicit_preset.map(|preset_id| ResourceLock::Preset {
            preset_id: preset_id.to_string(),
        }),
        ..ResourceRoutingRequest::default()
    };
    let (candidates, pools) = build_live_candidates(
        &live.catalog,
        &live.nodes,
        &live.episodes,
        &live.prices,
        difficulty,
        now_ms,
    );
    let selection = select_resource(&request, &candidates, &pools, now_ms);
    let Some((selected, preset)) = selection.selected.as_ref().and_then(|sel| {
        live.catalog
            .iter()
            .find(|p| p.preset_id == sel.summary.preset_id)
            .map(|p| (sel, p))
    }) else {
        let reason = selection
            .zero_candidate_reason
            .as_deref()
            .unwrap_or("no eligible resource candidate");
        return Err(format!("resource routing ({policy}): {reason}"));
    };
    let decision = RoutingDecision {
        preset_id: preset.preset_id.clone(),
        model_profile: preset.model_profile,
        engine_label: (!preset.engine_label.is_empty()).then(|| preset.engine_label.clone()),
        model_label: (!preset.model_label.is_empty()).then(|| preset.model_label.clone()),
        difficulty,
        routed_difficulty: selection.routed_difficulty,
        required_grade: selection.required_grade,
        preset_grade: selected.summary.routing_grade,
        cost_rank: preset.cost_rank,
        explicit: explicit_preset.is_some(),
        execution_profile: preset.execution_profile.clone(),
        reprobe: false,
    };
    Ok((decision, selection))
}

/// Additive `resource_routing` block attached to `GET /api/grading`:
/// deterministic selection across all 3 difficulties x 4 policies plus sanitized
/// historical replay reports across all 4 policies.
pub(crate) fn api_resource_routing(
    catalog: &[GradedPreset],
    nodes: &[NodeV1],
    episodes: &[TaskEpisode],
    prices: &Prices,
    now_ms: i64,
) -> Value {
    let mut by_difficulty = serde_json::Map::new();
    for difficulty in TaskDifficulty::ALL {
        let (candidates, pools) =
            build_live_candidates(catalog, nodes, episodes, prices, difficulty, now_ms);
        let mut by_policy = serde_json::Map::new();
        for policy in RoutingPolicy::ALL {
            let req = ResourceRoutingRequest {
                difficulty,
                policy,
                ..ResourceRoutingRequest::default()
            };
            let decision = select_resource(&req, &candidates, &pools, now_ms);
            by_policy.insert(policy.as_str().to_string(), json!(decision));
        }
        by_difficulty.insert(difficulty.as_str().to_string(), Value::Object(by_policy));
    }

    let records = build_sanitized_replay(catalog, nodes, episodes, prices);
    let mut replay_by_policy = serde_json::Map::new();
    for policy in RoutingPolicy::ALL {
        replay_by_policy.insert(
            policy.as_str().to_string(),
            json!(evaluate_replay(&records, policy)),
        );
    }

    json!({
        "policies": RoutingPolicy::ALL.iter().map(|p| p.as_str()).collect::<Vec<_>>(),
        "decisions": Value::Object(by_difficulty),
        "replay": Value::Object(replay_by_policy),
    })
}

/// Build live [`ResourceCandidate`]s and [`SharedQuotaPool`]s from the catalog,
/// enrolled nodes, historical episodes, and price registry.
pub(crate) fn build_live_candidates(
    catalog: &[GradedPreset],
    nodes: &[NodeV1],
    episodes: &[TaskEpisode],
    prices: &Prices,
    difficulty: TaskDifficulty,
    now_ms: i64,
) -> (Vec<ResourceCandidate>, Vec<SharedQuotaPool>) {
    let observations: Vec<PeerTaskObservation> = episodes
        .iter()
        .filter_map(observation_from_episode)
        .collect();
    let peer_map = aggregate_peer_evidence(&observations);
    let pools = pools_from_env();
    let preset_pools = preset_pools_from_env();
    let candidates = assemble_candidates(
        catalog,
        nodes,
        &peer_map,
        &preset_pools,
        prices,
        difficulty,
        (now_ms, true),
    );
    (candidates, pools)
}

/// Build chronologically causal, sanitized replay records from closed
/// [`TaskEpisode`]s. Each record only sees peer evidence from episodes strictly
/// prior to it (zero look-ahead leakage) and replaces task IDs with `task-NNNN`.
pub(crate) fn build_sanitized_replay(
    catalog: &[GradedPreset],
    nodes: &[NodeV1],
    episodes: &[TaskEpisode],
    prices: &Prices,
) -> Vec<SanitizedReplayRecord> {
    let mut closed: Vec<&TaskEpisode> = episodes
        .iter()
        .filter(|ep| ep.first_preset_id.is_some() && ep.outcome != EpisodeOutcome::InFlight)
        .collect();
    closed.sort_by_key(|ep| (ep.assigned_at_ms, ep.task_id));

    let mut prior_obs = Vec::new();
    let mut records = Vec::with_capacity(closed.len());
    let pools = pools_from_env();
    let preset_pools = preset_pools_from_env();

    for (idx, ep) in closed.iter().enumerate() {
        let difficulty =
            TaskDifficulty::from_rank(i64::from(ep.difficulty.rank())).unwrap_or_default();
        let peer_map = aggregate_peer_evidence(&prior_obs);
        let candidates = assemble_candidates(
            catalog,
            nodes,
            &peer_map,
            &preset_pools,
            prices,
            difficulty,
            (ep.assigned_at_ms, false),
        );
        records.push(SanitizedReplayRecord {
            task_key: format!("task-{:04}", idx + 1),
            dispatched_at_ms: ep.assigned_at_ms,
            baseline_preset_id: ep.first_preset_id.clone().unwrap_or_default(),
            baseline_node_name: None,
            observed: observed_outcome_from_episode(ep, catalog, prices),
            request: ResourceRoutingRequest {
                difficulty,
                ..ResourceRoutingRequest::default()
            },
            candidates,
            pools: pools.clone(),
        });

        if let Some(obs) = observation_from_episode(ep) {
            prior_obs.push(obs);
        }
    }
    records
}

fn assemble_candidates(
    catalog: &[GradedPreset],
    nodes: &[NodeV1],
    peer_map: &BTreeMap<
        (String, TaskDifficulty),
        spawn_core::grading::resource_router::PeerTaskStats,
    >,
    preset_pools: &BTreeMap<String, String>,
    prices: &Prices,
    difficulty: TaskDifficulty,
    (now_ms, estimate_busy_wait): (i64, bool),
) -> Vec<ResourceCandidate> {
    let node_snaps = build_node_snapshots(nodes, now_ms);
    let mut candidates = Vec::new();
    for preset in catalog {
        let engine = preset.driver_id().driver;
        let peer_evidence = peer_map
            .get(&(preset.preset_id.clone(), difficulty))
            .cloned()
            .unwrap_or_default();
        let billing = billing_for_preset(preset, prices, preset_pools);
        for snap in &node_snaps {
            let mut node = snap.clone();
            if node.node_id != "local" {
                let (cap, free) = node_engine_slots(nodes, &node.node_name, engine);
                node.capacity_slots = cap;
                node.free_slots = free;
                if estimate_busy_wait && cap > 0 && free == 0 {
                    node.active_queue_depth = node.active_queue_depth.max(1);
                    node.estimated_queue_wait_secs =
                        180 + (node.load1_milli / 1000).saturating_mul(15);
                }
            }
            candidates.push(ResourceCandidate {
                candidate_id: format!("{}@{}", preset.preset_id, node.node_name),
                preset: preset.clone(),
                permission: PermissionState::Authorized {},
                capabilities: ModelCapabilities {
                    tags: vec!["tool_use".to_string(), "reasoning".to_string()],
                    max_context_tokens: 200_000,
                },
                allowed_data_scopes: vec![DataScope::Public, DataScope::Internal],
                billing: billing.clone(),
                node,
                peer_evidence: peer_evidence.clone(),
            });
        }
    }
    candidates
}

fn observation_from_episode(ep: &TaskEpisode) -> Option<PeerTaskObservation> {
    if ep.outcome == EpisodeOutcome::InFlight {
        return None;
    }
    let preset_id = ep.first_preset_id.as_ref()?.clone();
    let difficulty = TaskDifficulty::from_rank(i64::from(ep.difficulty.rank())).unwrap_or_default();
    let (queue_secs, exec_secs, verify_secs, rework_secs) = phase_timings_secs(ep);
    let outcome = match classify_episode_verdict(ep) {
        ReplayVerdict::FirstPass {} => PeerOutcome::FirstPass {},
        ReplayVerdict::QualityRework { rework_rounds } => PeerOutcome::QualityRework {
            rework_rounds,
            rework_secs,
        },
        ReplayVerdict::InfraFault { bucket } => PeerOutcome::InfraFault { bucket },
        ReplayVerdict::Unjudged {} => return None,
    };
    Some(PeerTaskObservation {
        preset_id,
        difficulty,
        outcome,
        queue_secs,
        prep_secs: 15,
        exec_secs,
        verify_secs,
    })
}

fn classify_episode_verdict(ep: &TaskEpisode) -> ReplayVerdict {
    if ep.quality_rejections > 0 {
        return ReplayVerdict::QualityRework {
            rework_rounds: ep.quality_rejections,
        };
    }
    if let Some(verdict) = ep.last_gate_verdict
        && let Some(AttemptFailureKind::SystemFriction { bucket }) =
            AttemptFailureKind::of_gate_verdict(verdict)
        && !matches!(
            ep.outcome,
            EpisodeOutcome::Landed | EpisodeOutcome::Accepted
        )
    {
        return ReplayVerdict::InfraFault { bucket };
    }
    match ep.outcome {
        EpisodeOutcome::Landed | EpisodeOutcome::Accepted => ReplayVerdict::FirstPass {},
        EpisodeOutcome::Aborted => ReplayVerdict::InfraFault {
            bucket: FrictionBucket::ControllerHostFault {},
        },
        EpisodeOutcome::Rejected
        | EpisodeOutcome::OverBudget
        | EpisodeOutcome::Cancelled
        | EpisodeOutcome::InFlight => ReplayVerdict::Unjudged {},
    }
}

fn observed_outcome_from_episode(
    ep: &TaskEpisode,
    catalog: &[GradedPreset],
    prices: &Prices,
) -> ObservedTaskOutcome {
    let delivery_secs = ep.closed_at_ms.map(|closed| {
        u64::try_from(closed.saturating_sub(ep.assigned_at_ms).max(0)).unwrap_or(0) / 1000
    });
    let passes = u64::from(ep.rework.saturating_add(1));
    let incremental_cash_micro_usd = ep
        .first_preset_id
        .as_deref()
        .and_then(|id| catalog.iter().find(|p| p.preset_id == id))
        .and_then(|preset| per_pass_micro_usd(prices, &preset.model_label))
        .map(|per_pass| per_pass.saturating_mul(passes));
    ObservedTaskOutcome {
        verdict: classify_episode_verdict(ep),
        delivery_secs,
        incremental_cash_micro_usd,
    }
}

fn phase_timings_secs(ep: &TaskEpisode) -> (u64, u64, u64, u64) {
    let ms_diff =
        |end: i64, start: i64| u64::try_from(end.saturating_sub(start).max(0)).unwrap_or(0) / 1000;
    let delivered = ep.delivered_at_ms.unwrap_or(ep.assigned_at_ms);
    let queue_secs = ms_diff(delivered, ep.assigned_at_ms);
    let first_reported = ep
        .stages
        .iter()
        .find(|s| s.kind == ControlRecordKind::TaskReported)
        .map(|s| s.at_ms);
    let first_verified = ep
        .stages
        .iter()
        .find(|s| {
            matches!(
                s.kind,
                ControlRecordKind::TaskReviewed | ControlRecordKind::TaskGated
            )
        })
        .map(|s| s.at_ms);
    let closed = ep.closed_at_ms.unwrap_or(ep.updated_at_ms);
    let exec_secs =
        first_reported.map_or_else(|| ms_diff(closed, delivered), |t| ms_diff(t, delivered));
    let verify_secs = match (first_reported, first_verified) {
        (Some(rep), Some(ver)) => ms_diff(ver, rep),
        _ => 30,
    };
    let rework_secs = if ep.quality_rejections > 0 {
        first_verified.map_or(0, |ver| ms_diff(closed, ver))
    } else {
        0
    };
    (queue_secs, exec_secs, verify_secs, rework_secs)
}

fn build_node_snapshots(nodes: &[NodeV1], now_ms: i64) -> Vec<NodeResourceSnapshot> {
    if nodes.is_empty() {
        return vec![local_node_snapshot()];
    }
    nodes.iter().map(|n| snapshot_from_v1(n, now_ms)).collect()
}

fn local_node_snapshot() -> NodeResourceSnapshot {
    NodeResourceSnapshot {
        node_id: "local".to_string(),
        node_name: "local".to_string(),
        health: NodeHealthState::Ready {},
        isolation: NodeIsolation::Namespace {},
        supported_engines: vec![
            "claude".to_string(),
            "agy".to_string(),
            "codex".to_string(),
            "gemini".to_string(),
        ],
        labels: vec!["local".to_string()],
        capacity_slots: 1,
        free_slots: 1,
        active_queue_depth: 0,
        estimated_queue_wait_secs: 0,
        load1_milli: 0,
        mem_available_mb: 16_384,
        warm_base: WarmBaseState::Warm {},
    }
}

fn snapshot_from_v1(node: &NodeV1, now_ms: i64) -> NodeResourceSnapshot {
    let lost = node.status == NodeStatus::Active
        && node
            .last_beat_ms
            .is_none_or(|beat| now_ms.saturating_sub(beat) > DEFAULT_NODE_LOST_MS);
    let health = if node.status != NodeStatus::Active || lost {
        NodeHealthState::Offline {}
    } else if node.drained {
        NodeHealthState::Drained {}
    } else if node.degraded {
        NodeHealthState::Degraded {}
    } else {
        NodeHealthState::Ready {}
    };
    let labels: Vec<String> = node
        .spec
        .as_ref()
        .and_then(|s| s.get("labels"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let has_jail = node
        .spec
        .as_ref()
        .and_then(|s| s.get("versions"))
        .and_then(|v| v.get("agent-jail"))
        .and_then(Value::as_str)
        .is_some_and(|v| !v.is_empty());
    let isolation = if has_jail && labels.iter().any(|l| l == "sandbox:namespace") {
        NodeIsolation::Namespace {}
    } else {
        NodeIsolation::Unisolated {}
    };
    let supported_engines = node
        .spec
        .as_ref()
        .and_then(|s| s.get("capacities_total"))
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(k, v)| {
                    (v.as_u64().unwrap_or(0) > 0)
                        .then(|| k.strip_prefix("agent_").map(str::to_string))
                        .flatten()
                })
                .collect()
        })
        .unwrap_or_default();
    let mem_available_mb = node
        .mem_available_mb
        .or_else(|| node.mem_avail_bytes.map(|b| b / (1024 * 1024)))
        .unwrap_or(0);
    NodeResourceSnapshot {
        node_id: node.node_id.clone().unwrap_or_else(|| node.name.clone()),
        node_name: node.name.clone(),
        health,
        isolation,
        supported_engines,
        labels,
        capacity_slots: 0,
        free_slots: 0,
        active_queue_depth: 0,
        estimated_queue_wait_secs: 0,
        load1_milli: node.load1_milli.unwrap_or(0),
        mem_available_mb,
        warm_base: if node.warm_bases.is_empty() {
            WarmBaseState::Cold {}
        } else {
            WarmBaseState::Warm {}
        },
    }
}

fn node_engine_slots(nodes: &[NodeV1], node_name: &str, engine: &str) -> (u64, u64) {
    let pool_key = format!("agent_{engine}");
    let Some(node) = nodes.iter().find(|n| n.name == node_name) else {
        return (0, 0);
    };
    let cap = node
        .spec
        .as_ref()
        .and_then(|s| s.get("capacities_total"))
        .and_then(|c| c.get(&pool_key))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let free = node
        .capacities
        .as_ref()
        .and_then(|c| c.get(&pool_key))
        .and_then(Value::as_u64)
        .unwrap_or(cap);
    (cap, free)
}

fn per_pass_micro_usd(prices: &Prices, model_label: &str) -> Option<u64> {
    let usd = prices.usd(model_label, STANDARD_PASS_TOKENS)?;
    if !usd.is_finite() || usd < 0.0 {
        return None;
    }
    let scaled = (usd * 1_000_000.0).round();
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "nonnegative finite micro-USD"
    )]
    Some(scaled as u64)
}

fn billing_for_preset(
    preset: &GradedPreset,
    prices: &Prices,
    preset_pools: &BTreeMap<String, String>,
) -> BillingSpec {
    if let Some(pool_id) = preset_pools.get(&preset.preset_id) {
        let base_opp = per_pass_micro_usd(prices, &preset.model_label).unwrap_or(100_000);
        return BillingSpec::Subscription {
            pool_id: pool_id.clone(),
            unit_cost_units: 1,
            base_opportunity_micro_usd: base_opp,
        };
    }
    let cash = per_pass_micro_usd(prices, &preset.model_label);
    if cash == Some(0) {
        BillingSpec::Subscription {
            pool_id: format!("included:{}", preset.preset_id),
            unit_cost_units: 1,
            base_opportunity_micro_usd: 25_000,
        }
    } else {
        BillingSpec::PayPerUse {
            per_pass_cash_micro_usd: cash,
        }
    }
}

fn pools_from_env() -> Vec<SharedQuotaPool> {
    crate::config::env_value("SPAWN_QUOTA_POOLS")
        .and_then(|raw| serde_json::from_str::<Vec<SharedQuotaPool>>(&raw).ok())
        .unwrap_or_default()
}

fn preset_pools_from_env() -> BTreeMap<String, String> {
    crate::config::env_value("SPAWN_PRESET_POOLS")
        .and_then(|raw| serde_json::from_str::<BTreeMap<String, String>>(&raw).ok())
        .unwrap_or_default()
}

fn parse_policy_flag(flags: &Flags) -> Result<RoutingPolicy, String> {
    let Some(raw) = flags.get("policy") else {
        return Ok(RoutingPolicy::Auto);
    };
    RoutingPolicy::parse(&raw).ok_or_else(|| {
        format!(
            "--policy must be auto, subscription-first, quality-first, or speed-first, not {raw}"
        )
    })
}

fn parse_route_request(flags: &Flags) -> Result<ResourceRoutingRequest, String> {
    let policy = parse_policy_flag(flags)?;
    let difficulty = if let Some(raw) = flags.get("difficulty") {
        TaskDifficulty::parse(&raw)
            .ok_or_else(|| format!("--difficulty is l1, l2 or l3, not {raw}"))?
    } else if let Some(brief) = flags.get("brief") {
        classify_difficulty(&brief).difficulty
    } else {
        TaskDifficulty::L2
    };
    let quality_rejections = parse_u32_flag(flags, "rework")?.unwrap_or(0);
    let lock = parse_lock_flags(flags)?;
    let data_scope = match flags.get("data-scope") {
        None => DataScope::Internal,
        Some(raw) => DataScope::parse(&raw).ok_or_else(|| {
            format!("--data-scope must be public, internal, confidential, or local_only, not {raw}")
        })?,
    };
    let max_incremental_cash_micro_usd = match flags.get("budget-usd") {
        None => None,
        Some(raw) => {
            let usd: f64 = raw
                .parse()
                .map_err(|_| format!("--budget-usd must be a non-negative number, not {raw}"))?;
            if !usd.is_finite() || usd < 0.0 {
                return Err(format!("--budget-usd must be non-negative, not {raw}"));
            }
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "validated non-negative finite USD"
            )]
            Some((usd * 1_000_000.0).round() as u64)
        }
    };
    let paid_mode = if flags.switch("subscription-only") {
        PaidMode::SubscriptionOnly {}
    } else if max_incremental_cash_micro_usd.is_some() {
        PaidMode::AllowPaidUpToCap {}
    } else {
        PaidMode::AllowPaidUnbounded {}
    };
    let required_capabilities = flags
        .get("require-cap")
        .map(|s| {
            s.split(',')
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    Ok(ResourceRoutingRequest {
        difficulty,
        quality_rejections,
        policy,
        lock,
        required_capabilities,
        min_context_tokens: parse_u32_flag(flags, "min-context")?.unwrap_or(0),
        data_scope,
        budget: BudgetConstraint {
            paid_mode,
            max_incremental_cash_micro_usd,
        },
        min_node_mem_mb: parse_u64_flag(flags, "min-mem-mb")?.unwrap_or(0),
        sandbox: SandboxRequirement::Any {},
        required_node_labels: Vec::new(),
        max_queue_wait_secs: parse_u64_flag(flags, "max-queue-secs")?,
        busy_node_policy: if flags.switch("require-free-slot") {
            BusyNodePolicy::RequireFreeSlot {}
        } else {
            BusyNodePolicy::QueueWithWait {}
        },
        quota_ttl_secs: parse_u64_flag(flags, "quota-ttl-secs")?.unwrap_or(300),
        quota_guard: if flags.switch("require-fresh-quota") {
            QuotaGuard::RequireFreshQuota {}
        } else {
            QuotaGuard::AllowUnknownConservative {}
        },
    })
}

fn parse_lock_flags(flags: &Flags) -> Result<Option<ResourceLock>, String> {
    let locks = [
        flags
            .get("lock-preset")
            .map(|preset_id| ResourceLock::Preset { preset_id }),
        flags
            .get("lock-model")
            .map(|model_label| ResourceLock::Model { model_label }),
        flags
            .get("lock-engine")
            .map(|engine| ResourceLock::Engine { engine }),
        flags
            .get("lock-node")
            .map(|node| ResourceLock::Node { node }),
    ];
    let present: Vec<ResourceLock> = locks.into_iter().flatten().collect();
    if present.len() > 1 {
        return Err(
            "specify at most one of --lock-preset, --lock-model, --lock-engine, --lock-node"
                .to_string(),
        );
    }
    Ok(present.into_iter().next())
}

fn parse_u32_flag(flags: &Flags, name: &str) -> Result<Option<u32>, String> {
    flags
        .get(name)
        .map(|raw| {
            raw.parse::<u32>()
                .map_err(|_| format!("--{name} must be a non-negative integer, not {raw}"))
        })
        .transpose()
}

fn parse_u64_flag(flags: &Flags, name: &str) -> Result<Option<u64>, String> {
    flags
        .get(name)
        .map(|raw| {
            raw.parse::<u64>()
                .map_err(|_| format!("--{name} must be a non-negative integer, not {raw}"))
        })
        .transpose()
}

fn format_decision_text(decision: &ResourceSelectionDecision) -> String {
    let mut out = vec![format!(
        "resource route: policy={} difficulty={} routed={} required_grade={}",
        decision.policy, decision.difficulty, decision.routed_difficulty, decision.required_grade
    )];
    if let Some(sel) = &decision.selected {
        out.push(format!(
            "selected: {} ({}/{}, node={}, grade={}, cash={}, opp={}, time={}s, first_pass={})",
            sel.summary.preset_id,
            sel.summary.engine,
            sel.summary.model_label,
            sel.summary.node_name,
            sel.summary.routing_grade,
            format_usd(sel.summary.estimate.cost.incremental_cash_micro_usd),
            format_usd(sel.summary.estimate.cost.subscription_opportunity_micro_usd),
            sel.summary.estimate.time.total_expected_secs,
            format_bps(sel.summary.estimate.first_pass_bps)
        ));
        for reason in &sel.reasons {
            out.push(format!("  why: {reason}"));
        }
    } else {
        out.push(format!(
            "selected: none ({})",
            decision
                .zero_candidate_reason
                .as_deref()
                .unwrap_or("no eligible candidate")
        ));
    }
    for alt in &decision.alternatives {
        out.push(format!(
            "  alt {}: {}",
            alt.summary.candidate_id, alt.not_chosen_reason
        ));
    }
    for rej in &decision.rejected {
        out.push(format!("  rejected {}: {}", rej.candidate_id, rej.summary));
    }
    out.join("\n")
}

fn format_replay_text(report: &ReplayEvaluationReport) -> String {
    let cov = &report.sample_coverage;
    let base = &report.baseline_observed;
    let cf = &report.counterfactual_estimates;
    let fp = |opt: Option<u32>| opt.map_or_else(|| "n/a".to_string(), format_bps);
    let q_str = |opt: Option<spawn_core::grading::resource_replay::TimeQuantiles>| {
        opt.map_or_else(
            || "n/a".to_string(),
            |q| {
                format!(
                    "p50={}s p90={}s p95={}s (n={})",
                    q.p50_secs, q.p90_secs, q.p95_secs, q.count
                )
            },
        )
    };
    format!(
        "replay evaluation: policy={}\n\
         coverage: total={} evaluable={} ({}) judged={} infra_excluded={} matched={} switched={}\n\
         baseline (observed): first_pass={} time=[{}] incremental_cash={}\n\
         router matched (observed): first_pass={} time=[{}] incremental_cash={}\n\
         counterfactual (ESTIMATED, not observed): switched={} ({} of evaluable) est_first_pass={} est_time=[{}] est_cash={} est_opp={}",
        report.policy,
        cov.total_records,
        cov.evaluable_records,
        format_bps(cov.coverage_bps),
        cov.judged_records,
        cov.infra_fault_excluded,
        cov.same_choice_records,
        cov.switched_choice_records,
        fp(base.first_pass_bps),
        q_str(base.delivery_time_quantiles),
        format_usd(base.total_incremental_cash_micro_usd),
        fp(report.router_matched_observed.first_pass_bps),
        q_str(report.router_matched_observed.delivery_time_quantiles),
        format_usd(
            report
                .router_matched_observed
                .total_incremental_cash_micro_usd
        ),
        cf.switched_count,
        format_bps(cf.counterfactual_share_bps),
        fp(cf.estimated_switched_first_pass_bps),
        q_str(cf.estimated_switched_delivery_quantiles),
        format_usd(cf.estimated_switched_incremental_cash_micro_usd),
        format_usd(cf.estimated_switched_opportunity_micro_usd),
    )
}
