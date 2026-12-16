// Read model for `/api/missions` and `/api/tasks/<n>` (pure at module load).
import { labels, type Labels } from "./label.ts";
import {
  gradeTone,
  normalizeSkillGrade,
  normalizeTaskReworkStepUp,
  normalizeTierRole,
  taskGradingSummary,
  type BadgeTone,
  type SkillGrade,
  type TaskGradingInput,
} from "./taskGrading.ts";
import { normalizeActivity, normalizeTaskLivenessState } from "./taskActivity.ts";
import { normalizeTaskRecovery } from "./taskRecovery.ts";
import { normalizeTaskSync } from "./taskCheckpoints.ts";
import { normalizeHolds, type SourceHold } from "./attention.ts";
import {
  isRecord as isObject,
  readMapped,
  readOptionalNumber as optionalNumber,
  readOptionalText as optionalText,
  wMapList,
  wObj,
  wOptObj,
} from "./wire.ts";

export type { SourceHold } from "./attention.ts";
export type {
  BadgeTone,
  SkillGrade,
  TaskGradingInput,
  TaskReworkStepUp,
  TierRole,
} from "./taskGrading.ts";
export type { TaskLivenessState } from "./taskActivity.ts";
export type { TaskRecoveryView } from "./taskRecovery.ts";

export const TASK_STATES = [
  "assigned",
  "delivered",
  "reported",
  "revise",
  "accepted",
  "cancelled",
  "landing",
  "landed",
] as const;
export type TaskState = (typeof TASK_STATES)[number] | "unknown";
export type ResidentState = "proposed" | "approved" | "retired" | "unknown";

const taskState = (value: unknown): TaskState => {
  const key = typeof value === "string" ? value.toLowerCase() : "";
  return (TASK_STATES as readonly string[]).includes(key) ? (key as TaskState) : "unknown";
};
const residentState = (value: unknown): ResidentState => {
  const key = typeof value === "string" ? value.toLowerCase() : "";
  return key === "proposed" || key === "approved" || key === "retired" ? key : "unknown";
};

const normalizeLastGate = wOptObj({
  verdict: (v) => optionalText(v) ?? "unknown",
  reason: "s?",
  metric: "s?",
  candidate: "s?",
  at_ms: "n?",
});

const readParked = wObj({ pushed: "s", scenarios: "s[]!" });
const normalizeParked = (v: unknown) =>
  isObject(v) && optionalText(v.pushed) !== null ? readParked(v) : null;

const readRemoteJob = wObj({
  job: "s",
  state: "s",
  attempts: "i+",
  max_attempts: "n?",
  node: "s?",
  enqueued_at_ms: "n?",
  leased_at_ms: "n?",
  lease_expires_ms: "n?",
  grace_until_ms: "n?",
  queue_deadline_ms: "n?",
  finished_at_ms: "n?",
  timeout_ms: "n?",
});
const normalizeRemoteJob = (v: unknown) =>
  isObject(v) && optionalText(v.job) !== null && optionalText(v.state) !== null
    ? readRemoteJob(v)
    : null;
export type TaskRemoteJob = NonNullable<ReturnType<typeof normalizeRemoteJob>>;

const normalizeRemote = (value: unknown) => {
  if (!isObject(value)) return null;
  const agent = normalizeRemoteJob(value.agent);
  const gate = normalizeRemoteJob(value.gate);
  return agent === null && gate === null ? null : { agent, gate };
};
export type TaskRemote = NonNullable<ReturnType<typeof normalizeRemote>>;

const readStage = wObj({ stage: "s", verdict: "s?", at_ms: "n?", took_ms: "n?" });
const normalizeStage = (v: unknown) =>
  isObject(v) && optionalText(v.stage) !== null ? readStage(v) : null;
export type TaskStage = NonNullable<ReturnType<typeof normalizeStage>>;

const readBudget = wOptObj({ minutes: "n?", tool_calls: "n?" });

const readTaskFields = wObj({
  id: "n?",
  kind: "s?",
  agent_id: "s?",
  session_id: "s?",
  brief: "s?",
  state: taskState,
  revisions: (v) => Math.max(0, optionalNumber(v) ?? 0),
  review_note: "s?",
  report: "s?",
  brief_bytes: "n?",
  review_note_bytes: "n?",
  report_bytes: "n?",
  candidate: "s?",
  objective: "n?",
  metric: "s?",
  last_gate: normalizeLastGate,
  activity: normalizeActivity,
  stages: wMapList(normalizeStage),
  model: "s?",
  difficulty: normalizeSkillGrade,
  routed_difficulty: normalizeSkillGrade,
  preset_id: "s?",
  first_preset_id: "s?",
  tier_role: normalizeTierRole,
  quality_rejections: "i+?",
  engine_label: "s?",
  model_label: "s?",
  served_model: "s?",
  launch_engine: "s?",
  launch_model: "s?",
  execution_profile: "s?",
  rework_step_up: normalizeTaskReworkStepUp,
  held_by: "n?",
  parked: normalizeParked,
  remote: normalizeRemote,
  created_by: "s?",
  created_at_ms: "n?",
  updated_at_ms: "n?",
  last_event_at_ms: "n?",
  silence_ms: "n?",
  liveness_state: normalizeTaskLivenessState,
  recovery: normalizeTaskRecovery,
  sync: normalizeTaskSync,
});

type TaskOptKeys =
  | "brief_bytes"
  | "review_note_bytes"
  | "report_bytes"
  | "parked"
  | "remote"
  | "last_event_at_ms"
  | "silence_ms"
  | "liveness_state"
  | "recovery"
  | "sync";
type TaskRaw = Omit<ReturnType<typeof readTaskFields>, TaskOptKeys> &
  Partial<Pick<ReturnType<typeof readTaskFields>, TaskOptKeys>> & { raw_state: string | null };
export type MissionTask = Labels & TaskGradingInput & TaskRaw;

const normalizeTask = (value: unknown): MissionTask | null =>
  isObject(value)
    ? { ...labels(value), ...readTaskFields(value), raw_state: optionalText(value.state) }
    : null;

export interface MissionHalt {
  event: number;
  at_ms: number | null;
  gone: string[] | null;
}

export function normalizeHalt(value: unknown): MissionHalt | null {
  if (!isObject(value)) return null;
  const event = optionalNumber(value.event);
  if (event === null) return null;
  return {
    event,
    at_ms: optionalNumber(value.at_ms),
    gone: Array.isArray(value.gone)
      ? value.gone.filter((n): n is string => typeof n === "string")
      : null,
  };
}

export interface MissionPause {
  at_ms: number | null;
  event_id: number;
  reason: string | null;
}

export function normalizePause(value: unknown): MissionPause | null {
  if (!isObject(value)) return null;
  const event_id = optionalNumber(value.event_id);
  return event_id === null
    ? null
    : { at_ms: optionalNumber(value.at_ms), event_id, reason: optionalText(value.reason) };
}

const readMissionFields = wObj({
  id: "n?",
  text: "s?",
  origin: "s?",
  sources: wMapList(optionalText),
  state: "s?",
  summary: "s?",
  gate: "s?",
  accept: "s?",
  budget: readBudget,
  baseline: "s?",
  halted: "s?",
  paused: normalizePause,
  objectives: wOptObj({ backlog: "s?", resident: "s?" }),
  hold: "n?",
  created_at_ms: "n?",
  updated_at_ms: "n?",
});

function normalizeMission(value: unknown) {
  if (!isObject(value)) return null;
  const fields = readMissionFields(value);
  return {
    ...fields,
    mission_name: labels(value).mission_name,
    halt: fields.halted === null ? null : normalizeHalt(value.halt),
    tasks: readMapped(value.tasks, normalizeTask).sort(
      (a, b) => (a.created_at_ms ?? 0) - (b.created_at_ms ?? 0) || (a.id ?? 0) - (b.id ?? 0),
    ),
  };
}
export type Mission = NonNullable<ReturnType<typeof normalizeMission>>;

const readResidentFields = wObj({
  name: "s?",
  agent_id: "s?",
  session_id: "s?",
  charter: "s?",
  state: residentState,
  proposed_by: "s?",
  approved_by: "s?",
  created_at_ms: "n?",
  updated_at_ms: "n?",
});
const normalizeResident = (value: unknown) =>
  isObject(value)
    ? { ...labels(value), ...readResidentFields(value), raw_state: optionalText(value.state) }
    : null;
export type Resident = NonNullable<ReturnType<typeof normalizeResident>>;

export interface Missions {
  generated_at_ms?: number | null;
  missions: Mission[];
  residents: Resident[];
  holds: SourceHold[];
}

const RESIDENT_RANK: Record<ResidentState, number> = {
  proposed: 0,
  approved: 1,
  unknown: 2,
  retired: 3,
};

export function normalizeMissions(value: unknown): Missions {
  const raw = isObject(value) ? value : {};
  return {
    generated_at_ms: optionalNumber(raw.generated_at_ms),
    missions: readMapped(raw.missions, normalizeMission).sort(
      (a, b) => (b.created_at_ms ?? 0) - (a.created_at_ms ?? 0) || (b.id ?? 0) - (a.id ?? 0),
    ),
    residents: readMapped(raw.residents, normalizeResident).sort(
      (a, b) =>
        RESIDENT_RANK[a.state] - RESIDENT_RANK[b.state] ||
        (a.name ?? "").localeCompare(b.name ?? ""),
    ),
    holds: normalizeHolds(raw.holds),
  };
}

export async function fetchMissions(signal: AbortSignal): Promise<Missions> {
  const { readApi } = await import("./api.ts");
  return readApi("/api/missions", signal, normalizeMissions);
}

export async function fetchMissionsSummary(signal: AbortSignal): Promise<Missions> {
  const { readApi } = await import("./api.ts");
  return readApi("/api/missions?summary=1", signal, normalizeMissions);
}

export const normalizeTaskTexts = wObj({
  id: "n?",
  brief: "s?",
  report: "s?",
  review_note: "s?",
  updated_at_ms: "n?",
});
export type TaskTexts = ReturnType<typeof normalizeTaskTexts>;

export async function fetchTaskTexts(task: number, signal: AbortSignal): Promise<TaskTexts> {
  const { readApi } = await import("./api.ts");
  return readApi(`/api/tasks/${task}`, signal, normalizeTaskTexts);
}

export interface StageStep {
  label: string;
  tone: "forward" | "back" | "closed";
}
export interface TaskReviewCommand {
  label: string;
  command: string;
}

export function stageStep(stage: TaskStage): StageStep {
  switch (stage.stage) {
    case "reviewed":
      return stage.verdict === "accepted"
        ? { label: "accepted", tone: "forward" }
        : { label: "sent back", tone: "back" };
    case "gated":
      if (stage.verdict === "accepted") return { label: "landing", tone: "forward" };
      if (stage.verdict === "host_fault") {
        return { label: "gate host fault (the host's, not the work's)", tone: "forward" };
      }
      return {
        label: `gate ${stage.verdict ?? "verdict"}`,
        tone:
          stage.verdict === "rejected" ||
          stage.verdict === "conflict" ||
          stage.verdict === "incompatible"
            ? "back"
            : "forward",
      };
    case "held":
      return { label: "waits behind the owner's hold", tone: "forward" };
    case "aborted":
    case "cancelled":
      return { label: stage.stage, tone: "closed" };
    default:
      return { label: stage.stage, tone: "forward" };
  }
}

export const approveCommand = (name: string | null): string =>
  `spawn resident approve --name ${name ?? "<name>"}`;

export const formatDifficultyLabel = (
  grade: SkillGrade | null | undefined,
): "L1" | "L2" | "L3" | null =>
  grade === "l1" ? "L1" : grade === "l2" ? "L2" : grade === "l3" ? "L3" : null;

export const taskDifficultyTone = (grade: SkillGrade | null | undefined): BadgeTone =>
  gradeTone(grade ?? null);

const joinParts = (parts: Array<string | null | undefined>) =>
  parts.filter((p): p is string => Boolean(p)).join(" · ");

export function formatTaskGrading(task: TaskGradingInput) {
  const summary = taskGradingSummary(task);
  if (!summary) return null;
  const {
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
  } = summary;
  const activeDifficulty = routedDifficulty ?? difficulty;
  const difficultyLabel = formatDifficultyLabel(difficulty);
  const routedDifficultyLabel = formatDifficultyLabel(routedDifficulty);
  const initialDifficultyTone = taskDifficultyTone(difficulty ?? routedDifficulty);
  const difficultyTone: BadgeTone = steppedUp ? "warning" : taskDifficultyTone(activeDifficulty);
  const stepUpLabel =
    steppedUp && difficultyLabel && routedDifficultyLabel
      ? `${difficultyLabel} → ${routedDifficultyLabel}`
      : null;
  const difficultyBadge = stepUpLabel ?? formatDifficultyLabel(activeDifficulty);
  const compactDifficultyBadge =
    steppedUp && difficultyLabel && routedDifficultyLabel
      ? `${difficultyLabel}→${routedDifficultyLabel}`
      : formatDifficultyLabel(activeDifficulty);
  const presetTrajectory = rerouted ? `${firstPresetId} → ${presetId}` : null;
  const presetBadge = presetTrajectory ?? presetId;
  const launched = launchEngine && launchModel ? `${launchEngine}/${launchModel}` : launchEngine;
  const engineModelLabel = servedModel ?? launched;
  const presetLabel = modelLabel;
  const modelDrift =
    launchEngine !== null &&
    launchEngine !== "claude" &&
    launchModel !== null &&
    servedModel !== null &&
    servedModel !== launchModel;
  const hasReworkHistory = steppedUp || rerouted || qualityRejections > 0 || reworkStepUp !== null;
  const reworkBadge = steppedUp
    ? qualityRejections > 0
      ? `step-up · ${qualityRejections} rej`
      : "step-up"
    : rerouted
      ? qualityRejections > 0
        ? `rerouted · ${qualityRejections} rej`
        : "rerouted"
      : qualityRejections > 0
        ? `${qualityRejections} quality rej`
        : null;
  const compactReworkBadge = steppedUp
    ? qualityRejections > 0
      ? `↑${qualityRejections}`
      : "↑"
    : qualityRejections > 0
      ? `${qualityRejections}r`
      : rerouted
        ? "⇄"
        : null;
  const reworkNote = stepUpLabel
    ? `stepped up ${stepUpLabel}`
    : steppedUp
      ? "stepped up"
      : qualityRejections > 0 && routedDifficultyLabel
        ? `same tier (${routedDifficultyLabel})`
        : rerouted && routedDifficultyLabel
          ? `rerouted (${routedDifficultyLabel})`
          : null;
  const tierSuffix = tierRole ? ` · tier ${tierRole}` : "";
  const difficultyTitle = stepUpLabel
    ? `Stepped up ${stepUpLabel}${tierSuffix}`
    : difficultyBadge
      ? `Difficulty ${difficultyBadge}${tierSuffix}`
      : tierRole
        ? `Tier ${tierRole}`
        : "";
  const presetTitle = joinParts([
    rerouted ? `Rerouted ${firstPresetId} → ${presetId}` : presetId ? `Preset ${presetId}` : null,
    executionProfile ? `profile ${executionProfile}` : null,
    engineModelLabel,
    presetLabel ? `preset label ${presetLabel}` : null,
  ]);
  const reworkTitle = joinParts([
    qualityRejections > 0
      ? `${qualityRejections} quality rejection${qualityRejections === 1 ? "" : "s"}`
      : null,
    stepUpLabel ? `stepped up ${stepUpLabel}` : steppedUp ? "stepped up" : null,
    rerouted ? `rerouted ${firstPresetId} → ${presetId}` : null,
  ]);
  const tooltipLine = joinParts([
    difficultyBadge,
    tierRole,
    presetBadge,
    engineModelLabel,
    reworkBadge,
  ]);
  return {
    difficulty,
    routedDifficulty,
    difficultyLabel,
    routedDifficultyLabel,
    initialDifficultyTone,
    difficultyTone,
    difficultyBadge,
    compactDifficultyBadge,
    stepUpLabel,
    steppedUp,
    tierRole,
    presetId,
    firstPresetId,
    rerouted,
    presetTrajectory,
    presetBadge,
    engineLabel,
    modelLabel,
    engineModelLabel,
    presetLabel,
    modelDrift,
    executionProfile,
    qualityRejections,
    hasReworkHistory,
    reworkBadge,
    compactReworkBadge,
    reworkNote,
    difficultyTitle,
    presetTitle,
    reworkTitle,
    tooltipLine,
    reworkStepUp,
  };
}
export type TaskGradingView = NonNullable<ReturnType<typeof formatTaskGrading>>;

export function taskReviewCommands(
  taskId: number | null | undefined,
  locale: "zh" | "en" = "en",
): TaskReviewCommand[] {
  if (typeof taskId !== "number" || !Number.isSafeInteger(taskId) || taskId <= 0) return [];
  const id = String(taskId);
  const zh = locale === "zh";
  return [
    { label: zh ? "领先 main 的提交" : "Commits ahead of main", command: `spawn task commits ${id}` },
    { label: zh ? "差异摘要" : "Diff summary", command: `spawn task diff ${id} --stat` },
    {
      label: zh ? "合入演练（ff-only）" : "Land dry-run (ff-only)",
      command: `spawn task land ${id} --dry-run`,
    },
    {
      label: zh ? "合入演练（squash）" : "Land dry-run (squash)",
      command: `spawn task land ${id} --squash --dry-run`,
    },
  ];
}

const UNDER_REVIEW: ReadonlyArray<TaskState> = ["reported", "revise", "accepted", "landing"];
export const isReviewable = (task: Pick<MissionTask, "state" | "candidate">): boolean =>
  task.state !== "landed" &&
  task.state !== "cancelled" &&
  task.state !== "unknown" &&
  (task.candidate !== null || UNDER_REVIEW.includes(task.state));
