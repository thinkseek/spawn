import { peekApi, readApi } from "./api";
import { normalizeAdtContract, type ObjectiveAdtContract } from "./features.ts";
import { labels, type Labels } from "./label.ts";
import { isCut } from "./validated";
import {
  isRecord as isObject,
  readList as list,
  readNumber as number,
  readObject as object,
  readOptionalNumber as optionalNumber,
  readOptionalText as optionalText,
  readText as text,
} from "./wire.ts";

export type Direction = "lower" | "higher";
export type ObjectiveStatus = "open" | "solved" | "met" | "owner";

export interface GateVerdict {
  verdict: string;
  reason: string | null;
  metric: string | null;
  candidate: string | null;
  at_ms: number;
}

export interface RsiTask extends Labels {
  id: number;
  kind: string | null;
  agent_id: string | null;
  session_id: string | null;
  state: string;
  revisions: number;
  objective: number | null;
  candidate: string | null;
  base: string | null;
  metric: string | null;
  scenario: string | null;
  brief: string | null;
  review_note: string | null;
  brief_bytes?: number | null;
  review_note_bytes?: number | null;
  created_by: string | null;
  created_at_ms: number;
  delivered_at_ms: number | null;
  updated_at_ms: number;
  gates: GateVerdict[];
}

export interface RsiLanding {
  task: number;
  at_ms: number;
  metric: string | null;
  baseline: number | null;
  candidate: number | null;
}
export interface RsiSolvedOnBase {
  event: number;
  task: number | null;
  base: string | null;
  at_ms: number | null;
}

export interface RsiObjective {
  id: number;
  title: string;
  prompt: string;
  prompt_bytes?: number | null;
  recurring: boolean;
  metric: string | null;
  unit: string;
  direction: Direction;
  target: number | null;
  status: ObjectiveStatus;
  current: number | null;
  tasks: number[];
  landings: RsiLanding[];
  solved_on_base: RsiSolvedOnBase | null;
  adt_contract: ObjectiveAdtContract | null;
}

export interface RsiResident extends Labels {
  name: string;
  agent_id: string | null;
  session_id: string | null;
  state: string | null;
}

export interface RsiMission {
  id: number;
  text: string | null;
  mission_name: string | null;
  state: string | null;
  sources: string[];
  gate: string | null;
  accept: string | null;
  budget: { minutes: number | null; tool_calls: number | null } | null;
  baseline: string | null;
  halted: string | null;
  scenario_floor: number;
  gate_rejections: number;
  gate_aborts: number;
  backlog: string | null;
  backlog_error: string | null;
  resident: RsiResident | null;
  next_objective: number | null;
  objectives: RsiObjective[];
  tasks: RsiTask[];
}

export interface RsiDashboard {
  generated_at_ms: number;
  halt_after: number;
  missions: RsiMission[];
}
export interface RsiTaskDetail extends RsiTask {
  mission_id: number | null;
  report: string | null;
  gate_log: string | null;
  gates: (GateVerdict & { log: string | null })[];
}
export interface RsiPane {
  live: boolean;
  terminal: string | null;
  session_id: string | null;
  captured_at_ms: number;
  text: string;
  source?: "pty" | "observed";
}
export interface MetricPoint {
  task: number;
  at_ms: number;
  baseline: number | null;
  candidate: number | null;
}
export interface WholePrompt {
  prompt: string;
  prompt_bytes: number | null;
}

export const HALT_LIMIT = 3;
const SETTLED = new Set(["landed", "cancelled"]);
export const isSettled = (state: string): boolean => SETTLED.has(state);

function normalizeGate(value: unknown): GateVerdict {
  const r = object(value);
  return {
    verdict: text(r.verdict, "unknown"),
    reason: optionalText(r.reason),
    metric: optionalText(r.metric),
    candidate: optionalText(r.candidate),
    at_ms: number(r.at_ms),
  };
}

function normalizeTask(value: unknown): RsiTask {
  const r = object(value);
  return {
    ...labels(r),
    id: number(r.id),
    kind: optionalText(r.kind),
    agent_id: optionalText(r.agent_id),
    session_id: optionalText(r.session_id),
    state: text(r.state, "unknown"),
    revisions: Math.max(0, number(r.revisions)),
    objective: optionalNumber(r.objective),
    candidate: optionalText(r.candidate),
    base: optionalText(r.base),
    metric: optionalText(r.metric),
    scenario: optionalText(r.scenario),
    brief: optionalText(r.brief),
    review_note: optionalText(r.review_note),
    brief_bytes: optionalNumber(r.brief_bytes),
    review_note_bytes: optionalNumber(r.review_note_bytes),
    created_by: optionalText(r.created_by),
    created_at_ms: number(r.created_at_ms),
    delivered_at_ms: optionalNumber(r.delivered_at_ms),
    updated_at_ms: number(r.updated_at_ms),
    gates: list(r.gates)
      .map(normalizeGate)
      .sort((a, b) => a.at_ms - b.at_ms),
  };
}

export function solvedOnBaseNote(objective: RsiObjective): string | null {
  const rec = objective.solved_on_base;
  if (!rec) return null;
  return `solved on the base at ${rec.base ? rec.base.slice(0, 7) : "the base"}${rec.task === null ? "" : `, task #${rec.task}`}`;
}

function normalizeObjective(value: unknown): RsiObjective {
  const r = object(value);
  const id = number(r.id);
  const s = r.solved_on_base;
  return {
    id,
    title: text(r.title, `Objective ${id}`),
    prompt: text(r.prompt),
    prompt_bytes: optionalNumber(r.prompt_bytes),
    recurring: r.recurring === true,
    metric: optionalText(r.metric),
    unit: text(r.unit),
    direction: r.direction === "higher" ? "higher" : "lower",
    target: optionalNumber(r.target),
    status: r.status === "solved" || r.status === "met" || r.status === "owner" ? r.status : "open",
    current: optionalNumber(r.current),
    tasks: list(r.tasks).filter((t): t is number => typeof t === "number"),
    landings: list(r.landings)
      .map((v) => {
        const o = object(v);
        return {
          task: number(o.task),
          at_ms: number(o.at_ms),
          metric: optionalText(o.metric),
          baseline: optionalNumber(o.baseline),
          candidate: optionalNumber(o.candidate),
        };
      })
      .sort((a, b) => a.at_ms - b.at_ms || a.task - b.task),
    solved_on_base: isObject(s)
      ? {
          event: number(s.event),
          task: optionalNumber(s.task),
          base: optionalText(s.base),
          at_ms: optionalNumber(s.at_ms),
        }
      : null,
    adt_contract: normalizeAdtContract(r.adt_contract),
  };
}

function normalizeMission(value: unknown): RsiMission {
  const r = object(value);
  const res = r.resident,
    bud = r.budget;
  return {
    id: number(r.id),
    text: optionalText(r.text),
    mission_name: labels(r).mission_name,
    state: optionalText(r.state),
    sources: list(r.sources).filter((s): s is string => typeof s === "string"),
    gate: optionalText(r.gate),
    accept: optionalText(r.accept),
    budget: isObject(bud)
      ? { minutes: optionalNumber(bud.minutes), tool_calls: optionalNumber(bud.tool_calls) }
      : null,
    baseline: optionalText(r.baseline),
    halted: optionalText(r.halted),
    scenario_floor: number(r.scenario_floor),
    gate_rejections: number(r.gate_rejections),
    gate_aborts: number(r.gate_aborts),
    backlog: optionalText(r.backlog),
    backlog_error: optionalText(r.backlog_error),
    resident: isObject(res)
      ? {
          ...labels(res),
          name: text(res.name, "resident"),
          agent_id: optionalText(res.agent_id),
          session_id: optionalText(res.session_id),
          state: optionalText(res.state),
        }
      : null,
    next_objective: optionalNumber(r.next_objective),
    objectives: list(r.objectives)
      .map(normalizeObjective)
      .sort((a, b) => a.id - b.id),
    tasks: list(r.tasks)
      .map(normalizeTask)
      .sort((a, b) => b.id - a.id),
  };
}

export function normalizeDashboard(value: unknown): RsiDashboard {
  const r = object(value);
  return {
    generated_at_ms: number(r.generated_at_ms, Date.now()),
    halt_after: number(r.halt_after, HALT_LIMIT) || HALT_LIMIT,
    missions: list(r.missions)
      .map(normalizeMission)
      .sort((a, b) => a.id - b.id),
  };
}

export function normalizeTaskDetail(value: unknown): RsiTaskDetail {
  const r = object(value);
  return {
    ...normalizeTask(r),
    mission_id: optionalNumber(r.mission_id),
    brief: optionalText(r.brief),
    report: optionalText(r.report),
    gate_log: optionalText(r.gate_log),
    gates: list(r.gates)
      .map((e) => ({ ...normalizeGate(e), log: optionalText(object(e).log) }))
      .sort((a, b) => a.at_ms - b.at_ms),
  };
}

export function normalizePane(value: unknown): RsiPane {
  const r = object(value);
  return {
    live: r.live === true,
    terminal: optionalText(r.terminal),
    session_id: optionalText(r.session_id),
    captured_at_ms: number(r.captured_at_ms),
    text: text(r.text),
    source: r.source === "observed" ? "observed" : "pty",
  };
}

export function openTask(mission: RsiMission): RsiTask | null {
  return mission.tasks.find((t) => !isSettled(t.state)) ?? null;
}

export function focusObjective(mission: RsiMission): RsiObjective | null {
  const id = openTask(mission)?.objective ?? mission.next_objective;
  return (
    mission.objectives.find((o) => o.id === id) ??
    mission.objectives[mission.objectives.length - 1] ??
    null
  );
}

export function metricPoints(objective: RsiObjective | null): MetricPoint[] {
  return objective
    ? objective.landings.map(({ task, at_ms, baseline, candidate }) => ({
        task,
        at_ms,
        baseline,
        candidate,
      }))
    : [];
}

export async function fetchDashboard(signal: AbortSignal): Promise<RsiDashboard> {
  return readApi("/api/objectives", signal, normalizeDashboard);
}

export function peekDashboard(): RsiDashboard | null {
  return peekApi("/api/objectives", normalizeDashboard);
}

export function promptTitle(objective: Pick<RsiObjective, "prompt" | "prompt_bytes">): string {
  return isCut(objective.prompt, objective.prompt_bytes ?? null)
    ? `${objective.prompt}…`
    : objective.prompt;
}

export function normalizeWholePrompt(value: unknown): WholePrompt {
  const r = object(value);
  return { prompt: text(r.prompt), prompt_bytes: optionalNumber(r.prompt_bytes) };
}

export async function fetchWholePrompt(
  mission: number,
  objective: number,
  signal: AbortSignal,
): Promise<WholePrompt> {
  return readApi(`/api/objectives/${mission}/${objective}`, signal, normalizeWholePrompt);
}
