// Read model for `/api/fleet`, `/api/sessions/<id>/judgements`, `/commands`, and `/pane`.
import { peekApi, readApi, type SessionState } from "./api";
import { normalizeAgentStatus } from "./agentStatus.ts";
import { labels } from "./label.ts";
import type { CommandMessage, MessageActed } from "./messages.ts";
import { normalizeNodeList } from "./nodes";
import {
  normalizeBackups,
  normalizeGateRoom,
  normalizeMemory,
  normalizeStorage,
  normalizeWorkspaceBackend,
} from "./resources";
import { normalizePane, type RsiPane } from "./rsi";
import {
  isRecord as isObject,
  readList as list,
  readMapped,
  readNumber as number,
  readNumRecord,
  readObject as object,
  readOptionalNumber as optionalNumber,
  readOptionalText as optionalText,
  readText as text,
  wList,
  wMapList,
  wObj,
  wOptObj,
  wStr,
} from "./wire.ts";

export const LADDER_STEPS = ["rules", "model", "dispatcher", "supervisor", "human"] as const;
export type LadderStep = (typeof LADDER_STEPS)[number];

export const FLEET_STATES = ["WORKING", "WAITING", "BLOCKED", "COMPLETED", "UNKNOWN"] as const;
export type FleetState = (typeof FLEET_STATES)[number];
export type Role = "supervisor" | "node_guardian" | "worker" | "rsi";
export type JudgeKind = "rules" | "jev" | "other";
export type Probabilities = Record<FleetState, number>;
export type DeliveredTask = { id: number; may_reassign: boolean };

export interface Evidence {
  screen_tail: string | null;
  task: string | null;
  facts: Array<[string, string]>;
}

const ROLE_RANK: Record<Role, number> = { supervisor: 0, node_guardian: 1, worker: 2, rsi: 3 };
const roleOf = (v: unknown): Role =>
  v === "supervisor" || v === "node_guardian" || v === "rsi" ? v : "worker";

export function fleetState(value: unknown): FleetState {
  if (typeof value !== "string") return "UNKNOWN";
  const key = value.toUpperCase();
  return (FLEET_STATES as readonly string[]).includes(key) ? (key as FleetState) : "UNKNOWN";
}

const optionalState = (v: unknown): FleetState | null =>
  typeof v === "string" && v ? fleetState(v) : null;
export const sessionState = (state: FleetState): SessionState =>
  state.toLowerCase() as SessionState;
export const judgeKind = (judge: string | null | undefined): JudgeKind => {
  const key = (judge ?? "").toLowerCase();
  return key === "rules" || key === "jev" ? key : "other";
};

function probabilities(value: unknown): Probabilities | null {
  if (!isObject(value)) return null;
  const out = {} as Probabilities;
  let any = false;
  for (const state of FLEET_STATES) {
    const raw = optionalNumber(value[state] ?? value[state.toLowerCase()]);
    out[state] = raw ?? 0;
    if (raw !== null) any = true;
  }
  return any ? out : null;
}

const EVIDENCE_HIDDEN = new Set([
  "screen_tail",
  "screen",
  "task",
  "agent_id",
  "session_id",
  "engine",
  "ambiguity",
]);

function factValue(value: unknown): string | null {
  if (value == null) return null;
  if (typeof value === "string") return value === "" ? null : value;
  if (typeof value === "number") return Number.isFinite(value) ? String(value) : null;
  if (typeof value === "boolean") return value ? "yes" : "no";
  try {
    return JSON.stringify(value);
  } catch {
    return null;
  }
}

function evidence(value: unknown): Evidence | null {
  if (!isObject(value)) return null;
  const facts: Array<[string, string]> = [];
  for (const [k, raw] of Object.entries(value)) {
    if (EVIDENCE_HIDDEN.has(k)) continue;
    const shown = factValue(raw);
    if (shown !== null) facts.push([k, shown]);
  }
  return {
    screen_tail: optionalText(value.screen_tail) ?? optionalText(value.screen),
    task: optionalText(value.task),
    facts,
  };
}

export const normalizeJudgement = wOptObj({
  state: fleetState,
  confidence: "n?",
  judge: wStr("unknown"),
  reason: "s?",
  based_on_seq: "n?",
  ambiguity: "s?",
  rules_state: optionalState,
  probabilities,
  needs_human: "n?",
  latency_ms: "n?",
  attention: "b?",
  attention_reason: "s?",
  evidence,
  fingerprint: "s?",
});
export type Judgement = NonNullable<ReturnType<typeof normalizeJudgement>>;

const readJob = wObj({
  id: "s",
  kind: (v) => text(v) || "job",
  started_at_ms: "n?",
  age_ms: "n?",
});
const normalizeJob = (v: unknown) => (optionalText(object(v).id) ? readJob(v) : null);
export type BackgroundJob = NonNullable<ReturnType<typeof normalizeJob>>;

const readActivity = wObj({
  current_tool: "s?",
  current_tool_summary: "s?",
  jobs: wMapList(normalizeJob),
  last_event_name: "s?",
  last_event_at_ms: "n?",
  turn_open: "b?",
  turn_at_ms: "n?",
  event_count: "n?",
  tool_calls: "n?",
  executions: "n?",
});
export type Activity = ReturnType<typeof readActivity>;

const normalizeRemoteWork = wOptObj({
  job_id: "s?",
  state: (v): "leased" | "queued" | string => optionalText(v) ?? "leased",
  node: "s?",
  node_id: "s?",
  engine: "s?",
  model: "s?",
  mission_id: "n?",
  task_id: "n?",
  mission_name: "s?",
  task_title: "s?",
  task_state: "s?",
  task_kind: "s?",
  resident_name: "s?",
  leased_at_ms: "n?",
  enqueued_at_ms: "n?",
  lease_expires_ms: "n?",
  queue_deadline_ms: "n?",
  since_ms: "n?",
});

const normalizeDeliveredTask = (value: unknown): DeliveredTask | null => {
  const raw = object(value);
  const id = optionalNumber(raw.id);
  return id === null ? null : { id, may_reassign: raw.may_reassign === true };
};

const normalizeScreenPreview = (value: unknown): string[] | null => {
  if (!Array.isArray(value)) return null;
  const lines = value.filter((line): line is string => typeof line === "string" && line.trim() !== "");
  return lines.length > 0 ? lines : null;
};

const readAgentFields = wObj({
  agent_id: "s",
  engine: "s?",
  node: "s?",
  terminal: "s?",
  current_activity: "s?",
  screen_preview: normalizeScreenPreview,
  live: "b",
  execution_id: "s?",
  started_at_ms: "n?",
  ended_at_ms: "n?",
  state_since_ms: "n?",
  judged_at_ms: "n?",
  task: "s?",
  activity: readActivity,
  status: normalizeAgentStatus,
  delivered_task: normalizeDeliveredTask,
  remote: normalizeRemoteWork,
});

function normalizeAgent(value: unknown) {
  const raw = object(value);
  const session_id = text(raw.session_id);
  if (!session_id) return null;
  const role = roleOf(raw.role);
  const judgement = normalizeJudgement(raw.judgement);
  return {
    ...labels(raw),
    ...readAgentFields(raw),
    session_id,
    role,
    role_rank: number(raw.role_rank, ROLE_RANK[role]),
    state: fleetState(raw.state ?? judgement?.state),
    attention: false,
    judgement,
    watched: raw.live === true && raw.watched === true,
  };
}
export type FleetAgent = NonNullable<ReturnType<typeof normalizeAgent>>;

const readDiskPlace = wObj({
  label: "s",
  path: "s",
  free_bytes: "n?",
  warn_bytes: "n",
  floor_bytes: "n",
});

const readLastHour = wObj({
  judgements: "n",
  by_judge: "rec<n>",
  judge_unavailable: "n",
  model_latency_p50_ms: "n?",
  disagreements: "n",
  tool_calls: "n",
  failures: "n",
});

function normalizeHealth(value: unknown, agents: FleetAgent[]) {
  const health = object(value);
  const byStateRaw = object(health.by_state);
  const hasByState = Object.keys(byStateRaw).length > 0;
  const derived = Object.fromEntries(FLEET_STATES.map((s) => [s, 0])) as Record<FleetState, number>;
  for (const agent of agents) derived[agent.state] += 1;
  const by_state = Object.fromEntries(
    FLEET_STATES.map((s) => [
      s,
      hasByState ? number(byStateRaw[s] ?? byStateRaw[s.toLowerCase()]) : derived[s],
    ]),
  ) as Record<FleetState, number>;

  const ladderRaw = object(health.ladder_24h);
  const known = new Set<string>([...LADDER_STEPS, "liveness"]);
  const ladder_24h = Object.fromEntries(
    [...LADDER_STEPS, "liveness"].map((s) => [s, number(ladderRaw[s])]),
  ) as Record<LadderStep | "liveness", number>;
  const ladder_extra = Object.entries(readNumRecord(ladderRaw)).filter(([k]) => !known.has(k));

  return {
    generated_at_ms: optionalNumber(health.generated_at_ms),
    agents_total: number(health.agents_total, agents.length),
    live: number(health.live, agents.filter((a) => a.live).length),
    by_state,
    last_hour: readLastHour(health.last_hour),
    ladder_24h,
    ladder_extra,
    agent_hours_24h: optionalNumber(health.agent_hours_24h),
    human_per_agent_hour: optionalNumber(health.human_per_agent_hour),
    disk: list(health.disk).map(readDiskPlace),
    memory: normalizeMemory(health.memory),
    gate_room: normalizeGateRoom(health.gate_room),
    storage: normalizeStorage(health.storage),
    backups: normalizeBackups(health.backups),
    workspace_backend: normalizeWorkspaceBackend(
      health.workspace_backend ?? object(health.storage).workspace_backend,
    ),
  };
}
export type FleetHealth = ReturnType<typeof normalizeHealth>;

export function normalizeFleet(value: unknown) {
  const raw = object(value);
  const agents = readMapped(raw.agents, normalizeAgent).sort(
    (a, b) =>
      a.role_rank - b.role_rank ||
      a.agent_id.localeCompare(b.agent_id) ||
      a.session_id.localeCompare(b.session_id),
  );
  const health = normalizeHealth(raw.health, agents);
  return {
    generated_at_ms: optionalNumber(raw.generated_at_ms) ?? health.generated_at_ms,
    agents,
    health,
    nodes: normalizeNodeList(raw.nodes ?? object(raw.health).nodes),
  };
}
export type Fleet = Omit<ReturnType<typeof normalizeFleet>, "generated_at_ms"> & {
  generated_at_ms?: number | null;
};

export interface JudgementRecord {
  session_seq: number | null;
  recorded_at_ms: number | null;
  observation: Judgement;
}

export function normalizeJudgements(value: unknown): JudgementRecord[] {
  return readMapped(value, (entry) => {
    const raw = object(entry);
    const observation = normalizeJudgement(raw.observation);
    return observation
      ? {
          session_seq: optionalNumber(raw.session_seq),
          recorded_at_ms: optionalNumber(raw.recorded_at_ms),
          observation,
        }
      : null;
  });
}

const normalizeActed = (v: unknown): MessageActed | null =>
  isObject(v) && typeof v.outcome === "string"
    ? { outcome: v.outcome, why: typeof v.why === "string" ? v.why : null }
    : null;

const normalizeMessage: (v: unknown) => CommandMessage | null = wOptObj({
  state: wStr("recorded"),
  typed_at_ms: "n?",
  taken_at_ms: "n?",
  answered_at_ms: "n?",
  taken: "n",
  not_taken: "b",
  acted: normalizeActed,
  acted_at_ms: "n?",
});

const readCommand = wObj({
  command_id: "n?",
  principal: wStr("unknown"),
  action: wStr("unknown"),
  text: "s?",
  state: "s?",
  succeeded: "b?",
  error: "s?",
  created_at_ms: "n?",
  finished_at_ms: "n?",
  waiting: "b",
  message: normalizeMessage,
});
export type CommandRecord = ReturnType<typeof readCommand>;
export const normalizeCommands = wList(readCommand);

const sessionPath = (id: string) => encodeURIComponent(id);
export const fetchFleet = (signal: AbortSignal): Promise<Fleet> =>
  readApi("/api/fleet", signal, normalizeFleet);
export const peekFleet = (): Fleet | null => peekApi("/api/fleet", normalizeFleet);
export const fetchJudgements = (
  sessionId: string,
  signal: AbortSignal,
  limit = 60,
): Promise<JudgementRecord[]> =>
  readApi(
    `/api/sessions/${sessionPath(sessionId)}/judgements?limit=${limit}`,
    signal,
    normalizeJudgements,
  );
export const fetchCommands = (
  sessionId: string,
  signal: AbortSignal,
  limit = 40,
): Promise<CommandRecord[]> =>
  readApi(
    `/api/sessions/${sessionPath(sessionId)}/commands?limit=${limit}`,
    signal,
    normalizeCommands,
  );
export const fetchAgentPane = (sessionId: string, signal: AbortSignal): Promise<RsiPane> =>
  readApi(`/api/sessions/${sessionPath(sessionId)}/pane`, signal, normalizePane);

export const ALLOWED_BY_AMBIGUITY: Record<string, FleetState[]> = {
  turn_stopped_idle: ["WAITING", "BLOCKED", "COMPLETED"],
  quiet_live: ["WORKING", "WAITING", "BLOCKED"],
  engine_error: ["WORKING", "WAITING", "BLOCKED"],
  exited_on_its_own: ["COMPLETED", "BLOCKED"],
  lost: ["UNKNOWN", "BLOCKED", "COMPLETED"],
};

const AMBIGUITY_COPY: Record<string, [string, string]> = {
  turn_stopped_idle: ["turn ended and the agent went idle", "Is it waiting for input, blocked, or done?"],
  quiet_live: ["engine alive but quiet", "Still working, waiting, or blocked?"],
  engine_error: ["engine reported an error", "Will it recover, or is it waiting or blocked?"],
  exited_on_its_own: ["engine exited on its own", "Did it finish, or fail and block?"],
  lost: ["engine lost without an exit report", "Unknown, blocked, or actually done?"],
};

const REASON_TEXT: Record<string, string> = {
  JUDGE_UNAVAILABLE:
    "No judge answered (Jev unreachable or not configured), showing the rules' guess",
  WAITING_FOR_USER_INPUT: "Waiting for user input",
  WAITING_FOR_BACKGROUND_JOB:
    "Working on its own background job: its turn ended while a job it started still runs, and the engine wakes it when the job reports",
};

export const allowedStates = (ambiguity: string | null): FleetState[] | null =>
  ambiguity && Object.hasOwn(ALLOWED_BY_AMBIGUITY, ambiguity) ? ALLOWED_BY_AMBIGUITY[ambiguity] : null;

const humanize = (code: string): string => {
  const words = code.replace(/[_-]+/g, " ").trim().toLowerCase();
  return words.charAt(0).toUpperCase() + words.slice(1);
};

export function ambiguityText(ambiguity: string | null): string | null {
  if (!ambiguity) return null;
  const known = Object.hasOwn(AMBIGUITY_COPY, ambiguity) ? AMBIGUITY_COPY[ambiguity][0] : undefined;
  return known ? known.charAt(0).toUpperCase() + known.slice(1) : humanize(ambiguity);
}

export const ambiguityQuestion = (ambiguity: string | null): string | null =>
  ambiguity && Object.hasOwn(AMBIGUITY_COPY, ambiguity) ? AMBIGUITY_COPY[ambiguity][1] : null;

export const onOwnJob = (agent: FleetAgent): boolean =>
  agent.live && agent.judgement?.reason === "WAITING_FOR_BACKGROUND_JOB";

export function jobAge(job: BackgroundJob, now = Date.now()): string {
  const ms = job.age_ms ?? (job.started_at_ms === null ? null : now - job.started_at_ms);
  if (ms === null || !Number.isFinite(ms)) return "—";
  const minutes = Math.floor(Math.max(0, ms) / 60_000);
  if (minutes < 1) return `${Math.floor(Math.max(0, ms) / 1_000)}s`;
  if (minutes < 60) return `${minutes}m`;
  return `${Math.floor(minutes / 60)}h ${String(minutes % 60).padStart(2, "0")}m`;
}

export function jobsText(jobs: BackgroundJob[]): string | null {
  const [oldest, ...rest] = jobs;
  if (!oldest) return null;
  return `${oldest.kind} ${oldest.id} · ${jobAge(oldest)}${rest.length > 0 ? ` (+${rest.length} more)` : ""}`;
}

export const reasonText = (reason: string | null): string | null =>
  reason ? (Object.hasOwn(REASON_TEXT, reason) ? REASON_TEXT[reason] : humanize(reason)) : null;

export const ROLE_LABEL: Record<Role, string> = {
  supervisor: "Supervisor",
  node_guardian: "Guardian",
  worker: "Worker",
  rsi: "RSI",
};
const FLEET_STATE_ZH: Record<string, string> = {
  WORKING: "工作中",
  WAITING: "等待",
  BLOCKED: "受阻",
  COMPLETED: "已完成",
  UNKNOWN: "未知",
};
export const stateLabelUpper = (state: FleetState, locale: "zh" | "en" = "en"): string =>
  locale === "zh"
    ? (Object.hasOwn(FLEET_STATE_ZH, state) ? FLEET_STATE_ZH[state] : state)
    : state.charAt(0) + state.slice(1).toLowerCase();

export const percent = (value: number | null | undefined): string =>
  value == null || !Number.isFinite(value) ? "—" : `${Math.round(value * 100)}%`;
