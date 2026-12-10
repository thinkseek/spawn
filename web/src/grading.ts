import {
  isRecord as isObject,
  readOptionalText as optionalText,
  readOptionalNumber as optionalNumber,
} from "./wire.ts";
import { emptySystemFriction, normalizeSystemFriction } from "./scorecardFormat.ts";
import type { SystemFriction } from "./scorecardFormat.ts";
// Read model for `/api/grading`: normalizes the grading catalog and groups
// presets by the top-down 3-tier model stack (`T3 top-decision`, `T2 mainline`,
// `T1 mechanical-offload`), degrading gracefully when fields are absent.
// Pure module with no DOM or fetch imports so `node --test` runs it directly.

export type SkillGrade = "l1" | "l2" | "l3";
export type PresetState = "unexamined" | "active" | "demoted" | "disabled" | "unknown";
export type TierRole = "top-decision" | "mainline" | "mechanical-offload";
export type TopDownTierId = "t3" | "t2" | "t1" | "ungraded";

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
  return { presets, profiles, systemFriction };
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
