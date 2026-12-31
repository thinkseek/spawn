//! White-box Three-Pillar System Evaluator (Performance × Stability × Resource).
//! Computes floor-/ceiling-raising metrics from already-loaded inputs (zero extra SQL),
//! backed by the `spawn.three_pillar_score` Cairn kernel.
use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};
use spawn_core::control::{EpisodeOutcome, TaskEpisode};
use spawn_core::grading::resource_replay::ReplayVerdict;
use spawn_core::grading::resource_router::{PeerTaskObservation, aggregate_peer_evidence};
use spawn_core::grading::{GradedPreset, SkillGrade, TaskDifficulty, TaskUrgency};
use spawn_postgres::{NodeStatus, NodeV1};

use super::three_pillar_score_verified::{
    self, SpawnThreePillarScoreDifficulty, SpawnThreePillarScorePillarId,
    SpawnThreePillarScoreRsiMode, SpawnThreePillarScoreUrgency,
};
use super::{
    SystemFrictionView, evaluator_report::push_diag_with_action, resource_routing as rr,
    telemetry::EvaluationTelemetry,
};

/// Nearest-rank percentile (`0..=100`) over an ascending slice (`0` when empty).
fn pct(s: &[u64], p: usize) -> u64 {
    let i = (p * s.len()).div_ceil(100).saturating_sub(1);
    s.get(i).or(s.last()).copied().unwrap_or(0)
}
fn rdiv(n: u64, d: u64) -> u64 {
    n.saturating_add(d / 2).checked_div(d).unwrap_or(0)
}
fn sat_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}
fn to_u64(v: i64) -> u64 {
    u64::try_from(v.max(0)).unwrap_or(0)
}
fn cairn_diff(diff: TaskDifficulty) -> SpawnThreePillarScoreDifficulty {
    match diff {
        TaskDifficulty::L1 => SpawnThreePillarScoreDifficulty::DiffL1,
        TaskDifficulty::L2 => SpawnThreePillarScoreDifficulty::DiffL2,
        TaskDifficulty::L3 => SpawnThreePillarScoreDifficulty::DiffL3,
    }
}
fn cairn_urgency(urgency: TaskUrgency) -> SpawnThreePillarScoreUrgency {
    match urgency {
        TaskUrgency::Interactive => SpawnThreePillarScoreUrgency::Interactive,
        TaskUrgency::Async => SpawnThreePillarScoreUrgency::Async,
    }
}

const PILLAR_FLOOR_BREACH_SCORE: u64 = 40;

/// Inputs for [`build_pillars`] beyond catalog/nodes/episodes.
pub(crate) struct PillarContext<'a> {
    pub(crate) friction: &'a SystemFrictionView,
    pub(crate) board: &'a [Value],
    pub(crate) drift: &'a [Value],
    pub(crate) telemetry: &'a EvaluationTelemetry,
    pub(crate) now_ms: i64,
}

/// Split `total_p90_secs` into `(non_gate_secs, gate_wait_secs, gate_exec_secs)`.
/// Conserves `total_p90_secs` when split telemetry is present, scaling proportionally
/// if independent p90 quantiles exceed the total.
pub(crate) fn split_gate_latency(
    total_p90_secs: u64,
    gate_wait_p90_secs: Option<u64>,
    gate_exec_p90_secs: Option<u64>,
) -> (u64, u64, u64) {
    if gate_wait_p90_secs.is_none() && gate_exec_p90_secs.is_none() {
        return (total_p90_secs, 0, 0);
    }
    let w = gate_wait_p90_secs.unwrap_or(0);
    let e = gate_exec_p90_secs.unwrap_or(0);
    let sum = w.saturating_add(e);
    if sum == 0 {
        return (total_p90_secs, 0, 0);
    }
    if sum <= total_p90_secs {
        (total_p90_secs - sum, w, e)
    } else {
        let scaled_w = u64::try_from(
            u128::from(w).saturating_mul(u128::from(total_p90_secs)) / u128::from(sum),
        )
        .unwrap_or(total_p90_secs);
        (0, scaled_w, total_p90_secs.saturating_sub(scaled_w))
    }
}

/// Calibrated performance score details returned by the Cairn `three_pillar_score` kernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PerfCalibration {
    pub(crate) difficulty: TaskDifficulty,
    pub(crate) urgency: TaskUrgency,
    pub(crate) non_gate_secs: u64,
    pub(crate) effective_p90_secs: u64,
    pub(crate) comfort_p90_secs: u64,
    pub(crate) half_scale_secs: u64,
    pub(crate) score: u64,
}

/// Compute the smooth, bounded, monotonic performance score for `(diff, urgency)`
/// distinguishing `gate_wait_p90_secs` from `gate_exec_p90_secs`.
pub(crate) fn calibrate_performance(
    has_samples: bool,
    diff: TaskDifficulty,
    urgency: TaskUrgency,
    total_p90_secs: u64,
    gate_wait_p90_secs: Option<u64>,
    gate_exec_p90_secs: Option<u64>,
) -> PerfCalibration {
    let cd = cairn_diff(diff);
    let cu = cairn_urgency(urgency);
    let (non_gate_secs, gate_wait_secs, gate_exec_secs) =
        split_gate_latency(total_p90_secs, gate_wait_p90_secs, gate_exec_p90_secs);
    let eff = to_u64(
        three_pillar_score_verified::spawn_three_pillar_score_effective_latency_secs(
            cu,
            sat_i64(non_gate_secs),
            sat_i64(gate_wait_secs),
            sat_i64(gate_exec_secs),
        ),
    );
    let comfort =
        to_u64(three_pillar_score_verified::spawn_three_pillar_score_comfort_secs(cd, cu));
    let half =
        to_u64(three_pillar_score_verified::spawn_three_pillar_score_half_scale_secs(cd, cu));
    let score = to_u64(
        three_pillar_score_verified::spawn_three_pillar_score_performance_score(
            has_samples,
            cd,
            cu,
            sat_i64(non_gate_secs),
            sat_i64(gate_wait_secs),
            sat_i64(gate_exec_secs),
        ),
    );
    PerfCalibration {
        difficulty: diff,
        urgency,
        non_gate_secs,
        effective_p90_secs: eff,
        comfort_p90_secs: comfort,
        half_scale_secs: half,
        score,
    }
}

fn gate_phase_p90_secs(telemetry: &EvaluationTelemetry) -> (Option<u64>, Option<u64>) {
    let mut wait_ms = Vec::new();
    let mut exec_ms = Vec::new();
    for s in &telemetry.funnel {
        if let Some(w) = s.gate_wait_ms() {
            wait_ms.push(w);
        }
        if let (Some(gv), Some(gs)) = (s.gate_verdict_at_ms, s.gate_start_at_ms) {
            exec_ms.push(u64::try_from(gv.saturating_sub(gs).max(0)).unwrap_or(0));
        }
    }
    wait_ms.sort_unstable();
    exec_ms.sort_unstable();
    let wait_p90 = (!wait_ms.is_empty()).then(|| rdiv(pct(&wait_ms, 90), 1_000));
    let exec_p90 = (!exec_ms.is_empty()).then(|| rdiv(pct(&exec_ms, 90), 1_000));
    (wait_p90, exec_p90)
}

fn median_difficulty(obs: &[PeerTaskObservation]) -> TaskDifficulty {
    if obs.is_empty() {
        return TaskDifficulty::L2;
    }
    let mut diffs: Vec<TaskDifficulty> = obs.iter().map(|o| o.difficulty).collect();
    diffs.sort_unstable_by_key(|d| d.rank());
    let i = (50 * diffs.len()).div_ceil(100).saturating_sub(1);
    diffs.get(i).copied().unwrap_or(TaskDifficulty::L2)
}

pub(crate) fn summary_line(p: &Value) -> String {
    let (m, w) = (p["rsi_mode"].as_str(), p["weakest_pillar"].as_str());
    let sc = |k: &str| p[k]["score"].as_u64().unwrap_or(0);
    format!(
        "pillars: mode={} weakest={} perf={}/100 stab={}/100 res={}/100",
        m.unwrap_or("unknown"),
        w.unwrap_or("unknown"),
        sc("performance"),
        sc("stability"),
        sc("resource")
    )
}

/// Build `evaluation.pillars` and pillar-generated `rsi_diagnostics` items.
pub(crate) fn build_pillars(
    catalog: &[GradedPreset],
    nodes: &[NodeV1],
    episodes: &[TaskEpisode],
    ctx: &PillarContext<'_>,
) -> (Value, Vec<Value>) {
    let win = rr::preset_window_starts(catalog);
    let (mut closed, mut obs) = (Vec::new(), Vec::new());
    for ep in episodes {
        if ep.outcome != EpisodeOutcome::InFlight && rr::episode_in_preset_window(ep, &win) {
            closed.push(ep);
            obs.extend(rr::observation_from_episode(ep));
        }
    }
    let act: Vec<_> = nodes
        .iter()
        .filter(|n| n.status == NodeStatus::Active)
        .collect();
    let (gate_wait_p90, gate_exec_p90) = gate_phase_p90_secs(ctx.telemetry);
    let (perf, dom, ps) = build_performance(&obs, gate_wait_p90, gate_exec_p90);
    let (stab, st_m, ss) =
        build_stability(&obs, &act, ctx.friction, ctx.board, ctx.drift, ctx.now_ms);
    let (res, res_m, res_has_data, rs) = build_resource(catalog, &act, &closed, ctx.now_ms);
    let diags = pillar_diags(
        dom,
        st_m,
        res_m,
        ((!obs.is_empty(), ps), ss, (res_has_data, rs)),
    );
    let weak = match three_pillar_score_verified::spawn_three_pillar_score_weakest_pillar(
        sat_i64(ps),
        sat_i64(ss),
        sat_i64(rs),
    ) {
        SpawnThreePillarScorePillarId::Performance => "performance",
        SpawnThreePillarScorePillarId::Stability => "stability",
        SpawnThreePillarScorePillarId::Resource => "resource",
    };
    let has_high_diag = diags.iter().any(|d| d["severity"] == "high");
    let mode = match three_pillar_score_verified::spawn_three_pillar_score_select_rsi_mode(
        sat_i64(ps),
        sat_i64(ss),
        sat_i64(rs),
        has_high_diag,
    ) {
        SpawnThreePillarScoreRsiMode::FloorRaising => "floor_raising",
        SpawnThreePillarScoreRsiMode::CeilingRaising => "ceiling_raising",
    };
    let val = json!({"performance":perf,"stability":stab,"resource":res,"rsi_mode":mode,"weakest_pillar":weak});
    (val, diags)
}

fn append_pillar_floor_breaches(
    out: &mut Vec<Value>,
    (dn, ds, db): (&str, u64, &str),
    (perf_has_samples, ps): (bool, u64),
    ss: u64,
    (res_has_data, rs): (bool, u64),
) {
    if perf_has_samples && ps < PILLAR_FLOOR_BREACH_SCORE {
        push_diag_with_action(
            out,
            ["pillar:performance:floor-breach", "high", db, "performance"],
            15,
            &format!(
                "performance pillar score {ps}/100 is below floor ({PILLAR_FLOOR_BREACH_SCORE}); dominant stage {dn} ({ds}% of p50)"
            ),
            "Diagnose performance floor breach across queue, exec, and gate wait/verify latency",
            "spawn grade diagnose --json",
        );
    }
    if ss < PILLAR_FLOOR_BREACH_SCORE {
        push_diag_with_action(
            out,
            [
                "pillar:stability:floor-breach",
                "high",
                "system_friction",
                "stability",
            ],
            15,
            &format!(
                "stability pillar score {ss}/100 is below floor ({PILLAR_FLOOR_BREACH_SCORE})"
            ),
            "Diagnose stability floor breach (infra friction, degraded nodes, strikes, or preset drift)",
            "spawn grade diagnose --json",
        );
    }
    if res_has_data && rs < PILLAR_FLOOR_BREACH_SCORE {
        push_diag_with_action(
            out,
            [
                "pillar:resource:floor-breach",
                "high",
                "router_misclassification",
                "resource",
            ],
            15,
            &format!("resource pillar score {rs}/100 is below floor ({PILLAR_FLOOR_BREACH_SCORE})"),
            "Diagnose resource floor breach (goodput, L3 overspend, node saturation, or expiring quotas)",
            "spawn grade status --json",
        );
    }
}

fn pillar_diags(
    (dn, dp, tp, ds): (&str, u64, u64, u64),
    (deg, stk): (u64, u64),
    (gp, l3p, l3o, l12, exp, mexp): (u64, u64, u64, u64, u64, u8),
    (perf_info, ss, res_info): ((bool, u64), u64, (bool, u64)),
) -> Vec<Value> {
    let mut out = Vec::new();
    let db = match dn {
        "queue" | "verify" => "system_friction",
        "exec" => "model_capability_or_speed",
        _ => "performance",
    };
    let (dsev, dg) = if ds >= 50 {
        ("high", 12)
    } else {
        ("medium", 8)
    };
    let (nsev, ng) = if deg >= 1 {
        ("high", 10)
    } else {
        ("medium", 5)
    };
    let did = format!("pillar:performance:dominant-stage:{dn}");
    let rules = [
        (
            ds >= 35,
            [did.as_str(), dsev, db, dn],
            dg,
            format!("{dn} is {ds}% of pipeline p50 ({dp}s of {tp}s)"),
            "Reduce dominant stage latency",
            "spawn grade diagnose --json",
        ),
        (
            l3p >= 40,
            [
                "pillar:resource:l3-overspend",
                "high",
                "router_misclassification",
                "l1-l2-pool",
            ],
            10,
            format!("{l3p}% of L1/L2 closed tasks routed to L3 ({l3o}/{l12})"),
            "Collect L1/L2 peer samples or tighten routing",
            "spawn grade status --json",
        ),
        (
            gp < 75,
            [
                "pillar:resource:goodput",
                "medium",
                "router_misclassification",
                "closed-tasks",
            ],
            7,
            format!("Goodput is {gp}% across judged closed tasks"),
            "Inspect timeout, abort, and rework losses",
            "spawn scorecard delivery --json",
        ),
        (
            exp >= 1,
            [
                "pillar:resource:expiring-quota",
                "medium",
                "resource",
                "local_quotas",
            ],
            5,
            format!("{exp} quota bucket(s) reset within 90m with up to {mexp}% remaining"),
            "Route async tasks onto expiring buckets",
            "spawn grade status --json",
        ),
        (
            deg >= 1 || stk > 0,
            [
                "pillar:stability:degraded-nodes",
                nsev,
                "system_friction",
                "nodes",
            ],
            ng,
            format!("{deg} degraded node(s), {stk} active host fault strike(s)"),
            "Inspect degraded nodes and host fault strikes",
            "spawn node list --json",
        ),
    ];
    for (ok, meta, gain, f, act, cmd) in rules {
        if ok {
            push_diag_with_action(&mut out, meta, gain, &f, act, cmd);
        }
    }
    append_pillar_floor_breaches(&mut out, (dn, ds, db), perf_info, ss, res_info);
    out
}

/// Stage waterfall p50/p90 (`queue`, `prep`, `exec`, `verify`), calibration, and ceiling target.
fn build_performance(
    obs: &[PeerTaskObservation],
    gate_wait_p90: Option<u64>,
    gate_exec_p90: Option<u64>,
) -> (Value, (&'static str, u64, u64, u64), u64) {
    let mut b: [Vec<u64>; 5] = Default::default();
    for o in obs {
        let s = [o.queue_secs, o.prep_secs, o.exec_secs, o.verify_secs];
        for i in 0..4 {
            b[i].push(s[i]);
        }
        b[4].push(s.into_iter().fold(0u64, u64::saturating_add));
    }
    for v in &mut b {
        v.sort_unstable();
    }
    let names = ["queue", "prep", "exec", "verify"];
    let st: Vec<_> = (0..4)
        .map(|i| (names[i], pct(&b[i], 50), pct(&b[i], 90)))
        .collect();
    let (tp50, tp90) = (pct(&b[4], 50), pct(&b[4], 90));
    let (dn, dp, dp90) = st
        .iter()
        .copied()
        .fold(st[0], |a, c| if c.1 > a.1 { c } else { a });
    let ds = rdiv(dp.saturating_mul(100), tp50);
    let diff = median_difficulty(obs);
    let cal = calibrate_performance(
        !obs.is_empty(),
        diff,
        TaskUrgency::Interactive,
        tp90,
        gate_wait_p90,
        gate_exec_p90,
    );
    let score = cal.score;
    let ceil = (!obs.is_empty()).then(|| {
        let t = dp90.saturating_mul(75).div_ceil(100).max(10);
        json!({"stage":dn,"current_p90_secs":dp90,"target_p90_secs":t,"label":format!("{dn} p90 {dp90}s -> {t}s")})
    });
    let urgency_label = match cal.urgency {
        TaskUrgency::Interactive => "interactive",
        TaskUrgency::Async => "async",
    };
    let calibration = json!({
        "curve": "hyperbolic_v2",
        "difficulty": cal.difficulty.as_str(),
        "urgency": urgency_label,
        "non_gate_secs": cal.non_gate_secs,
        "gate_wait_p90_secs": gate_wait_p90,
        "gate_exec_p90_secs": gate_exec_p90,
        "effective_p90_secs": cal.effective_p90_secs,
        "comfort_p90_secs": cal.comfort_p90_secs,
        "half_scale_secs": cal.half_scale_secs,
    });
    let val = json!({"samples":obs.len(),"waterfall":{"queue":{"p50_secs":st[0].1,"p90_secs":st[0].2},"prep":{"p50_secs":st[1].1,"p90_secs":st[1].2},"exec":{"p50_secs":st[2].1,"p90_secs":st[2].2},"verify":{"p50_secs":st[3].1,"p90_secs":st[3].2}},"total_p50_secs":tp50,"total_p90_secs":tp90,"dominant_stage":dn,"dominant_share_pct":ds,"score":score,"ceiling_target":ceil,"calibration":calibration});
    (val, (dn, dp, tp50, ds), score)
}

/// Clean first-pass, infra bps, node health, strikes, and `drift.len()` (`detect_preset_drift().0`).
fn build_stability(
    obs: &[PeerTaskObservation],
    act: &[&NodeV1],
    fr: &SystemFrictionView,
    board: &[Value],
    drift: &[Value],
    now_ms: i64,
) -> (Value, (u64, u64), u64) {
    let (mut w, mut n, mut inf, mut jdg) = (0u64, 0u64, 0u64, 0u64);
    for r in board
        .iter()
        .filter(|r| r["state"] == "active" && r["evidence_sufficient"] == true)
    {
        let k = r["judged_samples"].as_u64().unwrap_or(1).max(1);
        (w, n) = (w + r["clean_pass_bps"].as_u64().unwrap_or(0) * k, n + k);
    }
    for s in aggregate_peer_evidence(obs).into_values() {
        (inf, jdg) = (
            inf + u64::from(s.infra_fault_samples),
            jdg + u64::from(s.judged_samples),
        );
    }
    let ibps = (inf * 10_000).checked_div(inf + jdg).unwrap_or(0);
    let i24 = fr.recency.as_ref().map_or(0, |r| r.incidents_24h);
    let (tot, drf, mut hlth, mut deg, mut stk) =
        (act.len() as u64, drift.len() as u64, 0u64, 0u64, 0u64);
    for d in act {
        let fresh = d
            .last_beat_ms
            .is_some_and(|b| now_ms.saturating_sub(b) <= 120_000);
        hlth += u64::from(!d.degraded && !d.drained && fresh);
        deg += u64::from(d.degraded);
        stk += u64::try_from(d.host_fault_strikes.max(0)).unwrap_or(0);
    }
    let score = to_u64(
        three_pillar_score_verified::spawn_three_pillar_score_stability_score(
            sat_i64(ibps),
            sat_i64(tot.saturating_sub(hlth)),
            sat_i64(stk),
            sat_i64(drf),
            sat_i64(i24),
        ),
    );
    let val = json!({"clean_first_pass_pct":rdiv(w,n*100),"infra_friction_tax_bps":ibps,"friction_incidents_24h":i24,"healthy_nodes":hlth,"total_nodes":tot,"active_host_fault_strikes":stk,"drifted_presets":drf,"score":score});
    (val, (deg, stk), score)
}

type ResourceDiagMetrics = (u64, u64, u64, u64, u64, u8);

/// Goodput, L3 overspend, fleet CPU/mem means, deduplicated local quotas, and score.
#[allow(clippy::cast_precision_loss)]
fn build_resource(
    catalog: &[GradedPreset],
    act: &[&NodeV1],
    closed: &[&TaskEpisode],
    now_ms: i64,
) -> (Value, ResourceDiagMetrics, bool, u64) {
    let gr: BTreeMap<_, _> = catalog
        .iter()
        .map(|p| (&*p.preset_id, p.routing_grade()))
        .collect();
    let (mut gn, mut gd, mut l3o, mut l12) = (0u64, 0u64, 0u64, 0u64);
    for ep in closed {
        if !matches!(rr::classify_episode_verdict(ep), ReplayVerdict::Unjudged {}) {
            gd += 1;
            gn += u64::from(matches!(
                ep.outcome,
                EpisodeOutcome::Landed | EpisodeOutcome::Accepted
            ));
        }
        if ep.difficulty.rank() <= 2 {
            l12 += 1;
            l3o += u64::from(
                ep.first_preset_id
                    .as_deref()
                    .and_then(|id| gr.get(id))
                    .copied()
                    .flatten()
                    == Some(SkillGrade::L3),
            );
        }
    }
    let (gp, l3p) = (rdiv(gn * 100, gd), rdiv(l3o * 100, l12));
    let (mut cs, mut cc, mut ms, mut mc) = (0u64, 0u64, 0.0f64, 0u64);
    for nd in act {
        if let Some(t) = nd.cpu_pct_tenths {
            (cs, cc) = (cs + u64::from(t), cc + 1);
        }
        if let (Some(t), Some(a)) = (nd.mem_total_bytes.filter(|&t| t > 0), nd.mem_avail_bytes) {
            (ms, mc) = (ms + 100.0 * (1.0 - a.min(t) as f64 / t as f64), mc + 1);
        }
    }
    let cpu_t = (cc > 0).then(|| rdiv(cs, cc));
    let mem_t = (mc > 0).then(|| {
        format!(
            "{:.0}",
            ((ms / mc as f64) * 10.0).round().clamp(0.0, 1000.0)
        )
        .parse::<u64>()
        .unwrap_or(0)
    });
    let (mut seen, mut qs, mut qsum, mut qcnt, mut exp, mut mexp) =
        (BTreeSet::new(), Vec::new(), 0u64, 0u64, 0u64, 0u8);
    let hor = now_ms.saturating_add(90 * 60_000);
    for nd in act {
        for q in &nd.local_quotas {
            let key = q
                .account_fp
                .as_deref()
                .filter(|s| !s.is_empty())
                .map_or_else(
                    || format!("np:{}:{}:{}", nd.name, q.engine, q.profile),
                    |fp| format!("fp:{fp}"),
                );
            if !seen.insert(key) {
                continue;
            }
            qs.push(json!({"account_fp":q.account_fp,"account_label":q.account_label,"engine":q.engine,"profile":q.profile,"family":q.family,"remaining_pct":q.remaining_pct,"reset_at_ms":q.reset_at_ms}));
            if q.disabled {
                continue;
            }
            let rem = q.remaining_pct.unwrap_or(100);
            (qsum, qcnt) = (qsum + u64::from(rem), qcnt + 1);
            let soon = [q.reset_at_ms, q.five_hour_reset_at_ms, q.weekly_reset_at_ms]
                .into_iter()
                .flatten()
                .filter(|&t| t > now_ms)
                .min();
            if rem >= 60 && soon.is_some_and(|t| t <= hor) {
                (exp, mexp) = (exp + 1, mexp.max(rem));
            }
        }
    }
    let score = to_u64(
        three_pillar_score_verified::spawn_three_pillar_score_resource_score(
            sat_i64(gp),
            sat_i64(l3p),
            cpu_t.is_some(),
            sat_i64(cpu_t.unwrap_or(0)),
            mem_t.is_some(),
            sat_i64(mem_t.unwrap_or(0)),
            sat_i64(exp),
        ),
    );
    let has_data = gd > 0 || l12 > 0 || cpu_t.is_some() || mem_t.is_some() || exp > 0;
    let val = json!({"goodput_pct":gp,"l3_overspend_pct":l3p,"fleet_cpu_pct":cpu_t.map(|t|t as f64/10.0),"fleet_mem_used_pct":mem_t.map(|t|t as f64/10.0),"local_quotas":qs,"quota_headroom_pct":rdiv(qsum,qcnt),"near_expiry_unused_buckets":exp,"score":score});
    (val, (gp, l3p, l3o, l12, exp, mexp), has_data, score)
}
