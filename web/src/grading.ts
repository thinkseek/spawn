// Read model for `/api/grading` (pure, no DOM or fetch imports).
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

export type SkillGrade = "l1" | "l2" | "l3";
export type PresetState = "unexamined" | "active" | "demoted" | "disabled" | "unknown";
export type TierRole = "top-decision" | "mainline" | "mechanical-offload";
export type TopDownTierId = "t3" | "t2" | "t1" | "ungraded";
export type RoutingPolicyId = "auto" | "subscription-first" | "quality-first" | "speed-first";
export const ROUTING_POLICIES: readonly RoutingPolicyId[] = [
  "auto",
  "subscription-first",
  "quality-first",
  "speed-first",
];
export type BadgeTone = "neutral" | "info" | "success" | "warning" | "danger" | "purple";

export const normalizeSkillGrade = (v: unknown): SkillGrade | null => {
  const k = typeof v === "string" ? v.toLowerCase() : "";
  return k === "l1" || k === "l2" || k === "l3" ? k : null;
};

export const normalizeTierRole = (v: unknown): TierRole | null => {
  const k = typeof v === "string" ? v.toLowerCase() : "";
  return k === "top-decision" || k === "mainline" || k === "mechanical-offload" ? k : null;
};

export const tierRoleForGrade = (grade: SkillGrade | null): TierRole | null =>
  grade === "l3"
    ? "top-decision"
    : grade === "l2"
      ? "mainline"
      : grade === "l1"
        ? "mechanical-offload"
        : null;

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
});

const readEstimate = wObj({
  first_pass_bps: "i+",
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

export interface GradingCatalog {
  presets: GradingPreset[];
  profiles: string[];
  systemFriction: SystemFriction;
  resourceRouting?: ResourceRoutingCatalog;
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
  return resourceRouting
    ? { presets, profiles, systemFriction, resourceRouting }
    : { presets, profiles, systemFriction };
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

export const gradeTone = (grade: SkillGrade | null): BadgeTone =>
  grade === "l3" ? "purple" : grade === "l2" ? "info" : "neutral";

export const presetStateTone = (state: PresetState): BadgeTone =>
  state === "active"
    ? "success"
    : state === "demoted"
      ? "warning"
      : state === "disabled"
        ? "danger"
        : "neutral";

export function normalizeTaskReworkStepUp(value: unknown) {
  if (!isObject(value)) return null;
  const from_difficulty = normalizeSkillGrade(value.from_difficulty);
  const routed_difficulty = normalizeSkillGrade(value.routed_difficulty);
  return {
    quality_rejections: readNum(value.quality_rejections),
    from_difficulty,
    routed_difficulty,
    stepped_up:
      value.stepped_up === true ||
      (from_difficulty !== null &&
        routed_difficulty !== null &&
        from_difficulty !== routed_difficulty),
    first_preset_id: optionalText(value.first_preset_id),
    preset_id: optionalText(value.preset_id),
  };
}
export type TaskReworkStepUp = NonNullable<ReturnType<typeof normalizeTaskReworkStepUp>>;

export interface TaskGradingInput {
  difficulty?: SkillGrade | null;
  routed_difficulty?: SkillGrade | null;
  preset_id?: string | null;
  first_preset_id?: string | null;
  tier_role?: TierRole | null;
  quality_rejections?: number | null;
  engine_label?: string | null;
  model_label?: string | null;
  served_model?: string | null;
  launch_engine?: string | null;
  launch_model?: string | null;
  execution_profile?: string | null;
  rework_step_up?: TaskReworkStepUp | null;
}

export function taskGradingSummary(task: TaskGradingInput) {
  const reworkStepUp = normalizeTaskReworkStepUp(task.rework_step_up);
  const difficulty = normalizeSkillGrade(task.difficulty) ?? reworkStepUp?.from_difficulty ?? null;
  const routedDifficulty =
    normalizeSkillGrade(task.routed_difficulty) ?? reworkStepUp?.routed_difficulty ?? difficulty;
  const presetId = optionalText(task.preset_id) ?? reworkStepUp?.preset_id ?? null;
  const firstPresetId = optionalText(task.first_preset_id) ?? reworkStepUp?.first_preset_id ?? null;
  const qualityRejections = readNum(task.quality_rejections ?? reworkStepUp?.quality_rejections);
  const engineLabel = optionalText(task.engine_label);
  const modelLabel = optionalText(task.model_label);
  const servedModel = optionalText(task.served_model);
  const launchEngine = optionalText(task.launch_engine);
  const launchModel = optionalText(task.launch_model);
  const executionProfile = optionalText(task.execution_profile);
  const rawTierRole = normalizeTierRole(task.tier_role);

  const hasExtras =
    presetId !== null ||
    firstPresetId !== null ||
    qualityRejections > 0 ||
    reworkStepUp !== null ||
    executionProfile !== null ||
    engineLabel !== null ||
    modelLabel !== null ||
    servedModel !== null;
  if (!hasExtras && difficulty === "l2" && (routedDifficulty === null || routedDifficulty === "l2")) {
    return null;
  }
  const tierRole = rawTierRole ?? tierRoleForGrade(routedDifficulty ?? difficulty);
  if (!hasExtras && difficulty === null && routedDifficulty === null && tierRole === null) {
    return null;
  }
  return {
    difficulty,
    routedDifficulty,
    steppedUp:
      reworkStepUp?.stepped_up === true ||
      (difficulty !== null && routedDifficulty !== null && difficulty !== routedDifficulty),
    tierRole,
    presetId,
    firstPresetId,
    rerouted: firstPresetId !== null && presetId !== null && firstPresetId !== presetId,
    qualityRejections,
    engineLabel,
    modelLabel,
    servedModel,
    launchEngine,
    launchModel,
    executionProfile,
    reworkStepUp,
  };
}
