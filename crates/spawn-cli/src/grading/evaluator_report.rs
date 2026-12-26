//! Model × Harness evaluator, 2-axis scenario matrix, and system evaluation score.
//! Backs `/api/grading` (`evaluation`).

use std::collections::BTreeMap;

use serde_json::{Value, json};
use spawn_core::control::TaskEpisode;
use spawn_core::grading::resource_router::{
    EvidenceMode, PeerTaskObservation, PeerTaskStats, ResourceRoutingRequest, RoutingPolicy,
    aggregate_peer_evidence, select_resource,
};
use spawn_core::grading::{GradedPreset, PresetState, SkillGrade, TaskDifficulty, TaskUrgency};
use spawn_postgres::NodeV1;

use super::resource_routing::{build_live_candidates, observation_from_episode};
use crate::model_prices::Prices;

const SLA_SECS: [(TaskDifficulty, u64); 3] = [
    (TaskDifficulty::L1, 300),
    (TaskDifficulty::L2, 420),
    (TaskDifficulty::L3, 600),
];

pub(crate) fn api_evaluation(
    catalog: &[GradedPreset],
    nodes: &[NodeV1],
    episodes: &[TaskEpisode],
    prices: &Prices,
    now_ms: i64,
) -> Value {
    let mut by_preset: BTreeMap<String, Vec<PeerTaskObservation>> = BTreeMap::new();
    for mut o in episodes.iter().filter_map(observation_from_episode) {
        o.difficulty = TaskDifficulty::L2;
        by_preset.entry(o.preset_id.clone()).or_default().push(o);
    }
    let board = build_leaderboard(catalog, &by_preset);
    let matrix = build_scenario_matrix(catalog, nodes, episodes, prices, now_ms);
    let score = build_system_score(&board, &matrix);
    json!({
        "router_name": "EffectFirstRouter",
        "system_score": score,
        "model_harness_leaderboard": board,
        "scenario_matrix": matrix,
    })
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

fn build_leaderboard(
    catalog: &[GradedPreset],
    by_preset: &BTreeMap<String, Vec<PeerTaskObservation>>,
) -> Vec<Value> {
    let mut rows: Vec<_> = catalog
        .iter()
        .map(|p| {
            let s = by_preset
                .get(&p.preset_id)
                .and_then(|v| aggregate_peer_evidence(v).into_values().next())
                .unwrap_or_default();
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
                "harness": p.driver_id().driver,
                "model": p.model_label,
                "state": p.state,
                "routing_grade": p.routing_grade(),
                "judged_samples": s.judged_samples,
                "clean_pass_bps": (s.judged_samples > 0).then_some(clean),
                "timeout_samples": s.timeout_samples,
                "rework_samples": rw,
                "p80_exec_secs": (s.judged_samples > 0).then_some(p80),
                "evidence_sufficient": s.is_sufficient(),
                "recommended_fit": fit_tag(p, &s, clean, p80),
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
    episodes: &[TaskEpisode],
    prices: &Prices,
    now_ms: i64,
) -> Vec<Value> {
    let mut cells = Vec::with_capacity(6);
    for (difficulty, sla) in SLA_SECS {
        let (cands, pools) =
            build_live_candidates(catalog, nodes, episodes, prices, difficulty, now_ms);
        for urgency in [TaskUrgency::Interactive, TaskUrgency::Async] {
            let req = ResourceRoutingRequest {
                difficulty,
                urgency,
                policy: RoutingPolicy::Auto,
                ..Default::default()
            };
            let dec = select_resource(&req, &cands, &pools, now_ms);
            let emp = matches!(dec.evidence_mode, EvidenceMode::EmpiricalPeerEvidence {});
            let sel = dec.selected.as_ref();
            let secs = sel.map(|s| s.summary.estimate.time.total_expected_secs);
            let mode = match (sel, emp) {
                (None, _) => "none",
                (Some(_), true) => "empirical",
                (Some(_), false) => "cold_start",
            };
            cells.push(json!({
                "difficulty": difficulty,
                "urgency": urgency,
                "selected_preset_id": sel.map(|s| &s.summary.preset_id),
                "harness": sel.map(|s| &s.summary.engine),
                "model": sel.map(|s| &s.summary.model_label),
                "clean_pass_bps": sel.map(|s| s.summary.estimate.clean_pass_bps),
                "expected_secs": secs,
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
