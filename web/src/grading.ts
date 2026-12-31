// Read model and API for `/api/grading`.
import { peekApi, readApi } from "./api.ts";
import {
  normalizeSkillGrade,
  normalizeTierRole,
  tierRoleForGrade,
  type BadgeTone,
  type SkillGrade,
  type TierRole,
} from "./taskGrading.ts";
export {
  gradeTone,
  normalizeSkillGrade,
  normalizeTaskReworkStepUp,
  normalizeTierRole,
  taskGradingSummary,
  tierRoleForGrade,
} from "./taskGrading.ts";
export type {
  BadgeTone,
  SkillGrade,
  TaskGradingInput,
  TaskReworkStepUp,
  TierRole,
} from "./taskGrading.ts";

import {
  isRecord as isObject,
  readEnumOrNull,
  readMapped,
  readNonNeg,
  readNonNegInt as readNum,
  readOptNonNeg,
  readOptionalText as optionalText,
  wObj,
  wOptObj,
} from "./wire.ts";
import {
  emptySystemFriction,
  normalizeSystemFriction,
  type SystemFriction,
} from "./systemFriction.ts";

export type PresetState = "unexamined" | "active" | "demoted" | "disabled" | "unknown";
export type TopDownTierId = "t3" | "t2" | "t1" | "ungraded";
export type RoutingPolicyId = "auto" | "subscription-first" | "quality-first" | "speed-first";
export const ROUTING_POLICIES: readonly RoutingPolicyId[] = [
  "auto",
  "subscription-first",
  "quality-first",
  "speed-first",
];
const normalizeState = (v: unknown): PresetState => {
  const k = typeof v === "string" ? v.toLowerCase() : "";
  return k === "unexamined" || k === "active" || k === "demoted" || k === "disabled"
    ? k
    : "unknown";
};

const readTimeBreakdown = wObj({
  queue_secs: "i+",
  prep_secs: "i+",
  exec_secs: "i+",
  verify_secs: "i+",
  expected_rework_secs: "i+",
  total_expected_secs: "i+",
});

const readCostBreakdown = wObj({
  per_pass_cash_micro_usd: "i+",
  incremental_cash_micro_usd: "i+",
  subscription_opportunity_micro_usd: "i+",
  auto_objective_micro_usd: "i+",
  effect_loss: "i+",
});

const readEstimate = wObj({
  first_pass_bps: "i+",
  clean_pass_bps: "i+",
  expected_passes_bps: (v) => readNum(v, 10_000),
  time: readTimeBreakdown,
  cost: readCostBreakdown,
});

function normalizeCandidateView(value: unknown) {
  if (!isObject(value)) return null;
  const candidate_id = optionalText(value.candidate_id);
  const preset_id = optionalText(value.preset_id);
  if (!candidate_id || !preset_id) return null;
  const rawBilling = isObject(value.billing) ? optionalText(value.billing.mode) : null;
  const rawQuota = isObject(value.quota) ? optionalText(value.quota.status) : null;
  return {
    candidate_id,
    preset_id,
    engine: optionalText(value.engine) ?? "",
    model_label: optionalText(value.model_label) ?? preset_id,
    routing_grade: normalizeSkillGrade(value.routing_grade) ?? ("l2" as SkillGrade),
    node_name: optionalText(value.node_name) ?? "local",
    billing_mode: (rawBilling === "subscription" || rawBilling === "paid_overflow"
      ? rawBilling
      : "pay_per_use") as "subscription" | "pay_per_use" | "paid_overflow",
    quota_status: (rawQuota === "fresh" || rawQuota === "unknown" || rawQuota === "exhausted"
      ? rawQuota
      : "not_applicable") as "fresh" | "unknown" | "exhausted" | "not_applicable",
    estimate: readEstimate(value.estimate),
  };
}
export type ResourceCandidateView = NonNullable<ReturnType<typeof normalizeCandidateView>>;
export type SelectedResourceView = ResourceCandidateView & { reasons: string[] };
export type AlternativeResourceView = ResourceCandidateView & { not_chosen_reason: string };

const readRejected = wObj({
  candidate_id: "s",
  preset_id: "s",
  node_name: (v) => optionalText(v) ?? "local",
  summary: (v) => optionalText(v) ?? "",
});
const normalizeRejected = (v: unknown) =>
  isObject(v) && optionalText(v.candidate_id) && optionalText(v.preset_id) ? readRejected(v) : null;

function normalizeSelection(policy: RoutingPolicyId, value: unknown) {
  if (!isObject(value)) return null;
  const selObj = isObject(value.selected) ? normalizeCandidateView(value.selected) : null;
  const selReasons =
    isObject(value.selected) && Array.isArray(value.selected.reasons)
      ? value.selected.reasons.filter((r): r is string => typeof r === "string")
      : [];
  const alternatives = readMapped(value.alternatives, (item): AlternativeResourceView | null => {
    const base = normalizeCandidateView(item);
    return base && isObject(item)
      ? { ...base, not_chosen_reason: optionalText(item.not_chosen_reason) ?? "" }
      : null;
  });
  const evMode = isObject(value.evidence_mode) ? optionalText(value.evidence_mode.mode) : null;
  return {
    policy,
    difficulty: normalizeSkillGrade(value.difficulty) ?? ("l2" as SkillGrade),
    routed_difficulty: normalizeSkillGrade(value.routed_difficulty) ?? ("l2" as SkillGrade),
    required_grade: normalizeSkillGrade(value.required_grade) ?? ("l2" as SkillGrade),
    evidence_mode: (evMode === "empirical_peer_evidence"
      ? "empirical_peer_evidence"
      : "trusted_grading_fallback") as "empirical_peer_evidence" | "trusted_grading_fallback",
    selected: selObj ? ({ ...selObj, reasons: selReasons } as SelectedResourceView) : null,
    alternatives,
    rejected: readMapped(value.rejected, normalizeRejected),
    zero_candidate_reason: optionalText(value.zero_candidate_reason),
  };
}
export type ResourceSelectionView = NonNullable<ReturnType<typeof normalizeSelection>>;

const normalizeQuantiles = wOptObj({
  count: "i+",
  p50_secs: "i+",
  p90_secs: "i+",
  p95_secs: "i+",
});

const normalizeObserved = wObj({
  judged_count: "i+",
  first_pass_count: "i+",
  first_pass_bps: "n?",
  delivery_time_quantiles: normalizeQuantiles,
  total_incremental_cash_micro_usd: "i+",
  measured_spend_count: "i+",
});

const readCoverage = wObj({
  total_records: "i+",
  judged_records: "i+",
  infra_fault_excluded: "i+",
  evaluable_records: "i+",
  same_choice_records: "i+",
  switched_choice_records: "i+",
  coverage_bps: "i+",
});

const readCounterfactual = wObj({
  disclaimer: (v) => optionalText(v) ?? "",
  switched_count: "i+",
  estimated_switched_first_pass_bps: "n?",
  prior_backed_switched_count: "i+",
  empirical_switched_first_pass_bps: "n?",
  estimated_switched_delivery_quantiles: normalizeQuantiles,
  estimated_switched_incremental_cash_micro_usd: "i+",
  estimated_switched_opportunity_micro_usd: "i+",
  counterfactual_share_bps: "i+",
});

const normalizeReplay = (policy: RoutingPolicyId, value: unknown) =>
  isObject(value)
    ? {
        policy,
        coverage: readCoverage(value.sample_coverage),
        baseline_observed: normalizeObserved(value.baseline_observed),
        router_matched_observed: normalizeObserved(value.router_matched_observed),
        counterfactual_estimates: readCounterfactual(value.counterfactual_estimates),
      }
    : null;
export type ReplayPolicyView = NonNullable<ReturnType<typeof normalizeReplay>>;

export interface ResourceRoutingCatalog {
  decisions: Record<SkillGrade, Partial<Record<RoutingPolicyId, ResourceSelectionView>>>;
  replay: Partial<Record<RoutingPolicyId, ReplayPolicyView>>;
}

function normalizeResourceRouting(value: unknown): ResourceRoutingCatalog | undefined {
  if (!isObject(value)) return undefined;
  const rawDecisions = isObject(value.decisions) ? value.decisions : {};
  const decisions: Record<SkillGrade, Partial<Record<RoutingPolicyId, ResourceSelectionView>>> = {
    l1: {},
    l2: {},
    l3: {},
  };
  let hasAny = false;
  for (const grade of ["l1", "l2", "l3"] as const) {
    const byPolicy = isObject(rawDecisions[grade]) ? rawDecisions[grade] : {};
    for (const policy of ROUTING_POLICIES) {
      const sel = normalizeSelection(policy, byPolicy[policy]);
      if (sel) {
        decisions[grade][policy] = sel;
        hasAny = true;
      }
    }
  }
  const rawReplay = isObject(value.replay) ? value.replay : {};
  const replay: Partial<Record<RoutingPolicyId, ReplayPolicyView>> = {};
  for (const policy of ROUTING_POLICIES) {
    const rep = normalizeReplay(policy, rawReplay[policy]);
    if (rep) {
      replay[policy] = rep;
      hasAny = true;
    }
  }
  return hasAny ? { decisions, replay } : undefined;
}

const readPresetBase = wObj({
  label_only: "b",
  cost_rank: "i+",
  onboarded_grade: normalizeSkillGrade,
  calibrated_grade: normalizeSkillGrade,
  locked_grade: normalizeSkillGrade,
  reprobe_due: "b",
  window_start_ms: "n?",
});

function normalizePreset(value: unknown) {
  if (!isObject(value)) return null;
  const preset_id = optionalText(value.preset_id);
  if (preset_id === null) return null;
  const base = readPresetBase(value);
  const state = normalizeState(value.state);
  const routing_grade =
    "routing_grade" in value
      ? normalizeSkillGrade(value.routing_grade)
      : state === "active" || state === "demoted"
        ? (base.locked_grade ?? base.calibrated_grade)
        : null;
  const rawDriver = optionalText(value.driver);
  const rawEngine = optionalText(value.engine_label);
  const model_profile = optionalText(value.model_profile) ?? "default";
  const execution_profile = optionalText(value.execution_profile);
  return {
    ...base,
    preset_id,
    engine_label: rawEngine ?? rawDriver,
    model_label: optionalText(value.model_label) ?? preset_id,
    model_profile,
    execution_profile,
    profile: optionalText(value.profile) ?? execution_profile ?? model_profile,
    driver: rawDriver ?? rawEngine,
    state,
    raw_state: optionalText(value.state),
    routing_grade,
    tier_role: normalizeTierRole(value.tier_role) ?? tierRoleForGrade(routing_grade),
  };
}
export type GradingPreset = NonNullable<ReturnType<typeof normalizePreset>>;

export type RecommendedFit =
  | "interactive_fast" | "mainline_reliable" | "async_batch_only"
  | "l3_frontier" | "degraded_review" | "needs_evidence" | "inactive";

const optNum = (v: unknown): number | null =>
  typeof v === "number" && Number.isFinite(v) ? v : null;
const VALID_FITS: readonly RecommendedFit[] = [
  "interactive_fast", "mainline_reliable", "async_batch_only",
  "l3_frontier", "degraded_review", "needs_evidence", "inactive",
];

const RSI_MODES = ["floor_raising", "ceiling_raising"] as const;
const PILLAR_IDS = ["performance", "stability", "resource"] as const;
const readStage = (v: unknown) => {
  const o = isObject(v) ? v : {};
  return { p50_secs: readNonNeg(o.p50_secs), p90_secs: readNonNeg(o.p90_secs) };
};
const readPerfCalibration = (v: unknown) => {
  if (!isObject(v)) return null;
  const curve = optionalText(v.curve);
  const difficulty = normalizeSkillGrade(v.difficulty);
  if (!curve || !difficulty) return null;
  return {
    curve,
    difficulty,
    urgency: (optionalText(v.urgency) === "async" ? "async" : "interactive") as "interactive" | "async",
    non_gate_secs: readNonNeg(v.non_gate_secs),
    gate_wait_p90_secs: readOptNonNeg(v.gate_wait_p90_secs),
    gate_exec_p90_secs: readOptNonNeg(v.gate_exec_p90_secs),
    effective_p90_secs: readNonNeg(v.effective_p90_secs),
    comfort_p90_secs: readNonNeg(v.comfort_p90_secs),
    half_scale_secs: readNonNeg(v.half_scale_secs),
  };
};
const readCeilingTarget = (v: unknown) => {
  if (!isObject(v)) return null;
  const stage = optionalText(v.stage), label = optionalText(v.label);
  return stage && label ? { stage, current_p90_secs: readNonNeg(v.current_p90_secs), target_p90_secs: readNonNeg(v.target_p90_secs), label } : null;
};
const readLocalQuota = (v: unknown) => {
  if (!isObject(v)) return null;
  const account_fp = optionalText(v.account_fp) ?? "", account_label = optionalText(v.account_label) ?? "";
  const engine = optionalText(v.engine) ?? "", profile = optionalText(v.profile) ?? "";
  return !account_fp && !account_label && !engine && !profile
    ? null
    : { account_fp, account_label, engine, profile, family: optionalText(v.family) ?? "", remaining_pct: readOptNonNeg(v.remaining_pct), reset_at_ms: optNum(v.reset_at_ms) };
};
function normalizePillars(value: unknown) {
  if (!isObject(value) || !isObject(value.performance) || !isObject(value.stability) || !isObject(value.resource)) return undefined;
  const rsi_mode = readEnumOrNull(value.rsi_mode, RSI_MODES), weakest_pillar = readEnumOrNull(value.weakest_pillar, PILLAR_IDS);
  const perf = value.performance, stab = value.stability, res = value.resource;
  if (!rsi_mode || !weakest_pillar || !isObject(perf.waterfall)) return undefined;
  const wf = perf.waterfall;
  const rawCal = "calibration" in perf ? readPerfCalibration(perf.calibration) : null;
  return {
    performance: { samples: readNum(perf.samples), waterfall: { queue: readStage(wf.queue), prep: readStage(wf.prep), exec: readStage(wf.exec), verify: readStage(wf.verify) }, total_p50_secs: readNonNeg(perf.total_p50_secs), total_p90_secs: readNonNeg(perf.total_p90_secs), dominant_stage: optionalText(perf.dominant_stage) ?? "none", dominant_share_pct: readNonNeg(perf.dominant_share_pct), score: readNum(perf.score), ceiling_target: readCeilingTarget(perf.ceiling_target), ...(rawCal ? { calibration: rawCal } : {}) },
    stability: { clean_first_pass_pct: readNonNeg(stab.clean_first_pass_pct), infra_friction_tax_bps: readNum(stab.infra_friction_tax_bps), friction_incidents_24h: readNum(stab.friction_incidents_24h), healthy_nodes: readNum(stab.healthy_nodes), total_nodes: readNum(stab.total_nodes), active_host_fault_strikes: readNum(stab.active_host_fault_strikes), drifted_presets: readNum(stab.drifted_presets), score: readNum(stab.score) },
    resource: { goodput_pct: readNonNeg(res.goodput_pct), l3_overspend_pct: readNonNeg(res.l3_overspend_pct), fleet_cpu_pct: optNum(res.fleet_cpu_pct), fleet_mem_used_pct: optNum(res.fleet_mem_used_pct), local_quotas: readMapped(res.local_quotas, readLocalQuota), quota_headroom_pct: readNonNeg(res.quota_headroom_pct), near_expiry_unused_buckets: readNum(res.near_expiry_unused_buckets), score: readNum(res.score) },
    rsi_mode,
    weakest_pillar,
  };
}
export type EvaluationPillars = NonNullable<ReturnType<typeof normalizePillars>>;

const readFunnelStage = (v: unknown) => {
  const o = isObject(v) ? v : {};
  return {
    p50_secs: readOptNonNeg(o.p50_secs),
    p95_secs: readOptNonNeg(o.p95_secs),
    p99_secs: readOptNonNeg(o.p99_secs),
    n: readNum(o.n),
  };
};
function normalizeFunnel(value: unknown) {
  if (!isObject(value)) return undefined;
  return {
    window_since_ms: optNum(value.window_since_ms),
    sample_tasks: readNum(value.sample_tasks),
    queue_wait_s: readFunnelStage(value.queue_wait_s),
    agent_exec_s: readFunnelStage(value.agent_exec_s),
    gate_wait_s: readFunnelStage(value.gate_wait_s),
    gate_exec_s: readFunnelStage(value.gate_exec_s),
    land_lag_s: readFunnelStage(value.land_lag_s),
    total_cycle_s: readFunnelStage(value.total_cycle_s),
  };
}
export type EvaluationFunnel = NonNullable<ReturnType<typeof normalizeFunnel>>;

const readTally = (v: unknown) => {
  const o = isObject(v) ? v : {};
  return { count: readNum(o.count), wasted_secs: readOptNonNeg(o.wasted_secs) };
};
function normalizeAttribution(value: unknown) {
  if (!isObject(value)) return undefined;
  const ga = isObject(value.gate_aborts) ? value.gate_aborts : {};
  const hf = isObject(value.gate_host_faults) ? value.gate_host_faults : {};
  const qr = isObject(value.quality_rejections) ? value.quality_rejections : {};
  const rawCauses = isObject(qr.by_cause) ? qr.by_cause : {};
  const by_cause = {
    fmt: readTally(Object.hasOwn(rawCauses, "fmt") ? rawCauses.fmt : undefined),
    clippy: readTally(Object.hasOwn(rawCauses, "clippy") ? rawCauses.clippy : undefined),
    tsc: readTally(Object.hasOwn(rawCauses, "tsc") ? rawCauses.tsc : undefined),
    test: readTally(Object.hasOwn(rawCauses, "test") ? rawCauses.test : undefined),
    merge_conflict: readTally(Object.hasOwn(rawCauses, "merge_conflict") ? rawCauses.merge_conflict : undefined),
    other: readTally(Object.hasOwn(rawCauses, "other") ? rawCauses.other : undefined),
  };
  return {
    window_since_ms: optNum(value.window_since_ms),
    gate_aborts: {
      total: readNum(ga.total),
      wasted_secs: readOptNonNeg(ga.wasted_secs),
      by_scenario_exit_code: readMapped(ga.by_scenario_exit_code, (item) =>
        isObject(item)
          ? {
              scenario: optionalText(item.scenario),
              exit_code: typeof item.exit_code === "number" && Number.isFinite(item.exit_code) ? Math.trunc(item.exit_code) : null,
              count: readNum(item.count),
              wasted_secs: readOptNonNeg(item.wasted_secs),
            }
          : null,
      ),
    },
    gate_host_faults: {
      total: readNum(hf.total),
      wasted_secs: readOptNonNeg(hf.wasted_secs),
      by_reason: readMapped(hf.by_reason, (item) =>
        isObject(item) && optionalText(item.reason)
          ? { reason: optionalText(item.reason)!, count: readNum(item.count), wasted_secs: readOptNonNeg(item.wasted_secs) }
          : null,
      ),
    },
    quality_rejections: {
      total: readNum(qr.total),
      wasted_secs: readOptNonNeg(qr.wasted_secs),
      by_cause,
    },
    rework_ratio: readOptNonNeg(value.rework_ratio),
    rework_revisions: readNum(value.rework_revisions),
    landed_tasks: readNum(value.landed_tasks),
    first_pass_landed_tasks: readNum(value.first_pass_landed_tasks),
    first_pass_land_rate_bps: readOptNonNeg(value.first_pass_land_rate_bps),
  };
}
export type EvaluationAttribution = NonNullable<ReturnType<typeof normalizeAttribution>>;

function normalizeCounterfactual(value: unknown) {
  if (!isObject(value)) return undefined;
  const rows = readMapped(value.rows, (r) => {
    if (!isObject(r)) return null;
    const preset_id = optionalText(r.preset_id);
    const difficulty = normalizeSkillGrade(r.difficulty);
    if (!preset_id || !difficulty) return null;
    return {
      preset_id,
      difficulty,
      judged_samples: readNum(r.judged_samples),
      clean_first_pass_bps: readOptNonNeg(r.clean_first_pass_bps),
      post_revise_land_bps: readOptNonNeg(r.post_revise_land_bps),
      revised_samples: readNum(r.revised_samples),
      post_revise_landed_samples: readNum(r.post_revise_landed_samples),
      p80_duration_secs: readOptNonNeg(r.p80_duration_secs),
      cash_micro_usd_per_landed: readOptNonNeg(r.cash_micro_usd_per_landed),
      tokens_per_landed: readOptNonNeg(r.tokens_per_landed),
      landed_tasks: readNum(r.landed_tasks),
      canary_samples: readNum(r.canary_samples),
      canary_min_samples: readNum(r.canary_min_samples, 5),
      canary_progress: optionalText(r.canary_progress) ?? "0/5",
      evidence_sufficient: r.evidence_sufficient === true,
      eligible: r.eligible === true,
      eligible_empirical: r.eligible_empirical === true,
      cost_regret_micro_usd: readOptNonNeg(r.cost_regret_micro_usd),
      latency_regret_secs: readOptNonNeg(r.latency_regret_secs),
    };
  });
  const rawBest = isObject(value.best_eligible) ? value.best_eligible : {};
  const best_eligible: Partial<Record<SkillGrade, {
    cost_preset_id: string | null;
    cash_micro_usd_per_landed: number | null;
    latency_preset_id: string | null;
    p80_duration_secs: number | null;
  }>> = {};
  for (const grade of ["l1", "l2", "l3"] as const) {
    if (!Object.hasOwn(rawBest, grade)) continue;
    const item = rawBest[grade];
    if (!isObject(item)) continue;
    best_eligible[grade] = {
      cost_preset_id: optionalText(item.cost_preset_id),
      cash_micro_usd_per_landed: readOptNonNeg(item.cash_micro_usd_per_landed),
      latency_preset_id: optionalText(item.latency_preset_id),
      p80_duration_secs: readOptNonNeg(item.p80_duration_secs),
    };
  }
  return {
    min_evidence_samples: readNum(value.min_evidence_samples, 5),
    rows_total: readNum(value.rows_total, rows.length),
    truncated: value.truncated === true,
    rows,
    best_eligible,
  };
}
export type EvaluationCounterfactual = NonNullable<ReturnType<typeof normalizeCounterfactual>>;

function normalizeProofChain(value: unknown) {
  if (!isObject(value)) return undefined;
  const rawTruth = isObject(value.feature_truth_counts) ? value.feature_truth_counts : null;
  const feature_truth_counts = rawTruth
    ? {
        undefined: readNum(rawTruth.undefined),
        unproven: readNum(rawTruth.unproven),
        verified: readNum(rawTruth.verified),
        live: readNum(rawTruth.live),
        unverified_live_drift: readNum(rawTruth.unverified_live_drift),
      }
    : null;
  return {
    cairn_kernels_verified: readOptNonNeg(value.cairn_kernels_verified),
    cairn_kernels_total: readOptNonNeg(value.cairn_kernels_total),
    cairn_verified_ok: typeof value.cairn_verified_ok === "boolean" ? value.cairn_verified_ok : null,
    feature_truth_counts,
    feature_missions: readOptNonNeg(value.feature_missions),
    main_green_ratio_bps: readOptNonNeg(value.main_green_ratio_bps),
    gate_verdicts_total: readOptNonNeg(value.gate_verdicts_total),
    main_red_gate_events: readOptNonNeg(value.main_red_gate_events),
    baseline_ttl_state: optionalText(value.baseline_ttl_state),
  };
}
export type EvaluationProofChain = NonNullable<ReturnType<typeof normalizeProofChain>>;

function normalizeMissionSummary(value: unknown) {
  if (!isObject(value)) return null;
  const mission_id = optNum(value.mission_id);
  if (mission_id === null || !Number.isInteger(mission_id) || mission_id < 0) return null;
  const rawRepo = typeof value.repo === "string" ? value.repo.trim() : "";
  return {
    mission_id,
    repo: rawRepo || `mission-${mission_id}`,
    landed: readNum(value.landed),
    first_pass_bps: readOptNonNeg(value.first_pass_bps),
    gate_wait_p50: readOptNonNeg(value.gate_wait_p50),
    active_tasks: readNum(value.active_tasks),
  };
}
export type EvaluationMissionSummary = NonNullable<ReturnType<typeof normalizeMissionSummary>>;

function normalizeEvaluation(value: unknown) {
  if (!isObject(value) || !isObject(value.system_score)) return undefined;
  const sc = value.system_score;
  const rawGrade = optionalText(sc.grade);
  const system_score = {
    overall_score: readNum(sc.overall_score),
    grade: (rawGrade === "healthy" || rawGrade === "degraded" ? rawGrade : "cold_start") as "healthy" | "degraded" | "cold_start",
    clean_pass_score: optNum(sc.clean_pass_score),
    interactive_sla_score: readNum(sc.interactive_sla_score),
    evidence_coverage_score: readNum(sc.evidence_coverage_score),
    pool_readiness_score: readNum(sc.pool_readiness_score),
  };
  const la = isObject(value.loss_attribution) ? value.loss_attribution : null;
  const loss_attribution = la
    ? {
        router_misclassification: readNum(la.router_misclassification_tasks ?? la.router_misclassification),
        router_misclassification_24h: optNum(la.router_misclassification_tasks_24h ?? la.router_misclassification_24h),
        model_capability_or_speed: readNum(la.model_capability_or_speed_tasks ?? la.model_capability_or_speed),
        model_capability_or_speed_24h: optNum(la.model_capability_or_speed_tasks_24h ?? la.model_capability_or_speed_24h),
        harness_compat: readNum(la.harness_compat_tasks ?? la.harness_compat),
        harness_compat_24h: optNum(la.harness_compat_tasks_24h ?? la.harness_compat_24h),
        system_friction: readNum(la.system_friction),
        system_friction_tasks: optNum(la.system_friction_tasks),
        system_friction_24h: optNum(la.system_friction_24h),
        system_friction_tasks_24h: optNum(la.system_friction_tasks_24h),
        window_since_ms: optNum(la.window_since_ms),
        primary_bottleneck: optionalText(la.primary_bottleneck) ?? "none",
      }
    : null;
  const parseByDifficulty = (raw: unknown): Record<string, { judged_samples: number; clean_pass_bps: number; p80_exec_secs: number }> => {
    const out: Record<string, { judged_samples: number; clean_pass_bps: number; p80_exec_secs: number }> = {};
    if (isObject(raw)) for (const [k, v] of Object.entries(raw)) if (isObject(v)) out[k] = { judged_samples: readNum(v.judged_samples), clean_pass_bps: readNum(v.clean_pass_bps), p80_exec_secs: readNum(v.p80_exec_secs) };
    return out;
  };
  const parseBoardRow = (r: unknown) => {
    if (!isObject(r)) return null;
    const preset_id = optionalText(r.preset_id);
    if (!preset_id) return null;
    const fit = optionalText(r.recommended_fit);
    return {
      preset_id,
      harness: optionalText(r.harness) ?? "claude",
      model: optionalText(r.model) ?? preset_id,
      state: normalizeState(r.state),
      routing_grade: normalizeSkillGrade(r.routing_grade),
      judged_samples: readNum(r.judged_samples),
      clean_pass_bps: optNum(r.clean_pass_bps),
      timeout_samples: readNum(r.timeout_samples),
      rework_samples: readNum(r.rework_samples),
      p80_exec_secs: optNum(r.p80_exec_secs),
      median_exec_secs: optNum(r.median_exec_secs),
      median_queue_secs: optNum(r.median_queue_secs),
      median_verify_secs: optNum(r.median_verify_secs),
      infra_fault_samples: readNum(r.infra_fault_samples),
      by_difficulty: parseByDifficulty(r.by_difficulty),
      evidence_sufficient: r.evidence_sufficient === true,
      canary_due: r.canary_due === true,
      recommended_fit: (VALID_FITS.includes(fit as RecommendedFit) ? fit : "needs_evidence") as RecommendedFit,
    };
  };
  const model_harness_leaderboard = readMapped(value.model_harness_leaderboard, parseBoardRow);
  const model_harness_matrix = readMapped(value.model_harness_matrix, (m) => {
    if (!isObject(m)) return null;
    const model = optionalText(m.model);
    if (!model) return null;
    const harnesses = readMapped(m.harnesses, parseBoardRow);
    return {
      model,
      best_harness: optionalText(m.best_harness) ?? "",
      best_preset_id: optionalText(m.best_preset_id) ?? "",
      harness_count: readNum(m.harness_count, harnesses.length),
      clean_pass_gap_bps: optNum(m.clean_pass_gap_bps),
      p80_gap_secs: optNum(m.p80_gap_secs),
      comparison_note: optionalText(m.comparison_note) ?? "",
      harnesses,
    };
  });
  const drift_alerts = readMapped(value.drift_alerts, (d) => {
    if (!isObject(d)) return null;
    const preset_id = optionalText(d.preset_id);
    if (!preset_id) return null;
    const ds = optionalText(d.drift_status);
    return {
      preset_id,
      harness: optionalText(d.harness) ?? "",
      model: optionalText(d.model) ?? "",
      drift_status: (ds === "degraded" || ds === "stable" ? ds : "insufficient_data") as "degraded" | "stable" | "insufficient_data",
      recent_samples: readNum(d.recent_samples),
      baseline_samples: readNum(d.baseline_samples),
      recent_clean_pass_bps: readNum(d.recent_clean_pass_bps),
      baseline_clean_pass_bps: readNum(d.baseline_clean_pass_bps),
      clean_pass_drop_bps: readNum(d.clean_pass_drop_bps),
      recent_p80_secs: readNum(d.recent_p80_secs),
      baseline_p80_secs: readNum(d.baseline_p80_secs),
      p80_ratio_bps: readNum(d.p80_ratio_bps, 10_000),
      mix_shifted: d.mix_shifted === true,
      quality_drift: d.quality_drift === true,
      latency_drift: d.latency_drift === true,
    };
  });
  const scenario_matrix = readMapped(value.scenario_matrix, (c) => {
    if (!isObject(c)) return null;
    const difficulty = normalizeSkillGrade(c.difficulty);
    if (!difficulty) return null;
    const em = optionalText(c.evidence_mode);
    return {
      difficulty,
      urgency: (optionalText(c.urgency) === "async" ? "async" : "interactive") as "interactive" | "async",
      selected_preset_id: optionalText(c.selected_preset_id),
      selected_grade: normalizeSkillGrade(c.selected_grade),
      harness: optionalText(c.harness),
      model: optionalText(c.model),
      clean_pass_bps: optNum(c.clean_pass_bps),
      expected_secs: optNum(c.expected_secs),
      exec_secs: optNum(c.exec_secs),
      queue_verify_secs: optNum(c.queue_verify_secs),
      sla_secs: optNum(c.sla_secs),
      within_sla: c.within_sla === true,
      effect_loss: optNum(c.effect_loss),
      evidence_mode: (em === "empirical" || em === "cold_start" ? em : "none") as "empirical" | "cold_start" | "none",
      why: optionalText(c.why) ?? "",
    };
  });
  const rsi_diagnostics = readMapped(value.rsi_diagnostics, (d) => {
    if (!isObject(d)) return null;
    const id = optionalText(d.id);
    if (!id) return null;
    const sev = optionalText(d.severity);
    return {
      id,
      severity: (sev === "high" || sev === "medium" ? sev : "info") as "high" | "medium" | "info",
      category: optionalText(d.category) ?? "general",
      blame_bucket: optionalText(d.blame_bucket),
      target: optionalText(d.target) ?? "",
      expected_score_gain: optNum(d.expected_score_gain),
      finding: optionalText(d.finding) ?? "",
      recommended_action: optionalText(d.recommended_action) ?? "",
      rsi_command: optionalText(d.rsi_command) ?? "",
    };
  });
  const rawCls = isObject(value.classifier_status) ? value.classifier_status : null;
  const classifier_status = rawCls ? { mode: optionalText(rawCls.mode) ?? "auto", effective_method: optionalText(rawCls.effective_method) ?? "rule-two-axis", configured_endpoints: readNum(rawCls.configured_endpoints), cooling_endpoints: readNum(rawCls.cooling_endpoints), primary_model: optionalText(rawCls.primary_model) } : null;
  const pillars = "pillars" in value ? normalizePillars(value.pillars) : undefined;
  const funnel = "funnel" in value ? normalizeFunnel(value.funnel) : undefined;
  const attribution = "attribution" in value ? normalizeAttribution(value.attribution) : undefined;
  const counterfactual = "counterfactual" in value ? normalizeCounterfactual(value.counterfactual) : undefined;
  const proof_chain = "proof_chain" in value ? normalizeProofChain(value.proof_chain) : undefined;
  const missions_summary = readMapped(value.missions_summary, normalizeMissionSummary);
  return {
    router_name: optionalText(value.router_name) ?? "EffectFirstRouter",
    system_score,
    loss_attribution,
    model_harness_leaderboard,
    model_harness_matrix,
    drift_alerts,
    scenario_matrix,
    rsi_diagnostics,
    classifier_status,
    reprobe_interval_secs: optNum(value.reprobe_interval_secs),
    ...(pillars ? { pillars } : {}),
    ...(funnel ? { funnel } : {}),
    ...(attribution ? { attribution } : {}),
    ...(counterfactual ? { counterfactual } : {}),
    ...(proof_chain ? { proof_chain } : {}),
    missions_summary,
  };
}
export type EvaluationReport = NonNullable<ReturnType<typeof normalizeEvaluation>>;
export type RsiDiagnosticItem = EvaluationReport["rsi_diagnostics"][number];

export type UiGateVerdict =
  | { kind: "Pass" } | { kind: "Warn"; count: number } | { kind: "Veto"; redline: string; view: string };
export type UiEvalGradeKind = "L0_Broken" | "L1_Functional" | "L2_Clear" | "L3_Crafted" | "L4_Signature";
export interface UiEvalAxes { hierarchy_signal: number; rhythm_optical: number; feel_ergonomics: number; type_surface: number; mobile_resilience: number; benchmark_fit: number; }
export interface UiEvalProject {
  project: string; target_url: string; evaluated_commit: string; views_checked: number;
  l1_verdict: UiGateVerdict; l1_counts: { veto: number; warn: number; pass: number };
  score: number; ceiling_cap: number; ceiling_reason: string; grade: UiEvalGradeKind;
  axes: UiEvalAxes; top_bottleneck: string; next_upgrade: string;
}
export interface UiEvalSnapshot { generated_at_ms: number; evaluator_version: string; projects: UiEvalProject[]; }
export interface UiTelemetryProject {
  project: string; samples: number; p75_lcp_ms: number | null; p75_cls: number | null;
  p75_inp_ms: number | null; p75_font_ms: number | null; error_rate: number;
  last_seen_ms: number; l3_telemetry_pass: boolean;
}
export interface UiTelemetrySummary { updated_at_ms: number; projects: Record<string, UiTelemetryProject>; }
const cap100 = (n: unknown) => Math.max(0, Math.min(100, readNum(n)));
const cap5 = (n: unknown) => Math.max(0, Math.min(5, readNum(n)));
const GRADE_IDS = ["L0_Broken", "L1_Functional", "L2_Clear", "L3_Crafted", "L4_Signature"];

export function normalizeUiEval(value: unknown): UiEvalSnapshot | null {
  if (!isObject(value) || !Array.isArray(value.projects)) return null;
  const txt = (o: unknown, k: string) => optionalText(isObject(o) ? o[k] : null) ?? "";
  const verdict = (raw: unknown): UiGateVerdict => {
    const o = isObject(raw) ? raw : {};
    if (o.kind === "Warn") return { kind: "Warn", count: readNum(o.count) };
    if (o.kind === "Veto") return { kind: "Veto", redline: txt(o, "redline"), view: txt(o, "view") };
    return { kind: "Pass" };
  };
  const projects = value.projects.map((raw): UiEvalProject | null => {
    if (!isObject(raw) || !optionalText(raw.project)) return null;
    const c = isObject(raw.l1_counts) ? raw.l1_counts : {}, a = isObject(raw.axes) ? raw.axes : {};
    const gradeRaw = isObject(raw.grade) ? raw.grade.kind : raw.grade;
    const grade = (GRADE_IDS as string[]).includes(gradeRaw as string) ? gradeRaw as UiEvalGradeKind : "L0_Broken";
    return { project: txt(raw, "project"), target_url: txt(raw, "target_url"), evaluated_commit: txt(raw, "evaluated_commit"), views_checked: readNum(raw.views_checked), l1_verdict: verdict(raw.l1_verdict), l1_counts: { veto: readNum(c.veto), warn: readNum(c.warn), pass: readNum(c.pass) }, score: cap100(raw.score), ceiling_cap: cap100(raw.ceiling_cap), ceiling_reason: txt(raw, "ceiling_reason"), grade, axes: { hierarchy_signal: cap5(a.hierarchy_signal), rhythm_optical: cap5(a.rhythm_optical), feel_ergonomics: cap5(a.feel_ergonomics), type_surface: cap5(a.type_surface), mobile_resilience: cap5(a.mobile_resilience), benchmark_fit: cap5(a.benchmark_fit) }, top_bottleneck: txt(raw, "top_bottleneck"), next_upgrade: txt(raw, "next_upgrade") };
  }).filter((p): p is UiEvalProject => p !== null);
  return { generated_at_ms: readNum(value.generated_at_ms), evaluator_version: txt(value, "evaluator_version"), projects };
}

export function normalizeUiTelemetry(value: unknown): UiTelemetrySummary | null {
  if (!isObject(value) || !isObject(value.projects)) return null;
  const projects: Record<string, UiTelemetryProject> = {};
  for (const [k, raw] of Object.entries(value.projects)) {
    if (!isObject(raw)) continue;
    projects[k] = {
      project: optionalText(raw.project) ?? k,
      samples: readNum(raw.samples),
      p75_lcp_ms: optNum(raw.p75_lcp_ms),
      p75_cls: optNum(raw.p75_cls),
      p75_inp_ms: optNum(raw.p75_inp_ms),
      p75_font_ms: optNum(raw.p75_font_ms),
      error_rate: readNum(raw.error_rate),
      last_seen_ms: readNum(raw.last_seen_ms),
      l3_telemetry_pass: raw.l3_telemetry_pass === true,
    };
  }
  return { updated_at_ms: readNum(value.updated_at_ms), projects };
}

export interface GradingCatalog {
  presets: GradingPreset[];
  profiles: string[];
  reprobe_interval_secs: number | null;
  systemFriction: SystemFriction;
  resourceRouting?: ResourceRoutingCatalog;
  evaluation?: EvaluationReport;
  uiEval: UiEvalSnapshot | null;
  uiTelemetry?: UiTelemetrySummary | null;
}

export function normalizeGrading(raw: unknown): GradingCatalog {
  const obj = isObject(raw) ? raw : {};
  const presets = readMapped(obj.presets, normalizePreset);
  const rawProfiles = Array.isArray(obj.profiles)
    ? obj.profiles.filter((e): e is string => typeof e === "string" && e !== "")
    : [];
  const profiles = [
    ...new Set(rawProfiles.length > 0 ? rawProfiles : presets.map((p) => p.profile)),
  ].sort();
  const systemFriction =
    "system_friction" in obj ? normalizeSystemFriction(obj.system_friction) : emptySystemFriction();
  const resourceRouting =
    "resource_routing" in obj ? normalizeResourceRouting(obj.resource_routing) : undefined;
  const evaluation =
    "evaluation" in obj ? normalizeEvaluation(obj.evaluation) : undefined;
  return {
    presets,
    profiles,
    reprobe_interval_secs: optNum(obj.reprobe_interval_secs),
    systemFriction,
    ...(resourceRouting ? { resourceRouting } : {}),
    ...(evaluation ? { evaluation } : {}),
    uiEval: normalizeUiEval(obj.ui_eval),
    uiTelemetry: normalizeUiTelemetry(obj.ui_telemetry),
  };
}

export const presetEngineModelLabel = (
  preset: Pick<GradingPreset, "engine_label" | "driver" | "model_label">,
): string => {
  const engine = preset.engine_label ?? preset.driver;
  return engine ? `${engine}/${preset.model_label}` : preset.model_label;
};

export const formatMicroUsd = (microUsd: number): string => `$${(microUsd / 1_000_000).toFixed(4)}`;
export const formatBpsPercent = (bps: number | null): string =>
  bps === null ? "—" : `${(bps / 100).toFixed(1)}%`;

const STATE_ORDER: Record<PresetState, number> = {
  active: 0,
  demoted: 1,
  disabled: 2,
  unexamined: 3,
  unknown: 4,
};
const sortPresets = (presets: GradingPreset[]): GradingPreset[] =>
  [...presets].sort(
    (a, b) =>
      STATE_ORDER[a.state] - STATE_ORDER[b.state] ||
      a.cost_rank - b.cost_rank ||
      a.preset_id.localeCompare(b.preset_id),
  );

export interface TopDownTierGroup {
  id: TopDownTierId;
  grade: SkillGrade | null;
  tierRole: TierRole | null;
  presets: GradingPreset[];
}

export function groupByTopDownTier(presets: ReadonlyArray<GradingPreset>): TopDownTierGroup[] {
  const buckets: Record<TopDownTierId, GradingPreset[]> = { t3: [], t2: [], t1: [], ungraded: [] };
  for (const p of presets) {
    const grade = p.routing_grade ?? p.locked_grade ?? p.calibrated_grade ?? p.onboarded_grade;
    if (grade === "l3") buckets.t3.push(p);
    else if (grade === "l2") buckets.t2.push(p);
    else if (grade === "l1") buckets.t1.push(p);
    else buckets.ungraded.push(p);
  }
  const groups: TopDownTierGroup[] = [
    { id: "t3", grade: "l3", tierRole: "top-decision", presets: sortPresets(buckets.t3) },
    { id: "t2", grade: "l2", tierRole: "mainline", presets: sortPresets(buckets.t2) },
    { id: "t1", grade: "l1", tierRole: "mechanical-offload", presets: sortPresets(buckets.t1) },
  ];
  if (buckets.ungraded.length > 0) {
    groups.push({ id: "ungraded", grade: null, tierRole: null, presets: sortPresets(buckets.ungraded) });
  }
  return groups;
}

export const presetStateTone = (state: PresetState): BadgeTone =>
  state === "active"
    ? "success"
    : state === "demoted"
      ? "warning"
      : state === "disabled"
        ? "danger"
        : "neutral";

export const fetchGrading = (signal: AbortSignal): Promise<GradingCatalog> =>
  readApi("/api/grading", signal, normalizeGrading);
export const peekGrading = (): GradingCatalog | null => peekApi("/api/grading", normalizeGrading);
