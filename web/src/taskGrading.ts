import { isRecord, readNonNegInt as readNum, readOptionalText as optionalText } from "./wire.ts";

export type SkillGrade = "l1" | "l2" | "l3";
export type TierRole = "top-decision" | "mainline" | "mechanical-offload";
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
  grade === "l3" ? "top-decision" : grade === "l2" ? "mainline" : grade === "l1" ? "mechanical-offload" : null;
export const gradeTone = (grade: SkillGrade | null): BadgeTone =>
  grade === "l3" ? "purple" : grade === "l2" ? "info" : "neutral";

export function normalizeTaskReworkStepUp(value: unknown) {
  if (!isRecord(value)) return null;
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
