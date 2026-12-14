import { isRecord as isObject, readOptionalText as text } from "./wire.ts";

export interface LogEvent {
  id: number;
  agent_id: string;
  session_id: string;
  execution_id: string | null;
  source: string;
  event_name: string;
  detail: unknown;
  recorded_at_ms: number;
}

export const PLACES = [
  "supervisor",
  "gateway",
  "dispatcher",
  "bridge",
  "integrator",
  "gate",
  "log",
  "transcripts",
  "workspace",
  "sources",
  "github",
] as const;
export type Place = (typeof PLACES)[number];
export type NodeKey = Place | `agent:${string}`;
export type Tone = "trace" | "commit" | "command" | "task" | "landing";
export type Role = "supervisor" | "resident" | "worker";
export type Mode = "live" | "replay";

export type Effect =
  | { kind: "travel"; route: NodeKey[]; tone: Tone }
  | { kind: "spark"; node: NodeKey }
  | { kind: "verdict"; node: "gate"; verdict: string; accepted: boolean };

export interface StageAgent {
  key: NodeKey;
  agentId: string;
  role: Role;
  label: string;
  running: boolean;
  executionId: string | null;
  endedAtMs: number | null;
  slot: number;
}

export interface Stage {
  agents: Record<string, StageAgent>;
}
export interface LandingMission {
  objectives?: readonly { landings?: readonly { at_ms: number }[] | null }[] | null;
  tasks?: readonly { id: number }[] | null;
}

export const SUPERVISOR_AGENT = "agent_supervisor";
export const RESIDENT_PREFIX = "agent_resident_";
export const STANDING_RESIDENTS = ["rsi", "supply"] as const;
export const LINGER_MS = 12_000;
export const REPLAY_SPEEDS = [10, 30, 60] as const;
export const REPLAY_HOURS = [1, 3, 6] as const;
export const MAX_MARKS = 160;

export const agentNode = (agentId: string): NodeKey => `agent:${agentId}`;
export const roleOf = (agentId: string): Role =>
  agentId === SUPERVISOR_AGENT
    ? "supervisor"
    : agentId.startsWith(RESIDENT_PREFIX)
      ? "resident"
      : "worker";
export const agentLabel = (agentId: string): string =>
  agentId === SUPERVISOR_AGENT
    ? "supervisor"
    : agentId.startsWith(RESIDENT_PREFIX)
      ? agentId.slice(RESIDENT_PREFIX.length)
      : agentId.replace(/^agent_(worker_)?/, "");

export function controlRecord(event: LogEvent): Record<string, unknown> | null {
  return event.event_name === "control.recorded" &&
    isObject(event.detail) &&
    isObject(event.detail.record)
    ? event.detail.record
    : null;
}

const INTEGRATOR_TYPES = new Set([
  "task.gated",
  "task.landed",
  "task.aborted",
  "mission.halted",
  "source.push_refused",
]);

export function emitter(event: LogEvent): NodeKey {
  const rec = controlRecord(event);
  if (event.source !== "control" && rec === null) return agentNode(event.agent_id);
  const type = rec ? text(rec.type) : null;
  if (type === "task.assigned" || type === "task.delivered") return "dispatcher";
  if (
    (type && INTEGRATOR_TYPES.has(type)) ||
    (type === "source.moved" && rec?.request !== undefined)
  )
    return "integrator";
  return "supervisor";
}

export function effectsOf(event: LogEvent): Effect[] {
  const effects: Effect[] = [{ kind: "travel", route: [emitter(event), "log"], tone: "trace" }];
  const agent = agentNode(event.agent_id);
  switch (event.event_name) {
    case "artifact.committed":
      effects.push({ kind: "travel", route: [agent, "workspace"], tone: "commit" });
      break;
    case "command.accepted":
      effects.push({ kind: "travel", route: ["supervisor", "gateway", agent], tone: "command" });
      break;
    case "execution.started":
      effects.push({ kind: "travel", route: ["bridge", agent], tone: "command" });
      break;
    case "turn.stopped":
      effects.push({ kind: "travel", route: [agent, "transcripts"], tone: "trace" });
      break;
    case "tool.started":
    case "tool.completed":
    case "tool.failed":
      effects.push({ kind: "spark", node: agent });
      break;
    case "control.recorded": {
      const rec = controlRecord(event);
      const t = rec ? text(rec.type) : null;
      if (t === "task.assigned") {
        const a = text(rec?.agent_id);
        if (a) effects.push({ kind: "travel", route: ["dispatcher", agentNode(a)], tone: "task" });
      } else if (t === "task.gated") {
        const v = text(rec?.verdict) ?? "unknown";
        effects.push(
          { kind: "travel", route: ["integrator", "gate"], tone: "task" },
          { kind: "verdict", node: "gate", verdict: v, accepted: v === "accepted" },
        );
      } else if (t === "task.landed")
        effects.push({
          kind: "travel",
          route: ["workspace", "sources", "github"],
          tone: "landing",
        });
      break;
    }
  }
  return effects;
}

const standing = (agentId: string): StageAgent => ({
  key: agentNode(agentId),
  agentId,
  role: roleOf(agentId),
  label: agentLabel(agentId),
  running: false,
  executionId: null,
  endedAtMs: null,
  slot: -1,
});

const put = (stage: Stage, agent: StageAgent): Stage => ({
  agents: { ...stage.agents, [agent.agentId]: agent },
});

function withAgent(stage: Stage, agentId: string): Stage {
  if (stage.agents[agentId]) return stage;
  const agent = standing(agentId);
  if (agent.role === "worker") {
    const taken = new Set(Object.values(stage.agents).map((a) => a.slot));
    let slot = 0;
    while (taken.has(slot)) slot += 1;
    agent.slot = slot;
  }
  return put(stage, agent);
}

export function emptyStage(): Stage {
  const agents: Record<string, StageAgent> = {};
  for (const id of [SUPERVISOR_AGENT, ...STANDING_RESIDENTS.map((n) => RESIDENT_PREFIX + n)])
    agents[id] = standing(id);
  return { agents };
}

export function applyEvent(stage: Stage, event: LogEvent): Stage {
  if (event.source === "control" || controlRecord(event) !== null) return stage;
  const next = withAgent(stage, event.agent_id);
  const agent = next.agents[event.agent_id];
  if (event.event_name === "execution.started")
    return put(next, { ...agent, running: true, executionId: event.execution_id, endedAtMs: null });
  if (event.event_name === "execution.ended") {
    return agent.executionId === null || agent.executionId === event.execution_id
      ? put(next, { ...agent, running: false, executionId: null, endedAtMs: event.recorded_at_ms })
      : next;
  }
  if (
    !agent.running &&
    event.execution_id !== null &&
    (event.event_name.startsWith("tool.") || event.event_name === "turn.stopped")
  ) {
    return put(next, { ...agent, running: true, executionId: event.execution_id, endedAtMs: null });
  }
  if (!agent.running && agent.role === "worker") {
    return put(next, { ...agent, endedAtMs: Math.max(agent.endedAtMs ?? 0, event.recorded_at_ms) });
  }
  return next;
}

export function prune(stage: Stage, nowMs: number): Stage {
  const gone = Object.values(stage.agents).filter(
    (a) =>
      a.role === "worker" && !a.running && a.endedAtMs !== null && nowMs - a.endedAtMs > LINGER_MS,
  );
  if (gone.length === 0) return stage;
  const agents = { ...stage.agents };
  for (const a of gone) delete agents[a.agentId];
  return { agents };
}

export function stageFromFleet(
  fleet: { agent_id: string; live: boolean; execution_id: string | null }[],
): Stage {
  let stage = emptyStage();
  for (const row of fleet) {
    if (!row.live && roleOf(row.agent_id) === "worker") continue;
    stage = withAgent(stage, row.agent_id);
    if (row.live)
      stage = put(stage, {
        ...stage.agents[row.agent_id],
        running: true,
        executionId: row.execution_id,
      });
  }
  return stage;
}

export const runningCount = (stage: Stage): number =>
  Object.values(stage.agents).filter((a) => a.running).length;
export const eventsPerMinute = (events: readonly LogEvent[], nowMs: number): number =>
  events.filter((e) => e.recorded_at_ms > nowMs - 60_000 && e.recorded_at_ms <= nowMs).length;

export function startOfDay(ms: number): number {
  const day = new Date(ms);
  day.setHours(0, 0, 0, 0);
  return day.getTime();
}

export function landedToday(events: readonly LogEvent[], nowMs: number): number {
  const from = startOfDay(nowMs);
  return events.filter(
    (e) =>
      e.recorded_at_ms >= from &&
      e.recorded_at_ms <= nowMs &&
      controlRecord(e)?.type === "task.landed",
  ).length;
}

const JUDGING = new Set(["accepted", "rejected", "conflict", "incompatible"]);

export function gatePassRate(events: readonly LogEvent[], nowMs: number): number | null {
  let judged = 0,
    accepted = 0;
  for (const e of events) {
    if (e.recorded_at_ms > nowMs) continue;
    const rec = controlRecord(e);
    if (rec?.type !== "task.gated" || typeof rec.verdict !== "string" || !JUDGING.has(rec.verdict))
      continue;
    judged += 1;
    if (rec.verdict === "accepted") accepted += 1;
  }
  return judged === 0 ? null : accepted / judged;
}

export function landings(events: readonly LogEvent[], nowMs: number): Map<number, number> {
  const landed = new Map<number, number>();
  for (const e of events) {
    if (e.recorded_at_ms > nowMs) continue;
    const rec = controlRecord(e);
    if (rec?.type === "task.landed" && typeof rec.id === "number") {
      landed.set(rec.id, Math.max(landed.get(rec.id) ?? 0, e.recorded_at_ms));
    }
  }
  return landed;
}

export function missionLastLanding(
  mission: LandingMission,
  seen: ReadonlyMap<number, number>,
  atMs: number,
): number | null {
  let last: number | null = null;
  const consider = (at: number | undefined) => {
    if (typeof at === "number" && Number.isFinite(at) && at <= atMs && (last === null || at > last))
      last = at;
  };
  for (const o of mission.objectives ?? []) for (const l of o.landings ?? []) consider(l.at_ms);
  for (const t of mission.tasks ?? []) consider(seen.get(t.id));
  return last;
}

export function admitMarks<T extends { tone: Tone }>(
  marks: readonly T[],
  added: readonly T[],
): T[] {
  const room = MAX_MARKS - marks.length;
  if (added.length <= room) return [...marks, ...added];
  const kept = [
    ...added.filter((m) => m.tone !== "trace"),
    ...added.filter((m) => m.tone === "trace"),
  ].slice(0, Math.max(room, 0));
  return [...marks, ...kept];
}
