//! Decision-grade evaluator telemetry: funnel latency, failure attribution,
//! counterfactual per-preset rows, and the unified proof-chain health snapshot.
//!
//! All inputs are real data: bounded PostgreSQL rows loaded by
//! [`load_evaluation_telemetry`] plus replayed [`TaskEpisode`]s and the
//! grading catalog. Builders degrade gracefully to `null`/omitted percentiles
//! when the sample window is empty or short (nearest-rank percentiles).

use std::collections::BTreeMap;

use serde_json::{Value, json};
use spawn_core::control::{ControlRecordKind, EpisodeOutcome, TaskEpisode};
use spawn_core::grading::resource_router::{MIN_EVIDENCE_SAMPLES, aggregate_peer_evidence};
use spawn_core::grading::{GradedPreset, TaskDifficulty};
use spawn_postgres::{EvalFunnelSample, EvalGateEvent, EvalReviewRejection, PostgresStore};

use super::resource_routing::{STANDARD_PASS_TOKENS, per_pass_micro_usd};
use super::{resource_routing as rr, telemetry_floor_ms};
use crate::model_prices::Prices;

/// Bound on raw rows fetched per telemetry query.
pub(crate) const TELEMETRY_ROW_LIMIT: i64 = 2_000;
/// Bound on missions fetched from `mission_board_summary` for per-mission observability.
const MISSION_SUMMARY_LIMIT: i64 = 200;
/// Bound on funnel samples kept for percentile computation.
const MAX_FUNNEL_SAMPLES: usize = 2_000;
/// Bound on per-preset x difficulty counterfactual rows in the payload.
const MAX_COUNTERFACTUAL_ROWS: usize = 300;
const REGISTRY_GAP_REASON_PREFIX: &str = "the gate cargo registry is missing ";
const QUALITY_CAUSES: [&str; 6] = ["fmt", "clippy", "tsc", "test", "merge_conflict", "other"];

/// Proof-chain inputs loaded from the feature-map/cairn snapshots.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ProofChainInputs {
    pub(crate) cairn_kernels_verified: Option<u64>,
    pub(crate) cairn_kernels_total: Option<u64>,
    pub(crate) cairn_verified_ok: Option<bool>,
    pub(crate) feature_truth_counts: Option<FeatureTruthCounts>,
    pub(crate) feature_missions: Option<u64>,
    pub(crate) baseline_ttl_state: Option<String>,
    pub(crate) blocking_task_id: Option<i64>,
    pub(crate) baseline_signed: Option<bool>,
    pub(crate) remediation_hint: Option<String>,
}

/// Counts of the five `chain_proof` single-truth verdict kinds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct FeatureTruthCounts {
    pub(crate) undefined: u64,
    pub(crate) unproven: u64,
    pub(crate) verified: u64,
    pub(crate) live: u64,
    pub(crate) unverified_live_drift: u64,
}

/// Minimal mission metadata loaded for `evaluation.missions_summary`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct MissionSummaryMeta {
    pub(crate) mission_id: i64,
    pub(crate) sources: Vec<String>,
}

/// Bounded live telemetry passed alongside the evaluator inputs.
#[derive(Debug, Clone, Default)]
pub(crate) struct EvaluationTelemetry {
    pub(crate) floor_ms: Option<i64>,
    pub(crate) funnel: Vec<EvalFunnelSample>,
    pub(crate) gate_events: Vec<EvalGateEvent>,
    pub(crate) review_rejections: Vec<EvalReviewRejection>,
    pub(crate) gate_verdicts_total: Option<u64>,
    pub(crate) main_red_gate_events: Option<u64>,
    pub(crate) proof_chain: ProofChainInputs,
    pub(crate) missions: Vec<MissionSummaryMeta>,
}

/// Caller-supplied proof-chain snapshot provider (feature-map/cairn live outside grading).
pub(crate) type ProofChainProvider = fn(&PostgresStore) -> Value;

/// Load bounded PostgreSQL telemetry and the proof-chain snapshot for `catalog`.
pub(crate) fn load_evaluation_telemetry(
    store: &PostgresStore,
    catalog: &[GradedPreset],
    now_ms: i64,
    proof_chain_snapshot: Option<&Value>,
) -> EvaluationTelemetry {
    let floor = telemetry_floor_ms(catalog, now_ms);
    let raw = store
        .grading_eval_telemetry(floor, TELEMETRY_ROW_LIMIT)
        .unwrap_or_default();
    let proof_chain = proof_chain_snapshot
        .map(proof_chain_from_snapshot)
        .unwrap_or_default();
    let missions = store
        .mission_board_summary(MISSION_SUMMARY_LIMIT)
        .map(|board| missions_from_board(&board))
        .unwrap_or_default();
    EvaluationTelemetry {
        floor_ms: Some(floor),
        funnel: raw.funnel,
        gate_events: raw.gate_events,
        review_rejections: raw.review_rejections,
        gate_verdicts_total: raw.gate_verdicts_total,
        main_red_gate_events: raw.main_red_gate_events,
        proof_chain,
        missions,
    }
}

/// Extract `(mission_id, sources)` defensively from a `mission_board_summary` payload.
pub(crate) fn missions_from_board(board: &Value) -> Vec<MissionSummaryMeta> {
    board
        .get("missions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let mission_id = m.get("id").and_then(Value::as_i64)?;
            let sources = m
                .get("sources")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            Some(MissionSummaryMeta {
                mission_id,
                sources,
            })
        })
        .collect()
}

fn proof_chain_from_snapshot(snapshot: &Value) -> ProofChainInputs {
    let count = |k: &str| snapshot[k].as_u64();
    let truth = snapshot["feature_truth_counts"]
        .as_object()
        .map(|m| FeatureTruthCounts {
            undefined: m.get("undefined").and_then(Value::as_u64).unwrap_or(0),
            unproven: m.get("unproven").and_then(Value::as_u64).unwrap_or(0),
            verified: m.get("verified").and_then(Value::as_u64).unwrap_or(0),
            live: m.get("live").and_then(Value::as_u64).unwrap_or(0),
            unverified_live_drift: m
                .get("unverified_live_drift")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        });
    ProofChainInputs {
        cairn_kernels_verified: count("cairn_kernels_verified"),
        cairn_kernels_total: count("cairn_kernels_total"),
        cairn_verified_ok: snapshot["cairn_verified_ok"].as_bool(),
        feature_truth_counts: truth,
        feature_missions: count("feature_missions"),
        baseline_ttl_state: snapshot["baseline_ttl_state"].as_str().map(str::to_string),
        blocking_task_id: snapshot["blocking_task_id"].as_i64(),
        baseline_signed: snapshot["baseline_signed"].as_bool(),
        remediation_hint: snapshot["remediation_hint"].as_str().map(str::to_string),
    }
}

fn rdiv(n: u64, d: u64) -> u64 {
    n.saturating_add(d / 2).checked_div(d).unwrap_or(0)
}

pub(super) fn bps(n: u64, d: u64) -> Option<u32> {
    (d > 0).then(|| u32::try_from(rdiv(n.saturating_mul(10_000), d)).unwrap_or(u32::MAX))
}

pub(super) fn nearest_rank(sorted: &[u64], p: usize) -> Option<u64> {
    if sorted.is_empty() {
        return None;
    }
    let idx = (p * sorted.len())
        .div_ceil(100)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    sorted.get(idx).copied()
}

#[allow(clippy::cast_precision_loss)]
pub(super) fn secs3(ms: u64) -> f64 {
    ((ms as f64 / 1000.0) * 1000.0).round() / 1000.0
}

fn stage_percentiles(mut samples_ms: Vec<u64>) -> Value {
    samples_ms.sort_unstable();
    let p = |pct: usize| nearest_rank(&samples_ms, pct).map(secs3);
    json!({
        "p50_secs": p(50), "p95_secs": p(95), "p99_secs": p(99),
        "n": samples_ms.len(),
    })
}

pub(super) fn ms_between(end: Option<i64>, start: Option<i64>) -> Option<u64> {
    let (end, start) = (end?, start?);
    Some(u64::try_from(end.saturating_sub(start).max(0)).unwrap_or(0))
}

pub(super) fn window_floor(
    catalog: &[GradedPreset],
    now_ms: i64,
    telemetry: &EvaluationTelemetry,
) -> i64 {
    telemetry
        .floor_ms
        .unwrap_or_else(|| telemetry_floor_ms(catalog, now_ms))
}

pub(super) fn closed_in_window<'a>(
    catalog: &[GradedPreset],
    episodes: &'a [TaskEpisode],
    floor: i64,
) -> Vec<&'a TaskEpisode> {
    let windows = rr::preset_window_starts(catalog);
    episodes
        .iter()
        .filter(|ep| ep.outcome != EpisodeOutcome::InFlight)
        .filter(|ep| rr::episode_in_preset_window(ep, &windows))
        .filter(|ep| ep.assigned_at_ms >= floor)
        .collect()
}

fn funnel_samples_from_episodes(
    catalog: &[GradedPreset],
    episodes: &[TaskEpisode],
    floor: i64,
) -> Vec<EvalFunnelSample> {
    closed_in_window(catalog, episodes, floor)
        .into_iter()
        .map(|ep| {
            let reported = ep
                .stages
                .iter()
                .find(|s| s.kind == ControlRecordKind::TaskReported)
                .map(|s| s.at_ms);
            let accepted = (ep.outcome == EpisodeOutcome::Landed)
                .then(|| {
                    ep.gate_verdicts
                        .iter()
                        .rev()
                        .find(|g| g.verdict == spawn_core::control::GateVerdict::Accepted)
                        .map(|g| g.at_ms)
                })
                .flatten();
            let gated = ep
                .stages
                .iter()
                .rev()
                .find(|s| s.kind == ControlRecordKind::TaskGated)
                .map(|s| s.at_ms);
            let landed = ep
                .stages
                .iter()
                .rev()
                .find(|s| s.kind == ControlRecordKind::TaskLanded)
                .map(|s| s.at_ms)
                .or_else(|| {
                    (ep.outcome == EpisodeOutcome::Landed)
                        .then_some(ep.closed_at_ms)
                        .flatten()
                });
            EvalFunnelSample {
                task_id: ep.task_id,
                created_at_ms: ep.assigned_at_ms,
                leased_at_ms: ep.first_delivered_at_ms,
                reported_at_ms: reported,
                gate_start_at_ms: None,
                gate_enqueued_at_ms: None,
                gate_verdict_at_ms: accepted.or(gated),
                landed_at_ms: landed,
            }
        })
        .collect()
}

/// Build `evaluation.funnel` (P50/P95/P99 seconds across the loop stages).
pub(crate) fn build_funnel(
    catalog: &[GradedPreset],
    episodes: &[TaskEpisode],
    now_ms: i64,
    telemetry: &EvaluationTelemetry,
) -> Value {
    let floor = window_floor(catalog, now_ms, telemetry);
    let mut samples = if telemetry.funnel.is_empty() {
        funnel_samples_from_episodes(catalog, episodes, floor)
    } else {
        telemetry.funnel.clone()
    };
    if samples.len() > MAX_FUNNEL_SAMPLES {
        samples.sort_by_key(|s| std::cmp::Reverse((s.created_at_ms, s.task_id)));
        samples.truncate(MAX_FUNNEL_SAMPLES);
        samples.sort_by_key(|s| (s.created_at_ms, s.task_id));
    }
    let mut queue = Vec::new();
    let mut exec = Vec::new();
    let mut gate_wait = Vec::new();
    let mut gate_exec = Vec::new();
    let mut land_lag = Vec::new();
    let mut total = Vec::new();
    for s in &samples {
        let created = Some(s.created_at_ms);
        if let Some(ms) = ms_between(s.leased_at_ms, created) {
            queue.push(ms);
        }
        if let Some(ms) = ms_between(s.reported_at_ms, s.leased_at_ms) {
            exec.push(ms);
        }
        if let Some(ms) = s.gate_wait_ms() {
            gate_wait.push(ms);
        }
        if let Some(ms) = ms_between(s.gate_verdict_at_ms, s.gate_start_at_ms) {
            gate_exec.push(ms);
        }
        if let Some(ms) = ms_between(s.landed_at_ms, s.gate_verdict_at_ms) {
            land_lag.push(ms);
        }
        if let Some(ms) = ms_between(s.landed_at_ms, created) {
            total.push(ms);
        }
    }
    json!({
        "window_since_ms": floor,
        "sample_tasks": samples.len(),
        "queue_wait_s": stage_percentiles(queue),
        "agent_exec_s": stage_percentiles(exec),
        "gate_wait_s": stage_percentiles(gate_wait),
        "gate_exec_s": stage_percentiles(gate_exec),
        "land_lag_s": stage_percentiles(land_lag),
        "total_cycle_s": stage_percentiles(total),
    })
}

#[derive(Default)]
struct Tally {
    count: u64,
    wasted: Option<u64>,
}

impl Tally {
    fn add(&mut self, wasted: Option<u64>) {
        self.add_n(1, wasted);
    }

    fn add_n(&mut self, n: u64, wasted: Option<u64>) {
        self.count = self.count.saturating_add(n);
        if let Some(w) = wasted {
            self.wasted = Some(self.wasted.unwrap_or(0).saturating_add(w));
        }
    }
}

pub(super) fn episode_revisions(ep: &TaskEpisode) -> u64 {
    u64::from(ep.rework.max(ep.quality_rejections))
}

/// Host-fault reason key: the event's `evidence` code verbatim, with the
/// offline cargo registry-gap reason folded to `registry_gap`.
fn host_fault_reason(evidence: Option<&str>, reason: Option<&str>) -> String {
    let reason_text = reason.unwrap_or("").trim();
    let ev = evidence.map(str::trim).filter(|s| !s.is_empty());
    if reason_text.starts_with(REGISTRY_GAP_REASON_PREFIX) {
        return "registry_gap".to_string();
    }
    if let Some(evidence) = ev {
        if evidence == "gate" && reason_text.contains("cargo registry") {
            return "registry_gap".to_string();
        }
        return evidence.to_string();
    }
    let low = reason_text.to_ascii_lowercase();
    let key = if low.contains("main red") || (low.contains("main of") && low.contains("is red")) {
        "main_red"
    } else if low.contains("base disagrees") || low.contains("disagrees with itself") {
        "base_disagrees"
    } else if low.contains("cannot judge") {
        "cannot_judge"
    } else if low.contains("memory limit") {
        "memory_limit"
    } else if low.contains("validator defect") {
        "validator_defect"
    } else if low.contains("sandbox never started") {
        "sandbox_never_started"
    } else if low.contains("test server never started") {
        "test_server_never_started"
    } else if low.contains("load-sensitive") || low.contains("parked") {
        "load_sensitive_parked"
    } else if low.contains("tmpfs") {
        "tmpfs_budget_exceeded"
    } else if low.contains("scratch") {
        "scratch_budget_exceeded"
    } else if low.contains("quota") {
        "quota_exhausted"
    } else if low.contains("rate limit") {
        "rate_limited"
    } else if low.contains("auth") {
        "auth_failure"
    } else if low.contains("drain") {
        "agent_drained"
    } else {
        "other"
    };
    key.to_string()
}

/// Quality-rejection cause classifier (documented order):
/// `merge_conflict` (verdict `conflict` or merge/conflict-marker text), `fmt`,
/// `clippy`, `tsc`, `test`, else `other`.
fn rejection_cause(verdict: Option<&str>, text: &str) -> &'static str {
    if verdict == Some("conflict") {
        return "merge_conflict";
    }
    let low = text.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| low.contains(n));
    if has(&[
        "merge conflict",
        "conflict markers",
        "merge with main",
        "rebase conflict",
    ]) {
        "merge_conflict"
    } else if has(&[
        "cargo fmt",
        "rustfmt",
        "fmt --check",
        "fmt check",
        "check-fmt",
        "needs formatting",
        "formatting",
        "prettier",
        "fmt denied",
    ]) {
        "fmt"
    } else if has(&["clippy"]) {
        "clippy"
    } else if has(&["tsc", "typecheck", "type check", "typescript", "noemit"]) {
        "tsc"
    } else if has(&["test", "assert", "panicked", "regression"]) {
        "test"
    } else {
        "other"
    }
}

fn event_text(ev: &EvalGateEvent) -> String {
    ev.reason
        .as_deref()
        .or(ev.note.as_deref())
        .unwrap_or("")
        .to_string()
}

fn abort_key(scenario: Option<&str>, exit_code: Option<i32>) -> (Option<String>, Option<i32>) {
    (scenario.map(str::to_string), exit_code)
}

fn collect_aborts(
    telemetry: &EvaluationTelemetry,
    closed: &[&TaskEpisode],
) -> BTreeMap<(Option<String>, Option<i32>), Tally> {
    let mut out: BTreeMap<(Option<String>, Option<i32>), Tally> = BTreeMap::new();
    if !telemetry.gate_events.is_empty() {
        for ev in telemetry
            .gate_events
            .iter()
            .filter(|e| e.verdict == "aborted")
        {
            let key = abort_key(ev.scenario.as_deref(), ev.exit_code);
            out.entry(key).or_default().add(ev.wasted_secs);
        }
        return out;
    }
    for ep in closed {
        let aborts = ep
            .gate_verdicts
            .iter()
            .filter(|g| g.verdict == spawn_core::control::GateVerdict::Aborted)
            .count() as u64;
        if aborts > 0 {
            let key = abort_key(ep.scenario.as_deref(), None);
            out.entry(key).or_default().add_n(aborts, None);
        }
    }
    out
}

fn collect_host_faults(
    telemetry: &EvaluationTelemetry,
    closed: &[&TaskEpisode],
) -> BTreeMap<String, Tally> {
    let mut out: BTreeMap<String, Tally> = BTreeMap::new();
    if !telemetry.gate_events.is_empty() {
        for ev in telemetry
            .gate_events
            .iter()
            .filter(|e| e.verdict == "host_fault")
        {
            let key = host_fault_reason(ev.evidence.as_deref(), ev.reason.as_deref());
            out.entry(key).or_default().add(ev.wasted_secs);
        }
        return out;
    }
    for ep in closed {
        for gate in ep
            .gate_verdicts
            .iter()
            .filter(|g| g.verdict == spawn_core::control::GateVerdict::HostFault)
        {
            let key = host_fault_reason(None, gate.note.as_deref());
            out.entry(key).or_default().add(None);
        }
    }
    out
}

fn collect_quality_rejections(
    telemetry: &EvaluationTelemetry,
    closed: &[&TaskEpisode],
) -> BTreeMap<&'static str, Tally> {
    let mut out: BTreeMap<&'static str, Tally> = BTreeMap::new();
    if !telemetry.gate_events.is_empty() || !telemetry.review_rejections.is_empty() {
        for ev in telemetry
            .gate_events
            .iter()
            .filter(|e| matches!(e.verdict.as_str(), "rejected" | "conflict" | "incompatible"))
        {
            let text = event_text(ev);
            let cause = rejection_cause(Some(&ev.verdict), &text);
            out.entry(cause).or_default().add(ev.wasted_secs);
        }
        for review in &telemetry.review_rejections {
            let cause = rejection_cause(None, review.text.as_deref().unwrap_or(""));
            out.entry(cause).or_default().add(review.wasted_secs);
        }
        return out;
    }
    for ep in closed {
        let gates: Vec<_> = ep
            .gate_verdicts
            .iter()
            .filter(|g| {
                matches!(
                    g.verdict,
                    spawn_core::control::GateVerdict::Rejected
                        | spawn_core::control::GateVerdict::Conflict
                        | spawn_core::control::GateVerdict::Incompatible
                )
            })
            .collect();
        if gates.is_empty() {
            if ep.quality_rejections > 0 {
                let cause = rejection_cause(None, ep.review_note.as_deref().unwrap_or(""));
                out.entry(cause)
                    .or_default()
                    .add_n(u64::from(ep.quality_rejections), None);
            }
            continue;
        }
        for gate in gates {
            let verdict = gate.verdict.as_str();
            let cause = rejection_cause(Some(verdict), gate.note.as_deref().unwrap_or(""));
            out.entry(cause).or_default().add(None);
        }
    }
    out
}

fn grouped_rows(map: &BTreeMap<(Option<String>, Option<i32>), Tally>) -> Value {
    let mut rows: Vec<_> = map
        .iter()
        .map(|((scenario, exit_code), t)| {
            json!({
                "scenario": scenario, "exit_code": exit_code,
                "count": t.count, "wasted_secs": t.wasted,
            })
        })
        .collect();
    rows.sort_by(|a, b| {
        b["count"]
            .as_u64()
            .cmp(&a["count"].as_u64())
            .then_with(|| a["scenario"].as_str().cmp(&b["scenario"].as_str()))
            .then_with(|| a["exit_code"].as_i64().cmp(&b["exit_code"].as_i64()))
    });
    Value::Array(rows)
}

fn grouped_reasons(map: &BTreeMap<String, Tally>) -> Value {
    let mut rows: Vec<_> = map
        .iter()
        .map(|(reason, t)| json!({"reason": reason, "count": t.count, "wasted_secs": t.wasted}))
        .collect();
    rows.sort_by(|a, b| {
        b["count"]
            .as_u64()
            .cmp(&a["count"].as_u64())
            .then_with(|| a["reason"].as_str().cmp(&b["reason"].as_str()))
    });
    Value::Array(rows)
}

fn total_tally<'a>(tallies: impl Iterator<Item = &'a Tally>) -> (u64, Option<u64>) {
    let mut count = 0u64;
    let mut wasted: Option<u64> = None;
    for t in tallies {
        count = count.saturating_add(t.count);
        if let Some(w) = t.wasted {
            wasted = Some(wasted.unwrap_or(0).saturating_add(w));
        }
    }
    (count, wasted)
}

/// Build `evaluation.attribution`: exact gate abort/host-fault/rejection counts,
/// rework ratio, and first-pass land rate.
pub(crate) fn build_attribution(
    catalog: &[GradedPreset],
    episodes: &[TaskEpisode],
    now_ms: i64,
    telemetry: &EvaluationTelemetry,
) -> Value {
    let floor = window_floor(catalog, now_ms, telemetry);
    let closed = closed_in_window(catalog, episodes, floor);
    let aborts = collect_aborts(telemetry, &closed);
    let host_faults = collect_host_faults(telemetry, &closed);
    let rejections = collect_quality_rejections(telemetry, &closed);

    let (abort_total, abort_wasted) = total_tally(aborts.values());
    let (hf_total, hf_wasted) = total_tally(host_faults.values());
    let (qr_total, qr_wasted) = total_tally(rejections.values());

    let mut causes = serde_json::Map::new();
    for cause in QUALITY_CAUSES {
        let t = rejections.get(cause);
        causes.insert(
            cause.to_string(),
            json!({
                "count": t.map_or(0, |t| t.count),
                "wasted_secs": t.and_then(|t| t.wasted),
            }),
        );
    }

    let (mut landed, mut revisions, mut first_pass) = (0u64, 0u64, 0u64);
    for ep in &closed {
        if ep.outcome != EpisodeOutcome::Landed {
            continue;
        }
        landed += 1;
        let r = episode_revisions(ep);
        revisions = revisions.saturating_add(r);
        if r == 0 {
            first_pass += 1;
        }
    }
    #[allow(clippy::cast_precision_loss)]
    let rework_ratio = (landed > 0).then(|| {
        let ratio = revisions as f64 / landed as f64;
        (ratio * 10_000.0).round() / 10_000.0
    });
    json!({
        "window_since_ms": floor,
        "gate_aborts": {
            "total": abort_total, "wasted_secs": abort_wasted,
            "by_scenario_exit_code": grouped_rows(&aborts),
        },
        "gate_host_faults": {
            "total": hf_total, "wasted_secs": hf_wasted,
            "by_reason": grouped_reasons(&host_faults),
        },
        "quality_rejections": {
            "total": qr_total, "wasted_secs": qr_wasted,
            "by_cause": Value::Object(causes),
        },
        "rework_ratio": rework_ratio,
        "rework_revisions": revisions,
        "landed_tasks": landed,
        "first_pass_landed_tasks": first_pass,
        "first_pass_land_rate_bps": bps(first_pass, landed),
    })
}

struct CounterfactualRow {
    preset_id: String,
    difficulty: TaskDifficulty,
    judged_samples: u32,
    clean_first_pass_bps: Option<u32>,
    post_revise_land_bps: Option<u32>,
    revised_samples: u64,
    post_revise_landed_samples: u64,
    p80_duration_secs: Option<u64>,
    cash_micro_usd_per_landed: Option<u64>,
    tokens_per_landed: Option<u64>,
    landed_tasks: u64,
    eligible: bool,
    eligible_empirical: bool,
}

fn per_pass_tokens() -> u64 {
    STANDARD_PASS_TOKENS
        .into_iter()
        .fold(0u64, u64::saturating_add)
}

fn counterfactual_row(
    preset_id: &str,
    difficulty: TaskDifficulty,
    eps: &[&TaskEpisode],
    catalog: &[GradedPreset],
    prices: &Prices,
) -> CounterfactualRow {
    let observations: Vec<_> = eps
        .iter()
        .filter_map(|ep| rr::observation_from_episode(ep))
        .collect();
    let stats = aggregate_peer_evidence(&observations)
        .into_values()
        .next()
        .unwrap_or_default();
    let judged = stats.judged_samples;
    let revised: Vec<_> = eps
        .iter()
        .copied()
        .filter(|ep| episode_revisions(ep) > 0)
        .collect();
    let post_landed = revised
        .iter()
        .filter(|ep| {
            matches!(
                ep.outcome,
                EpisodeOutcome::Landed | EpisodeOutcome::Accepted
            )
        })
        .count() as u64;
    let mut durations: Vec<u64> = eps
        .iter()
        .filter(|ep| rr::observation_from_episode(ep).is_some())
        .map(|ep| {
            let end = ep.closed_at_ms.unwrap_or(ep.updated_at_ms);
            u64::try_from(end.saturating_sub(ep.assigned_at_ms).max(0)).unwrap_or(0) / 1000
        })
        .collect();
    durations.sort_unstable();
    let landed: Vec<_> = eps
        .iter()
        .copied()
        .filter(|ep| ep.outcome == EpisodeOutcome::Landed)
        .collect();
    let landed_tasks = landed.len() as u64;
    let total_passes = landed
        .iter()
        .map(|ep| episode_revisions(ep).saturating_add(1))
        .fold(0u64, u64::saturating_add);
    let tokens_per_landed = (landed_tasks > 0)
        .then(|| rdiv(total_passes.saturating_mul(per_pass_tokens()), landed_tasks));
    let preset = catalog.iter().find(|p| p.preset_id == preset_id);
    let cash_micro_usd_per_landed = (landed_tasks > 0)
        .then(|| preset.and_then(|p| per_pass_micro_usd(prices, &p.model_label)))
        .flatten()
        .map(|per_pass| rdiv(per_pass.saturating_mul(total_passes), landed_tasks));
    let eligible = preset.is_some_and(|p| {
        p.state.is_routable()
            && p.routing_grade()
                .is_some_and(|g| g >= difficulty.required_grade())
    });
    CounterfactualRow {
        preset_id: preset_id.to_string(),
        difficulty,
        judged_samples: judged,
        clean_first_pass_bps: stats.clean_pass_bps(),
        post_revise_land_bps: bps(post_landed, revised.len() as u64),
        revised_samples: revised.len() as u64,
        post_revise_landed_samples: post_landed,
        p80_duration_secs: nearest_rank(&durations, 80),
        cash_micro_usd_per_landed,
        tokens_per_landed,
        landed_tasks,
        eligible,
        eligible_empirical: eligible && judged >= MIN_EVIDENCE_SAMPLES,
    }
}

type BestValue = (u64, String);
type BestByDifficulty = BTreeMap<TaskDifficulty, (Option<BestValue>, Option<BestValue>)>;

fn best_eligible_by_difficulty(rows: &[CounterfactualRow]) -> BestByDifficulty {
    let mut out = BTreeMap::new();
    for d in TaskDifficulty::ALL {
        let eligible = || {
            rows.iter()
                .filter(move |r| r.difficulty == d && r.eligible_empirical)
        };
        let best_cost = eligible()
            .filter_map(|r| {
                r.cash_micro_usd_per_landed
                    .map(|v| (v, r.preset_id.clone()))
            })
            .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let best_lat = eligible()
            .filter_map(|r| r.p80_duration_secs.map(|v| (v, r.preset_id.clone())))
            .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        if best_cost.is_some() || best_lat.is_some() {
            out.insert(d, (best_cost, best_lat));
        }
    }
    out
}

/// Build `evaluation.counterfactual`: per-preset x difficulty clean first-pass,
/// post-revise land, P80 duration, cost per landed task, canary progress, and
/// regret versus the best eligible empirical preset for each dimension.
pub(crate) fn build_counterfactual(
    catalog: &[GradedPreset],
    episodes: &[TaskEpisode],
    prices: &Prices,
) -> Value {
    let windows = rr::preset_window_starts(catalog);
    let mut slices: BTreeMap<(String, TaskDifficulty), Vec<&TaskEpisode>> = BTreeMap::new();
    for ep in episodes {
        if ep.outcome == EpisodeOutcome::InFlight || !rr::episode_in_preset_window(ep, &windows) {
            continue;
        }
        let Some(preset_id) = ep.first_preset_id.as_deref() else {
            continue;
        };
        let difficulty =
            TaskDifficulty::from_rank(i64::from(ep.difficulty.rank())).unwrap_or_default();
        slices
            .entry((preset_id.to_string(), difficulty))
            .or_default()
            .push(ep);
    }
    let mut rows: Vec<_> = slices
        .iter()
        .map(|((preset_id, difficulty), eps)| {
            counterfactual_row(preset_id, *difficulty, eps, catalog, prices)
        })
        .collect();
    let total_rows = rows.len();
    rows.sort_by(|a, b| {
        a.preset_id
            .cmp(&b.preset_id)
            .then_with(|| a.difficulty.rank().cmp(&b.difficulty.rank()))
    });
    rows.truncate(MAX_COUNTERFACTUAL_ROWS);
    let best = best_eligible_by_difficulty(&rows);
    let mut out_rows = Vec::with_capacity(rows.len());
    for row in &rows {
        let (best_cost, best_lat) = best.get(&row.difficulty).cloned().unwrap_or((None, None));
        let cost_regret = match (row.cash_micro_usd_per_landed, best_cost.as_ref()) {
            (Some(v), Some((best, _))) => Some(v.saturating_sub(*best)),
            _ => None,
        };
        let latency_regret = match (row.p80_duration_secs, best_lat.as_ref()) {
            (Some(v), Some((best, _))) => Some(v.saturating_sub(*best)),
            _ => None,
        };
        out_rows.push(json!({
            "preset_id": row.preset_id,
            "difficulty": row.difficulty.as_str(),
            "judged_samples": row.judged_samples,
            "clean_first_pass_bps": row.clean_first_pass_bps,
            "post_revise_land_bps": row.post_revise_land_bps,
            "revised_samples": row.revised_samples,
            "post_revise_landed_samples": row.post_revise_landed_samples,
            "p80_duration_secs": row.p80_duration_secs,
            "cash_micro_usd_per_landed": row.cash_micro_usd_per_landed,
            "tokens_per_landed": row.tokens_per_landed,
            "landed_tasks": row.landed_tasks,
            "canary_samples": row.judged_samples,
            "canary_min_samples": MIN_EVIDENCE_SAMPLES,
            "canary_progress": format!("{}/{}", row.judged_samples, MIN_EVIDENCE_SAMPLES),
            "evidence_sufficient": row.judged_samples >= MIN_EVIDENCE_SAMPLES,
            "eligible": row.eligible,
            "eligible_empirical": row.eligible_empirical,
            "cost_regret_micro_usd": cost_regret,
            "latency_regret_secs": latency_regret,
        }));
    }
    let mut best_obj = serde_json::Map::new();
    for d in TaskDifficulty::ALL {
        if let Some((best_cost, best_lat)) = best.get(&d) {
            best_obj.insert(
                d.as_str().to_string(),
                json!({
                    "cost_preset_id": best_cost.as_ref().map(|(_, id)| id),
                    "cash_micro_usd_per_landed": best_cost.as_ref().map(|(v, _)| v),
                    "latency_preset_id": best_lat.as_ref().map(|(_, id)| id),
                    "p80_duration_secs": best_lat.as_ref().map(|(v, _)| v),
                }),
            );
        }
    }
    json!({
        "min_evidence_samples": MIN_EVIDENCE_SAMPLES,
        "rows_total": total_rows,
        "truncated": total_rows > out_rows.len(),
        "rows": out_rows,
        "best_eligible": Value::Object(best_obj),
    })
}

fn main_red_text(text: &str) -> bool {
    let low = text.to_ascii_lowercase();
    low.contains("main red") || (low.contains("main of") && low.contains("is red"))
}

fn proof_cairn(telemetry: &EvaluationTelemetry) -> (Option<u64>, Option<u64>, Option<bool>) {
    let pc = &telemetry.proof_chain;
    (
        pc.cairn_kernels_verified,
        pc.cairn_kernels_total,
        pc.cairn_verified_ok,
    )
}

/// Build `evaluation.proof_chain`: unified Cairn, feature-truth, main-green,
/// and baseline-TTL health snapshot.
pub(crate) fn build_proof_chain(
    catalog: &[GradedPreset],
    episodes: &[TaskEpisode],
    now_ms: i64,
    telemetry: &EvaluationTelemetry,
) -> Value {
    let floor = window_floor(catalog, now_ms, telemetry);
    let (cairn_ok, cairn_total, cairn_verified) = proof_cairn(telemetry);
    let truth = telemetry
        .proof_chain
        .feature_truth_counts
        .as_ref()
        .map(|c| {
            json!({
                "undefined": c.undefined, "unproven": c.unproven, "verified": c.verified,
                "live": c.live, "unverified_live_drift": c.unverified_live_drift,
            })
        });
    let (gate_total, main_red) = if let (Some(total), Some(red)) = (
        telemetry.gate_verdicts_total,
        telemetry.main_red_gate_events,
    ) {
        (Some(total), Some(red.min(total)))
    } else {
        let closed = closed_in_window(catalog, episodes, floor);
        let mut total = 0u64;
        let mut red = 0u64;
        for ep in closed {
            for gate in &ep.gate_verdicts {
                total += 1;
                if gate.verdict == spawn_core::control::GateVerdict::HostFault
                    && gate.note.as_deref().is_some_and(main_red_text)
                {
                    red += 1;
                }
            }
        }
        ((total > 0).then_some(total), (total > 0).then_some(red))
    };
    let main_green_bps = match (gate_total, main_red) {
        (Some(total), Some(red)) if total > 0 => Some(rdiv(
            total.saturating_sub(red).saturating_mul(10_000),
            total,
        )),
        _ => None,
    };
    json!({
        "cairn_kernels_verified": cairn_ok,
        "cairn_kernels_total": cairn_total,
        "cairn_verified_ok": cairn_verified,
        "feature_truth_counts": truth,
        "feature_missions": telemetry.proof_chain.feature_missions,
        "main_green_ratio_bps": main_green_bps,
        "gate_verdicts_total": gate_total,
        "main_red_gate_events": main_red,
        "baseline_ttl_state": telemetry.proof_chain.baseline_ttl_state,
        "blocking_task_id": telemetry.proof_chain.blocking_task_id,
        "baseline_signed": telemetry.proof_chain.baseline_signed,
        "remediation_hint": telemetry.proof_chain.remediation_hint,
    })
}

#[cfg(test)]
#[path = "telemetry_tests.rs"]
mod tests;
