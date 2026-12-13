import {
  isRecord as isObject,
  readOptionalText as optionalText,
  readOptionalNumber as optionalNumber,
} from "./wire.ts";
import { emptySystemFriction, normalizeSystemFriction } from "./systemFriction.ts";
import type { SystemFriction } from "./systemFriction.ts";
// Read model for `/api/grading`: normalizes the grading catalog and groups
// presets by the top-down 3-tier model stack (`T3 top-decision`, `T2 mainline`,
// `T1 mechanical-offload`), degrading gracefully when fields are absent.
// Pure module with no DOM or fetch imports so `node --test` runs it directly.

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

/** `"engine/model"` when an engine or driver label is known, else `"model"`. */
export function presetEngineModelLabel(
  preset: Pick<GradingPreset, "engine_label" | "driver" | "model_label">,
): string {
  const engine = preset.engine_label ?? preset.driver;
  return engine ? `${engine}/${preset.model_label}` : preset.model_label;
}

export interface GradingCatalog {
  presets: GradingPreset[];
  profiles: string[];
  /** The fleet's system friction book (objective 680), strictly additive:
   * no preset's grade or calibration window reads it. */
  systemFriction: SystemFriction;
  /** Deterministic resource selection & replay comparison across all 4 policies (#737). */
  resourceRouting?: ResourceRoutingCatalog;
}

/** One tier of the top-down stack. Carries data only: which models sit in a
 * tier comes from the presets the backend returns, and the tier's wording is
 * the view's (bilingual) concern. */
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
  /** What it ran on: its latest recorded call's model, and the engine and
   * model its session's start recorded (`spawn_task_models`). */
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

export function normalizeSkillGrade(value: unknown): SkillGrade | null {
  if (typeof value !== "string") return null;
  const key = value.toLowerCase();
  return key === "l1" || key === "l2" || key === "l3" ? key : null;
}

export function normalizeTierRole(value: unknown): TierRole | null {
  if (typeof value !== "string") return null;
  const key = value.toLowerCase();
  return key === "top-decision" || key === "mainline" || key === "mechanical-offload" ? key : null;
}

export function tierRoleForGrade(grade: SkillGrade | null): TierRole | null {
  switch (grade) {
    case "l3":
      return "top-decision";
    case "l2":
      return "mainline";
    case "l1":
      return "mechanical-offload";
    default:
      return null;
  }
}

function normalizeState(value: unknown): PresetState {
  if (typeof value !== "string") return "unknown";
  const key = value.toLowerCase();
  return key === "unexamined" || key === "active" || key === "demoted" || key === "disabled"
    ? key
    : "unknown";
}

function normalizePreset(value: unknown): GradingPreset | null {
  if (!isObject(value)) return null;
  const preset_id = optionalText(value.preset_id);
  if (preset_id === null) return null;
  const state = normalizeState(value.state);
  const onboarded_grade = normalizeSkillGrade(value.onboarded_grade);
  const calibrated_grade = normalizeSkillGrade(value.calibrated_grade);
  const locked_grade = normalizeSkillGrade(value.locked_grade);
  const routable = state === "active" || state === "demoted";
  const derivedRoutingGrade = routable ? (locked_grade ?? calibrated_grade) : null;
  const routing_grade =
    "routing_grade" in value ? normalizeSkillGrade(value.routing_grade) : derivedRoutingGrade;
  const rawDriver = optionalText(value.driver);
  const rawEngine = optionalText(value.engine_label);
  const engine_label = rawEngine ?? rawDriver;
  const driver = rawDriver ?? rawEngine;
  const model_label = optionalText(value.model_label) ?? preset_id;
  const model_profile = optionalText(value.model_profile) ?? "default";
  const execution_profile = optionalText(value.execution_profile);
  const profile = optionalText(value.profile) ?? execution_profile ?? model_profile;
  const tier_role = normalizeTierRole(value.tier_role) ?? tierRoleForGrade(routing_grade);
  const cost_rank = Math.max(0, Math.trunc(optionalNumber(value.cost_rank) ?? 0));
  return {
    preset_id,
    engine_label,
    model_label,
    model_profile,
    execution_profile,
    profile,
    driver,
    label_only: value.label_only === true,
    cost_rank,
    state,
    raw_state: optionalText(value.state),
    onboarded_grade,
    calibrated_grade,
    locked_grade,
    routing_grade,
    tier_role,
    reprobe_due: value.reprobe_due === true,
    window_start_ms: optionalNumber(value.window_start_ms),
  };
}

export function normalizeGrading(raw: unknown): GradingCatalog {
  const obj = isObject(raw) ? raw : {};
  const rawPresets = Array.isArray(obj.presets) ? obj.presets : [];
  const presets = rawPresets
    .map(normalizePreset)
    .filter((preset): preset is GradingPreset => preset !== null);
  const rawProfiles = Array.isArray(obj.profiles)
    ? obj.profiles.filter((entry): entry is string => typeof entry === "string" && entry !== "")
    : [];
  const profiles =
    rawProfiles.length > 0
      ? [...new Set(rawProfiles)].sort()
      : [...new Set(presets.map((preset) => preset.profile))].sort();
  const systemFriction =
    "system_friction" in obj
      ? normalizeSystemFriction(obj.system_friction)
      : emptySystemFriction();
  const resourceRouting =
    "resource_routing" in obj ? normalizeResourceRouting(obj.resource_routing) : undefined;
  return resourceRouting
    ? { presets, profiles, systemFriction, resourceRouting }
    : { presets, profiles, systemFriction };
}

function readNum(value: unknown, fallback = 0): number {
  const n = optionalNumber(value);
  return n !== null && n >= 0 ? Math.trunc(n) : fallback;
}

function normalizeCandidateView(value: unknown): ResourceCandidateView | null {
  if (!isObject(value)) return null;
  const candidate_id = optionalText(value.candidate_id);
  const preset_id = optionalText(value.preset_id);
  if (!candidate_id || !preset_id) return null;
  const est = isObject(value.estimate) ? value.estimate : {};
  const time = isObject(est.time) ? est.time : {};
  const cost = isObject(est.cost) ? est.cost : {};
  const billingObj = isObject(value.billing) ? value.billing : {};
  const rawBilling = optionalText(billingObj.mode);
  const billing_mode =
    rawBilling === "subscription" || rawBilling === "paid_overflow" ? rawBilling : "pay_per_use";
  const quotaObj = isObject(value.quota) ? value.quota : {};
  const rawQuota = optionalText(quotaObj.status);
  const quota_status =
    rawQuota === "fresh" || rawQuota === "unknown" || rawQuota === "exhausted"
      ? rawQuota
      : "not_applicable";
  return {
    candidate_id,
    preset_id,
    engine: optionalText(value.engine) ?? "",
    model_label: optionalText(value.model_label) ?? preset_id,
    routing_grade: normalizeSkillGrade(value.routing_grade) ?? "l2",
    node_name: optionalText(value.node_name) ?? "local",
    billing_mode,
    quota_status,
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
  const alternatives: AlternativeResourceView[] = Array.isArray(value.alternatives)
    ? value.alternatives
        .map((item) => {
          const base = normalizeCandidateView(item);
          if (!base || !isObject(item)) return null;
          return { ...base, not_chosen_reason: optionalText(item.not_chosen_reason) ?? "" };
        })
        .filter((x): x is AlternativeResourceView => x !== null)
    : [];
  const rejected: RejectedResourceView[] = Array.isArray(value.rejected)
    ? value.rejected
        .map((item) => {
          if (!isObject(item)) return null;
          const candidate_id = optionalText(item.candidate_id);
          const preset_id = optionalText(item.preset_id);
          if (!candidate_id || !preset_id) return null;
          return {
            candidate_id,
            preset_id,
            node_name: optionalText(item.node_name) ?? "local",
            summary: optionalText(item.summary) ?? "",
          };
        })
        .filter((x): x is RejectedResourceView => x !== null)
    : [];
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

function normalizeQuantiles(value: unknown): TimeQuantilesView | null {
  if (!isObject(value)) return null;
  return {
    count: readNum(value.count),
    p50_secs: readNum(value.p50_secs),
    p90_secs: readNum(value.p90_secs),
    p95_secs: readNum(value.p95_secs),
  };
}

function normalizeObserved(value: unknown): ObservedMetricsView {
  const obj = isObject(value) ? value : {};
  return {
    judged_count: readNum(obj.judged_count),
    first_pass_count: readNum(obj.first_pass_count),
    first_pass_bps: optionalNumber(obj.first_pass_bps),
    delivery_time_quantiles: normalizeQuantiles(obj.delivery_time_quantiles),
    total_incremental_cash_micro_usd: readNum(obj.total_incremental_cash_micro_usd),
    measured_spend_count: readNum(obj.measured_spend_count),
  };
}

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

export function formatMicroUsd(microUsd: number): string {
  return `$${(microUsd / 1_000_000).toFixed(4)}`;
}

export function formatBpsPercent(bps: number | null): string {
  if (bps === null) return "—";
  return `${(bps / 100).toFixed(1)}%`;
}

const STATE_ORDER: Record<PresetState, number> = {
  active: 0,
  demoted: 1,
  disabled: 2,
  unexamined: 3,
  unknown: 4,
};

function sortPresets(presets: GradingPreset[]): GradingPreset[] {
  return [...presets].sort(
    (left, right) =>
      STATE_ORDER[left.state] - STATE_ORDER[right.state] ||
      left.cost_rank - right.cost_rank ||
      left.preset_id.localeCompare(right.preset_id),
  );
}

export function groupByTopDownTier(presets: ReadonlyArray<GradingPreset>): TopDownTierGroup[] {
  const buckets: Record<TopDownTierId, GradingPreset[]> = {
    t3: [],
    t2: [],
    t1: [],
    ungraded: [],
  };

  for (const preset of presets) {
    const grade =
      preset.routing_grade ??
      preset.locked_grade ??
      preset.calibrated_grade ??
      preset.onboarded_grade;
    if (grade === "l3") buckets.t3.push(preset);
    else if (grade === "l2") buckets.t2.push(preset);
    else if (grade === "l1") buckets.t1.push(preset);
    else buckets.ungraded.push(preset);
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

export type BadgeTone = "neutral" | "info" | "success" | "warning" | "danger" | "purple";

export function gradeTone(grade: SkillGrade | null): BadgeTone {
  switch (grade) {
    case "l3":
      return "purple";
    case "l2":
      return "info";
    default:
      return "neutral";
  }
}

export function presetStateTone(state: PresetState): BadgeTone {
  switch (state) {
    case "active":
      return "success";
    case "demoted":
      return "warning";
    case "disabled":
      return "danger";
    default:
      return "neutral";
  }
}

export function normalizeTaskReworkStepUp(value: unknown): TaskReworkStepUp | null {
  if (!isObject(value)) return null;
  const from_difficulty = normalizeSkillGrade(value.from_difficulty);
  const routed_difficulty = normalizeSkillGrade(value.routed_difficulty);
  const first_preset_id = optionalText(value.first_preset_id);
  const preset_id = optionalText(value.preset_id);
  const quality_rejections = Math.max(0, Math.trunc(optionalNumber(value.quality_rejections) ?? 0));
  const stepped_up =
    value.stepped_up === true ||
    (from_difficulty !== null && routed_difficulty !== null && from_difficulty !== routed_difficulty);
  return {
    quality_rejections,
    from_difficulty,
    routed_difficulty,
    stepped_up,
    first_preset_id,
    preset_id,
  };
}

export function taskGradingSummary(task: TaskGradingInput): TaskGradingSummary | null {
  const reworkStepUp = normalizeTaskReworkStepUp(task.rework_step_up);
  const difficulty = normalizeSkillGrade(task.difficulty) ?? reworkStepUp?.from_difficulty ?? null;
  const routedDifficulty =
    normalizeSkillGrade(task.routed_difficulty) ?? reworkStepUp?.routed_difficulty ?? difficulty;
  const presetId = optionalText(task.preset_id) ?? reworkStepUp?.preset_id ?? null;
  const firstPresetId = optionalText(task.first_preset_id) ?? reworkStepUp?.first_preset_id ?? null;
  const qualityRejections = Math.max(
    0,
    Math.trunc(optionalNumber(task.quality_rejections) ?? reworkStepUp?.quality_rejections ?? 0),
  );
  const engineLabel = optionalText(task.engine_label);
  const modelLabel = optionalText(task.model_label);
  const servedModel = optionalText(task.served_model);
  const launchEngine = optionalText(task.launch_engine);
  const launchModel = optionalText(task.launch_model);
  const executionProfile = optionalText(task.execution_profile);
  const rawTierRole = normalizeTierRole(task.tier_role);

  // `mission_tasks.difficulty` defaults to 2 ('l2') and `rework_step_up` is
  // `null` for historical or unrouted default rows. Suppress badges for pure
  // default unrouted rows (`preset_id == null && first_preset_id == null &&
  // quality_rejections == 0 && difficulty == 'l2' && routed_difficulty == 'l2'`)
  // so legacy tasks do not show synthetic `l2 · mainline` pills everywhere.
  const isPlainDefaultUnrouted =
    presetId === null &&
    firstPresetId === null &&
    qualityRejections === 0 &&
    difficulty === "l2" &&
    (routedDifficulty === null || routedDifficulty === "l2") &&
    reworkStepUp === null &&
    executionProfile === null &&
    engineLabel === null &&
    modelLabel === null &&
    servedModel === null;
  if (isPlainDefaultUnrouted) {
    return null;
  }

  const tierRole = rawTierRole ?? tierRoleForGrade(routedDifficulty ?? difficulty);
  if (
    difficulty === null &&
    routedDifficulty === null &&
    presetId === null &&
    firstPresetId === null &&
    tierRole === null &&
    engineLabel === null &&
    modelLabel === null &&
    servedModel === null &&
    executionProfile === null &&
    qualityRejections === 0 &&
    reworkStepUp === null
  ) {
    return null;
  }

  const steppedUp =
    reworkStepUp?.stepped_up === true ||
    (difficulty !== null && routedDifficulty !== null && difficulty !== routedDifficulty);
  const rerouted = firstPresetId !== null && presetId !== null && firstPresetId !== presetId;
  return {
    difficulty,
    routedDifficulty,
    steppedUp,
    tierRole,
    presetId,
    firstPresetId,
    rerouted,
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
