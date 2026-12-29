// Shared ordering, grouping, titling, and snapshot freshness model (pure, type-only imports).
import type { FleetAgent } from "./fleet";
import type { Locale } from "./i18n.ts";
import type { Mission, MissionTask, Missions, TaskState } from "./missions";
import type { ScorecardScope } from "./scorecard";

export type TaskSection = "in_flight" | "landed" | "sent_back" | "cancelled";
export const TASK_SECTIONS: readonly TaskSection[] = [
  "in_flight",
  "landed",
  "sent_back",
  "cancelled",
];
export const SECTION_LABEL: Record<TaskSection, string> = {
  in_flight: "In flight",
  landed: "Landed or accepted",
  sent_back: "Sent back",
  cancelled: "Cancelled",
};

export interface Attempt<T> {
  item: T;
  task: MissionTask;
  outcome: string;
}
export interface TaskGroup<T> {
  key: string;
  item: T;
  task: MissionTask;
  section: TaskSection;
  earlier: Attempt<T>[];
}
export interface SectionGroups<T> {
  section: TaskSection;
  groups: TaskGroup<T>[];
}
export type MissionClass = "open" | "idle" | "closed";
export type AgentGroupId = "always_on" | "on_task" | "idle" | "ended";
export const AGENT_GROUPS: readonly AgentGroupId[] = ["always_on", "on_task", "idle", "ended"];

export interface TaskRef {
  mission_id: number | null;
  mission_name: string;
  task_id: number | null;
  state: TaskState;
  label: string;
  title: string | null;
  open: boolean;
  at_ms: number;
}
export interface FleetContext {
  known: boolean;
  residents: Map<string, string> | null;
  approved: Array<{ name: string; agent_id: string | null; session_id: string | null }>;
  openTasks: Map<string, TaskRef>;
  lastTasks: Map<string, TaskRef>;
}
export type AgentFacts = Pick<
  FleetAgent,
  "session_id" | "agent_id" | "role" | "live" | "attention" | "ended_at_ms" | "started_at_ms"
> & { activity: Pick<FleetAgent["activity"], "last_event_at_ms"> };
export type SnapshotFreshnessLevel = "fresh" | "aging" | "frozen";
export interface SnapshotFreshnessView {
  level: SnapshotFreshnessLevel;
  label: string;
  ageMs: number | null;
  driftMs: number | null;
}

export const LIVENESS_THRESHOLDS = {
  snapshotStaleMs: 3 * 60_000,
  snapshotFrozenMs: 10 * 60_000,
  nodeHeartbeatDriftMs: 3 * 60_000,
} as const;

type Gated = Pick<Mission, "gate" | "accept">;
type Ordered = Pick<
  Mission,
  "id" | "state" | "halted" | "gate" | "tasks" | "created_at_ms" | "updated_at_ms"
>;

export const taskStart = (task: Pick<MissionTask, "stages" | "created_at_ms">): number =>
  task.stages.find((s) => s.at_ms !== null)?.at_ms ?? task.created_at_ms ?? 0;

export function taskActivity(
  task: Pick<MissionTask, "stages" | "created_at_ms" | "updated_at_ms">,
): number {
  let latest = Math.max(task.created_at_ms ?? 0, task.updated_at_ms ?? 0);
  for (const s of task.stages) if (s.at_ms !== null && s.at_ms > latest) latest = s.at_ms;
  return latest;
}

export function taskSection(
  task: Pick<MissionTask, "state">,
  mission: Pick<Mission, "gate">,
): TaskSection {
  switch (task.state) {
    case "landed":
      return "landed";
    case "accepted":
      return mission.gate ? "in_flight" : "landed";
    case "revise":
      return "sent_back";
    case "cancelled":
      return "cancelled";
    default:
      return "in_flight";
  }
}

export function isOpenTask(
  task: Pick<MissionTask, "state">,
  mission: Pick<Mission, "gate">,
): boolean {
  const s = taskSection(task, mission);
  return s === "in_flight" || s === "sent_back";
}

const aborted = (task: Pick<MissionTask, "stages">) =>
  task.stages.some((s) => s.stage === "aborted");
const STATE_WORDS: Record<string, string> = {
  assigned: "waiting for its worker",
  delivered: "in work",
  revise: "sent back",
};
export const stateWords = (state: string): string =>
  Object.hasOwn(STATE_WORDS, state) ? STATE_WORDS[state] : state;

export function taskStateLabel(
  task: Pick<MissionTask, "state" | "raw_state" | "stages">,
  mission: Gated,
): string {
  switch (task.state) {
    case "reported":
      return mission.gate && mission.accept === "gate" ? "gating" : "in review";
    case "accepted":
      return mission.gate ? "gating" : "accepted";
    case "revise":
      return "sent back";
    case "cancelled":
      return aborted(task) ? "aborted at budget" : "cancelled";
    case "unknown":
      return task.raw_state ?? "unknown";
    default:
      return stateWords(task.state);
  }
}

function lastSendBack(task: Pick<MissionTask, "stages">): string | null {
  for (let i = task.stages.length - 1; i >= 0; i -= 1) {
    const s = task.stages[i];
    if (s.stage === "reviewed") return s.verdict === "accepted" ? null : "rejected";
    if (s.stage === "gated") {
      const v = s.verdict ?? "";
      return v === "rejected" || v === "conflict" || v === "incompatible" ? v : null;
    }
  }
  return null;
}

export function attemptOutcome(
  task: Pick<MissionTask, "state" | "raw_state" | "stages">,
  mission: Gated,
): string {
  if (aborted(task)) return "aborted at budget";
  const back = lastSendBack(task);
  if (task.state === "cancelled") return back ? `${back}, then cancelled` : "cancelled";
  if (task.state === "revise") return back ?? "sent back";
  return taskStateLabel(task, mission);
}

const OBJECTIVE_LINE = /^objective\s+\d+\s*[:.—-]\s*(.+)$/i;
const PLACEHOLDER = /^task\s+\d+\.?$/i;
const OWNER_LEAD = /^owner[\w-]*\s+work\s+on\s+[^():.]+?\s*(?:\([^)]*\))?\s*[:.]\s+/i;
const GOAL_LEAD = /^goal:\s*/i;

function clip(text: string, max: number): string {
  const flat = text.replace(/\s+/g, " ").trim();
  if (flat.length <= max) return flat;
  const cut = flat.slice(0, max - 1);
  const space = cut.lastIndexOf(" ");
  return `${(space > max * 0.6 ? cut.slice(0, space) : cut).replace(/[\s,;:.—-]+$/, "")}…`;
}

function withoutLead(line: string, missionNameText: string | null): string {
  let rest = line;
  const name = missionNameText?.trim();
  if (name)
    rest = rest.replace(
      new RegExp(
        `^${name.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}\\s*(?:\\([^)]*\\))?\\s*[:.]\\s+`,
        "i",
      ),
      "",
    );
  rest = rest.replace(OWNER_LEAD, "").replace(GOAL_LEAD, "").trim();
  return rest ? rest.charAt(0).toUpperCase() + rest.slice(1) : line;
}

export function taskTitle(
  task: Pick<MissionTask, "brief"> & { task_title?: string | null },
  options: { objectiveTitle?: string | null; missionName?: string | null; max?: number } = {},
): string | null {
  const max = options.max ?? 120;
  const given = options.objectiveTitle?.trim();
  if (given && !PLACEHOLDER.test(given)) return clip(given, max);
  if (task.task_title) return clip(task.task_title, max);
  const lines = (task.brief ?? "")
    .split("\n")
    .map((l) => l.trim().replace(/^#+\s*/, ""))
    .filter(Boolean);
  if (lines.length === 0) return null;
  const obj = OBJECTIVE_LINE.exec(lines[0]);
  if (obj) {
    const title = obj[1].trim();
    return !PLACEHOLDER.test(title) ? clip(title, max) : clip(lines[1] ?? lines[0], max);
  }
  return clip(withoutLead(lines[0], options.missionName ?? null), max);
}

const byStart = (a: MissionTask, b: MissionTask) =>
  taskStart(a) - taskStart(b) || (a.id ?? 0) - (b.id ?? 0);

export function groupTasks<T>(
  items: readonly T[],
  taskOf: (item: T) => MissionTask,
  mission: Gated,
): SectionGroups<T>[] {
  const buckets = new Map<string, T[]>();
  items.forEach((item, index) => {
    const t = taskOf(item);
    const key =
      t.objective !== null ? `objective:${t.objective}` : `task:${t.id ?? `index-${index}`}`;
    const b = buckets.get(key);
    if (b) b.push(item);
    else buckets.set(key, [item]);
  });
  const sections = new Map<TaskSection, TaskGroup<T>[]>();
  for (const [key, bucket] of buckets) {
    const ordered = [...bucket].sort((a, b) => byStart(taskOf(a), taskOf(b)));
    const flying = ordered.filter((e) => taskSection(taskOf(e), mission) === "in_flight");
    const item = flying.length > 0 ? flying[flying.length - 1] : ordered[ordered.length - 1];
    const task = taskOf(item);
    const section = taskSection(task, mission);
    const earlier = ordered
      .filter((e) => e !== item)
      .reverse()
      .map((e) => ({ item: e, task: taskOf(e), outcome: attemptOutcome(taskOf(e), mission) }));
    const list = sections.get(section);
    const group = { key, item, task, section, earlier };
    if (list) list.push(group);
    else sections.set(section, [group]);
  }
  const out: SectionGroups<T>[] = [];
  for (const section of TASK_SECTIONS) {
    const groups = sections.get(section);
    if (!groups) continue;
    groups.sort((a, b) =>
      section === "in_flight"
        ? byStart(a.task, b.task)
        : taskActivity(b.task) - taskActivity(a.task) || (b.task.id ?? 0) - (a.task.id ?? 0),
    );
    out.push({ section, groups });
  }
  return out;
}

export function missionName(
  mission: Pick<Mission, "id" | "text"> & { mission_name?: string | null },
): string {
  if (mission.mission_name) return mission.mission_name;
  const text = (mission.text ?? "").trim().replace(/\s+/g, " ");
  if (!text) return mission.id !== null ? `Mission ${mission.id}` : "Mission";
  const colon = text.indexOf(":");
  if (colon > 0 && colon <= 40) return text.slice(0, colon);
  const sentence = text.split(/(?<=[.!?])\s/)[0];
  if (sentence.length <= 48) return sentence.replace(/[.!?]$/, "");
  const cut = sentence.slice(0, 47);
  const space = cut.lastIndexOf(" ");
  return `${(space > 24 ? cut.slice(0, space) : cut).trimEnd()}…`;
}

const CLASS_RANK: Record<MissionClass, number> = { open: 0, idle: 1, closed: 2 };
export const isActiveMission = (m: Pick<Mission, "state" | "halted">): boolean =>
  Boolean(m.halted) || m.state === null || m.state === "active" || m.state === "open";
export const missionClass = (
  m: Pick<Mission, "state" | "halted" | "gate" | "tasks">,
): MissionClass =>
  !isActiveMission(m) ? "closed" : m.tasks.some((t) => isOpenTask(t, m)) ? "open" : "idle";
export function missionActivity(
  m: Pick<Mission, "created_at_ms" | "updated_at_ms" | "tasks">,
): number {
  let latest = Math.max(m.created_at_ms ?? 0, m.updated_at_ms ?? 0);
  for (const t of m.tasks) latest = Math.max(latest, taskActivity(t));
  return latest;
}
export const compareMissions = (a: Ordered, b: Ordered): number =>
  CLASS_RANK[missionClass(a)] - CLASS_RANK[missionClass(b)] ||
  missionActivity(b) - missionActivity(a) ||
  (b.id ?? 0) - (a.id ?? 0);
export const orderMissions = <T extends Ordered>(missions: readonly T[]): T[] =>
  [...missions].sort(compareMissions);

const holdRank = (t: TaskRef) => (t.state === "assigned" ? 1 : 0);

export function fleetContext(missions: Missions | null): FleetContext {
  const openTasks = new Map<string, TaskRef>();
  const lastTasks = new Map<string, TaskRef>();
  if (!missions) return { known: false, residents: null, approved: [], openTasks, lastTasks };
  const residents = new Map<string, string>();
  const approved: FleetContext["approved"] = [];
  for (const r of missions.residents) {
    if (r.state === "retired") continue;
    const name = r.name ?? r.agent_id ?? r.session_id ?? "resident";
    if (r.session_id) residents.set(r.session_id, name);
    if (r.agent_id) residents.set(r.agent_id, name);
    if (r.state === "approved")
      approved.push({ name, agent_id: r.agent_id, session_id: r.session_id });
  }
  for (const m of missions.missions) {
    const name = missionName(m);
    for (const t of m.tasks) {
      const ref: TaskRef = {
        mission_id: m.id,
        mission_name: name,
        task_id: t.id,
        state: t.state,
        label: taskStateLabel(t, m),
        title: taskTitle(t, { missionName: name }),
        open: isOpenTask(t, m),
        at_ms: taskActivity(t),
      };
      for (const key of [t.session_id, t.agent_id]) {
        if (!key) continue;
        const last = lastTasks.get(key);
        if (!last || ref.at_ms > last.at_ms) lastTasks.set(key, ref);
        if (!ref.open) continue;
        const held = openTasks.get(key);
        if (
          !held ||
          holdRank(ref) < holdRank(held) ||
          (holdRank(ref) === holdRank(held) && ref.at_ms > held.at_ms)
        ) {
          openTasks.set(key, ref);
        }
      }
    }
  }
  return { known: true, residents, approved, openTasks, lastTasks };
}

export function residentName(
  agent: Pick<AgentFacts, "session_id" | "agent_id">,
  context: FleetContext,
): string | null {
  if (context.residents === null) return /^agent_resident_(.+)$/.exec(agent.agent_id)?.[1] ?? null;
  return context.residents.get(agent.session_id) ?? context.residents.get(agent.agent_id) ?? null;
}

export const heldTask = (
  agent: Pick<AgentFacts, "session_id" | "agent_id">,
  context: FleetContext,
): TaskRef | null =>
  context.openTasks.get(agent.session_id) ?? context.openTasks.get(agent.agent_id) ?? null;

export function splitId(id: string): { head: string; tail: string } {
  const at = id.lastIndexOf("_");
  if (at > 0 && at < id.length - 1) {
    const seg = id.slice(at + 1);
    if (/^\d+$/.test(seg) || seg.length <= 4) return { head: id.slice(0, at), tail: id.slice(at) };
  }
  return { head: id, tail: "" };
}

export function isQuietScope(scope: Pick<ScorecardScope, "scope" | "dimensions">): boolean {
  const d = scope.dimensions;
  return (
    scope.scope === "mission" &&
    d.throughput.n === 0 &&
    d.throughput.landed === 0 &&
    !((d.throughput.previous ?? 0) > 0) &&
    (d.gate_time?.n ?? 0) === 0 &&
    (d.gate_time?.runs ?? 0) === 0 &&
    (d.rework?.send_backs ?? 0) === 0 &&
    (d.autonomy?.interventions ?? 0) === 0 &&
    (d.reliability?.events ?? 0) === 0
  );
}

export function orderScopes<T extends Pick<ScorecardScope, "scope" | "mission" | "dimensions">>(
  scopes: readonly T[],
  missions: readonly Ordered[],
): T[] {
  const rank = new Map<number, number>();
  orderMissions(missions).forEach((m, i) => {
    if (m.id !== null) rank.set(m.id, i);
  });
  const pos = (s: T) =>
    s.mission === null ? -1 : (rank.get(s.mission) ?? missions.length + 1e6 - s.mission);
  return [...scopes].sort(
    (a, b) =>
      Number(a.scope !== "fleet") - Number(b.scope !== "fleet") ||
      Number(isQuietScope(a)) - Number(isQuietScope(b)) ||
      pos(a) - pos(b),
  );
}

const SNAPSHOT_LABEL: Record<SnapshotFreshnessLevel, Record<Locale, string>> = {
  frozen: { zh: "快照冻结", en: "Frozen snapshot" },
  aging: { zh: "快照偏旧", en: "Stale snapshot" },
  fresh: { zh: "实时心跳", en: "Live" },
};

export function snapshotFreshness(
  generatedAtMs: number | null | undefined,
  now = Date.now(),
  latestNodeBeatMs: number | null = null,
  locale: Locale = "zh",
): SnapshotFreshnessView {
  const at =
    typeof generatedAtMs === "number" && Number.isFinite(generatedAtMs) ? generatedAtMs : null;
  const ageMs = at !== null ? Math.max(0, now - at) : null;
  const driftMs =
    at !== null && latestNodeBeatMs !== null && Number.isFinite(latestNodeBeatMs)
      ? Math.max(0, latestNodeBeatMs - at)
      : null;
  const level: SnapshotFreshnessLevel =
    (ageMs !== null && ageMs >= LIVENESS_THRESHOLDS.snapshotFrozenMs) ||
    (driftMs !== null && driftMs >= LIVENESS_THRESHOLDS.nodeHeartbeatDriftMs)
      ? "frozen"
      : ageMs !== null && ageMs >= LIVENESS_THRESHOLDS.snapshotStaleMs
        ? "aging"
        : "fresh";
  return { level, label: SNAPSHOT_LABEL[level][locale], ageMs, driftMs };
}

export function effectiveSnapshotFreshness(
  generatedAtMs: number | null,
  freshnessAt: number | null,
  now: number,
  checkedAt: number | null | undefined,
  error: string | null,
  latestNodeBeatMs: number | null = null,
  locale: Locale = "zh",
): SnapshotFreshnessView {
  if (generatedAtMs !== null && checkedAt == null && error === null) {
    return { level: "fresh", label: SNAPSHOT_LABEL.fresh[locale], ageMs: null, driftMs: null };
  }
  return snapshotFreshness(freshnessAt, now, latestNodeBeatMs, locale);
}

const GATE_ABORTS_RE = /^(\d+)\s+gate aborts in a row$/i;
const GATE_REJECTIONS_RE = /^(\d+)\s+(?:gate\s+)?rejections in a row$/i;

export function localizeHaltReason(reason: string, locale: Locale = "en"): string {
  if (locale !== "zh") return reason;
  const trimmed = reason.trim();
  const aborts = GATE_ABORTS_RE.exec(trimmed);
  if (aborts) return `门禁连续 ${aborts[1]} 次异常中止`;
  const rejections = GATE_REJECTIONS_RE.exec(trimmed);
  if (rejections) return `门禁连续 ${rejections[1]} 次未通过`;
  return reason;
}

export function missionOwnerOfTask(
  missions: readonly Mission[],
  taskId: number | null,
): number | null {
  return taskId === null
    ? null
    : (missions.find((m) => m.tasks.some((tk) => tk.id === taskId))?.id ?? null);
}

export function focusedMission(
  missions: readonly Mission[],
  pickedId: number | null,
): Mission | null {
  if (pickedId !== null) return missions.find((m) => m.id === pickedId) ?? null;
  const open = missions.filter((m) => missionClass(m) !== "closed");
  return open.length === 1 ? open[0] : null;
}

export function projectsNewRequestMissionId(
  view: string,
  missions: readonly Mission[] | undefined,
  routeContext: { missionId: number | null; taskId: number | null },
  activeProjectId: number | null,
): number | null {
  const explicit =
    view === "missions"
      ? (missions ? missionOwnerOfTask(missions, routeContext.taskId) : null) ?? routeContext.missionId
      : (routeContext.missionId ?? activeProjectId);
  if (!missions) return explicit;
  return focusedMission(missions, explicit)?.id ?? null;
}
