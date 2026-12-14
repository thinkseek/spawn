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
  type TaskReworkStepUp,
  type TierRole,
} from "./grading.ts";
import {
  normalizeActivity,
  normalizeTaskLivenessState,
  type TaskActivity,
  type TaskLivenessState,
} from "./taskActivity.ts";
import { normalizeTaskRecovery, type TaskRecoveryView } from "./taskRecovery.ts";
import { normalizeTaskSync, type TaskSyncAssessment } from "./taskCheckpoints.ts";
import { normalizeHolds, type SourceHold } from "./attention.ts";
import {
  isRecord as isObject,
  readList as list,
  readOptionalText as optionalText,
  readOptionalNumber as optionalNumber,
} from "./wire.ts";

export type { SourceHold } from "./attention.ts";
export type {
  BadgeTone,
  SkillGrade,
  TaskGradingInput,
  TaskReworkStepUp,
  TierRole,
} from "./grading.ts";
export type { TaskLivenessState } from "./taskActivity.ts";
export type { TaskRecoveryView } from "./taskRecovery.ts";

export interface TaskGradingView {
  difficulty: SkillGrade | null;
  routedDifficulty: SkillGrade | null;
  difficultyLabel: "L1" | "L2" | "L3" | null;
  routedDifficultyLabel: "L1" | "L2" | "L3" | null;
  initialDifficultyTone: BadgeTone;
  difficultyTone: BadgeTone;
  difficultyBadge: string | null;
  compactDifficultyBadge: string | null;
  stepUpLabel: string | null;
  steppedUp: boolean;
  tierRole: TierRole | null;
  presetId: string | null;
  firstPresetId: string | null;
  rerouted: boolean;
  presetTrajectory: string | null;
  presetBadge: string | null;
  engineLabel: string | null;
  modelLabel: string | null;
  engineModelLabel: string | null;
  presetLabel: string | null;
  modelDrift: boolean;
  executionProfile: string | null;
  qualityRejections: number;
  hasReworkHistory: boolean;
  reworkBadge: string | null;
  compactReworkBadge: string | null;
  reworkNote: string | null;
  difficultyTitle: string;
  presetTitle: string;
  reworkTitle: string;
  tooltipLine: string;
  reworkStepUp: TaskReworkStepUp | null;
}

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

export interface LastGate {
  verdict: string;
  reason: string | null;
  metric: string | null;
  candidate: string | null;
  at_ms: number | null;
}

export interface TaskParked {
  pushed: string;
  scenarios: string[];
}

export interface TaskRemoteJob {
  job: string;
  state: string;
  attempts: number;
  max_attempts: number | null;
  node: string | null;
  enqueued_at_ms: number | null;
  leased_at_ms: number | null;
  lease_expires_ms: number | null;
  grace_until_ms: number | null;
  queue_deadline_ms: number | null;
  finished_at_ms: number | null;
  timeout_ms: number | null;
}

export interface TaskRemote {
  agent: TaskRemoteJob | null;
  gate: TaskRemoteJob | null;
}

export interface TaskStage {
  stage: string;
  verdict: string | null;
  at_ms: number | null;
  took_ms: number | null;
}

export interface Budget {
  minutes: number | null;
  tool_calls: number | null;
}

export type ResidentState = "proposed" | "approved" | "retired" | "unknown";

export interface MissionTask extends Labels, TaskGradingInput {
  id: number | null;
  kind: string | null;
  agent_id: string | null;
  session_id: string | null;
  brief: string | null;
  state: TaskState;
  raw_state: string | null;
  revisions: number;
  review_note: string | null;
  report: string | null;
  brief_bytes?: number | null;
  review_note_bytes?: number | null;
  report_bytes?: number | null;
  candidate: string | null;
  objective: number | null;
  metric: string | null;
  last_gate: LastGate | null;
  activity: TaskActivity | null;
  stages: TaskStage[];
  model: string | null;
  held_by: number | null;
  parked?: TaskParked | null;
  remote?: TaskRemote | null;
  created_by: string | null;
  created_at_ms: number | null;
  updated_at_ms: number | null;
  last_event_at_ms?: number | null;
  silence_ms?: number | null;
  liveness_state?: TaskLivenessState | null;
  recovery?: TaskRecoveryView | null;
  sync?: TaskSyncAssessment | null;
}

export interface MissionHalt {
  event: number;
  at_ms: number | null;
  gone: string[] | null;
}

export interface MissionPause {
  at_ms: number | null;
  event_id: number;
  reason: string | null;
}

export interface Mission {
  id: number | null;
  text: string | null;
  mission_name: string | null;
  origin: string | null;
  sources: string[];
  state: string | null;
  summary: string | null;
  gate: string | null;
  accept: string | null;
  budget: Budget | null;
  baseline: string | null;
  halted: string | null;
  halt: MissionHalt | null;
  paused: MissionPause | null;
  objectives: { backlog: string | null; resident: string | null } | null;
  hold: number | null;
  created_at_ms: number | null;
  updated_at_ms: number | null;
  tasks: MissionTask[];
}

export interface Resident extends Labels {
  name: string | null;
  agent_id: string | null;
  session_id: string | null;
  charter: string | null;
  state: ResidentState;
  raw_state: string | null;
  proposed_by: string | null;
  approved_by: string | null;
  created_at_ms: number | null;
  updated_at_ms: number | null;
}

export interface Missions {
  generated_at_ms?: number | null;
  missions: Mission[];
  residents: Resident[];
  holds: SourceHold[];
}

export interface TaskTexts {
  id: number | null;
  brief: string | null;
  report: string | null;
  review_note: string | null;
  updated_at_ms: number | null;
}

export interface StageStep {
  label: string;
  tone: "forward" | "back" | "closed";
}

export interface TaskReviewCommand {
  label: string;
  command: string;
}

const optionalNonNegativeInt = (value: unknown): number | null => {
  const raw = optionalNumber(value);
  return raw === null ? null : Math.max(0, Math.trunc(raw));
};

const taskState = (value: unknown): TaskState => {
  if (typeof value !== "string") return "unknown";
  const key = value.toLowerCase();
  return (TASK_STATES as readonly string[]).includes(key) ? (key as TaskState) : "unknown";
};

const residentState = (value: unknown): ResidentState => {
  if (typeof value !== "string") return "unknown";
  const key = value.toLowerCase();
  return key === "proposed" || key === "approved" || key === "retired" ? key : "unknown";
};

const normalizeLastGate = (value: unknown): LastGate | null =>
  isObject(value)
    ? {
        verdict: optionalText(value.verdict) ?? "unknown",
        reason: optionalText(value.reason),
        metric: optionalText(value.metric),
        candidate: optionalText(value.candidate),
        at_ms: optionalNumber(value.at_ms),
      }
    : null;

const normalizeParked = (value: unknown): TaskParked | null => {
  if (!isObject(value)) return null;
  const pushed = optionalText(value.pushed);
  if (pushed === null) return null;
  return {
    pushed,
    scenarios: list(value.scenarios).filter((n): n is string => typeof n === "string"),
  };
};

const normalizeRemoteJob = (value: unknown): TaskRemoteJob | null => {
  if (!isObject(value)) return null;
  const job = optionalText(value.job);
  const state = optionalText(value.state);
  if (job === null || state === null) return null;
  return {
    job,
    state,
    attempts: Math.max(0, Math.trunc(optionalNumber(value.attempts) ?? 0)),
    max_attempts: optionalNumber(value.max_attempts),
    node: optionalText(value.node),
    enqueued_at_ms: optionalNumber(value.enqueued_at_ms),
    leased_at_ms: optionalNumber(value.leased_at_ms),
    lease_expires_ms: optionalNumber(value.lease_expires_ms),
    grace_until_ms: optionalNumber(value.grace_until_ms),
    queue_deadline_ms: optionalNumber(value.queue_deadline_ms),
    finished_at_ms: optionalNumber(value.finished_at_ms),
    timeout_ms: optionalNumber(value.timeout_ms),
  };
};

const normalizeRemote = (value: unknown): TaskRemote | null => {
  if (!isObject(value)) return null;
  const agent = normalizeRemoteJob(value.agent);
  const gate = normalizeRemoteJob(value.gate);
  return agent === null && gate === null ? null : { agent, gate };
};

const normalizeStage = (value: unknown): TaskStage | null => {
  if (!isObject(value)) return null;
  const stage = optionalText(value.stage);
  return stage === null
    ? null
    : {
        stage,
        verdict: optionalText(value.verdict),
        at_ms: optionalNumber(value.at_ms),
        took_ms: optionalNumber(value.took_ms),
      };
};

function normalizeTask(value: unknown): MissionTask | null {
  if (!isObject(value)) return null;
  return {
    ...labels(value),
    id: optionalNumber(value.id),
    kind: optionalText(value.kind),
    agent_id: optionalText(value.agent_id),
    session_id: optionalText(value.session_id),
    brief: optionalText(value.brief),
    state: taskState(value.state),
    raw_state: optionalText(value.state),
    revisions: Math.max(0, optionalNumber(value.revisions) ?? 0),
    review_note: optionalText(value.review_note),
    report: optionalText(value.report),
    brief_bytes: optionalNumber(value.brief_bytes),
    review_note_bytes: optionalNumber(value.review_note_bytes),
    report_bytes: optionalNumber(value.report_bytes),
    candidate: optionalText(value.candidate),
    objective: optionalNumber(value.objective),
    metric: optionalText(value.metric),
    last_gate: normalizeLastGate(value.last_gate),
    activity: normalizeActivity(value.activity),
    stages: list(value.stages)
      .map(normalizeStage)
      .filter((s): s is TaskStage => s !== null),
    model: optionalText(value.model),
    difficulty: normalizeSkillGrade(value.difficulty),
    routed_difficulty: normalizeSkillGrade(value.routed_difficulty),
    preset_id: optionalText(value.preset_id),
    first_preset_id: optionalText(value.first_preset_id),
    tier_role: normalizeTierRole(value.tier_role),
    quality_rejections: optionalNonNegativeInt(value.quality_rejections),
    engine_label: optionalText(value.engine_label),
    model_label: optionalText(value.model_label),
    served_model: optionalText(value.served_model),
    launch_engine: optionalText(value.launch_engine),
    launch_model: optionalText(value.launch_model),
    execution_profile: optionalText(value.execution_profile),
    rework_step_up: normalizeTaskReworkStepUp(value.rework_step_up),
    held_by: optionalNumber(value.held_by),
    parked: normalizeParked(value.parked),
    remote: normalizeRemote(value.remote),
    created_by: optionalText(value.created_by),
    created_at_ms: optionalNumber(value.created_at_ms),
    updated_at_ms: optionalNumber(value.updated_at_ms),
    last_event_at_ms: optionalNumber(value.last_event_at_ms),
    silence_ms: optionalNumber(value.silence_ms),
    liveness_state: normalizeTaskLivenessState(value.liveness_state),
    recovery: normalizeTaskRecovery(value.recovery),
    sync: normalizeTaskSync(value.sync),
  };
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

export function normalizePause(value: unknown): MissionPause | null {
  if (!isObject(value)) return null;
  const event_id = optionalNumber(value.event_id);
  return event_id === null
    ? null
    : { at_ms: optionalNumber(value.at_ms), event_id, reason: optionalText(value.reason) };
}

function normalizeMission(value: unknown): Mission | null {
  if (!isObject(value)) return null;
  const halted = optionalText(value.halted);
  return {
    id: optionalNumber(value.id),
    text: optionalText(value.text),
    mission_name: labels(value).mission_name,
    origin: optionalText(value.origin),
    sources: list(value.sources)
      .map(optionalText)
      .filter((s): s is string => s !== null),
    state: optionalText(value.state),
    summary: optionalText(value.summary),
    gate: optionalText(value.gate),
    accept: optionalText(value.accept),
    budget: isObject(value.budget)
      ? {
          minutes: optionalNumber(value.budget.minutes),
          tool_calls: optionalNumber(value.budget.tool_calls),
        }
      : null,
    baseline: optionalText(value.baseline),
    halted,
    halt: halted === null ? null : normalizeHalt(value.halt),
    paused: normalizePause(value.paused),
    objectives: isObject(value.objectives)
      ? {
          backlog: optionalText(value.objectives.backlog),
          resident: optionalText(value.objectives.resident),
        }
      : null,
    hold: optionalNumber(value.hold),
    created_at_ms: optionalNumber(value.created_at_ms),
    updated_at_ms: optionalNumber(value.updated_at_ms),
    tasks: list(value.tasks)
      .map(normalizeTask)
      .filter((t): t is MissionTask => t !== null)
      .sort((a, b) => (a.created_at_ms ?? 0) - (b.created_at_ms ?? 0) || (a.id ?? 0) - (b.id ?? 0)),
  };
}

const normalizeResident = (value: unknown): Resident | null =>
  isObject(value)
    ? {
        ...labels(value),
        name: optionalText(value.name),
        agent_id: optionalText(value.agent_id),
        session_id: optionalText(value.session_id),
        charter: optionalText(value.charter),
        state: residentState(value.state),
        raw_state: optionalText(value.state),
        proposed_by: optionalText(value.proposed_by),
        approved_by: optionalText(value.approved_by),
        created_at_ms: optionalNumber(value.created_at_ms),
        updated_at_ms: optionalNumber(value.updated_at_ms),
      }
    : null;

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
    missions: list(raw.missions)
      .map(normalizeMission)
      .filter((m): m is Mission => m !== null)
      .sort((a, b) => (b.created_at_ms ?? 0) - (a.created_at_ms ?? 0) || (b.id ?? 0) - (a.id ?? 0)),
    residents: list(raw.residents)
      .map(normalizeResident)
      .filter((r): r is Resident => r !== null)
      .sort(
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

export function normalizeTaskTexts(value: unknown): TaskTexts {
  const raw = isObject(value) ? value : {};
  return {
    id: optionalNumber(raw.id),
    brief: optionalText(raw.brief),
    report: optionalText(raw.report),
    review_note: optionalText(raw.review_note),
    updated_at_ms: optionalNumber(raw.updated_at_ms),
  };
}

export async function fetchTaskTexts(task: number, signal: AbortSignal): Promise<TaskTexts> {
  const { readApi } = await import("./api.ts");
  return readApi(`/api/tasks/${task}`, signal, normalizeTaskTexts);
}

export function stageStep(stage: TaskStage): StageStep {
  switch (stage.stage) {
    case "reviewed":
      return stage.verdict === "accepted"
        ? { label: "accepted", tone: "forward" }
        : { label: "sent back", tone: "back" };
    case "gated":
      if (stage.verdict === "accepted") return { label: "landing", tone: "forward" };
      if (stage.verdict === "host_fault")
        return { label: "gate host fault (the host's, not the work's)", tone: "forward" };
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

export function formatTaskGrading(task: TaskGradingInput): TaskGradingView | null {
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

export function taskReviewCommands(
  taskId: number | null | undefined,
  locale: "zh" | "en" = "en",
): TaskReviewCommand[] {
  if (typeof taskId !== "number" || !Number.isSafeInteger(taskId) || taskId <= 0) return [];
  const id = String(taskId);
  const zh = locale === "zh";
  return [
    {
      label: zh ? "领先 main 的提交" : "Commits ahead of main",
      command: `spawn task commits ${id}`,
    },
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

export function isReviewable(task: Pick<MissionTask, "state" | "candidate">): boolean {
  if (task.state === "landed" || task.state === "cancelled" || task.state === "unknown")
    return false;
  return task.candidate !== null || UNDER_REVIEW.includes(task.state);
}
