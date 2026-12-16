import { peekApi, readApi } from "./api";
import { normalizeAdtContract } from "./objectiveAdt.ts";
import { labels, type Labels } from "./label.ts";
import { isCut } from "./validated";
import {
  isRecord as isObject,
  readList as list,
  readNumber as number,
  readObject as object,
  readOptionalText as optionalText,
  readText as text,
  wEnum,
  wObj,
  wOptObj,
  wStr,
} from "./wire.ts";

export type Direction = "lower" | "higher";
export const HALT_LIMIT = 3;
const SETTLED = new Set(["landed", "cancelled"]);
export const isSettled = (state: string): boolean => SETTLED.has(state);

const normalizeGate = wObj({
  verdict: wStr("unknown"),
  reason: "s?",
  metric: "s?",
  candidate: "s?",
  at_ms: "n",
});
export type GateVerdict = ReturnType<typeof normalizeGate>;

const readTaskFields = wObj({
  id: "n",
  kind: "s?",
  agent_id: "s?",
  session_id: "s?",
  state: wStr("unknown"),
  revisions: "n+",
  objective: "n?",
  candidate: "s?",
  base: "s?",
  metric: "s?",
  scenario: "s?",
  brief: "s?",
  review_note: "s?",
  brief_bytes: "n?",
  review_note_bytes: "n?",
  created_by: "s?",
  created_at_ms: "n",
  delivered_at_ms: "n?",
  updated_at_ms: "n",
});

type TaskOptKeys = "brief_bytes" | "review_note_bytes";
type RsiTaskBase = Omit<ReturnType<typeof readTaskFields>, TaskOptKeys> &
  Partial<Pick<ReturnType<typeof readTaskFields>, TaskOptKeys>> & { gates: GateVerdict[] };
export type RsiTask = Labels & RsiTaskBase;

function normalizeTask(value: unknown): RsiTask {
  const r = object(value);
  return {
    ...labels(r),
    ...readTaskFields(r),
    gates: list(r.gates)
      .map(normalizeGate)
      .sort((a, b) => a.at_ms - b.at_ms),
  };
}

const readLanding = wObj({ task: "n", at_ms: "n", metric: "s?", baseline: "n?", candidate: "n?" });

const readSolvedOnBase = wOptObj({ event: "n", task: "n?", base: "s?", at_ms: "n?" });

const readObjectiveFields = wObj({
  id: "n",
  prompt: "s",
  prompt_bytes: "n?",
  recurring: "b",
  metric: "s?",
  unit: "s",
  direction: wEnum(["lower", "higher"] as const, "lower"),
  target: "n?",
  status: wEnum(["open", "solved", "met", "owner"] as const, "open"),
  current: "n?",
  solved_on_base: readSolvedOnBase,
  adt_contract: normalizeAdtContract,
});

function normalizeObjective(value: unknown) {
  const r = object(value);
  const fields = readObjectiveFields(r);
  return {
    ...fields,
    title: text(r.title, `Objective ${fields.id}`),
    tasks: list(r.tasks).filter((t): t is number => typeof t === "number"),
    landings: list(r.landings)
      .map(readLanding)
      .sort((a, b) => a.at_ms - b.at_ms || a.task - b.task),
  };
}
export type RsiObjective = Omit<ReturnType<typeof normalizeObjective>, "prompt_bytes"> & {
  prompt_bytes?: number | null;
};

const readResidentFields = wObj({
  name: wStr("resident"),
  agent_id: "s?",
  session_id: "s?",
  state: "s?",
});
const normalizeResident = (v: unknown) =>
  isObject(v) ? { ...labels(v), ...readResidentFields(v) } : null;

const readMissionFields = wObj({
  id: "n",
  text: "s?",
  state: "s?",
  sources: "s[]!",
  gate: "s?",
  accept: "s?",
  budget: wOptObj({ minutes: "n?", tool_calls: "n?" }),
  baseline: "s?",
  halted: "s?",
  scenario_floor: "n",
  gate_rejections: "n",
  gate_aborts: "n",
  backlog: "s?",
  backlog_error: "s?",
  resident: normalizeResident,
  next_objective: "n?",
});

function normalizeMission(value: unknown) {
  const r = object(value);
  return {
    ...readMissionFields(r),
    mission_name: labels(r).mission_name,
    objectives: list(r.objectives)
      .map(normalizeObjective)
      .sort((a, b) => a.id - b.id),
    tasks: list(r.tasks)
      .map(normalizeTask)
      .sort((a, b) => b.id - a.id),
  };
}
export type RsiMission = ReturnType<typeof normalizeMission>;

export function normalizeDashboard(value: unknown) {
  const r = object(value);
  return {
    generated_at_ms: number(r.generated_at_ms, Date.now()),
    halt_after: number(r.halt_after, HALT_LIMIT) || HALT_LIMIT,
    missions: list(r.missions)
      .map(normalizeMission)
      .sort((a, b) => a.id - b.id),
  };
}
export type RsiDashboard = ReturnType<typeof normalizeDashboard>;

export function normalizeTaskDetail(value: unknown) {
  const r = object(value);
  return {
    ...normalizeTask(r),
    mission_id: typeof r.mission_id === "number" && Number.isFinite(r.mission_id) ? r.mission_id : null,
    brief: optionalText(r.brief),
    report: optionalText(r.report),
    gate_log: optionalText(r.gate_log),
    gates: list(r.gates)
      .map((e) => ({ ...normalizeGate(e), log: optionalText(object(e).log) }))
      .sort((a, b) => a.at_ms - b.at_ms),
  };
}
export type RsiTaskDetail = ReturnType<typeof normalizeTaskDetail>;

export const normalizePane = wObj({
  live: "b",
  terminal: "s?",
  session_id: "s?",
  captured_at_ms: "n",
  text: "s",
  source: wEnum(["pty", "observed"] as const, "pty"),
});
export type RsiPane = Omit<ReturnType<typeof normalizePane>, "source"> & {
  source?: "pty" | "observed";
};

export interface MetricPoint {
  task: number;
  at_ms: number;
  baseline: number | null;
  candidate: number | null;
}

export const solvedOnBaseNote = (objective: RsiObjective): string | null => {
  const rec = objective.solved_on_base;
  return rec
    ? `solved on the base at ${rec.base ? rec.base.slice(0, 7) : "the base"}${rec.task === null ? "" : `, task #${rec.task}`}`
    : null;
};

export const openTask = (mission: RsiMission): RsiTask | null =>
  mission.tasks.find((t) => !isSettled(t.state)) ?? null;

export function focusObjective(mission: RsiMission): RsiObjective | null {
  const id = openTask(mission)?.objective ?? mission.next_objective;
  return (
    mission.objectives.find((o) => o.id === id) ??
    mission.objectives[mission.objectives.length - 1] ??
    null
  );
}

export const metricPoints = (objective: RsiObjective | null): MetricPoint[] =>
  objective
    ? objective.landings.map(({ task, at_ms, baseline, candidate }) => ({
        task,
        at_ms,
        baseline,
        candidate,
      }))
    : [];

export const fetchDashboard = (signal: AbortSignal): Promise<RsiDashboard> =>
  readApi("/api/objectives", signal, normalizeDashboard);
export const peekDashboard = (): RsiDashboard | null =>
  peekApi("/api/objectives", normalizeDashboard);

export const promptTitle = (objective: Pick<RsiObjective, "prompt" | "prompt_bytes">): string =>
  isCut(objective.prompt, objective.prompt_bytes ?? null)
    ? `${objective.prompt}…`
    : objective.prompt;

export const normalizeWholePrompt = wObj({ prompt: "s", prompt_bytes: "n?" });
export type WholePrompt = ReturnType<typeof normalizeWholePrompt>;

export const fetchWholePrompt = (
  mission: number,
  objective: number,
  signal: AbortSignal,
): Promise<WholePrompt> =>
  readApi(`/api/objectives/${mission}/${objective}`, signal, normalizeWholePrompt);

export function ratchet(all: MetricPoint[]) {
  const points = all.filter((p) => p.candidate !== null || p.baseline !== null);
  if (points.length === 0) return { points, start: null as number | null, steps: [] as number[], best: null as number | null };
  const start = points[0].baseline ?? points[0].candidate ?? 0;
  const steps: number[] = [start];
  for (const p of points) steps.push(p.candidate ?? steps[steps.length - 1]);
  return { points, start, steps, best: steps[steps.length - 1] };
}

export const percentChange = (start: number | null, value: number | null): number | null =>
  start === null || value === null || start === 0 ? null : ((value - start) / Math.abs(start)) * 100;

export function formatPercent(change: number | null): string {
  if (change === null || !Number.isFinite(change)) return "—";
  if (Math.abs(change) < 0.05) return "0%";
  return `${change > 0 ? "+" : "−"}${Math.abs(change).toFixed(1)}%`;
}
