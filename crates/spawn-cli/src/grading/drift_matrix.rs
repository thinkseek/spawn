//! Disjoint 7d vs 30d preset drift guard and 2D Model × Harness comparison matrix.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};
use spawn_core::control::TaskEpisode;
use spawn_core::grading::resource_router::{PeerTaskObservation, aggregate_peer_evidence};
use spawn_core::grading::{GradedPreset, PresetState, TaskDifficulty};

use super::evaluator_report::{push_diag, push_diag_with_action};
use super::resource_routing::{
    episode_in_preset_window, observation_from_episode, preset_window_starts,
};

pub(crate) const DAY_MS: i64 = 86_400_000;
pub(crate) const RECENT_DAYS: i64 = 7;

type Win = (Vec<PeerTaskObservation>, u64, Vec<PeerTaskObservation>, u64);

fn u(v: &Value, k: &str) -> u64 {
    v[k].as_u64().unwrap_or(0)
}
fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}

pub(crate) fn detect_preset_drift(
    catalog: &[GradedPreset],
    episodes: &[TaskEpisode],
    now_ms: i64,
) -> (Vec<Value>, BTreeSet<String>) {
    let (r_ts, b_ts) = (now_ms - RECENT_DAYS * DAY_MS, now_ms - 30 * DAY_MS);
    let windows = preset_window_starts(catalog);
    let mut by_p: BTreeMap<String, Win> = BTreeMap::new();
    for ep in episodes {
        let ts = ep.closed_at_ms.unwrap_or(ep.updated_at_ms);
        if ts < b_ts || ts > now_ms || !episode_in_preset_window(ep, &windows) {
            continue;
        }
        let Some(mut o) = observation_from_episode(ep) else {
            continue;
        };
        o.difficulty = TaskDifficulty::L2;
        let rk = u64::try_from(ep.difficulty.rank()).unwrap_or(0);
        let w = by_p.entry(o.preset_id.clone()).or_default();
        if ts >= r_ts {
            w.1 += rk;
            w.0.push(o);
        } else {
            w.3 += rk;
            w.2.push(o);
        }
    }
    let agg = |v: &[PeerTaskObservation]| {
        aggregate_peer_evidence(v)
            .into_values()
            .next()
            .unwrap_or_default()
    };
    let (mut drifted, mut rows) = (BTreeSet::new(), Vec::new());
    for p in catalog.iter().filter(|p| p.state == PresetState::Active) {
        let Some(w) = by_p.get(&p.preset_id) else {
            continue;
        };
        let (rs, bs) = (agg(&w.0), agg(&w.2));
        let rc = rs.clean_pass_bps().unwrap_or(0);
        let bc = bs.clean_pass_bps().unwrap_or(0);
        let rp = rs.p80_exec_secs.max(rs.avg_exec_secs);
        let bp = bs.p80_exec_secs.max(bs.avg_exec_secs);
        let drop = bc.saturating_sub(rc);
        let ratio = rp.saturating_mul(10_000).checked_div(bp).unwrap_or(10_000);
        let (n0, n2) = (w.0.len() as u64, w.2.len() as u64);
        let shift = n0 > 0 && n2 > 0 && (w.1 * 100 / n0) > (w.3 * 100 / n2) + 35;
        let ok = rs.judged_samples >= 5 && bs.judged_samples >= 5;
        let qd = ok && drop >= 1_500;
        let ld = ok && bp >= 30 && ratio >= if shift { 18_000 } else { 14_000 };
        let (ord, st): (u8, &str) = match (ok, qd || ld) {
            (false, _) => (2, "insufficient_data"),
            (true, true) => {
                drifted.insert(p.preset_id.clone());
                (0, "degraded")
            }
            (true, false) => (1, "stable"),
        };
        rows.push((ord, u32::MAX - drop, p.preset_id.clone(), json!({"preset_id":p.preset_id,"harness":if p.engine_label.is_empty(){p.driver_id().driver}else{p.engine_label.as_str()},"model":p.model_label,"drift_status":st,"recent_samples":rs.judged_samples,"baseline_samples":bs.judged_samples,"recent_clean_pass_bps":rc,"baseline_clean_pass_bps":bc,"clean_pass_drop_bps":drop,"recent_p80_secs":rp,"baseline_p80_secs":bp,"p80_ratio_bps":ratio,"mix_shifted":shift,"quality_drift":qd,"latency_drift":ld})));
    }
    rows.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
    (rows.into_iter().map(|r| r.3).collect(), drifted)
}

pub(crate) fn build_model_harness_matrix(board: &[Value]) -> Vec<Value> {
    let mut g: BTreeMap<&str, Vec<&Value>> = BTreeMap::new();
    for r in board {
        if r["state"] == "active" && !s(r, "model").is_empty() {
            g.entry(s(r, "model")).or_default().push(r);
        }
    }
    let mut out = Vec::new();
    for (model, mut rows) in g {
        rows.sort_by_key(|r| {
            (
                u8::from(r["evidence_sufficient"] != true),
                u64::MAX - u(r, "clean_pass_bps"),
                u(r, "p80_exec_secs"),
                s(r, "harness"),
            )
        });
        let mut seen = BTreeSet::new();
        rows.retain(|r| seen.insert(s(r, "harness")));
        let emp: Vec<&&Value> = rows
            .iter()
            .filter(|r| r["evidence_sufficient"] == true)
            .collect();
        let (cg, pg, note) = if emp.len() >= 2 {
            let (hi, lo) = (emp[0], emp[emp.len() - 1]);
            let (c, p) = (
                u(hi, "clean_pass_bps").saturating_sub(u(lo, "clean_pass_bps")),
                u(lo, "p80_exec_secs").saturating_sub(u(hi, "p80_exec_secs")),
            );
            (
                Some(c),
                Some(p),
                format!(
                    "{} +{}.{}pp CleanPass, -{}s p80 vs {}",
                    s(hi, "harness"),
                    c / 100,
                    (c % 100) / 10,
                    p,
                    s(lo, "harness")
                ),
            )
        } else {
            (None, None, String::new())
        };
        let n = rows.len();
        out.push((u8::from(n < 2), model.to_string(), json!({"model":model,"best_harness":rows[0]["harness"],"best_preset_id":rows[0]["preset_id"],"harness_count":n,"clean_pass_gap_bps":cg,"p80_gap_secs":pg,"comparison_note":note,"harnesses":rows})));
    }
    out.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    out.into_iter().map(|x| x.2).collect()
}

pub(crate) fn append_drift_and_harness_diagnostics(
    out: &mut Vec<Value>,
    drift: &[Value],
    matrix: &[Value],
) {
    for d in drift.iter().filter(|d| d["drift_status"] == "degraded") {
        let id = s(d, "preset_id");
        let did = format!("model-drift:{id}");
        let (bc, rc, bn, rn) = (
            u(d, "baseline_clean_pass_bps"),
            u(d, "recent_clean_pass_bps"),
            u(d, "baseline_samples"),
            u(d, "recent_samples"),
        );
        let (bp, rp, rt) = (
            u(d, "baseline_p80_secs"),
            u(d, "recent_p80_secs"),
            u(d, "p80_ratio_bps") / 100,
        );
        let f = format!(
            "{id} 7d vs 30d drift: CleanPass {}.{}%->{}.{}% (n={bn}->{rn}), p80 {bp}s->{rp}s ({rt}%)",
            bc / 100,
            (bc % 100) / 10,
            rc / 100,
            (rc % 100) / 10
        );
        if d["quality_drift"] == true {
            push_diag(
                out,
                [&did, "high", "model_capability_or_speed", id],
                10,
                &f,
                &format!("spawn grade disable {id}"),
            );
        } else {
            push_diag_with_action(
                out,
                [&did, "medium", "model_capability_or_speed", id],
                10,
                &f,
                "Inspect latency/queue or keep restricted to async-only (do not blindly disable)",
                "spawn grade diagnose --json",
            );
        }
    }
    for m in matrix {
        let hs = m["harnesses"].as_array().map_or(&[][..], Vec::as_slice);
        let e: Vec<&Value> = hs
            .iter()
            .filter(|h| h["evidence_sufficient"] == true)
            .collect();
        if e.len() < 2 {
            continue;
        }
        let (bp, wp) = (u(e[0], "p80_exec_secs"), u(e[e.len() - 1], "p80_exec_secs"));
        if u(m, "clean_pass_gap_bps") >= 1_500 || (wp * 100 >= bp.max(1) * 135 && wp >= bp + 45) {
            let wid = s(e[e.len() - 1], "preset_id");
            let did = format!("harness-gap:{}", s(m, "model"));
            let cmd = format!("spawn grade disable {wid}");
            push_diag(
                out,
                [&did, "medium", "harness_compat", wid],
                9,
                s(m, "comparison_note"),
                &cmd,
            );
        }
    }
}
