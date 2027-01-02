//! Model × Harness evaluator, 2-axis scenario matrix, and system evaluation score.
//! Backs `/api/grading` (`evaluation`).

use std::collections::BTreeMap;

use serde_json::{Value, json};
use spawn_core::control::{EpisodeOutcome, TaskEpisode};
use spawn_core::grading::resource_router::{
    CandidateEvidenceSource, PeerTaskObservation, PeerTaskStats, ResourceRoutingRequest,
    RoutingPolicy, aggregate_peer_evidence, select_resource,
};
use spawn_core::grading::{GradedPreset, PresetState, SkillGrade, TaskDifficulty, TaskUrgency};
use spawn_postgres::NodeV1;

use super::SystemFrictionView;
use super::resource_routing::{
    LiveCandidateContext, episode_in_preset_window, load_live_routing_inputs,
    observation_from_episode, preset_window_starts,
};
use super::telemetry::EvaluationTelemetry;
use crate::model_prices::Prices;
use crate::{Flags, open_store};

const SLA_SECS: [(TaskDifficulty, u64); 3] = [
    (TaskDifficulty::L1, 300),
    (TaskDifficulty::L2, 420),
    (TaskDifficulty::L3, 600),
];

pub(crate) fn diagnose_command(
    rest: &[String],
    proof_chain_provider: Option<super::telemetry::ProofChainProvider>,
) -> Result<(), String> {
    let flags = Flags::parse_with_switches(rest, &["json"])?;
    super::only(&flags, &[])?;
    let store = open_store()?;
    let lv = load_live_routing_inputs(&store, false)?;
    let now = super::now_ms();
    let fr = super::system_friction_view_30d(&store, &lv.catalog, now)?;
    let act = store.grading_activity().unwrap_or_default();
    let ctx = LiveEvalContext::live(&fr, &act, now, super::reprobe_interval_ms());
    let proof_chain = proof_chain_provider.map(|snapshot| snapshot(&store));
    let telemetry =
        super::telemetry::load_evaluation_telemetry(&store, &lv.catalog, now, proof_chain.as_ref());
    let r = api_evaluation_live_with_telemetry(
        &lv.catalog,
        &lv.nodes,
        &lv.episodes,
        &lv.prices,
        &ctx,
        &telemetry,
    );
    if flags.switch("json") {
        super::print(&r);
        return Ok(());
    }
    let sc = &r["system_score"];
    println!(
        "EffectFirstRouter {}/100 ({}) | bottleneck={} | SLA {}% | Evidence {}%",
        sc["overall_score"],
        sc["grade"],
        r["loss_attribution"]["primary_bottleneck"],
        sc["interactive_sla_score"],
        sc["evidence_coverage_score"]
    );
    if let Some(p) = r.get("pillars").filter(|v| v.is_object()) {
        println!("{}", super::pillars::summary_line(p));
    }
    for d in r["rsi_diagnostics"].as_array().into_iter().flatten() {
        println!(
            "  [{}|{}] {}: {} -> {}",
            d["severity"], d["blame_bucket"], d["target"], d["finding"], d["rsi_command"]
        );
    }
    Ok(())
}

pub(crate) struct LiveEvalContext<'a> {
    pub(crate) friction: &'a SystemFrictionView,
    pub(crate) activity: &'a [spawn_core::grading::PresetActivity],
    pub(crate) now_ms: i64,
    pub(crate) classifier_status: Option<Value>,
    pub(crate) reprobe_interval_secs: Option<u64>,
}

impl<'a> LiveEvalContext<'a> {
    pub(crate) fn live(
        friction: &'a SystemFrictionView,
        activity: &'a [spawn_core::grading::PresetActivity],
        now_ms: i64,
        reprobe_ms: i64,
    ) -> Self {
        Self {
            friction,
            activity,
            now_ms,
            classifier_status: Some(super::semantic_classifier::status_snapshot()),
            reprobe_interval_secs: super::reprobe_interval_secs_opt(reprobe_ms),
        }
    }
}

#[cfg(test)]
pub(crate) use super::observability_tests::api_evaluation;

#[cfg(test)]
pub(crate) fn api_evaluation_live(
    catalog: &[GradedPreset],
    nodes: &[NodeV1],
    episodes: &[TaskEpisode],
    prices: &Prices,
    ctx: &LiveEvalContext<'_>,
) -> Value {
    api_evaluation_live_with_telemetry(
        catalog,
        nodes,
        episodes,
        prices,
        ctx,
        &EvaluationTelemetry::default(),
    )
}

pub(crate) fn api_evaluation_live_with_telemetry(
    catalog: &[GradedPreset],
    nodes: &[NodeV1],
    episodes: &[TaskEpisode],
    prices: &Prices,
    ctx: &LiveEvalContext<'_>,
    telemetry: &EvaluationTelemetry,
) -> Value {
    api_evaluation_live_with_prepared(catalog, nodes, episodes, prices, ctx, telemetry, None)
}

/// Evaluator payload with optional precomputed live routing candidates shared across builders.
pub(crate) fn api_evaluation_live_with_prepared(
    catalog: &[GradedPreset],
    nodes: &[NodeV1],
    episodes: &[TaskEpisode],
    prices: &Prices,
    ctx: &LiveEvalContext<'_>,
    telemetry: &EvaluationTelemetry,
    prepared: Option<&LiveCandidateContext>,
) -> Value {
    let (friction, now_ms, reprobe_secs) = (ctx.friction, ctx.now_ms, ctx.reprobe_interval_secs);
    let mut by_preset: BTreeMap<String, Vec<PeerTaskObservation>> = BTreeMap::new();
    let mut by_preset_diff: BTreeMap<String, BTreeMap<TaskDifficulty, Vec<PeerTaskObservation>>> =
        BTreeMap::new();
    let windows = preset_window_starts(catalog);
    for o in episodes
        .iter()
        .filter(|ep| episode_in_preset_window(ep, &windows))
        .filter_map(observation_from_episode)
    {
        by_preset_diff
            .entry(o.preset_id.clone())
            .or_default()
            .entry(o.difficulty)
            .or_default()
            .push(o.clone());
        let mut flat = o;
        flat.difficulty = TaskDifficulty::L2;
        by_preset
            .entry(flat.preset_id.clone())
            .or_default()
            .push(flat);
    }
    let board = build_leaderboard(catalog, &by_preset, &by_preset_diff, ctx);
    let local_cand_ctx;
    let cand_ctx = if let Some(ctx) = prepared {
        ctx
    } else {
        local_cand_ctx = LiveCandidateContext::new(catalog, nodes, episodes, now_ms);
        &local_cand_ctx
    };
    let matrix = build_scenario_matrix(catalog, nodes, prices, now_ms, cand_ctx);
    let score = build_system_score(&board, &matrix);
    let attribution = build_loss_attribution(catalog, episodes, friction, now_ms);
    let (drift, _) = super::drift_matrix::detect_preset_drift(catalog, episodes, now_ms);
    let mh_matrix = super::drift_matrix::build_model_harness_matrix(&board);
    let mut diags = build_rsi_diagnostics(&board, &matrix, &score, &attribution, ctx, &drift);
    super::drift_matrix::append_drift_and_harness_diagnostics(&mut diags, &drift, &mh_matrix);
    let pillar_ctx = super::pillars::PillarContext {
        friction,
        board: &board,
        drift: &drift,
        telemetry,
        now_ms,
    };
    let (pillars, p_diags) = super::pillars::build_pillars(catalog, nodes, episodes, &pillar_ctx);
    diags.extend(p_diags);
    let funnel = super::telemetry::build_funnel(catalog, episodes, now_ms, telemetry);
    let telem_attribution =
        super::telemetry::build_attribution(catalog, episodes, now_ms, telemetry);
    let counterfactual = super::telemetry::build_counterfactual(catalog, episodes, prices);
    let proof_chain = super::telemetry::build_proof_chain(catalog, episodes, now_ms, telemetry);
    let missions_summary = build_missions_summary(catalog, episodes, now_ms, telemetry);
    let mut out = json!({
        "router_name": "EffectFirstRouter", "system_score": score, "loss_attribution": attribution,
        "model_harness_leaderboard": board, "model_harness_matrix": mh_matrix, "drift_alerts": drift,
        "scenario_matrix": matrix, "rsi_diagnostics": diags, "reprobe_interval_secs": reprobe_secs,
        "pillars": pillars, "funnel": funnel, "attribution": telem_attribution,
        "counterfactual": counterfactual, "proof_chain": proof_chain,
        "missions_summary": missions_summary,
    });
    if let Some(cs) = &ctx.classifier_status {
        out["classifier_status"] = cs.clone();
    }
    out
}

#[derive(Default)]
struct MissionAcc {
    repo: Option<String>,
    landed: u64,
    first_pass: u64,
    active_tasks: u64,
    gate_waits_ms: Vec<u64>,
}

/// Extract a repo basename from a local path, URL, or SCP-style git source.
pub(crate) fn repo_basename(source: &str) -> Option<String> {
    let trimmed = source.trim().trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return None;
    }
    let base = if trimmed.contains("://") {
        trimmed.rsplit('/').next()?
    } else {
        trimmed.rsplit(['/', '\\', ':']).next()?
    };
    let base = base.trim();
    (!base.is_empty() && base != "." && base != "..").then(|| base.to_string())
}

fn mission_repo(mission_id: i64, sources: &[String]) -> String {
    sources
        .iter()
        .find_map(|s| repo_basename(s))
        .unwrap_or_else(|| format!("mission-{mission_id}"))
}

/// Build `evaluation.missions_summary`: per-mission landed count, first-pass
/// rate (basis points over windowed landed tasks, matching `build_attribution`),
/// nearest-rank median gate wait seconds (from `telemetry.funnel`, matching
/// `build_funnel`), and currently active (`InFlight`) tasks.
pub(crate) fn build_missions_summary(
    catalog: &[GradedPreset],
    episodes: &[TaskEpisode],
    now_ms: i64,
    telemetry: &EvaluationTelemetry,
) -> Value {
    let floor = super::telemetry::window_floor(catalog, now_ms, telemetry);
    let mut by_mission: BTreeMap<i64, MissionAcc> = BTreeMap::new();
    for m in &telemetry.missions {
        let acc = by_mission.entry(m.mission_id).or_default();
        if acc.repo.is_none() {
            acc.repo = Some(mission_repo(m.mission_id, &m.sources));
        }
    }
    let mut task_to_mission: BTreeMap<i64, i64> = BTreeMap::new();
    for ep in episodes {
        task_to_mission.insert(ep.task_id, ep.mission_id);
        let acc = by_mission.entry(ep.mission_id).or_default();
        if ep.outcome == EpisodeOutcome::InFlight {
            acc.active_tasks = acc.active_tasks.saturating_add(1);
        }
    }
    for ep in super::telemetry::closed_in_window(catalog, episodes, floor) {
        if ep.outcome != EpisodeOutcome::Landed {
            continue;
        }
        let acc = by_mission.entry(ep.mission_id).or_default();
        acc.landed = acc.landed.saturating_add(1);
        if super::telemetry::episode_revisions(ep) == 0 {
            acc.first_pass = acc.first_pass.saturating_add(1);
        }
    }
    for sample in &telemetry.funnel {
        if let Some(&mission_id) = task_to_mission.get(&sample.task_id)
            && let Some(ms) = sample.gate_wait_ms()
        {
            by_mission
                .entry(mission_id)
                .or_default()
                .gate_waits_ms
                .push(ms);
        }
    }
    let rows = by_mission
        .into_iter()
        .map(|(mission_id, mut acc)| {
            acc.gate_waits_ms.sort_unstable();
            let repo = acc.repo.unwrap_or_else(|| format!("mission-{mission_id}"));
            json!({
                "mission_id": mission_id,
                "repo": repo,
                "landed": acc.landed,
                "first_pass_bps": super::telemetry::bps(acc.first_pass, acc.landed),
                "gate_wait_p50": super::telemetry::nearest_rank(&acc.gate_waits_ms, 50)
                    .map(super::telemetry::secs3),
                "active_tasks": acc.active_tasks,
            })
        })
        .collect();
    Value::Array(rows)
}

fn fit_tag(p: &GradedPreset, s: &PeerTaskStats, clean: u32, p80: u64) -> &'static str {
    match () {
        () if p.state != PresetState::Active => "inactive",
        () if !s.is_sufficient() => "needs_evidence",
        () if clean < 7_500 || s.timeout_samples >= 2 => "degraded_review",
        () if p.routing_grade() == Some(SkillGrade::L3) => "l3_frontier",
        () if p80 <= 180 && clean >= 9_000 => "interactive_fast",
        () if p80 <= 360 && clean >= 8_500 => "mainline_reliable",
        () => "async_batch_only",
    }
}

fn is_canary_due(p: &GradedPreset, tier_suff: bool, ctx: &LiveEvalContext<'_>) -> bool {
    let Some(secs) = ctx.reprobe_interval_secs else {
        return false;
    };
    let Some(g) = p.routing_grade() else {
        return false;
    };
    let last = ctx
        .activity
        .iter()
        .filter(|a| a.preset_id == p.preset_id && a.difficulty == g.difficulty())
        .map(|a| a.last_assigned_ms)
        .max()
        .unwrap_or(i64::MIN)
        .max(p.window_start_ms);
    let interval_ms = i64::try_from(secs)
        .unwrap_or(i64::MAX)
        .saturating_mul(1_000);
    let grade = i32::from(g.rank());
    let preset_readiness = if !p.state.is_routable() {
        super::canary_routing_verified::SpawnCanaryRoutingPresetReadiness::NotRoutable
    } else if p.is_cooling_at(ctx.now_ms) {
        super::canary_routing_verified::SpawnCanaryRoutingPresetReadiness::Cooling
    } else {
        super::canary_routing_verified::SpawnCanaryRoutingPresetReadiness::Ready
    };
    super::canary_routing_verified::spawn_canary_routing_decide_canary_admissibility(
        super::canary_routing_verified::SpawnCanaryRoutingCanaryAdmissibilityInput {
            target_grade: grade,
            preset_grade: grade,
            urgency_async: true,
            reprobe_interval_ms: interval_ms,
            elapsed_ms: ctx.now_ms.saturating_sub(last),
            in_flight: 0,
            peer_evidence_sufficient: tier_suff,
            preset_readiness,
        },
    ) == super::canary_routing_verified::SpawnCanaryRoutingCanaryVerdict::CanaryAllowed
}

fn build_leaderboard(
    catalog: &[GradedPreset],
    by_preset: &BTreeMap<String, Vec<PeerTaskObservation>>,
    by_preset_diff: &BTreeMap<String, BTreeMap<TaskDifficulty, Vec<PeerTaskObservation>>>,
    ctx: &LiveEvalContext<'_>,
) -> Vec<Value> {
    let mut rows: Vec<_> = catalog
        .iter()
        .map(|p| {
            let s = by_preset
                .get(&p.preset_id)
                .and_then(|v| aggregate_peer_evidence(v).into_values().next())
                .unwrap_or_default();
            let mut by_diff = serde_json::Map::new();
            let mut tier_suff = false;
            if let Some(tiers) = by_preset_diff.get(&p.preset_id) {
                for (d, obs) in tiers {
                    if let Some(ds) = aggregate_peer_evidence(obs).into_values().next()
                        && ds.judged_samples > 0
                    {
                        if Some(d.required_grade()) == p.routing_grade() && ds.is_sufficient() {
                            tier_suff = true;
                        }
                        by_diff.insert(
                            d.as_str().to_string(),
                            json!({
                                "judged_samples": ds.judged_samples,
                                "clean_pass_bps": ds.clean_pass_bps().unwrap_or(0),
                                "p80_exec_secs": ds.p80_exec_secs.max(ds.avg_exec_secs),
                            }),
                        );
                    }
                }
            }
            let clean = s.clean_pass_bps().unwrap_or(0);
            let p80 = s.p80_exec_secs.max(s.avg_exec_secs);
            let rw = s
                .judged_samples
                .saturating_sub(s.first_pass_samples)
                .saturating_sub(s.timeout_samples);
            let bucket: u8 = match (p.state == PresetState::Active, s.is_sufficient()) {
                (true, true) => 0,
                (true, false) => 1,
                _ => 2,
            };
            let row = json!({
                "preset_id": p.preset_id,
                "harness": if p.engine_label.is_empty() { p.driver_id().driver } else { p.engine_label.as_str() },
                "model": p.model_label,
                "state": p.state,
                "routing_grade": p.routing_grade(),
                "judged_samples": s.judged_samples,
                "clean_pass_bps": (s.judged_samples > 0).then_some(clean),
                "timeout_samples": s.timeout_samples,
                "rework_samples": rw,
                "p80_exec_secs": (s.judged_samples > 0).then_some(p80),
                "median_exec_secs": (s.judged_samples > 0).then_some(s.avg_exec_secs),
                "median_queue_secs": (s.judged_samples > 0).then_some(s.avg_queue_secs),
                "median_verify_secs": (s.judged_samples > 0).then_some(s.avg_verify_secs),
                "infra_fault_samples": s.infra_fault_samples,
                "evidence_sufficient": s.is_sufficient(),
                "canary_due": is_canary_due(p, tier_suff, ctx),
                "recommended_fit": fit_tag(p, &s, clean, p80),
                "by_difficulty": by_diff,
            });
            (bucket, u32::MAX - clean, p80, p.preset_id.clone(), row)
        })
        .collect();
    rows.sort_by(|a, b| (a.0, a.1, a.2, &a.3).cmp(&(b.0, b.1, b.2, &b.3)));
    rows.into_iter().map(|r| r.4).collect()
}

fn build_scenario_matrix(
    catalog: &[GradedPreset],
    nodes: &[NodeV1],
    prices: &Prices,
    now_ms: i64,
    cand_ctx: &LiveCandidateContext,
) -> Vec<Value> {
    let mut cells = Vec::with_capacity(6);
    for (difficulty, sla) in SLA_SECS {
        let cands = cand_ctx.candidates_for(catalog, nodes, prices, difficulty, now_ms);
        let pools = cand_ctx.pools();
        for urgency in [TaskUrgency::Interactive, TaskUrgency::Async] {
            let req = ResourceRoutingRequest {
                difficulty,
                urgency,
                policy: RoutingPolicy::Auto,
                ..Default::default()
            };
            let dec = select_resource(&req, &cands, pools, now_ms);
            let sel = dec.selected.as_ref();
            let secs = sel.map(|s| s.summary.estimate.time.total_expected_secs);
            let mode = match sel.map(|s| s.summary.estimate.evidence) {
                None => "none",
                Some(CandidateEvidenceSource::PeerEmpirical { .. }) => "empirical",
                Some(CandidateEvidenceSource::TrustedGradingPrior { .. }) => "cold_start",
            };
            cells.push(json!({
                "difficulty": difficulty,
                "urgency": urgency,
                "selected_preset_id": sel.map(|s| &s.summary.preset_id),
                "selected_grade": sel.map(|s| s.summary.routing_grade),
                "harness": sel.map(|s| &s.summary.engine),
                "model": sel.map(|s| &s.summary.model_label),
                "clean_pass_bps": sel.map(|s| s.summary.estimate.clean_pass_bps),
                "expected_secs": secs,
                "exec_secs": sel.map(|s| s.summary.estimate.time.exec_secs),
                "queue_verify_secs": sel.map(|s| s.summary.estimate.time.queue_secs.saturating_add(s.summary.estimate.time.verify_secs)),
                "sla_secs": (urgency == TaskUrgency::Interactive).then_some(sla),
                "within_sla": sel.is_some()
                    && (urgency == TaskUrgency::Async || secs.unwrap_or(u64::MAX) <= sla),
                "effect_loss": sel.map(|s| s.summary.estimate.cost.effect_loss),
                "evidence_mode": mode,
                "why": sel.and_then(|s| s.reasons.first()).cloned()
                    .or(dec.zero_candidate_reason).unwrap_or_default(),
            }));
        }
    }
    cells
}

fn build_system_score(rows: &[Value], cells: &[Value]) -> Value {
    let active = rows.iter().filter(|r| r["state"] == "active").count() as u64;
    let emp: Vec<&Value> = rows
        .iter()
        .filter(|r| r["state"] == "active" && r["evidence_sufficient"] == true)
        .collect();
    let cov = (emp.len() as u64 * 100) / active.max(1);
    let clean = (!emp.is_empty()).then(|| {
        let (w, n) = emp.iter().fold((0u64, 0u64), |(w, n), r| {
            let k = r["judged_samples"].as_u64().unwrap_or(1).max(1);
            (w + r["clean_pass_bps"].as_u64().unwrap_or(0) * k, n + k)
        });
        (w / n.max(1)) / 100
    });
    let cnt = |f: fn(&Value) -> bool| cells.iter().filter(|c| f(c)).count() as u64;
    let sla = (cnt(|c| c["urgency"] == "interactive" && c["within_sla"] == true) * 100) / 3;
    let pool = (cnt(|c| c["selected_preset_id"].is_string()) * 100) / 6;
    let overall = clean.map_or((sla * 40 + cov * 20 + pool * 40) / 100, |c| {
        (c * 45 + sla * 25 + cov * 15 + pool * 15) / 100
    });
    let grade = match (clean, overall >= 80) {
        (None, _) => "cold_start",
        (Some(_), true) => "healthy",
        (Some(_), false) => "degraded",
    };
    json!({
        "overall_score": overall, "grade": grade, "clean_pass_score": clean,
        "interactive_sla_score": sla, "evidence_coverage_score": cov, "pool_readiness_score": pool,
    })
}

fn build_loss_attribution(
    catalog: &[GradedPreset],
    episodes: &[TaskEpisode],
    friction: &SystemFrictionView,
    now_ms: i64,
) -> Value {
    let floor = super::friction_since_ms(catalog)
        .unwrap_or(0)
        .max(now_ms.saturating_sub(30 * super::drift_matrix::DAY_MS));
    let cut_24h = now_ms.saturating_sub(super::drift_matrix::DAY_MS);
    let (mut rm, mut mc, mut hc) = (0u64, 0u64, 0u64);
    let (mut rm24, mut mc24, mut hc24) = (0u64, 0u64, 0u64);
    for ep in episodes {
        let closed = ep.closed_at_ms.unwrap_or(ep.updated_at_ms);
        if ep.outcome == EpisodeOutcome::InFlight || closed < floor {
            continue;
        }
        let recent = u64::from(closed >= cut_24h);
        let stepped = ep.first_preset_id != ep.preset_id
            && ep.first_preset_id.is_some()
            && ep.preset_id.is_some()
            && ep.quality_rejections > 0;
        if stepped {
            rm += 1;
            rm24 += recent;
        } else if ep.outcome == EpisodeOutcome::Aborted && ep.reports == 0 {
            hc += 1;
            hc24 += recent;
        } else if ep.outcome == EpisodeOutcome::OverBudget || ep.quality_rejections > 0 {
            mc += 1;
            mc24 += recent;
        }
    }
    let f = &friction.summary;
    let ft = match f.affected_tasks {
        0 => f.incidents,
        n => n,
    };
    let primary = [
        ("router_misclassification", rm),
        ("model_capability_or_speed", mc),
        ("harness_compat", hc),
        ("system_friction", ft),
    ]
    .into_iter()
    .max_by_key(|(_, n)| *n)
    .filter(|(_, n)| *n > 0)
    .map_or("none", |(k, _)| k);
    let mut obj = json!({"router_misclassification": rm, "router_misclassification_24h": rm24, "router_misclassification_tasks": rm, "router_misclassification_tasks_24h": rm24, "model_capability_or_speed": mc, "model_capability_or_speed_24h": mc24, "model_capability_or_speed_tasks": mc, "model_capability_or_speed_tasks_24h": mc24, "harness_compat": hc, "harness_compat_24h": hc24, "harness_compat_tasks": hc, "harness_compat_tasks_24h": hc24, "system_friction": f.incidents, "system_friction_tasks": f.affected_tasks, "window_since_ms": floor, "primary_bottleneck": primary});
    if let Some(rec) = &friction.recency {
        obj["system_friction_24h"] = json!(rec.incidents_24h);
        obj["system_friction_tasks_24h"] = json!(rec.affected_tasks_24h);
    }
    obj
}

pub(super) fn push_diag_with_action(
    out: &mut Vec<Value>,
    m: [&str; 4],
    gain: u64,
    f: &str,
    act: &str,
    c: &str,
) {
    out.push(json!({"id":m[0],"severity":m[1],"category":m[2],"blame_bucket":m[2],"target":m[3],"expected_score_gain":gain,"finding":f,"recommended_action":act,"rsi_command":c}));
}

pub(super) fn push_diag(out: &mut Vec<Value>, m: [&str; 4], gain: u64, f: &str, c: &str) {
    let act = match m[2] {
        "router_misclassification" => "Enable llm-two-axis or refresh active pool evidence",
        "system_friction" => "Repair top system friction bucket in next RSI cycle",
        "harness_compat" => "Check harness protocol compatibility or switch harness",
        _ => "Restrict to async-only, switch harness, or disable preset",
    };
    push_diag_with_action(out, m, gain, f, act, c);
}

fn append_model_health_diags(out: &mut Vec<Value>, rows: &[Value], drift: &[Value]) {
    let recent_clean: BTreeMap<&str, u64> = drift
        .iter()
        .filter(|d| d["recent_samples"].as_u64().unwrap_or(0) >= 5)
        .filter_map(|d| {
            Some((
                d["preset_id"].as_str()?,
                d["recent_clean_pass_bps"].as_u64()?,
            ))
        })
        .collect();
    for r in rows
        .iter()
        .filter(|r| r["state"] == "active" && r["evidence_sufficient"] == true)
    {
        let id = r["preset_id"].as_str().unwrap_or("");
        let (clean, to) = (
            r["clean_pass_bps"].as_u64().unwrap_or(10_000),
            r["timeout_samples"].as_u64().unwrap_or(0),
        );
        let recent = recent_clean.get(id).copied();
        let eff = recent.unwrap_or(clean);
        if eff < 7_500 || to >= 2 {
            let win = if recent.is_some() { "7d " } else { "" };
            let f = format!(
                "{id} {win}CleanPass {}.{}%, timeouts {to}",
                eff / 100,
                (eff % 100) / 10
            );
            push_diag(
                out,
                [
                    &format!("model-health:{id}"),
                    "high",
                    "model_capability_or_speed",
                    id,
                ],
                12,
                &f,
                &format!("spawn grade disable {id}"),
            );
        }
    }
}

fn append_sla_breach_diags(out: &mut Vec<Value>, rows: &[Value], cells: &[Value]) {
    for c in cells
        .iter()
        .filter(|c| c["urgency"] == "interactive" && c["within_sla"] == false)
    {
        let d = c["difficulty"].as_str().unwrap_or("l2");
        let (id, target) = (
            format!("sla-breach:{d}:interactive"),
            format!("{d}/interactive"),
        );
        let Some(sel) = c["selected_preset_id"].as_str() else {
            let why = c["why"].as_str().unwrap_or("none");
            push_diag_with_action(
                out,
                [&id, "high", "router_misclassification", &target],
                8,
                &format!("{d} interactive has no eligible candidate ({why})"),
                &format!("Restore an eligible {d} preset, node capacity, or quota pool"),
                &format!("spawn grade route --difficulty {d} --urgency interactive --json"),
            );
            continue;
        };
        let (secs, sla) = (
            c["expected_secs"].as_u64().unwrap_or(0),
            c["sla_secs"].as_u64().unwrap_or(0),
        );
        let (exec, qv) = (
            c["exec_secs"].as_u64().unwrap_or(0),
            c["queue_verify_secs"].as_u64().unwrap_or(0),
        );
        let cell_diff = TaskDifficulty::parse(d).unwrap_or(TaskDifficulty::L2);
        let sel_grade = c["selected_grade"].as_str().and_then(SkillGrade::parse);
        let over = sel_grade.is_some_and(|g| g > cell_diff.required_grade());
        let has_emp_tier = rows.iter().any(|r| {
            r["state"] == "active"
                && r["routing_grade"].as_str() == Some(d)
                && r["by_difficulty"]
                    .get(d)
                    .and_then(|v| v["judged_samples"].as_u64())
                    .unwrap_or(0)
                    >= 5
        });
        let g = sel_grade.map_or("higher", SkillGrade::as_str);
        let route_cmd = format!("spawn grade route --difficulty {d} --urgency interactive --json");
        let gate_over = exec <= sla && exec.saturating_add(qv) > sla;
        let (bucket, finding, action, cmd) = match (over, has_emp_tier, qv > exec || gate_over) {
            (true, false, _) => (
                "router_misclassification",
                format!(
                    "{d} interactive fell back to {g} preset {sel} (est {secs}s > {sla}s; exec {exec}s, q/verify {qv}s): no empirical {d} peer"
                ),
                format!("Collect >=5 empirical samples on faster {d} presets via async canary"),
                "spawn grade status --json".into(),
            ),
            (_, _, true) => (
                "system_friction",
                format!(
                    "{d} interactive -> {sel} (est {secs}s > {sla}s; exec {exec}s, q/verify {qv}s)"
                ),
                "Exec is within SLA; reduce queue wait and gate verification latency before changing models".into(),
                "spawn scorecard --json".into(),
            ),
            (true, true, false) => (
                "model_capability_or_speed",
                format!(
                    "{d} interactive chose {g} preset {sel} (est {secs}s > {sla}s; exec {exec}s, q/verify {qv}s) over {d} peers"
                ),
                format!("Improve {d} peer CleanPass or reduce {sel} latency for interactive SLA"),
                route_cmd,
            ),
            (false, _, false) => (
                "model_capability_or_speed",
                format!(
                    "{d} interactive -> {sel} (est {secs}s > {sla}s; exec {exec}s, q/verify {qv}s)"
                ),
                "Restrict to async-only, switch harness, or disable preset".into(),
                route_cmd,
            ),
        };
        push_diag_with_action(
            out,
            [&id, "high", bucket, &target],
            8,
            &finding,
            &action,
            &cmd,
        );
    }
}

fn build_rsi_diagnostics(
    rows: &[Value],
    cells: &[Value],
    score: &Value,
    attr: &Value,
    ctx: &LiveEvalContext<'_>,
    drift: &[Value],
) -> Vec<Value> {
    let (friction, reprobe_interval_secs) = (ctx.friction, ctx.reprobe_interval_secs);
    let mut out = Vec::new();
    append_model_health_diags(&mut out, rows, drift);
    let rm = attr["router_misclassification"].as_u64().unwrap_or(0);
    if rm >= 2 {
        let rm24 = attr["router_misclassification_24h"].as_u64().unwrap_or(rm);
        let sev = if rm24 == 0 { "info" } else { "high" };
        let act = ctx
            .classifier_status
            .as_ref()
            .filter(|cs| {
                matches!(
                    cs["effective_method"].as_str(),
                    Some("llm-two-axis" | "cascade-compiled-llm")
                )
            })
            .map_or_else(
                || "Enable llm-two-axis or refresh active pool evidence".into(),
                |cs| {
                    let method = cs["effective_method"].as_str().unwrap_or("llm-two-axis");
                    format!(
                        "{method} is active ({}); review historical step-up tasks or calibrate tier thresholds",
                        cs["primary_model"].as_str().unwrap_or("configured")
                    )
                },
            );
        push_diag_with_action(
            &mut out,
            [
                "router:misclassification",
                sev,
                "router_misclassification",
                "SemanticAxisClassifier",
            ],
            10,
            &format!("{rm} step-up rework(s) from under-tiered routing ({rm24} in 24h)"),
            &act,
            "spawn grade route --llm-classify --brief <text> --json",
        );
    }
    append_sla_breach_diags(&mut out, rows, cells);
    let cov = score["evidence_coverage_score"].as_u64().unwrap_or(0);
    if cov < 50 {
        let act = reprobe_interval_secs.map_or_else(
            || "Enable SPAWN_GRADING_REPROBE_SECS to collect bounded async canary samples".into(),
            |s| format!("Async canary is enabled (every {s}s); run L1/L2 async tasks to collect >=5 samples per active preset"),
        );
        push_diag_with_action(
            &mut out,
            [
                "cold-start:evidence-coverage",
                "medium",
                "router_misclassification",
                "active_pool",
            ],
            6,
            &format!("Empirical coverage only {cov}% of active presets"),
            &act,
            "spawn grade status --json",
        );
    }
    if let Some(top) = friction.summary.top.first().filter(|t| t.incidents >= 3) {
        let b = top.bucket.as_str();
        let (sev, f) = match &friction.recency {
            None => (
                "medium",
                format!(
                    "{b}: {} incidents ({}s wasted)",
                    top.incidents, top.wasted_secs
                ),
            ),
            Some(rec) => {
                let n24 = rec.by_bucket.get(&top.bucket).map_or(0, |r| r.0);
                (
                    if n24 == 0 { "info" } else { "medium" },
                    format!(
                        "{b}: {} incidents across {} tasks ({n24} in 24h, {}s wasted)",
                        top.incidents, top.affected_tasks, top.wasted_secs
                    ),
                )
            }
        };
        push_diag(
            &mut out,
            [&format!("friction:{b}"), sev, "system_friction", b],
            7,
            &f,
            "spawn scorecard --json",
        );
    }
    out
}
