// Read model for `/api/fleet`, `/api/sessions/<id>/judgements`, `/commands`, and `/pane`.
import type { SessionState } from "./api";
import { peekApi, readApi } from "./api";
import { normalizeAgentStatus, type AgentStatus } from "./agentStatus.ts";
import { labels, type Labels } from "./label.ts";
import type { CommandMessage, MessageActed } from "./messages.ts";
import { normalizeNodeList, type NodeRow } from "./nodes";
import {
  normalizeBackups,
  normalizeGateRoom,
  normalizeMemory,
  normalizeStorage,
  normalizeWorkspaceBackend,
  type Backups,
  type GateRoom,
  type Memory,
  type Storage,
} from "./resources";
import { normalizePane, type RsiPane } from "./rsi";
import {
  isRecord as isObject,
  readObject as object,
  readList as list,
  readText as text,
  readOptionalText as optionalText,
  readNumber as number,
  readOptionalNumber as optionalNumber,
} from "./wire.ts";

export const FLEET_STATES = ["WORKING", "WAITING", "BLOCKED", "COMPLETED", "UNKNOWN"] as const;
export type FleetState = (typeof FLEET_STATES)[number];
export type Role = "supervisor" | "worker" | "rsi";
export type JudgeKind = "rules" | "jev" | "other";
export type Probabilities = Record<FleetState, number>;
export type DeliveredTask = { id: number; may_reassign: boolean };

export interface Evidence {
  screen_tail: string | null;
  task: string | null;
  facts: Array<[string, string]>;
}
export interface Judgement {
  state: FleetState;
  confidence: number | null;
  judge: string;
  reason: string | null;
  based_on_seq: number | null;
  ambiguity: string | null;
  rules_state: FleetState | null;
  probabilities: Probabilities | null;
  needs_human: number | null;
  stuck: number | null;
  latency_ms: number | null;
  attention: boolean | null;
  attention_reason: string | null;
  evidence: Evidence | null;
  fingerprint: string | null;
}

export interface BackgroundJob {
  id: string;
  kind: string;
  started_at_ms: number | null;
  age_ms: number | null;
}
export interface Activity {
  current_tool: string | null;
  current_tool_summary: string | null;
  jobs: BackgroundJob[];
  last_event_name: string | null;
  last_event_at_ms: number | null;
  turn_open: boolean | null;
  turn_at_ms: number | null;
  event_count: number | null;
  tool_calls: number | null;
  executions: number | null;
}

export interface RemoteWork {
  job_id: string | null;
  state: "leased" | "queued" | string;
  node: string | null;
  node_id: string | null;
  engine: string | null;
  model: string | null;
  mission_id: number | null;
  task_id: number | null;
  mission_name: string | null;
  task_title: string | null;
  task_state: string | null;
  task_kind: string | null;
  resident_name: string | null;
  leased_at_ms: number | null;
  enqueued_at_ms: number | null;
  lease_expires_ms: number | null;
  queue_deadline_ms: number | null;
  since_ms: number | null;
}

export interface FleetAgent extends Labels {
  session_id: string;
  agent_id: string;
  role: Role;
  role_rank: number;
  engine: string | null;
  live: boolean;
  execution_id: string | null;
  started_at_ms: number | null;
  ended_at_ms: number | null;
  state: FleetState;
  state_since_ms: number | null;
  attention: boolean;
  judged_at_ms: number | null;
  task: string | null;
  activity: Activity;
  judgement: Judgement | null;
  status: AgentStatus | null;
  delivered_task: DeliveredTask | null;
  watched: boolean;
  remote: RemoteWork | null;
}

export const LADDER_STEPS = ["rules", "model", "dispatcher", "supervisor", "human"] as const;
export type LadderStep = (typeof LADDER_STEPS)[number];

export interface DiskPlace {
  label: string;
  path: string;
  free_bytes: number | null;
  warn_bytes: number;
  floor_bytes: number;
}
export interface FleetHealth {
  generated_at_ms: number | null;
  agents_total: number;
  live: number;
  by_state: Record<FleetState, number>;
  last_hour: {
    judgements: number;
    by_judge: Record<string, number>;
    judge_unavailable: number;
    model_latency_p50_ms: number | null;
    disagreements: number;
    tool_calls: number;
    failures: number;
  };
  ladder_24h: Record<LadderStep | "liveness", number>;
  ladder_extra: Array<[string, number]>;
  agent_hours_24h: number | null;
  human_per_agent_hour: number | null;
  disk: DiskPlace[];
  memory: Memory | null;
  gate_room: GateRoom[] | null;
  storage: Storage | null;
  backups: Backups | null;
  workspace_backend: string | null;
}

export interface Fleet {
  generated_at_ms?: number | null;
  agents: FleetAgent[];
  health: FleetHealth;
  nodes: NodeRow[];
}
export interface JudgementRecord {
  session_seq: number | null;
  recorded_at_ms: number | null;
  observation: Judgement;
}
export interface CommandRecord {
  command_id: number | null;
  principal: string;
  action: string;
  text: string | null;
  state: string | null;
  succeeded: boolean | null;
  error: string | null;
  created_at_ms: number | null;
  finished_at_ms: number | null;
  waiting: boolean;
  message: CommandMessage | null;
}

const optionalBool = (v: unknown): boolean | null => (typeof v === "boolean" ? v : null);
const ROLE_RANK: Record<Role, number> = { supervisor: 0, worker: 1, rsi: 2 };
const role = (v: unknown): Role => (v === "supervisor" || v === "rsi" ? v : "worker");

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
  if (value === null || value === undefined) return null;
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

export function normalizeJudgement(value: unknown): Judgement | null {
  if (!isObject(value)) return null;
  return {
    state: fleetState(value.state),
    confidence: optionalNumber(value.confidence),
    judge: text(value.judge, "unknown"),
    reason: optionalText(value.reason),
    based_on_seq: optionalNumber(value.based_on_seq),
    ambiguity: optionalText(value.ambiguity),
    rules_state: optionalState(value.rules_state),
    probabilities: probabilities(value.probabilities),
    needs_human: optionalNumber(value.needs_human),
    stuck: optionalNumber(value.stuck),
    latency_ms: optionalNumber(value.latency_ms),
    attention: optionalBool(value.attention),
    attention_reason: optionalText(value.attention_reason),
    evidence: evidence(value.evidence),
    fingerprint: optionalText(value.fingerprint),
  };
}

const normalizeJobs = (value: unknown): BackgroundJob[] =>
  Array.isArray(value)
    ? value.flatMap((entry) => {
        const raw = object(entry);
        const id = optionalText(raw.id);
        return id
          ? [
              {
                id,
                kind: text(raw.kind) || "job",
                started_at_ms: optionalNumber(raw.started_at_ms),
                age_ms: optionalNumber(raw.age_ms),
              },
            ]
          : [];
      })
    : [];

const normalizeRemoteWork = (value: unknown): RemoteWork | null =>
  isObject(value)
    ? {
        job_id: optionalText(value.job_id),
        state: optionalText(value.state) ?? "leased",
        node: optionalText(value.node),
        node_id: optionalText(value.node_id),
        engine: optionalText(value.engine),
        model: optionalText(value.model),
        mission_id: optionalNumber(value.mission_id),
        task_id: optionalNumber(value.task_id),
        mission_name: optionalText(value.mission_name),
        task_title: optionalText(value.task_title),
        task_state: optionalText(value.task_state),
        task_kind: optionalText(value.task_kind),
        resident_name: optionalText(value.resident_name),
        leased_at_ms: optionalNumber(value.leased_at_ms),
        enqueued_at_ms: optionalNumber(value.enqueued_at_ms),
        lease_expires_ms: optionalNumber(value.lease_expires_ms),
        queue_deadline_ms: optionalNumber(value.queue_deadline_ms),
        since_ms: optionalNumber(value.since_ms),
      }
    : null;

const normalizeDeliveredTask = (value: unknown): DeliveredTask | null => {
  const raw = object(value);
  const id = optionalNumber(raw.id);
  return id === null ? null : { id, may_reassign: raw.may_reassign === true };
};

function normalizeAgent(value: unknown): FleetAgent | null {
  const raw = object(value);
  const sessionId = text(raw.session_id);
  if (!sessionId) return null;
  const activity = object(raw.activity);
  const agentRole = role(raw.role);
  const judgement = normalizeJudgement(raw.judgement);
  return {
    ...labels(raw),
    session_id: sessionId,
    agent_id: text(raw.agent_id),
    role: agentRole,
    role_rank: number(raw.role_rank, ROLE_RANK[agentRole]),
    engine: optionalText(raw.engine),
    live: raw.live === true,
    execution_id: optionalText(raw.execution_id),
    started_at_ms: optionalNumber(raw.started_at_ms),
    ended_at_ms: optionalNumber(raw.ended_at_ms),
    state: fleetState(raw.state ?? judgement?.state),
    state_since_ms: optionalNumber(raw.state_since_ms),
    attention: false,
    judged_at_ms: optionalNumber(raw.judged_at_ms),
    task: optionalText(raw.task),
    activity: {
      current_tool: optionalText(activity.current_tool),
      current_tool_summary: optionalText(activity.current_tool_summary),
      jobs: normalizeJobs(activity.jobs),
      last_event_name: optionalText(activity.last_event_name),
      last_event_at_ms: optionalNumber(activity.last_event_at_ms),
      turn_open: optionalBool(activity.turn_open),
      turn_at_ms: optionalNumber(activity.turn_at_ms),
      event_count: optionalNumber(activity.event_count),
      tool_calls: optionalNumber(activity.tool_calls),
      executions: optionalNumber(activity.executions),
    },
    judgement,
    status: normalizeAgentStatus(raw.status),
    delivered_task: normalizeDeliveredTask(raw.delivered_task),
    watched: raw.live === true && raw.watched === true,
    remote: normalizeRemoteWork(raw.remote),
  };
}

function normalizeHealth(value: unknown, agents: FleetAgent[]): FleetHealth {
  const health = object(value);
  const byStateRaw = object(health.by_state);
  const hasByState = Object.keys(byStateRaw).length > 0;
  const derived = Object.fromEntries(FLEET_STATES.map((s) => [s, 0])) as Record<FleetState, number>;
  for (const agent of agents) derived[agent.state] += 1;
  const byState = Object.fromEntries(
    FLEET_STATES.map((s) => [
      s,
      hasByState ? number(byStateRaw[s] ?? byStateRaw[s.toLowerCase()]) : derived[s],
    ]),
  ) as Record<FleetState, number>;

  const lastHour = object(health.last_hour);
  const byJudge: Record<string, number> = {};
  for (const [j, c] of Object.entries(object(lastHour.by_judge))) {
    const n = optionalNumber(c);
    if (n !== null) byJudge[j] = n;
  }

  const ladderRaw = object(health.ladder_24h);
  const known = new Set<string>([...LADDER_STEPS, "liveness"]);
  const ladder = Object.fromEntries(
    [...LADDER_STEPS, "liveness"].map((s) => [s, number(ladderRaw[s])]),
  ) as Record<LadderStep | "liveness", number>;
  const ladderExtra = Object.entries(ladderRaw)
    .filter(([k, c]) => !known.has(k) && optionalNumber(c) !== null)
    .map(([k, c]) => [k, number(c)] as [string, number]);

  return {
    generated_at_ms: optionalNumber(health.generated_at_ms),
    agents_total: number(health.agents_total, agents.length),
    live: number(health.live, agents.filter((a) => a.live).length),
    by_state: byState,
    last_hour: {
      judgements: number(lastHour.judgements),
      by_judge: byJudge,
      judge_unavailable: number(lastHour.judge_unavailable),
      model_latency_p50_ms: optionalNumber(lastHour.model_latency_p50_ms),
      disagreements: number(lastHour.disagreements),
      tool_calls: number(lastHour.tool_calls),
      failures: number(lastHour.failures),
    },
    ladder_24h: ladder,
    ladder_extra: ladderExtra,
    agent_hours_24h: optionalNumber(health.agent_hours_24h),
    human_per_agent_hour: optionalNumber(health.human_per_agent_hour),
    disk: list(health.disk).map((raw) => {
      const p = object(raw);
      return {
        label: text(p.label),
        path: text(p.path),
        free_bytes: optionalNumber(p.free_bytes),
        warn_bytes: number(p.warn_bytes),
        floor_bytes: number(p.floor_bytes),
      };
    }),
    memory: normalizeMemory(health.memory),
    gate_room: normalizeGateRoom(health.gate_room),
    storage: normalizeStorage(health.storage),
    backups: normalizeBackups(health.backups),
    workspace_backend: normalizeWorkspaceBackend(
      health.workspace_backend ?? object(health.storage).workspace_backend,
    ),
  };
}

export function normalizeFleet(value: unknown): Fleet {
  const raw = object(value);
  const agents = list(raw.agents)
    .map(normalizeAgent)
    .filter((a): a is FleetAgent => a !== null)
    .sort(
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

export function normalizeJudgements(value: unknown): JudgementRecord[] {
  return list(value).flatMap((entry) => {
    const raw = object(entry);
    const observation = normalizeJudgement(raw.observation);
    return observation
      ? [
          {
            session_seq: optionalNumber(raw.session_seq),
            recorded_at_ms: optionalNumber(raw.recorded_at_ms),
            observation,
          },
        ]
      : [];
  });
}

const normalizeActed = (v: unknown): MessageActed | null =>
  isObject(v) && typeof v.outcome === "string"
    ? { outcome: v.outcome, why: typeof v.why === "string" ? v.why : null }
    : null;

const normalizeMessage = (v: unknown): CommandMessage | null =>
  isObject(v)
    ? {
        state: text(v.state, "recorded"),
        typed_at_ms: optionalNumber(v.typed_at_ms),
        taken_at_ms: optionalNumber(v.taken_at_ms),
        answered_at_ms: optionalNumber(v.answered_at_ms),
        taken: optionalNumber(v.taken) ?? 0,
        not_taken: v.not_taken === true,
        acted: normalizeActed(v.acted),
        acted_at_ms: optionalNumber(v.acted_at_ms),
      }
    : null;

export function normalizeCommands(value: unknown): CommandRecord[] {
  return list(value).map((entry) => {
    const raw = object(entry);
    return {
      command_id: optionalNumber(raw.command_id),
      principal: text(raw.principal, "unknown"),
      action: text(raw.action, "unknown"),
      text: optionalText(raw.text),
      state: optionalText(raw.state),
      succeeded: optionalBool(raw.succeeded),
      error: optionalText(raw.error),
      created_at_ms: optionalNumber(raw.created_at_ms),
      finished_at_ms: optionalNumber(raw.finished_at_ms),
      waiting: raw.waiting === true,
      message: normalizeMessage(raw.message),
    };
  });
}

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

const AMBIGUITY_TEXT: Record<string, string> = {
  turn_stopped_idle: "turn ended and the agent went idle",
  quiet_live: "engine alive but quiet",
  engine_error: "engine reported an error",
  exited_on_its_own: "engine exited on its own",
  lost: "engine lost without an exit report",
};

const AMBIGUITY_QUESTION: Record<string, string> = {
  turn_stopped_idle: "Is it waiting for input, blocked, or done?",
  quiet_live: "Still working, waiting, or stuck?",
  engine_error: "Will it recover, or is it waiting or blocked?",
  exited_on_its_own: "Did it finish, or fail and block?",
  lost: "Unknown, blocked, or actually done?",
};

const REASON_TEXT: Record<string, string> = {
  JUDGE_UNAVAILABLE:
    "No judge answered (Jev unreachable or not configured), showing the rules' guess",
  WAITING_FOR_USER_INPUT: "Waiting for user input",
  WAITING_FOR_BACKGROUND_JOB:
    "Working on its own background job: its turn ended while a job it started still runs, and the engine wakes it when the job reports",
};

export const allowedStates = (ambiguity: string | null): FleetState[] | null =>
  ambiguity ? (ALLOWED_BY_AMBIGUITY[ambiguity] ?? null) : null;

const humanize = (code: string): string => {
  const words = code.replace(/[_-]+/g, " ").trim().toLowerCase();
  return words.charAt(0).toUpperCase() + words.slice(1);
};

export function ambiguityText(ambiguity: string | null): string | null {
  if (!ambiguity) return null;
  const known = AMBIGUITY_TEXT[ambiguity];
  return known ? known.charAt(0).toUpperCase() + known.slice(1) : humanize(ambiguity);
}

export const ambiguityQuestion = (ambiguity: string | null): string | null =>
  ambiguity ? (AMBIGUITY_QUESTION[ambiguity] ?? null) : null;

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
  reason ? (REASON_TEXT[reason] ?? humanize(reason)) : null;
export const ROLE_LABEL: Record<Role, string> = {
  supervisor: "Supervisor",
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
    ? (FLEET_STATE_ZH[state] ?? state)
    : state.charAt(0) + state.slice(1).toLowerCase();

export const percent = (value: number | null | undefined): string =>
  value == null || !Number.isFinite(value) ? "—" : `${Math.round(value * 100)}%`;
