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
  readMapped,
  readNonNegInt as readNum,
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
  const model_harness_leaderboard = readMapped(value.model_harness_leaderboard, (r) => {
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
      evidence_sufficient: r.evidence_sufficient === true,
      recommended_fit: (VALID_FITS.includes(fit as RecommendedFit) ? fit : "needs_evidence") as RecommendedFit,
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
      harness: optionalText(c.harness),
      model: optionalText(c.model),
      clean_pass_bps: optNum(c.clean_pass_bps),
      expected_secs: optNum(c.expected_secs),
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
      target: optionalText(d.target) ?? "",
      finding: optionalText(d.finding) ?? "",
      recommended_action: optionalText(d.recommended_action) ?? "",
      rsi_command: optionalText(d.rsi_command) ?? "",
    };
  });
  return {
    router_name: optionalText(value.router_name) ?? "EffectFirstRouter",
    system_score,
    model_harness_leaderboard,
    scenario_matrix,
    rsi_diagnostics,
  };
}
export type EvaluationReport = NonNullable<ReturnType<typeof normalizeEvaluation>>;
export type RsiDiagnosticItem = EvaluationReport["rsi_diagnostics"][number];

export interface GradingCatalog {
  presets: GradingPreset[];
  profiles: string[];
  systemFriction: SystemFriction;
  resourceRouting?: ResourceRoutingCatalog;
  evaluation?: EvaluationReport;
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
    systemFriction,
    ...(resourceRouting ? { resourceRouting } : {}),
    ...(evaluation ? { evaluation } : {}),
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
