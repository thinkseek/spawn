// Read model for `/api/grading` (pure, no DOM or fetch imports).
import {
  isRecord as isObject,
  readOptionalText as optionalText,
  readOptionalNumber as optionalNumber,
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

export interface DeliveryTimeBreakdown {
  queue_secs: number;
  prep_secs: number;
  exec_secs: number;
  verify_secs: number;
  expected_rework_secs: number;
  total_expected_secs: number;
}
export interface DeliveryCostBreakdown {
  per_pass_cash_micro_usd: number;
  incremental_cash_micro_usd: number;
  subscription_opportunity_micro_usd: number;
  auto_objective_micro_usd: number;
}
export interface ResourceCandidateEstimate {
  first_pass_bps: number;
  expected_passes_bps: number;
  time: DeliveryTimeBreakdown;
  cost: DeliveryCostBreakdown;
}
export interface ResourceCandidateView {
  candidate_id: string;
  preset_id: string;
  engine: string;
  model_label: string;
  routing_grade: SkillGrade;
  node_name: string;
  billing_mode: "subscription" | "pay_per_use" | "paid_overflow";
  quota_status: "fresh" | "unknown" | "exhausted" | "not_applicable";
  estimate: ResourceCandidateEstimate;
}
export interface SelectedResourceView extends ResourceCandidateView {
  reasons: string[];
}
export interface AlternativeResourceView extends ResourceCandidateView {
  not_chosen_reason: string;
}
export interface RejectedResourceView {
  candidate_id: string;
  preset_id: string;
  node_name: string;
  summary: string;
}
export interface ResourceSelectionView {
  policy: RoutingPolicyId;
  difficulty: SkillGrade;
  routed_difficulty: SkillGrade;
  required_grade: SkillGrade;
  evidence_mode: "empirical_peer_evidence" | "trusted_grading_fallback";
  selected: SelectedResourceView | null;
  alternatives: AlternativeResourceView[];
  rejected: RejectedResourceView[];
  zero_candidate_reason: string | null;
}
export interface TimeQuantilesView {
  count: number;
  p50_secs: number;
  p90_secs: number;
  p95_secs: number;
}
export interface ObservedMetricsView {
  judged_count: number;
  first_pass_count: number;
  first_pass_bps: number | null;
  delivery_time_quantiles: TimeQuantilesView | null;
  total_incremental_cash_micro_usd: number;
  measured_spend_count: number;
}
export interface ReplayPolicyView {
  policy: RoutingPolicyId;
  coverage: {
    total_records: number;
    judged_records: number;
    infra_fault_excluded: number;
    evaluable_records: number;
    same_choice_records: number;
    switched_choice_records: number;
    coverage_bps: number;
  };
  baseline_observed: ObservedMetricsView;
  router_matched_observed: ObservedMetricsView;
  counterfactual_estimates: {
    disclaimer: string;
    switched_count: number;
    estimated_switched_first_pass_bps: number | null;
    estimated_switched_delivery_quantiles: TimeQuantilesView | null;
    estimated_switched_incremental_cash_micro_usd: number;
    estimated_switched_opportunity_micro_usd: number;
    counterfactual_share_bps: number;
  };
}
export interface ResourceRoutingCatalog {
  decisions: Record<SkillGrade, Partial<Record<RoutingPolicyId, ResourceSelectionView>>>;
  replay: Partial<Record<RoutingPolicyId, ReplayPolicyView>>;
}
export interface GradingPreset {
  preset_id: string;
  engine_label: string | null;
  model_label: string;
  model_profile: string;
  execution_profile: string | null;
  profile: string;
  driver: string | null;
  label_only: boolean;
  cost_rank: number;
  state: PresetState;
  raw_state: string | null;
  onboarded_grade: SkillGrade | null;
  calibrated_grade: SkillGrade | null;
  locked_grade: SkillGrade | null;
  routing_grade: SkillGrade | null;
  tier_role: TierRole | null;
  reprobe_due: boolean;
  window_start_ms: number | null;
}
export interface GradingCatalog {
  presets: GradingPreset[];
  profiles: string[];
  systemFriction: SystemFriction;
  resourceRouting?: ResourceRoutingCatalog;
}
export interface TopDownTierGroup {
  id: TopDownTierId;
  grade: SkillGrade | null;
  tierRole: TierRole | null;
  presets: GradingPreset[];
}
export interface TaskReworkStepUp {
  quality_rejections: number;
  from_difficulty: SkillGrade | null;
  routed_difficulty: SkillGrade | null;
  stepped_up: boolean;
  first_preset_id: string | null;
  preset_id: string | null;
}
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
export interface TaskGradingSummary {
  difficulty: SkillGrade | null;
  routedDifficulty: SkillGrade | null;
  steppedUp: boolean;
  tierRole: TierRole | null;
  presetId: string | null;
  firstPresetId: string | null;
  rerouted: boolean;
  qualityRejections: number;
  engineLabel: string | null;
  modelLabel: string | null;
  servedModel: string | null;
  launchEngine: string | null;
  launchModel: string | null;
  executionProfile: string | null;
  reworkStepUp: TaskReworkStepUp | null;
}

export const presetEngineModelLabel = (
  preset: Pick<GradingPreset, "engine_label" | "driver" | "model_label">,
): string => {
  const engine = preset.engine_label ?? preset.driver;
  return engine ? `${engine}/${preset.model_label}` : preset.model_label;
};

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

const readNum = (v: unknown, fallback = 0): number => {
  const n = optionalNumber(v);
  return n !== null && n >= 0 ? Math.trunc(n) : fallback;
};

function normalizePreset(value: unknown): GradingPreset | null {
  if (!isObject(value)) return null;
  const preset_id = optionalText(value.preset_id);
  if (preset_id === null) return null;
  const state = normalizeState(value.state);
  const onboarded_grade = normalizeSkillGrade(value.onboarded_grade);
  const calibrated_grade = normalizeSkillGrade(value.calibrated_grade);
  const locked_grade = normalizeSkillGrade(value.locked_grade);
  const routing_grade =
    "routing_grade" in value
      ? normalizeSkillGrade(value.routing_grade)
      : state === "active" || state === "demoted"
        ? (locked_grade ?? calibrated_grade)
        : null;
  const rawDriver = optionalText(value.driver);
  const rawEngine = optionalText(value.engine_label);
  const model_profile = optionalText(value.model_profile) ?? "default";
  const execution_profile = optionalText(value.execution_profile);
  return {
    preset_id,
    engine_label: rawEngine ?? rawDriver,
    model_label: optionalText(value.model_label) ?? preset_id,
    model_profile,
    execution_profile,
    profile: optionalText(value.profile) ?? execution_profile ?? model_profile,
    driver: rawDriver ?? rawEngine,
    label_only: value.label_only === true,
    cost_rank: readNum(value.cost_rank),
    state,
    raw_state: optionalText(value.state),
    onboarded_grade,
    calibrated_grade,
    locked_grade,
    routing_grade,
    tier_role: normalizeTierRole(value.tier_role) ?? tierRoleForGrade(routing_grade),
    reprobe_due: value.reprobe_due === true,
    window_start_ms: optionalNumber(value.window_start_ms),
  };
}

export function normalizeGrading(raw: unknown): GradingCatalog {
  const obj = isObject(raw) ? raw : {};
  const presets = (Array.isArray(obj.presets) ? obj.presets : [])
    .map(normalizePreset)
    .filter((p): p is GradingPreset => p !== null);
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

function normalizeCandidateView(value: unknown): ResourceCandidateView | null {
  if (!isObject(value)) return null;
  const candidate_id = optionalText(value.candidate_id);
  const preset_id = optionalText(value.preset_id);
  if (!candidate_id || !preset_id) return null;
  const est = isObject(value.estimate) ? value.estimate : {};
  const time = isObject(est.time) ? est.time : {};
  const cost = isObject(est.cost) ? est.cost : {};
  const rawBilling = isObject(value.billing) ? optionalText(value.billing.mode) : null;
  const rawQuota = isObject(value.quota) ? optionalText(value.quota.status) : null;
  return {
    candidate_id,
    preset_id,
    engine: optionalText(value.engine) ?? "",
    model_label: optionalText(value.model_label) ?? preset_id,
    routing_grade: normalizeSkillGrade(value.routing_grade) ?? "l2",
    node_name: optionalText(value.node_name) ?? "local",
    billing_mode:
      rawBilling === "subscription" || rawBilling === "paid_overflow" ? rawBilling : "pay_per_use",
    quota_status:
      rawQuota === "fresh" || rawQuota === "unknown" || rawQuota === "exhausted"
        ? rawQuota
        : "not_applicable",
    estimate: {
      first_pass_bps: readNum(est.first_pass_bps),
      expected_passes_bps: readNum(est.expected_passes_bps, 10_000),
      time: {
        queue_secs: readNum(time.queue_secs),
        prep_secs: readNum(time.prep_secs),
        exec_secs: readNum(time.exec_secs),
        verify_secs: readNum(time.verify_secs),
        expected_rework_secs: readNum(time.expected_rework_secs),
        total_expected_secs: readNum(time.total_expected_secs),
      },
      cost: {
        per_pass_cash_micro_usd: readNum(cost.per_pass_cash_micro_usd),
        incremental_cash_micro_usd: readNum(cost.incremental_cash_micro_usd),
        subscription_opportunity_micro_usd: readNum(cost.subscription_opportunity_micro_usd),
        auto_objective_micro_usd: readNum(cost.auto_objective_micro_usd),
      },
    },
  };
}

function normalizeSelection(policy: RoutingPolicyId, value: unknown): ResourceSelectionView | null {
  if (!isObject(value)) return null;
  const selObj = isObject(value.selected) ? normalizeCandidateView(value.selected) : null;
  const selReasons =
    isObject(value.selected) && Array.isArray(value.selected.reasons)
      ? value.selected.reasons.filter((r): r is string => typeof r === "string")
      : [];
  const alternatives = (Array.isArray(value.alternatives) ? value.alternatives : [])
    .map((item) => {
      const base = normalizeCandidateView(item);
      return base && isObject(item)
        ? { ...base, not_chosen_reason: optionalText(item.not_chosen_reason) ?? "" }
        : null;
    })
    .filter((x): x is AlternativeResourceView => x !== null);
  const rejected = (Array.isArray(value.rejected) ? value.rejected : [])
    .map((item) => {
      if (!isObject(item)) return null;
      const candidate_id = optionalText(item.candidate_id);
      const preset_id = optionalText(item.preset_id);
      return candidate_id && preset_id
        ? {
            candidate_id,
            preset_id,
            node_name: optionalText(item.node_name) ?? "local",
            summary: optionalText(item.summary) ?? "",
          }
        : null;
    })
    .filter((x): x is RejectedResourceView => x !== null);
  const evMode = isObject(value.evidence_mode) ? optionalText(value.evidence_mode.mode) : null;
  return {
    policy,
    difficulty: normalizeSkillGrade(value.difficulty) ?? "l2",
    routed_difficulty: normalizeSkillGrade(value.routed_difficulty) ?? "l2",
    required_grade: normalizeSkillGrade(value.required_grade) ?? "l2",
    evidence_mode:
      evMode === "empirical_peer_evidence" ? "empirical_peer_evidence" : "trusted_grading_fallback",
    selected: selObj ? { ...selObj, reasons: selReasons } : null,
    alternatives,
    rejected,
    zero_candidate_reason: optionalText(value.zero_candidate_reason),
  };
}

const normalizeQuantiles = (v: unknown): TimeQuantilesView | null =>
  isObject(v)
    ? {
        count: readNum(v.count),
        p50_secs: readNum(v.p50_secs),
        p90_secs: readNum(v.p90_secs),
        p95_secs: readNum(v.p95_secs),
      }
    : null;

const normalizeObserved = (v: unknown): ObservedMetricsView => {
  const o = isObject(v) ? v : {};
  return {
    judged_count: readNum(o.judged_count),
    first_pass_count: readNum(o.first_pass_count),
    first_pass_bps: optionalNumber(o.first_pass_bps),
    delivery_time_quantiles: normalizeQuantiles(o.delivery_time_quantiles),
    total_incremental_cash_micro_usd: readNum(o.total_incremental_cash_micro_usd),
    measured_spend_count: readNum(o.measured_spend_count),
  };
};

function normalizeReplay(policy: RoutingPolicyId, value: unknown): ReplayPolicyView | null {
  if (!isObject(value)) return null;
  const cov = isObject(value.sample_coverage) ? value.sample_coverage : {};
  const cf = isObject(value.counterfactual_estimates) ? value.counterfactual_estimates : {};
  return {
    policy,
    coverage: {
      total_records: readNum(cov.total_records),
      judged_records: readNum(cov.judged_records),
      infra_fault_excluded: readNum(cov.infra_fault_excluded),
      evaluable_records: readNum(cov.evaluable_records),
      same_choice_records: readNum(cov.same_choice_records),
      switched_choice_records: readNum(cov.switched_choice_records),
      coverage_bps: readNum(cov.coverage_bps),
    },
    baseline_observed: normalizeObserved(value.baseline_observed),
    router_matched_observed: normalizeObserved(value.router_matched_observed),
    counterfactual_estimates: {
      disclaimer: optionalText(cf.disclaimer) ?? "",
      switched_count: readNum(cf.switched_count),
      estimated_switched_first_pass_bps: optionalNumber(cf.estimated_switched_first_pass_bps),
      estimated_switched_delivery_quantiles: normalizeQuantiles(
        cf.estimated_switched_delivery_quantiles,
      ),
      estimated_switched_incremental_cash_micro_usd: readNum(
        cf.estimated_switched_incremental_cash_micro_usd,
      ),
      estimated_switched_opportunity_micro_usd: readNum(
        cf.estimated_switched_opportunity_micro_usd,
      ),
      counterfactual_share_bps: readNum(cf.counterfactual_share_bps),
    },
  };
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
  if (buckets.ungraded.length > 0)
    groups.push({
      id: "ungraded",
      grade: null,
      tierRole: null,
      presets: sortPresets(buckets.ungraded),
    });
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

export function normalizeTaskReworkStepUp(value: unknown): TaskReworkStepUp | null {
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

export function taskGradingSummary(task: TaskGradingInput): TaskGradingSummary | null {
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
  if (!hasExtras && difficulty === "l2" && (routedDifficulty === null || routedDifficulty === "l2"))
    return null;
  const tierRole = rawTierRole ?? tierRoleForGrade(routedDifficulty ?? difficulty);
  if (!hasExtras && difficulty === null && routedDifficulty === null && tierRole === null)
    return null;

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
