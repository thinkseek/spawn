//! Per-scope A/B experiment journey trail projected from `task.gated` events.

use super::history::{Record, Task};
use serde::Serialize;
use spawn_core::stage_progress::{AbBenchVerdict, AbGainRecord};

const MAX_EXPERIMENTS: usize = 500;
const POLICY_KEYS: &str = "policy routing grading strategy prompt ab_policy 策略 分级 调度";
const PERF_KEYS: &str = "perf speedup latency throughput bench optimi 性能 加速 耗时";

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub(crate) struct AbExperimentEntry {
    pub(crate) seq: i64,
    pub(crate) at_ms: i64,
    pub(crate) mission_id: Option<i64>,
    pub(crate) task_id: Option<i64>,
    pub(crate) objective: Option<i64>,
    pub(crate) title: String,
    pub(crate) feature_id: Option<String>,
    pub(crate) category: &'static str,
    pub(crate) source_kind: &'static str,
    pub(crate) gate_verdict: String,
    pub(crate) candidate: Option<String>,
    pub(crate) stage_id: Option<String>,
    pub(crate) base_value: Option<f64>,
    pub(crate) cand_value: Option<f64>,
    pub(crate) speedup: Option<f64>,
    pub(crate) e2e_weight: Option<f64>,
    pub(crate) amdahl_e2e_speedup: Option<f64>,
    pub(crate) chained_e2e_speedup: Option<f64>,
    pub(crate) bench_verdict: Option<AbBenchVerdict>,
    pub(crate) anchor_ref: Option<String>,
}

fn r4(v: f64) -> f64 {
    let scaled = v * 10_000.0;
    if scaled.is_finite() {
        scaled.round() / 10_000.0
    } else {
        v
    }
}

pub(crate) fn extract_feature_from_goal(goal: &str) -> Option<String> {
    let id = goal
        .strip_prefix("Deliver verified feature `")?
        .split('`')
        .next()?
        .trim();
    (!id.is_empty()).then(|| id.to_string())
}

pub(crate) fn short_title(raw: &str) -> String {
    let line = raw
        .lines()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    line.trim_start_matches('#')
        .trim()
        .chars()
        .take(120)
        .collect()
}

fn classify(source: &str, title: &str, stage: Option<&str>) -> &'static str {
    let hay = format!("{title} {}", stage.unwrap_or_default()).to_ascii_lowercase();
    if POLICY_KEYS.split_whitespace().any(|k| hay.contains(k)) {
        "policy"
    } else if source != "direct_gate" || PERF_KEYS.split_whitespace().any(|k| hay.contains(k)) {
        "performance"
    } else {
        "feature"
    }
}

pub(crate) fn push_gated(
    rec: &Record,
    mission_id: Option<i64>,
    task: Option<&Task>,
    gains: &mut Vec<(i64, Option<i64>, AbGainRecord)>,
    out: &mut Vec<AbExperimentEntry>,
) {
    let verdict = rec.verdict.as_str().unwrap_or_default();
    let base = AbExperimentEntry {
        seq: rec.seq,
        at_ms: rec.at,
        mission_id,
        task_id: task.map(|t| t.id),
        objective: task.and_then(|t| t.objective),
        title: task.map(|t| t.title.clone()).unwrap_or_default(),
        feature_id: task.and_then(|t| t.feature_id.clone()),
        gate_verdict: verdict.to_string(),
        candidate: rec.candidate.as_str().map(|s| s.chars().take(12).collect()),
        ..AbExperimentEntry::default()
    };
    let start = out.len();
    for v in rec.ab_benchmarks.as_array().into_iter().flatten() {
        let Ok(g) = serde_json::from_value::<AbGainRecord>(v.clone()) else {
            continue;
        };
        if verdict == "accepted" {
            gains.push((rec.at, mission_id, g.clone()));
        }
        let mut e = base.clone();
        (e.source_kind, e.category) = (
            "paired_ab",
            classify("paired_ab", &e.title, Some(&g.stage_id)),
        );
        (e.stage_id, e.base_value, e.cand_value) = (
            Some(g.stage_id),
            Some(g.base_median_ms),
            Some(g.cand_median_ms),
        );
        (e.speedup, e.e2e_weight, e.amdahl_e2e_speedup) = (
            Some(r4(g.speedup)),
            Some(r4(g.e2e_weight)),
            Some(g.amdahl_e2e_speedup),
        );
        (e.bench_verdict, e.anchor_ref) = (Some(g.verdict), g.anchor_ref);
        out.push(e);
    }
    if out.len() == start
        && let Some(raw) = rec.metric.as_str()
    {
        for m in crate::objectives::metric_lines(raw) {
            if let (Some(b), Some(c)) = (m.baseline, m.candidate) {
                let mut e = base.clone();
                (e.source_kind, e.category) = (
                    "metric_gate",
                    classify("metric_gate", &e.title, Some(&m.name)),
                );
                (e.stage_id, e.base_value, e.cand_value) = (Some(m.name), Some(b), Some(c));
                e.speedup = (b > 0.0 && c > 0.0).then(|| r4((c / b).max(b / c)));
                out.push(e);
            }
        }
    }
    if out.len() == start && matches!(verdict, "accepted" | "rejected") {
        let mut e = base;
        (e.source_kind, e.category) = ("direct_gate", classify("direct_gate", &e.title, None));
        out.push(e);
    }
}

pub(crate) fn fold_ab_trail(raw: &[AbExperimentEntry]) -> Vec<AbExperimentEntry> {
    let (mut chain, mut seen) = (1.0f64, false);
    let mut entries: Vec<AbExperimentEntry> = raw
        .iter()
        .map(|item| {
            let mut e = item.clone();
            if let Some(s) = e.amdahl_e2e_speedup {
                if e.gate_verdict == "accepted" && s.is_finite() && s > 0.0 {
                    chain = (chain * s).min(f64::MAX / 10_000.0);
                    seen = true;
                }
                e.amdahl_e2e_speedup = Some(r4(s));
            }
            e.chained_e2e_speedup = seen.then(|| r4(chain));
            e
        })
        .collect();
    if entries.len() > MAX_EXPERIMENTS {
        entries.drain(..entries.len() - MAX_EXPERIMENTS);
    }
    entries
}
