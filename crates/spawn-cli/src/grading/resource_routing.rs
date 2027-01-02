//! Live store adapter, CLI commands (`spawn grade route`, `spawn grade replay`),
//! assignment integration (`spawn task assign --policy`), and `/api/grading`
//! payload builder for deterministic resource routing (#737).

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use spawn_core::control::{ControlRecordKind, EpisodeOutcome, TaskEpisode};
use spawn_core::grading::resource_replay::{
    ObservedTaskOutcome, ReplayEvaluationReport, ReplayEvaluator, ReplayStepInput, ReplayVerdict,
    SanitizedReplayRecord,
};
use spawn_core::grading::resource_router::{
    BillingSpec, BudgetConstraint, BusyNodePolicy, CandidateEvidenceSource, DataScope,
    ModelCapabilities, NodeHealthState, NodeIsolation, NodeResourceSnapshot, PaidMode,
    PeerEvidenceAccumulator, PeerOutcome, PeerTaskObservation, PeerTaskStats, PermissionState,
    QuotaGuard, QuotaSnapshotInput, ResourceCandidate, ResourceLock, ResourceRoutingRequest,
    ResourceSelectionDecision, RoutingPolicy, SandboxRequirement, SharedQuotaPool, WarmBaseState,
    aggregate_peer_evidence, format_bps, format_usd, select_resource,
};
use spawn_core::grading::{
    AttemptFailureKind, FrictionBucket, GradedPreset, PresetActivity, RoutingDecision,
    TaskDifficulty, TaskUrgency,
};
use spawn_postgres::{DEFAULT_NODE_LOST_MS, NodeStatus, NodeV1, PostgresStore};

use super::semantic_classifier::classify_task_axes;

use crate::model_prices::Prices;
use crate::{Flags, open_store};

pub(super) const STANDARD_PASS_TOKENS: [u64; 4] = [40_000, 8_000, 20_000, 120_000];
const ROUTE_FLAGS: &[&str] = &[
    "input",
    "policy",
    "difficulty",
    "urgency",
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
const REPLAY_FLAGS: &[&str] = &["policy", "input"];

#[derive(serde::Deserialize)]
struct FixedRouteSnapshot {
    candidates: Vec<ResourceCandidate>,
    #[serde(default)]
    pools: Vec<SharedQuotaPool>,
    #[serde(default)]
    now_ms: Option<i64>,
}

pub(crate) fn route_command(rest: &[String]) -> Result<(), String> {
    let flags = Flags::parse_with_switches(
        rest,
        &[
            "json",
            "llm-classify",
            "subscription-only",
            "require-free-slot",
            "require-fresh-quota",
        ],
    )?;
    super::only(&flags, ROUTE_FLAGS)?;
    let request = parse_route_request(&flags)?;
    let decision = if let Some(path) = flags.get("input") {
        let text = std::fs::read_to_string(&path).map_err(|e| format!("read {path}: {e}"))?;
        let snap: FixedRouteSnapshot =
            serde_json::from_str(&text).map_err(|e| format!("parse route snapshot {path}: {e}"))?;
        select_resource(
            &request,
            &snap.candidates,
            &snap.pools,
            snap.now_ms.unwrap_or_else(super::now_ms),
        )
    } else {
        evaluate_live_route(&open_store()?, &request, super::now_ms())?
    };
    if flags.switch("json") {
        super::print(&json!(decision));
    } else {
        println!("{}", format_decision_text(&decision));
    }
    Ok(())
}

pub(crate) fn replay_command(rest: &[String]) -> Result<(), String> {
    let flags = Flags::parse_with_switches(rest, &["json"])?;
    super::only(&flags, REPLAY_FLAGS)?;
    let policy = parse_policy_flag(&flags)?;
    let report = if let Some(path) = flags.get("input") {
        let text = std::fs::read_to_string(&path).map_err(|e| format!("read {path}: {e}"))?;
        let records: Vec<SanitizedReplayRecord> = serde_json::from_str(&text)
            .map_err(|e| format!("parse sanitized replay {path}: {e}"))?;
        spawn_core::grading::resource_replay::evaluate_replay(&records, policy)
    } else {
        let lv = load_live_routing_inputs(&open_store()?, true)?;
        evaluate_live_replays(&lv.catalog, &lv.nodes, &lv.episodes, &lv.prices, &[policy]).remove(0)
    };
    if flags.switch("json") {
        super::print(&json!(report));
    } else {
        println!("{}", format_replay_text(&report));
    }
    Ok(())
}

pub(crate) struct LiveRoutingInputs {
    pub(crate) catalog: Vec<GradedPreset>,
    pub(crate) nodes: Vec<NodeV1>,
    pub(crate) episodes: Vec<TaskEpisode>,
    pub(crate) prices: Prices,
}

pub(crate) fn load_live_routing_inputs(
    store: &PostgresStore,
    strict_episodes: bool,
) -> Result<LiveRoutingInputs, String> {
    let catalog = super::active_model_policy()
        .filter_presets(store.grading_catalog().map_err(|e| e.to_string())?);
    let nodes = store.nodes_v1().unwrap_or_default();
    let episodes = match store.replay_episodes_in_memory(None, false, &super::GRADING_REPLAY_CACHE)
    {
        Ok((eps, _)) => eps,
        Err(e) if strict_episodes => return Err(e.to_string()),
        Err(_) => Vec::new(),
    };
    Ok(LiveRoutingInputs {
        catalog,
        nodes,
        episodes,
        prices: Prices::with_store(store)?,
    })
}

pub(crate) fn evaluate_live_route(
    store: &PostgresStore,
    request: &ResourceRoutingRequest,
    now_ms: i64,
) -> Result<ResourceSelectionDecision, String> {
    let live = load_live_routing_inputs(store, false)?;
    let routed = request.difficulty.for_rework(request.quality_rejections);
    let (candidates, pools) = build_live_candidates(
        &live.catalog,
        &live.nodes,
        &live.episodes,
        &live.prices,
        routed,
        now_ms,
    );
    Ok(select_resource(request, &candidates, &pools, now_ms))
}

pub(crate) fn route_for_assignment(
    store: &PostgresStore,
    difficulty: TaskDifficulty,
    urgency: TaskUrgency,
    policy: RoutingPolicy,
    explicit_preset: Option<&str>,
    now_ms: i64,
) -> Result<(RoutingDecision, ResourceSelectionDecision), String> {
    if let Some(id) = explicit_preset {
        let raw = store.grading_catalog().map_err(|e| e.to_string())?;
        if let Some(p) = raw.iter().find(|p| p.preset_id == id) {
            super::enforce_preset(p, &super::active_model_policy())?;
        }
    }
    let live = load_live_routing_inputs(store, false)?;
    let request = ResourceRoutingRequest {
        difficulty,
        urgency,
        policy,
        lock: explicit_preset.map(|p| ResourceLock::Preset {
            preset_id: p.to_string(),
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
    let in_flight = store.grading_in_flight().unwrap_or_default();
    let selection = select_resource_balanced(
        &request,
        &candidates,
        &pools,
        &in_flight,
        super::preset_soft_cap(),
        now_ms,
    );
    let decision = selection_to_routing_decision(
        difficulty,
        explicit_preset,
        &live.catalog,
        &selection,
        policy,
    )?;
    Ok((decision, selection))
}

/// Select via `EffectFirstRouter`, preferring candidates with live free engine
/// slots (`free_slots > 0`) and spilling to lower saturation buckets
/// (`in_flight / soft_cap`) whenever no explicit lock is set, so high-concurrency
/// waves spread across all eligible presets/providers instead of queueing on a
/// saturated engine pool while peer pools sit idle.
pub(crate) fn select_resource_balanced(
    request: &ResourceRoutingRequest,
    candidates: &[ResourceCandidate],
    pools: &[SharedQuotaPool],
    in_flight: &BTreeMap<String, usize>,
    soft_cap: usize,
    now_ms: i64,
) -> ResourceSelectionDecision {
    if request.lock.is_some() {
        return select_resource(request, candidates, pools, now_ms);
    }
    let open: Vec<ResourceCandidate> = candidates
        .iter()
        .filter(|c| c.node.free_slots > 0)
        .cloned()
        .collect();
    if !open.is_empty() {
        let picked = select_in_bucket_order(request, &open, pools, in_flight, soft_cap, now_ms);
        if picked.selected.is_some() {
            return picked;
        }
    }
    select_in_bucket_order(request, candidates, pools, in_flight, soft_cap, now_ms)
}

fn select_in_bucket_order(
    request: &ResourceRoutingRequest,
    candidates: &[ResourceCandidate],
    pools: &[SharedQuotaPool],
    in_flight: &BTreeMap<String, usize>,
    soft_cap: usize,
    now_ms: i64,
) -> ResourceSelectionDecision {
    let base = select_resource(request, candidates, pools, now_ms);
    if soft_cap == 0 {
        return base;
    }
    let Some(sel) = base.selected.as_ref() else {
        return base;
    };
    let sel_bucket = in_flight.get(&sel.summary.preset_id).copied().unwrap_or(0) / soft_cap;
    for bucket in 0..sel_bucket {
        let filtered: Vec<ResourceCandidate> = candidates
            .iter()
            .filter(|c| {
                in_flight.get(&c.preset.preset_id).copied().unwrap_or(0) / soft_cap <= bucket
            })
            .cloned()
            .collect();
        if filtered.is_empty() {
            continue;
        }
        let balanced = select_resource(request, &filtered, pools, now_ms);
        if balanced.selected.is_some() {
            return balanced;
        }
    }
    base
}

fn selection_to_routing_decision(
    difficulty: TaskDifficulty,
    explicit_preset: Option<&str>,
    catalog: &[GradedPreset],
    selection: &ResourceSelectionDecision,
    policy: RoutingPolicy,
) -> Result<RoutingDecision, String> {
    let Some((selected, preset)) = selection.selected.as_ref().and_then(|sel| {
        catalog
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
    Ok(RoutingDecision {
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
    })
}

fn interactive_canary_sla_secs(target: TaskDifficulty) -> Option<u64> {
    match target {
        TaskDifficulty::L1 => Some(300),
        TaskDifficulty::L2 => Some(420),
        TaskDifficulty::L3 => None,
    }
}

fn canary_interval_allowed(target: TaskDifficulty, interval_ms: i64) -> bool {
    super::canary_routing_verified::spawn_canary_routing_canary_context_allowed(
        i32::from(target.rank()),
        true,
        interval_ms,
    )
}

fn canary_allowed(target: TaskDifficulty, urgency: TaskUrgency, interval_ms: i64) -> bool {
    super::canary_routing_verified::spawn_canary_routing_canary_context_allowed(
        i32::from(target.rank()),
        urgency == TaskUrgency::Async,
        interval_ms,
    )
}

fn interactive_sla_breach_needs_canary(
    target: TaskDifficulty,
    urgency: TaskUrgency,
    selection: &ResourceSelectionDecision,
) -> bool {
    if urgency != TaskUrgency::Interactive {
        return false;
    }
    let Some(sla_secs) = interactive_canary_sla_secs(target) else {
        return false;
    };
    let Some(sel) = selection.selected.as_ref() else {
        return false;
    };
    if !matches!(
        sel.summary.estimate.evidence,
        CandidateEvidenceSource::PeerEmpirical { .. }
    ) || sel.summary.estimate.time.total_expected_secs <= sla_secs
    {
        return false;
    }
    let required = target.required_grade();
    !selection.alternatives.iter().any(|alt| {
        alt.summary.routing_grade == required
            && matches!(
                alt.summary.estimate.evidence,
                CandidateEvidenceSource::PeerEmpirical { .. }
            )
            && alt.summary.estimate.clean_pass_bps >= 8_500
            && alt.summary.estimate.time.total_expected_secs <= sla_secs
    })
}

pub(crate) struct AsyncCanaryInputs<'a> {
    pub(crate) catalog: &'a [GradedPreset],
    pub(crate) episodes: &'a [TaskEpisode],
    pub(crate) activity: &'a [PresetActivity],
    pub(crate) in_flight: &'a BTreeMap<String, usize>,
}

pub(super) fn preset_window_starts(catalog: &[GradedPreset]) -> BTreeMap<&str, i64> {
    catalog
        .iter()
        .map(|p| (p.preset_id.as_str(), p.window_start_ms))
        .collect()
}

pub(super) fn episode_in_preset_window(ep: &TaskEpisode, windows: &BTreeMap<&str, i64>) -> bool {
    ep.first_preset_id
        .as_deref()
        .and_then(|id| windows.get(id))
        .is_none_or(|&start| ep.assigned_at_ms >= start)
}

fn select_canary_preset(
    target: TaskDifficulty,
    inputs: &AsyncCanaryInputs<'_>,
    (now_ms, reprobe_interval_ms): (i64, i64),
    is_hard_eligible: impl Fn(&str) -> bool,
) -> Option<RoutingDecision> {
    if !canary_interval_allowed(target, reprobe_interval_ms) {
        return None;
    }
    let windows = preset_window_starts(inputs.catalog);
    let obs: Vec<_> = inputs
        .episodes
        .iter()
        .filter(|ep| episode_in_preset_window(ep, &windows))
        .filter_map(observation_from_episode)
        .collect();
    let peer_map = aggregate_peer_evidence(&obs);
    let required = target.required_grade();
    let last_for = |p: &GradedPreset| {
        inputs
            .activity
            .iter()
            .filter(|a| a.preset_id == p.preset_id && a.difficulty == target)
            .map(|a| a.last_assigned_ms)
            .max()
            .unwrap_or(i64::MIN)
            .max(p.window_start_ms)
    };
    let mut ranked: Vec<_> = inputs
        .catalog
        .iter()
        .filter(|p| {
            let preset_grade = p.routing_grade().map_or(0, |g| i32::from(g.rank()));
            let in_flight = inputs
                .in_flight
                .get(&p.preset_id)
                .map_or(0, |&n| i32::try_from(n).unwrap_or(i32::MAX));
            let peer_sufficient = peer_map
                .get(&(p.preset_id.clone(), target))
                .is_some_and(PeerTaskStats::is_sufficient);
            let elapsed_ms = now_ms.saturating_sub(last_for(p));
            let preset_readiness = if !p.state.is_routable() {
                super::canary_routing_verified::SpawnCanaryRoutingPresetReadiness::NotRoutable
            } else if p.is_cooling_at(now_ms) {
                super::canary_routing_verified::SpawnCanaryRoutingPresetReadiness::Cooling
            } else {
                super::canary_routing_verified::SpawnCanaryRoutingPresetReadiness::Ready
            };
            super::canary_routing_verified::spawn_canary_routing_decide_canary_admissibility(
                super::canary_routing_verified::SpawnCanaryRoutingCanaryAdmissibilityInput {
                    target_grade: i32::from(required.rank()),
                    preset_grade,
                    urgency_async: true,
                    reprobe_interval_ms,
                    elapsed_ms,
                    in_flight,
                    peer_evidence_sufficient: peer_sufficient,
                    preset_readiness,
                },
            ) == super::canary_routing_verified::SpawnCanaryRoutingCanaryVerdict::CanaryAllowed
        })
        .collect();
    ranked.sort_by(|a, b| {
        last_for(a)
            .cmp(&last_for(b))
            .then(a.cost_rank.cmp(&b.cost_rank))
            .then_with(|| a.preset_id.cmp(&b.preset_id))
    });
    let p = ranked
        .into_iter()
        .find(|p| is_hard_eligible(&p.preset_id))?;
    Some(RoutingDecision {
        preset_id: p.preset_id.clone(),
        model_profile: p.model_profile,
        engine_label: (!p.engine_label.is_empty()).then(|| p.engine_label.clone()),
        model_label: (!p.model_label.is_empty()).then(|| p.model_label.clone()),
        difficulty: target,
        routed_difficulty: target,
        required_grade: required,
        preset_grade: required,
        cost_rank: p.cost_rank,
        explicit: false,
        execution_profile: p.execution_profile.clone(),
        reprobe: true,
    })
}

pub(crate) fn select_async_canary_preset(
    target: TaskDifficulty,
    urgency: TaskUrgency,
    inputs: &AsyncCanaryInputs<'_>,
    (now_ms, reprobe_interval_ms): (i64, i64),
    is_hard_eligible: impl Fn(&str) -> bool,
) -> Option<RoutingDecision> {
    if !canary_allowed(target, urgency, reprobe_interval_ms) {
        return None;
    }
    select_canary_preset(
        target,
        inputs,
        (now_ms, reprobe_interval_ms),
        is_hard_eligible,
    )
}

#[cfg(test)]
pub(super) fn select_interactive_sla_canary_preset(
    target: TaskDifficulty,
    urgency: TaskUrgency,
    selection: &ResourceSelectionDecision,
    inputs: &AsyncCanaryInputs<'_>,
    window: (i64, i64),
    is_hard_eligible: impl Fn(&str) -> bool,
) -> Option<RoutingDecision> {
    if !canary_interval_allowed(target, window.1)
        || !interactive_sla_breach_needs_canary(target, urgency, selection)
    {
        return None;
    }
    select_canary_preset(target, inputs, window, is_hard_eligible)
}

fn preset_hard_eligible(
    preset_id: &str,
    target: TaskDifficulty,
    urgency: TaskUrgency,
    built: (&[ResourceCandidate], &[SharedQuotaPool]),
    now_ms: i64,
) -> bool {
    let (candidates, pools) = built;
    let req = ResourceRoutingRequest {
        difficulty: target,
        urgency,
        policy: RoutingPolicy::Auto,
        lock: Some(ResourceLock::Preset {
            preset_id: preset_id.to_string(),
        }),
        ..Default::default()
    };
    select_resource(&req, candidates, pools, now_ms)
        .selected
        .is_some()
}

/// Fail-closed bounded async canary selection; `in_flight == 0` is a best-effort snapshot check (consistent with `preset_soft_cap()`).
pub(crate) fn async_canary_for_assignment(
    store: &PostgresStore,
    target: TaskDifficulty,
    urgency: TaskUrgency,
    activity: Option<&[PresetActivity]>,
    (now_ms, reprobe_interval_ms): (i64, i64),
) -> Option<RoutingDecision> {
    if !canary_allowed(target, urgency, reprobe_interval_ms) {
        return None;
    }
    let nodes = store.nodes_v1().ok()?;
    let catalog = filter_catalog_by_live_nodes(store.grading_catalog().ok()?, &nodes, now_ms);
    let (episodes, _) = store
        .replay_episodes_in_memory(None, false, &super::GRADING_REPLAY_CACHE)
        .ok()?;
    let (prices, in_flight) = (
        Prices::with_store(store).ok()?,
        store.grading_in_flight().ok()?,
    );
    let owned_act;
    let activity = if let Some(a) = activity {
        a
    } else {
        owned_act = store.grading_activity().ok()?;
        &owned_act
    };
    let (candidates, pools) =
        build_live_candidates(&catalog, &nodes, &episodes, &prices, target, now_ms);
    let inputs = AsyncCanaryInputs {
        catalog: &catalog,
        episodes: &episodes,
        activity,
        in_flight: &in_flight,
    };
    select_async_canary_preset(
        target,
        urgency,
        &inputs,
        (now_ms, reprobe_interval_ms),
        |preset_id| preset_hard_eligible(preset_id, target, urgency, (&candidates, &pools), now_ms),
    )
}

struct InteractiveCanaryEval<'a> {
    live: &'a LiveRoutingInputs,
    candidates: &'a [ResourceCandidate],
    pools: &'a [SharedQuotaPool],
    selection: &'a ResourceSelectionDecision,
}

fn try_interactive_canary(
    store: &PostgresStore,
    target: TaskDifficulty,
    eval: &InteractiveCanaryEval<'_>,
    activity: Option<&[PresetActivity]>,
    window: (i64, i64),
) -> Option<RoutingDecision> {
    let (now_ms, interval_ms) = window;
    if !canary_interval_allowed(target, interval_ms)
        || !interactive_sla_breach_needs_canary(target, TaskUrgency::Interactive, eval.selection)
    {
        return None;
    }
    let in_flight = store.grading_in_flight().ok()?;
    let owned_act;
    let activity = if let Some(a) = activity {
        a
    } else {
        owned_act = store.grading_activity().ok()?;
        &owned_act
    };
    let live_catalog =
        filter_catalog_by_live_nodes(eval.live.catalog.clone(), &eval.live.nodes, now_ms);
    let inputs = AsyncCanaryInputs {
        catalog: &live_catalog,
        episodes: &eval.live.episodes,
        activity,
        in_flight: &in_flight,
    };
    select_canary_preset(target, &inputs, window, |preset_id| {
        preset_hard_eligible(
            preset_id,
            target,
            TaskUrgency::Interactive,
            (eval.candidates, eval.pools),
            now_ms,
        )
    })
}

/// Route via `EffectFirstRouter` (`Auto`), permitting a bounded canary probe for
/// async L1/L2 tasks or interactive L1/L2 tasks whose empirical winner breaches SLA
/// without a proven reliable fast same-tier peer.
pub(crate) fn route_auto_with_canary(
    store: &PostgresStore,
    target: TaskDifficulty,
    urgency: TaskUrgency,
    activity: Option<&[PresetActivity]>,
    window: (i64, i64),
) -> Result<(RoutingDecision, Option<ResourceSelectionDecision>), String> {
    let (now_ms, _) = window;
    if let Some(decision) = async_canary_for_assignment(store, target, urgency, activity, window) {
        return Ok((decision, None));
    }
    let live = load_live_routing_inputs(store, false)?;
    let request = ResourceRoutingRequest {
        difficulty: target,
        urgency,
        policy: RoutingPolicy::Auto,
        ..ResourceRoutingRequest::default()
    };
    let (candidates, pools) = build_live_candidates(
        &live.catalog,
        &live.nodes,
        &live.episodes,
        &live.prices,
        target,
        now_ms,
    );
    let in_flight = store.grading_in_flight().unwrap_or_default();
    let selection = select_resource_balanced(
        &request,
        &candidates,
        &pools,
        &in_flight,
        super::preset_soft_cap(),
        now_ms,
    );
    let decision = selection_to_routing_decision(
        target,
        None,
        &live.catalog,
        &selection,
        RoutingPolicy::Auto,
    )?;
    if urgency == TaskUrgency::Interactive {
        let eval = InteractiveCanaryEval {
            live: &live,
            candidates: &candidates,
            pools: &pools,
            selection: &selection,
        };
        if let Some(canary) = try_interactive_canary(store, target, &eval, activity, window) {
            return Ok((canary, None));
        }
    }
    Ok((decision, Some(selection)))
}

/// Shared `/api/grading` resource-routing view built over a precomputed [`LiveCandidateContext`].
pub(crate) fn api_resource_routing(
    catalog: &[GradedPreset],
    nodes: &[NodeV1],
    episodes: &[TaskEpisode],
    prices: &Prices,
    now_ms: i64,
    ctx: &LiveCandidateContext,
) -> Value {
    let mut by_difficulty = serde_json::Map::new();
    for difficulty in TaskDifficulty::ALL {
        let candidates = ctx.candidates_for(catalog, nodes, prices, difficulty, now_ms);
        let pools = ctx.pools();
        let by_policy: serde_json::Map<String, Value> = RoutingPolicy::ALL
            .iter()
            .map(|&policy| {
                let req = ResourceRoutingRequest {
                    difficulty,
                    policy,
                    ..ResourceRoutingRequest::default()
                };
                (
                    policy.as_str().to_string(),
                    json!(select_resource(&req, &candidates, pools, now_ms)),
                )
            })
            .collect();
        by_difficulty.insert(difficulty.as_str().to_string(), Value::Object(by_policy));
    }
    let replay_by_policy: serde_json::Map<String, Value> =
        evaluate_live_replays(catalog, nodes, episodes, prices, &RoutingPolicy::ALL)
            .into_iter()
            .map(|report| (report.policy.as_str().to_string(), json!(report)))
            .collect();
    json!({
        "policies": RoutingPolicy::ALL.iter().map(|p| p.as_str()).collect::<Vec<_>>(),
        "decisions": Value::Object(by_difficulty),
        "replay": Value::Object(replay_by_policy),
    })
}

/// Difficulty-independent live routing inputs (drift-filtered peer evidence, quota pools, presets)
/// computed once and reused across per-difficulty candidate assembly.
pub(crate) struct LiveCandidateContext {
    peer_map: BTreeMap<(String, TaskDifficulty), PeerTaskStats>,
    pools: Vec<SharedQuotaPool>,
    preset_pools: BTreeMap<String, String>,
    local_pool_ids: BTreeSet<String>,
}

impl LiveCandidateContext {
    pub(crate) fn new(
        catalog: &[GradedPreset],
        nodes: &[NodeV1],
        episodes: &[TaskEpisode],
        now_ms: i64,
    ) -> Self {
        let (_, drifted) = super::drift_matrix::detect_preset_drift(catalog, episodes, now_ms);
        let recent_floor =
            now_ms.saturating_sub(super::drift_matrix::RECENT_DAYS * super::drift_matrix::DAY_MS);
        let windows = preset_window_starts(catalog);
        let observations: Vec<_> = episodes
            .iter()
            .filter(|ep| episode_in_preset_window(ep, &windows))
            .filter(|ep| {
                ep.first_preset_id
                    .as_deref()
                    .is_none_or(|id| !drifted.contains(id))
                    || ep.closed_at_ms.unwrap_or(ep.updated_at_ms) >= recent_floor
            })
            .filter_map(observation_from_episode)
            .collect();
        let peer_map = aggregate_peer_evidence(&observations);
        let mut pools: Vec<SharedQuotaPool> = json_env("SPAWN_QUOTA_POOLS");
        let local_pool_ids = append_node_local_quota_pools(&mut pools, nodes, now_ms);
        let preset_pools: BTreeMap<String, String> = json_env("SPAWN_PRESET_POOLS");
        Self {
            peer_map,
            pools,
            preset_pools,
            local_pool_ids,
        }
    }

    pub(crate) fn pools(&self) -> &[SharedQuotaPool] {
        &self.pools
    }

    pub(crate) fn candidates_for(
        &self,
        catalog: &[GradedPreset],
        nodes: &[NodeV1],
        prices: &Prices,
        difficulty: TaskDifficulty,
        now_ms: i64,
    ) -> Vec<ResourceCandidate> {
        assemble_candidates(
            catalog,
            nodes,
            &self.peer_map,
            (&self.preset_pools, &self.local_pool_ids),
            prices,
            difficulty,
            (now_ms, true),
        )
    }
}

pub(crate) fn build_live_candidates(
    catalog: &[GradedPreset],
    nodes: &[NodeV1],
    episodes: &[TaskEpisode],
    prices: &Prices,
    difficulty: TaskDifficulty,
    now_ms: i64,
) -> (Vec<ResourceCandidate>, Vec<SharedQuotaPool>) {
    let ctx = LiveCandidateContext::new(catalog, nodes, episodes, now_ms);
    (
        ctx.candidates_for(catalog, nodes, prices, difficulty, now_ms),
        ctx.pools().to_vec(),
    )
}

pub(crate) fn local_quota_family(engine: &str, model: &str) -> Option<&'static str> {
    let lower = model.to_ascii_lowercase();
    match engine {
        "agy" if lower.contains("gemini") => Some("gemini"),
        "agy" if lower.contains("claude") || lower.contains("gpt") => Some("claude_gpt"),
        "codex" => Some("codex"),
        _ => None,
    }
}

fn append_node_local_quota_pools(
    pools: &mut Vec<SharedQuotaPool>,
    nodes: &[NodeV1],
    now_ms: i64,
) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    for node in nodes {
        let mut by_key: BTreeMap<(&str, &str), Vec<&spawn_postgres::NodeLocalQuota>> =
            BTreeMap::new();
        for q in &node.local_quotas {
            by_key
                .entry((q.engine.as_str(), q.family.as_str()))
                .or_default()
                .push(q);
        }
        for ((engine, family), rows) in by_key {
            let pool_id = format!("local:{}:{engine}:{family}", node.name);
            let best_rem = rows
                .iter()
                .filter(|q| !q.disabled)
                .filter_map(|q| q.remaining_pct)
                .max();
            let probed = rows.iter().map(|q| q.probed_at_ms).max().unwrap_or(now_ms);
            let reset = rows
                .iter()
                .filter_map(|q| q.reset_at_ms.filter(|&m| m > now_ms))
                .min();
            let exhausted = rows
                .iter()
                .all(|q| q.disabled || q.remaining_pct == Some(0));
            let snapshot = if exhausted {
                QuotaSnapshotInput::Exhausted {
                    resets_at_ms: reset,
                }
            } else if let Some(rem) = best_rem {
                QuotaSnapshotInput::Observed {
                    remaining_units: u64::from(rem),
                    total_units: 100,
                    reserved_units: 0,
                    observed_at_ms: probed,
                    resets_at_ms: reset,
                }
            } else {
                QuotaSnapshotInput::Unavailable {}
            };
            pools.push(SharedQuotaPool {
                pool_id: pool_id.clone(),
                snapshot,
                cooling_until_ms: exhausted.then_some(reset).flatten(),
            });
            ids.insert(pool_id);
        }
    }
    ids
}

fn for_each_live_replay_step(
    catalog: &[GradedPreset],
    nodes: &[NodeV1],
    episodes: &[TaskEpisode],
    prices: &Prices,
    mut visit: impl FnMut(usize, &ReplayStepInput<'_>),
) {
    let windows = preset_window_starts(catalog);
    let mut closed: Vec<&TaskEpisode> = episodes
        .iter()
        .filter(|ep| {
            ep.first_preset_id.is_some()
                && ep.outcome != EpisodeOutcome::InFlight
                && episode_in_preset_window(ep, &windows)
        })
        .collect();
    closed.sort_by_key(|ep| (ep.assigned_at_ms, ep.task_id));
    let pools: Vec<SharedQuotaPool> = json_env("SPAWN_QUOTA_POOLS");
    let preset_pools: BTreeMap<String, String> = json_env("SPAWN_PRESET_POOLS");
    let mut candidates = assemble_candidates(
        catalog,
        nodes,
        &BTreeMap::new(),
        (&preset_pools, &BTreeSet::new()),
        prices,
        TaskDifficulty::default(),
        (0, false),
    );
    let mut peer_acc = PeerEvidenceAccumulator::default();
    let stride = nodes.len().max(1);
    for (idx, ep) in closed.into_iter().enumerate() {
        let difficulty =
            TaskDifficulty::from_rank(i64::from(ep.difficulty.rank())).unwrap_or_default();
        let node_healths: Vec<_> = nodes
            .iter()
            .map(|n| node_health_at(n, ep.assigned_at_ms))
            .collect();
        let preset_ev: Vec<_> = catalog
            .iter()
            .map(|p| resolve_evidence(|d| peer_acc.stats(&p.preset_id, d), difficulty))
            .collect();
        for (i, c) in candidates.iter_mut().enumerate() {
            if !nodes.is_empty() {
                c.node.health = node_healths[i % stride];
            }
            c.peer_evidence = preset_ev[i / stride];
        }
        let request = ResourceRoutingRequest {
            difficulty,
            urgency: spawn_core::grading::classify_urgency(&ep.brief),
            ..ResourceRoutingRequest::default()
        };
        let input = ReplayStepInput {
            dispatched_at_ms: ep.assigned_at_ms,
            baseline_preset_id: ep.first_preset_id.as_deref().unwrap_or(""),
            baseline_node_name: None,
            observed: observed_outcome_from_episode(ep, catalog, prices),
            request: &request,
            candidates: &candidates,
            pools: &pools,
        };
        visit(idx, &input);
        if let Some(obs) = observation_from_episode(ep) {
            peer_acc.push(&obs);
        }
    }
}

/// Stream live replay evaluation over a single reused candidate buffer across `policies`.
pub(crate) fn evaluate_live_replays(
    catalog: &[GradedPreset],
    nodes: &[NodeV1],
    episodes: &[TaskEpisode],
    prices: &Prices,
    policies: &[RoutingPolicy],
) -> Vec<ReplayEvaluationReport> {
    let mut evals: Vec<_> = policies.iter().copied().map(ReplayEvaluator::new).collect();
    for_each_live_replay_step(catalog, nodes, episodes, prices, |_, input| {
        for eval in &mut evals {
            eval.step_borrowed(input);
        }
    });
    evals.into_iter().map(ReplayEvaluator::finish).collect()
}

pub(crate) fn build_sanitized_replay(
    catalog: &[GradedPreset],
    nodes: &[NodeV1],
    episodes: &[TaskEpisode],
    prices: &Prices,
) -> Vec<SanitizedReplayRecord> {
    let mut records = Vec::new();
    for_each_live_replay_step(catalog, nodes, episodes, prices, |idx, input| {
        records.push(SanitizedReplayRecord {
            task_key: format!("task-{:04}", idx + 1),
            dispatched_at_ms: input.dispatched_at_ms,
            baseline_preset_id: input.baseline_preset_id.to_string(),
            baseline_node_name: None,
            observed: input.observed,
            request: input.request.clone(),
            candidates: input.candidates.to_vec(),
            pools: input.pools.to_vec(),
        });
    });
    records
}

fn assemble_candidates(
    catalog: &[GradedPreset],
    nodes: &[NodeV1],
    peer_map: &BTreeMap<(String, TaskDifficulty), PeerTaskStats>,
    (preset_pools, local_pool_ids): (&BTreeMap<String, String>, &BTreeSet<String>),
    prices: &Prices,
    difficulty: TaskDifficulty,
    (now_ms, estimate_busy_wait): (i64, bool),
) -> Vec<ResourceCandidate> {
    let node_snaps = if nodes.is_empty() {
        vec![local_node_snapshot()]
    } else {
        nodes.iter().map(|n| snapshot_from_v1(n, now_ms)).collect()
    };
    let mut candidates = Vec::new();
    for preset in catalog {
        let engine = preset.driver_id().driver;
        let peer_evidence = resolve_peer_evidence(peer_map, &preset.preset_id, difficulty);
        let base_billing = billing_for_preset(preset, prices, preset_pools);
        let cash_opp = per_pass_micro_usd(prices, &preset.model_label).unwrap_or(25_000);
        let quota_family = local_quota_family(engine, &preset.model_label);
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
            let billing = if !preset_pools.contains_key(&preset.preset_id)
                && let Some(family) = quota_family
                && let pool_id = format!("local:{}:{engine}:{family}", node.node_name)
                && local_pool_ids.contains(&pool_id)
            {
                BillingSpec::Subscription {
                    pool_id,
                    unit_cost_units: 1,
                    base_opportunity_micro_usd: cash_opp,
                }
            } else {
                base_billing.clone()
            };
            candidates.push(ResourceCandidate {
                candidate_id: format!("{}@{}", preset.preset_id, node.node_name),
                preset: preset.clone(),
                permission: PermissionState::Authorized {},
                capabilities: ModelCapabilities {
                    tags: vec!["tool_use".into(), "reasoning".into()],
                    max_context_tokens: 200_000,
                },
                allowed_data_scopes: vec![DataScope::Public, DataScope::Internal],
                billing,
                node,
                peer_evidence,
            });
        }
    }
    candidates
}

pub(super) fn observation_from_episode(ep: &TaskEpisode) -> Option<PeerTaskObservation> {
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
        ReplayVerdict::Timeout {} => PeerOutcome::Timeout { exec_secs },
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

pub(super) fn classify_episode_verdict(ep: &TaskEpisode) -> ReplayVerdict {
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
        EpisodeOutcome::OverBudget => ReplayVerdict::Timeout {},
        EpisodeOutcome::Aborted => ReplayVerdict::InfraFault {
            bucket: FrictionBucket::ControllerHostFault {},
        },
        _ => ReplayVerdict::Unjudged {},
    }
}

fn observed_outcome_from_episode(
    ep: &TaskEpisode,
    catalog: &[GradedPreset],
    prices: &Prices,
) -> ObservedTaskOutcome {
    let delivery_secs = ep
        .closed_at_ms
        .map(|c| u64::try_from(c.saturating_sub(ep.assigned_at_ms).max(0)).unwrap_or(0) / 1000);
    let passes = u64::from(ep.rework.saturating_add(1));
    let incremental_cash_micro_usd = ep
        .first_preset_id
        .as_deref()
        .and_then(|id| catalog.iter().find(|p| p.preset_id == id))
        .and_then(|p| per_pass_micro_usd(prices, &p.model_label))
        .map(|pp| pp.saturating_mul(passes));
    ObservedTaskOutcome {
        verdict: classify_episode_verdict(ep),
        delivery_secs,
        incremental_cash_micro_usd,
    }
}

fn active_rework_secs(ep: &TaskEpisode, first_verified: i64, closed: i64) -> u64 {
    let (mut saw_post, mut total_ms, mut active_start) = (false, 0i64, None::<i64>);
    for s in ep.stages.iter().filter(|s| s.at_ms >= first_verified) {
        match s.kind {
            ControlRecordKind::TaskDelivered => {
                saw_post = true;
                active_start.get_or_insert(s.at_ms);
            }
            ControlRecordKind::TaskReported => {
                if let Some(st) = active_start {
                    total_ms = total_ms.saturating_add(s.at_ms.saturating_sub(st).max(0));
                    active_start = Some(s.at_ms);
                }
            }
            ControlRecordKind::TaskGated
            | ControlRecordKind::TaskReviewed
            | ControlRecordKind::TaskLanded => {
                if let Some(st) = active_start.take() {
                    total_ms = total_ms.saturating_add(s.at_ms.saturating_sub(st).max(0));
                }
            }
            _ => {}
        }
    }
    if let Some(st) = active_start {
        total_ms = total_ms.saturating_add(closed.saturating_sub(st).max(0));
    }
    let ms = if saw_post {
        total_ms
    } else {
        closed.saturating_sub(first_verified)
    };
    u64::try_from(ms.max(0)).unwrap_or(0) / 1000
}

fn phase_timings_secs(ep: &TaskEpisode) -> (u64, u64, u64, u64) {
    let ms_diff =
        |end: i64, start: i64| u64::try_from(end.saturating_sub(start).max(0)).unwrap_or(0) / 1000;
    let delivered = ep.first_delivered_at_ms().unwrap_or(ep.assigned_at_ms);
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
        first_verified.map_or(0, |ver| active_rework_secs(ep, ver, closed))
    } else {
        0
    };
    (
        ms_diff(delivered, ep.assigned_at_ms),
        exec_secs,
        verify_secs,
        rework_secs,
    )
}

fn local_node_snapshot() -> NodeResourceSnapshot {
    NodeResourceSnapshot {
        node_id: "local".into(),
        node_name: "local".into(),
        health: NodeHealthState::Ready {},
        isolation: NodeIsolation::Namespace {},
        supported_engines: ["claude", "agy", "codex", "gemini"]
            .map(str::to_string)
            .to_vec(),
        engine_models: BTreeMap::new(),
        labels: vec!["local".into()],
        capacity_slots: 1,
        free_slots: 1,
        active_queue_depth: 0,
        estimated_queue_wait_secs: 0,
        load1_milli: 0,
        mem_available_mb: 16_384,
        warm_base: WarmBaseState::Warm {},
    }
}

fn node_health_at(node: &NodeV1, now_ms: i64) -> NodeHealthState {
    let lost = node.status == NodeStatus::Active
        && node
            .last_beat_ms
            .is_none_or(|b| now_ms.saturating_sub(b) > DEFAULT_NODE_LOST_MS);
    if node.status != NodeStatus::Active || lost {
        NodeHealthState::Offline {}
    } else if node.drained {
        NodeHealthState::Drained {}
    } else if node.degraded {
        NodeHealthState::Degraded {}
    } else {
        NodeHealthState::Ready {}
    }
}

fn snapshot_from_v1(node: &NodeV1, now_ms: i64) -> NodeResourceSnapshot {
    let health = node_health_at(node, now_ms);
    let spec = node.spec.as_ref();
    let labels: Vec<String> = spec
        .and_then(|s| s.get("labels"))
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let has_jail = spec
        .and_then(|s| s.get("versions")?.get("agent-jail"))
        .and_then(Value::as_str)
        .is_some_and(|v| !v.is_empty());
    let supported_engines = spec
        .and_then(|s| s.get("capacities_total"))
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| {
                    (v.as_u64().unwrap_or(0) > 0)
                        .then(|| k.strip_prefix("agent_").map(str::to_string))
                        .flatten()
                })
                .collect()
        })
        .unwrap_or_default();
    let engine_models = parse_engine_models(spec);
    NodeResourceSnapshot {
        node_id: node.node_id.clone().unwrap_or_else(|| node.name.clone()),
        node_name: node.name.clone(),
        health,
        isolation: if has_jail && labels.iter().any(|l| l == "sandbox:namespace") {
            NodeIsolation::Namespace {}
        } else {
            NodeIsolation::Unisolated {}
        },
        supported_engines,
        engine_models,
        labels,
        capacity_slots: 0,
        free_slots: 0,
        active_queue_depth: 0,
        estimated_queue_wait_secs: 0,
        load1_milli: node.load1_milli.unwrap_or(0),
        mem_available_mb: node
            .mem_available_mb
            .or_else(|| node.mem_avail_bytes.map(|b| b / (1024 * 1024)))
            .unwrap_or(0),
        warm_base: if node.warm_bases.is_empty() {
            WarmBaseState::Cold {}
        } else {
            WarmBaseState::Warm {}
        },
    }
}

fn parse_engine_models(spec: Option<&Value>) -> BTreeMap<String, Vec<String>> {
    spec.and_then(|s| s.get("engine_models"))
        .and_then(Value::as_object)
        .map(|obj| {
            obj.iter()
                .filter_map(|(engine, val)| {
                    let arr = val.as_array()?;
                    if arr.is_empty() {
                        return None;
                    }
                    let mut list: Vec<String> = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect();
                    if list.is_empty() {
                        list.push(String::new());
                    }
                    Some((engine.clone(), list))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Filter a grading catalog to presets runnable on at least one ready compute node.
/// When no remote `nodes` are registered (local/single-host mode), returns `catalog` unchanged.
pub(crate) fn filter_catalog_by_live_nodes(
    catalog: Vec<GradedPreset>,
    nodes: &[NodeV1],
    now_ms: i64,
) -> Vec<GradedPreset> {
    let catalog = super::active_model_policy().filter_presets(catalog);
    if nodes.is_empty() {
        return catalog;
    }
    let ready: Vec<NodeResourceSnapshot> = nodes
        .iter()
        .map(|n| snapshot_from_v1(n, now_ms))
        .filter(|snap| matches!(snap.health, NodeHealthState::Ready {}))
        .collect();
    catalog
        .into_iter()
        .filter(|preset| {
            let engine = preset.driver_id().driver;
            ready.iter().any(|snap| {
                let (cap, _) = node_engine_slots(nodes, &snap.node_name, engine);
                cap > 0
                    && snap.supported_engines.iter().any(|e| e == engine)
                    && snap.engine_models.get(engine).is_none_or(|allowed| {
                        allowed.is_empty()
                            || preset.model_label.is_empty()
                            || allowed.iter().any(|m| m == &preset.model_label)
                    })
            })
        })
        .collect()
}

fn node_engine_slots(nodes: &[NodeV1], node_name: &str, engine: &str) -> (u64, u64) {
    let pool_key = format!("agent_{engine}");
    let Some(node) = nodes.iter().find(|n| n.name == node_name) else {
        return (0, 0);
    };
    let cap = node
        .spec
        .as_ref()
        .and_then(|s| s.get("capacities_total")?.get(&pool_key)?.as_u64())
        .unwrap_or(0);
    let free = node
        .capacities
        .as_ref()
        .and_then(|c| c.get(&pool_key)?.as_u64())
        .unwrap_or(cap);
    (cap, free)
}

pub(super) fn per_pass_micro_usd(prices: &Prices, model_label: &str) -> Option<u64> {
    let usd = prices.usd(model_label, STANDARD_PASS_TOKENS)?;
    if !usd.is_finite() || usd < 0.0 {
        return None;
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "nonnegative finite micro-USD"
    )]
    Some((usd * 1_000_000.0).round() as u64)
}

fn resolve_evidence(
    lookup: impl Fn(TaskDifficulty) -> Option<PeerTaskStats>,
    difficulty: TaskDifficulty,
) -> PeerTaskStats {
    let exact = lookup(difficulty).unwrap_or_default();
    if exact.is_sufficient() {
        return exact;
    }
    TaskDifficulty::ALL
        .into_iter()
        .filter(|d| d.rank() > difficulty.rank())
        .find_map(|d| lookup(d).filter(PeerTaskStats::is_sufficient))
        .unwrap_or(exact)
}

pub(super) fn resolve_peer_evidence(
    peer_map: &BTreeMap<(String, TaskDifficulty), PeerTaskStats>,
    preset_id: &str,
    difficulty: TaskDifficulty,
) -> PeerTaskStats {
    resolve_evidence(
        |d| peer_map.get(&(preset_id.to_string(), d)).copied(),
        difficulty,
    )
}

pub(super) fn billing_for_preset(
    preset: &GradedPreset,
    prices: &Prices,
    preset_pools: &BTreeMap<String, String>,
) -> BillingSpec {
    let cash = per_pass_micro_usd(prices, &preset.model_label);
    if let Some(pool_id) = preset_pools.get(&preset.preset_id) {
        return BillingSpec::Subscription {
            pool_id: pool_id.clone(),
            unit_cost_units: 1,
            base_opportunity_micro_usd: cash.unwrap_or(100_000),
        };
    }
    if cash == Some(0) {
        BillingSpec::Subscription {
            pool_id: format!("included:{}", preset.preset_id),
            unit_cost_units: 1,
            base_opportunity_micro_usd: 0,
        }
    } else {
        BillingSpec::PayPerUse {
            per_pass_cash_micro_usd: cash,
        }
    }
}

fn json_env<T: DeserializeOwned + Default>(key: &str) -> T {
    crate::config::env_value(key)
        .and_then(|raw| serde_json::from_str::<T>(&raw).ok())
        .unwrap_or_default()
}

fn parse_policy_flag(flags: &Flags) -> Result<RoutingPolicy, String> {
    match flags.get("policy") {
        None => Ok(RoutingPolicy::Auto),
        Some(raw) => RoutingPolicy::parse(&raw).ok_or_else(|| {
            format!("--policy must be auto, subscription-first, quality-first, or speed-first, not {raw}")
        }),
    }
}

fn parse_int_flag<T: FromStr>(flags: &Flags, name: &str) -> Result<Option<T>, String> {
    flags
        .get(name)
        .map(|raw| {
            raw.parse::<T>()
                .map_err(|_| format!("--{name} must be a non-negative integer, not {raw}"))
        })
        .transpose()
}

fn parse_route_lock(flags: &Flags) -> Result<Option<ResourceLock>, String> {
    let locks: Vec<ResourceLock> = [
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
    ]
    .into_iter()
    .flatten()
    .collect();
    if locks.len() > 1 {
        return Err(
            "specify at most one of --lock-preset, --lock-model, --lock-engine, --lock-node".into(),
        );
    }
    Ok(locks.into_iter().next())
}

fn parse_route_request(flags: &Flags) -> Result<ResourceRoutingRequest, String> {
    let policy = parse_policy_flag(flags)?;
    let brief = flags.get("brief");
    let inferred = brief
        .as_deref()
        .filter(|_| flags.get("difficulty").is_none() || flags.get("urgency").is_none())
        .map(|b| classify_task_axes(b, flags.switch("llm-classify")));
    let difficulty = match flags.get("difficulty") {
        Some(raw) => TaskDifficulty::parse(&raw)
            .ok_or_else(|| format!("--difficulty is l1, l2 or l3, not {raw}"))?,
        None => inferred
            .as_ref()
            .map_or(TaskDifficulty::L2, |c| c.difficulty),
    };
    let urgency = match flags.get("urgency") {
        Some(raw) => TaskUrgency::parse(&raw)
            .ok_or_else(|| format!("--urgency is interactive or async, not {raw}"))?,
        None => inferred
            .as_ref()
            .map_or(TaskUrgency::Interactive, |c| c.urgency),
    };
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
    let lock = parse_route_lock(flags)?;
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
        quality_rejections: parse_int_flag(flags, "rework")?.unwrap_or(0),
        policy,
        urgency,
        lock,
        required_capabilities,
        min_context_tokens: parse_int_flag(flags, "min-context")?.unwrap_or(0),
        data_scope,
        budget: BudgetConstraint {
            paid_mode,
            max_incremental_cash_micro_usd,
        },
        min_node_mem_mb: parse_int_flag(flags, "min-mem-mb")?.unwrap_or(0),
        sandbox: SandboxRequirement::Any {},
        required_node_labels: Vec::new(),
        max_queue_wait_secs: parse_int_flag(flags, "max-queue-secs")?,
        busy_node_policy: if flags.switch("require-free-slot") {
            BusyNodePolicy::RequireFreeSlot {}
        } else {
            BusyNodePolicy::QueueWithWait {}
        },
        quota_ttl_secs: parse_int_flag(flags, "quota-ttl-secs")?.unwrap_or(300),
        quota_guard: if flags.switch("require-fresh-quota") {
            QuotaGuard::RequireFreshQuota {}
        } else {
            QuotaGuard::AllowUnknownConservative {}
        },
    })
}

fn format_decision_text(decision: &ResourceSelectionDecision) -> String {
    let mut out = vec![format!(
        "resource route: policy={} difficulty={} routed={} required_grade={}",
        decision.policy, decision.difficulty, decision.routed_difficulty, decision.required_grade
    )];
    if let Some(sel) = &decision.selected {
        out.push(format!(
            "selected: {} ({}/{}, node={}, grade={}, cash={}, opp={}, time={}s, first_pass={}, clean_pass={})",
            sel.summary.preset_id,
            sel.summary.engine,
            sel.summary.model_label,
            sel.summary.node_name,
            sel.summary.routing_grade,
            format_usd(sel.summary.estimate.cost.incremental_cash_micro_usd),
            format_usd(sel.summary.estimate.cost.subscription_opportunity_micro_usd),
            sel.summary.estimate.time.total_expected_secs,
            format_bps(sel.summary.estimate.first_pass_bps),
            format_bps(sel.summary.estimate.clean_pass_bps)
        ));
        out.extend(sel.reasons.iter().map(|r| format!("  why: {r}")));
    } else {
        out.push(format!(
            "selected: none ({})",
            decision
                .zero_candidate_reason
                .as_deref()
                .unwrap_or("no eligible candidate")
        ));
    }
    out.extend(
        decision
            .alternatives
            .iter()
            .map(|a| format!("  alt {}: {}", a.summary.candidate_id, a.not_chosen_reason)),
    );
    out.extend(
        decision
            .rejected
            .iter()
            .map(|r| format!("  rejected {}: {}", r.candidate_id, r.summary)),
    );
    out.join("\n")
}

fn format_replay_text(report: &ReplayEvaluationReport) -> String {
    let (cov, base, cf) = (
        &report.sample_coverage,
        &report.baseline_observed,
        &report.counterfactual_estimates,
    );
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

#[cfg(test)]
#[path = "resource_routing_tests.rs"]
mod engine_model_routing_tests;

#[cfg(test)]
#[path = "resource_routing_balanced_tests.rs"]
mod balanced_tests;
