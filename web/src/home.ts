// The home page's read model (design-ui-information.md §3): how each
// mission moves today, who is working now and on what, the supervisor's
// latest lines, and what happened today. Every answer is read from the
// endpoints the page already polls (/api/attention, /api/missions,
// /api/fleet); nothing here decides what the dispatcher decides, it only
// selects and words it. What needs the owner is the server's action list,
// `/api/actions` (actions.ts, issue #338).
//
// Pure: its runtime imports (attention.ts, ordering.ts) are pure too, so
// `node --test` loads it as it is (web/test/home.test.ts).

import type { Attention } from "./attention";
import type { Activity, FleetAgent, FleetHealth } from "./fleet";
import type { Locale } from "./i18n.ts";
import type { Mission, Missions, MissionTask } from "./missions";
import type { FleetContext, TaskRef } from "./ordering";
import {
  heldTask,
  isOpenTask,
  missionClass,
  missionName,
  residentName,
  taskStateLabel,
} from "./ordering.ts";

/** "Today" on the home page: the last 24 hours (the lead's default). */
export const TODAY_MS = 24 * 3_600_000;
/** A supervisor note for the owner is shown in full while younger. */
export const NOTE_FRESH_MS = 6 * 3_600_000;
/** At most this many of the fresh notes are shown; the rest are counted. */
export const NOTES_SHOWN = 2;

/** "5 h", "52 min": an age in the words a line can hold. */
export function ageText(ms: number, locale: Locale = "en"): string {
  const minutes = Math.max(0, Math.round(ms / 60_000));
  if (minutes < 60) return locale === "zh" ? `${minutes} 分钟` : `${minutes} min`;
  const hours = Math.round(minutes / 60);
  if (hours < 48) return locale === "zh" ? `${hours} 小时` : `${hours} h`;
  const days = Math.round(hours / 24);
  return locale === "zh" ? `${days} 天` : `${days} d`;
}

// ---------------------------------------------------------------------------
// Missions, today

export interface InFlight {
  task_id: number | null;
  title: string | null;
  /** The state in words (`gating`, `sent back`, …). */
  state: string;
  /** Since the task's latest record. */
  since_ms: number | null;
  /** How many of the task's gate verdicts were `conflict` (objective 069). */
  conflicts: number;
  /** How many `conflict` gate verdicts the mission's other tasks for the
   * same objective, assigned before it, had (objective 073); 0 with no
   * objective. */
  earlierConflicts: number;
  /** "sent back <n> times as a conflict[, <e> on earlier attempts]" when
   * `conflicts` and `earlierConflicts` are two or more in all, else null. */
  conflictText: string | null;
}

export interface MissionRow {
  id: number | null;
  name: string;
  halted: string | null;
  /** The owner paused it (objective 099): its work in flight waits. */
  paused: boolean;
  inFlight: InFlight[];
  landedToday: number;
  /** The latest send-back verdict today, with its reason. */
  lastRejection: { task_id: number | null; verdict: string; reason: string | null; at_ms: number } | null;
}

export interface MissionsToday {
  /** Active missions with open tasks (or halted), most recently moved first. */
  rows: MissionRow[];
  /** Active missions with nothing open: one folded line. `idle_ms`: how
   * long a mission that takes its work from an objective backlog has had
   * no task in work, since its last task ended (objective 058); null for
   * owner work, a mission that never had a task, or one the owner paused
   * (`paused`, objective 099: held by the owner, not idle). */
  quiet: Array<{ id: number | null; name: string; idle_ms: number | null; paused?: boolean }>;
  closed: number;
}

const SEND_BACK = new Set(["rejected", "conflict", "incompatible"]);

function latestRecord(task: MissionTask): number | null {
  let latest = task.updated_at_ms ?? task.created_at_ms ?? null;
  for (const stage of task.stages) {
    if (stage.at_ms !== null && (latest === null || stage.at_ms > latest)) latest = stage.at_ms;
  }
  return latest;
}

/** When a task landed (its `landed` stage, else its last record while
 * landed), or null. */
function landedAt(task: MissionTask, mission: Mission): number | null {
  const landed = task.state === "landed" || (task.state === "accepted" && !mission.gate);
  if (!landed) return null;
  const stage = [...task.stages]
    .reverse()
    .find((entry) => entry.stage === "landed" || (entry.stage === "reviewed" && entry.verdict === "accepted"));
  return stage?.at_ms ?? latestRecord(task);
}

/** Each send-back of a task: its gate's or review's verdict, with when. */
function sendBacks(task: MissionTask): Array<{ verdict: string; at_ms: number }> {
  return task.stages
    .filter((stage) => (stage.stage === "gated" || stage.stage === "reviewed") && stage.at_ms !== null)
    .filter((stage) => SEND_BACK.has(stage.verdict ?? ""))
    .map((stage) => ({ verdict: stage.verdict ?? "rejected", at_ms: stage.at_ms ?? 0 }));
}

/** How many of a task's gate verdicts were `conflict`: a `rejected` or
 * `incompatible` one, or a review's verdict, does not count. */
export function conflictCount(task: MissionTask): number {
  return task.stages.filter((stage) => stage.stage === "gated" && stage.verdict === "conflict").length;
}

/** The in-flight line's words for a task that lost rounds to conflicts,
 * its own and its objective's earlier attempts' together (objective 073):
 * "sent back 3 times as a conflict, 2 on earlier attempts"; null under two
 * in all. */
export function conflictText(conflicts: number, earlier = 0, locale: Locale = "en"): string | null {
  const total = conflicts + earlier;
  if (total < 2) return null;
  if (locale === "zh") return `因冲突打回 ${total} 次${earlier > 0 ? `（${earlier} 次在早前尝试）` : ""}`;
  return `sent back ${total} times as a conflict${earlier > 0 ? `, ${earlier} on earlier attempts` : ""}`;
}

/** A task's state words (taskStateLabel) in Chinese; English as it is. */
const TASK_LABEL_ZH: Record<string, string> = {
  "waiting for its worker": "等待执行者",
  "in work": "执行中",
  "sent back": "已打回",
  gating: "门禁中",
  "in review": "评审中",
  reported: "已提交",
  accepted: "已验收",
  landing: "落地中",
  landed: "已落地",
  cancelled: "已取消",
  "aborted at budget": "超预算中止",
  unknown: "未知",
};

export function taskLabelText(label: string, locale: Locale = "en"): string {
  return locale === "zh" ? (TASK_LABEL_ZH[label] ?? label) : label;
}

/** Whether `other` was assigned before `task`: by when each was made, the
 * id between two made at once (or with no time). */
function assignedBefore(other: MissionTask, task: MissionTask): boolean {
  const at = (entry: MissionTask) => entry.created_at_ms ?? Number.NEGATIVE_INFINITY;
  if (at(other) !== at(task)) return at(other) < at(task);
  return (other.id ?? 0) < (task.id ?? 0);
}

/** The `conflict` gate verdicts of the earlier attempts at `task`'s
 * objective: the mission's other tasks for the same objective assigned
 * before it (objective 073). A task with no objective has none; another
 * mission's objective of the same number is not the same objective (only
 * `mission`'s tasks are read). */
export function earlierConflictCount(task: MissionTask, mission: Mission): number {
  if (task.objective === null) return 0;
  return mission.tasks
    .filter((other) => other !== task && other.objective === task.objective && assignedBefore(other, task))
    .reduce((sum, other) => sum + conflictCount(other), 0);
}

export function missionsToday(missions: Missions | null, now: number): MissionsToday {
  const rows: Array<MissionRow & { moved: number }> = [];
  const quiet: MissionsToday["quiet"] = [];
  let closed = 0;
  const since = now - TODAY_MS;
  for (const mission of missions?.missions ?? []) {
    const name = missionName(mission);
    const kind = missionClass(mission);
    if (kind === "closed") {
      closed += 1;
      continue;
    }
    if (kind === "idle" && !mission.halted) {
      let ended: number | null = null;
      for (const task of mission.tasks) {
        const at = latestRecord(task);
        if (at !== null && (ended === null || at > ended)) ended = at;
      }
      if (mission.paused) {
        quiet.push({ id: mission.id, name, idle_ms: null, paused: true });
        continue;
      }
      const idle_ms = mission.objectives && ended !== null ? Math.max(0, now - ended) : null;
      quiet.push({ id: mission.id, name, idle_ms });
      continue;
    }
    const inFlight: InFlight[] = mission.tasks
      .filter((task) => isOpenTask(task, mission))
      .map((task) => {
        const conflicts = conflictCount(task);
        const earlierConflicts = earlierConflictCount(task, mission);
        return {
          task_id: task.id,
          title: task.task_title,
          state: taskStateLabel(task, mission),
          since_ms: latestRecord(task),
          conflicts,
          earlierConflicts,
          conflictText: conflictText(conflicts, earlierConflicts),
        };
      })
      .sort((left, right) => (left.task_id ?? 0) - (right.task_id ?? 0));
    let landedToday = 0;
    let lastRejection: MissionRow["lastRejection"] = null;
    let moved = mission.updated_at_ms ?? 0;
    for (const task of mission.tasks) {
      const landed = landedAt(task, mission);
      if (landed !== null && landed >= since) landedToday += 1;
      moved = Math.max(moved, latestRecord(task) ?? 0);
      for (const back of sendBacks(task)) {
        if (back.at_ms < since || (lastRejection && lastRejection.at_ms >= back.at_ms)) continue;
        const gate = task.last_gate;
        lastRejection = {
          task_id: task.id,
          verdict: back.verdict,
          // The reason is the last gate's when that is this verdict.
          reason: gate && gate.verdict === back.verdict ? gate.reason : null,
          at_ms: back.at_ms,
        };
      }
    }
    rows.push({
      id: mission.id,
      name,
      halted: mission.halted,
      paused: Boolean(mission.paused),
      inFlight,
      landedToday,
      lastRejection,
      moved,
    });
  }
  rows.sort((left, right) => right.moved - left.moved);
  return { rows: rows.map(({ moved: _moved, ...row }) => row), quiet, closed };
}

/** The card's words when no mission has work open: each mission that
 * takes its work from a backlog, with how long it has had none ("No mission
 * has work open: #4 Spawn RSI none for 3 h, #6 Supply PA none for 20 h.").
 * A paused mission is the owner's choice, not a want of work: left out. */
export function noWorkText(model: MissionsToday): string {
  const idle = model.quiet.filter((mission) => mission.idle_ms !== null && !mission.paused);
  if (idle.length === 0) return "No mission has work open.";
  return `No mission has work open: ${idle
    .map((mission) => `#${mission.id} ${mission.name} none for ${ageText(mission.idle_ms ?? 0)}`)
    .join(", ")}.`;
}

/** The folded line's words for the missions with nothing open, a backlog
 * mission with how long, a paused one as paused ("#4 Spawn RSI (no work
 * for 3 h), #6 Supply PA (paused), #8 Owner work"). */
export function quietText(quiet: MissionsToday["quiet"]): string {
  return quiet
    .map((mission) =>
      mission.paused
        ? `#${mission.id} ${mission.name} (paused)`
        : mission.idle_ms === null
          ? `#${mission.id} ${mission.name}`
          : `#${mission.id} ${mission.name} (no work for ${ageText(mission.idle_ms)})`,
    )
    .join(", ");
}

// ---------------------------------------------------------------------------
// Agents working now

export interface WorkingAgent {
  session_id: string;
  /** One name (design §4.5): `supervisor`, `resident · Supply PA`,
   * `worker · Supply PA T222`. */
  name: string;
  /** What the task is, in words. */
  task: string | null;
  /** What it is doing, in words. */
  doing: string;
  since_ms: number | null;
}

export interface AgentsNow {
  working: WorkingAgent[];
  /** Live agents with nothing to do, by name: one folded line. */
  idle: Array<{ session_id: string; name: string; since_ms: number | null }>;
}

/** The one name of an agent: its role and what it works for. */
export function agentName(agent: FleetAgent, context: FleetContext, task: TaskRef | null = heldTask(agent, context)): string {
  if (agent.role === "supervisor") return "supervisor";
  const resident = residentName(agent, context);
  // A resident on a task is named by its mission, as a worker is.
  if (resident) return task ? `resident · ${task.mission_name}${task.task_id !== null ? ` T${task.task_id}` : ""}` : `resident · ${resident}`;
  if (task) return `worker · ${task.mission_name}${task.task_id !== null ? ` T${task.task_id}` : ""}`;
  return agent.agent_id || agent.session_id;
}

/** The task an agent's name and second line go by: the one it holds, and
 * for a worker that holds none (it ended, or its task closed), its latest.
 * A resident without an open task goes by its own name instead. */
export function nameTask(agent: FleetAgent, context: FleetContext): TaskRef | null {
  const held = heldTask(agent, context);
  if (held || agent.role === "supervisor" || residentName(agent, context)) return held;
  return context.lastTasks.get(agent.session_id) ?? (agent.agent_id ? context.lastTasks.get(agent.agent_id) : undefined) ?? null;
}

/**
 * Every agent's one name (design §4.5), unique across the board: the
 * sidebar, home, the agent page, the trace and alerts all read this map, by
 * session id. Two agents can share a name (two workers on one task after a
 * reassign, or an ended worker and its successor): each then carries a
 * short suffix from its session id, the id's last word where those differ
 * ("worker · Supply PA T222 · 239"), else its last six characters.
 */
export function agentNames(agents: readonly FleetAgent[], context: FleetContext): Map<string, string> {
  const base = new Map<string, string>();
  const bySame = new Map<string, FleetAgent[]>();
  for (const agent of agents) {
    const name = agentName(agent, context, nameTask(agent, context));
    base.set(agent.session_id, name);
    const same = bySame.get(name);
    if (same) same.push(agent);
    else bySame.set(name, [agent]);
  }
  const names = new Map(base);
  for (const [name, same] of bySame) {
    if (same.length < 2) continue;
    const word = (agent: FleetAgent) => agent.session_id.split(/[_\-.]/).filter(Boolean).pop() ?? agent.session_id;
    const tail = (agent: FleetAgent) => agent.session_id.slice(-6);
    const words = same.map(word);
    const tails = same.map(tail);
    const suffixes = new Set(words).size === same.length ? words : new Set(tails).size === same.length ? tails : same.map((agent) => agent.session_id);
    same.forEach((agent, index) => names.set(agent.session_id, `${name} · ${suffixes[index]}`));
  }
  return names;
}

/** Whether an agent's row matches the sidebar's search: every word of the
 * query (case aside) is in its name (which carries its task's T-number),
 * its ids, its task's title, or its mission. An empty query matches every
 * agent. */
export function agentMatches(query: string, fields: ReadonlyArray<string | null | undefined>): boolean {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  if (words.length === 0) return true;
  const text = fields.filter(Boolean).join(" \n ").toLowerCase();
  return words.every((word) => text.includes(word));
}

/** What a row is searched by: `agentMatches`'s fields for an agent. */
export function agentSearchFields(agent: FleetAgent, context: FleetContext, name: string): string[] {
  const task = nameTask(agent, context);
  return [
    name,
    agent.agent_id,
    agent.session_id,
    task?.title ?? agent.task_title,
    task?.mission_name ?? agent.mission_name,
  ].filter((field): field is string => typeof field === "string" && field !== "");
}

const STATE_WORDS: Record<string, string> = {
  WORKING: "working",
  WAITING: "waiting at its prompt",
  BLOCKED: "blocked",
  COMPLETED: "done, at its prompt",
  UNKNOWN: "state unknown",
};

const STATE_WORDS_ZH: Record<string, string> = {
  WORKING: "工作中",
  WAITING: "等待输入",
  BLOCKED: "受阻",
  COMPLETED: "已完成，待命",
  UNKNOWN: "状态未知",
};

/** An agent's one name (agentName) in the page's locale: the role word
 * translated, the mission and T-number kept. */
export function agentNameText(name: string, locale: Locale = "en"): string {
  if (locale !== "zh") return name;
  if (name === "supervisor") return "主控";
  if (name.startsWith("supervisor · ")) return `主控 · ${name.slice("supervisor · ".length)}`;
  if (name.startsWith("resident · ")) return `常驻 · ${name.slice("resident · ".length)}`;
  if (name.startsWith("worker · ")) return `执行者 · ${name.slice("worker · ".length)}`;
  return name;
}

/** The open tool call in one line: `Bash · cargo test -p spawn-cli`, or the
 * tool alone when its call carries no summary; null when no tool is open. */
export function currentToolText(activity: Activity): string | null {
  if (!activity.current_tool) return null;
  const summary = activity.current_tool_summary;
  return summary ? `${activity.current_tool} · ${summary}` : activity.current_tool;
}

/** What an agent is doing, in words: its open tool, its background job,
 * else its task's step, else its judged state. */
export function doingWords(agent: FleetAgent, task: TaskRef | null, locale: Locale = "en"): string {
  const zh = locale === "zh";
  const activity = agent.activity;
  const tool = currentToolText(activity);
  if (tool) return zh ? `运行 ${tool}` : `running ${tool}`;
  const job = activity.jobs[0];
  if (job) return zh ? `等待后台 ${job.kind} 任务` : `waiting on its background ${job.kind} job`;
  if (task && task.state !== "assigned" && task.state !== "delivered" && agent.state !== "WORKING") {
    return taskLabelText(task.label, locale);
  }
  return (zh ? STATE_WORDS_ZH[agent.state] : STATE_WORDS[agent.state]) ?? agent.state.toLowerCase();
}

export function agentsNow(
  agents: readonly FleetAgent[] | null,
  context: FleetContext,
  locale: Locale = "en",
): AgentsNow {
  const working: WorkingAgent[] = [];
  const idle: AgentsNow["idle"] = [];
  // The board's one names (unique across it), as the sidebar shows them.
  const names = agentNames(agents ?? [], context);
  for (const agent of agents ?? []) {
    if (!agent.live) continue;
    const task = heldTask(agent, context);
    const busy = task !== null || agent.state === "WORKING" || agent.activity.current_tool !== null || agent.activity.jobs.length > 0;
    const raw = names.get(agent.session_id) ?? agentName(agent, context, task);
    const name = agentNameText(raw, locale);
    if (!busy) {
      idle.push({ session_id: agent.session_id, name, since_ms: agent.state_since_ms });
      continue;
    }
    working.push({
      session_id: agent.session_id,
      name,
      task: task?.title ?? agent.task_title,
      doing: doingWords(agent, task, locale),
      since_ms: agent.state_since_ms,
    });
  }
  // Ranked by the role in the English name, whatever the shown locale.
  const rank = (row: { session_id: string; name: string }) => {
    const raw = names.get(row.session_id) ?? row.name;
    return raw === "supervisor" ? 0 : raw.startsWith("resident") ? 1 : 2;
  };
  working.sort((left, right) => rank(left) - rank(right) || left.name.localeCompare(right.name));
  idle.sort((left, right) => rank(left) - rank(right) || left.name.localeCompare(right.name));
  return { working, idle };
}

// ---------------------------------------------------------------------------
// The supervisor's lines for the owner

export interface NotesShown {
  /** The shown lines, each with what became of the tasks it names ("T3
   * accepted"; "" when it names none), worded as `allNotes` words them. */
  shown: Array<{ text: string; at_ms: number | null; taskStates: string }>;
  /** Every other current note that is not settled (older than
   * NOTE_FRESH_MS, or past NOTES_SHOWN). */
  more: number;
  /** The notes of the supervisor's earlier turns that are not settled
   * (objective 078): its newest block restates what it still asks, so
   * these are neither shown nor in `more`. The full list has them. */
  earlier: number;
  /** The settled notes, left out of `shown` and `more`: a review ask whose
   * tasks have all ended (objective 064). The full list still has them. */
  settled: number;
}

/** A line for the owner as Home and the full list read it: the API's item,
 * whose `tasks` and `settled` an older server does not send. */
type NoteLike = { text: string; at_ms: number | null; tasks?: unknown; settled?: unknown; current?: unknown };

/** Whether a line is of the supervisor's newest block: an older server
 * that does not say counts every line as current. */
function isCurrent(note: NoteLike): boolean {
  return note.current !== false;
}

/** What became of the tasks a line names, "T2 accepted, T4 cancelled"; ""
 * when it names none (or an older server sends no `tasks`). */
function taskStates(note: NoteLike): string {
  const tasks = Array.isArray(note.tasks) ? note.tasks : [];
  return tasks
    .flatMap((task: unknown) => {
      const entry = typeof task === "object" && task !== null ? (task as { id?: unknown; state?: unknown }) : null;
      return entry && typeof entry.id === "number"
        ? [`T${entry.id} ${typeof entry.state === "string" ? entry.state : "unknown"}`]
        : [];
    })
    .join(", ");
}

function newestFirst<T extends NoteLike>(notes: readonly T[]): T[] {
  return [...notes].sort((left, right) => (right.at_ms ?? 0) - (left.at_ms ?? 0));
}

/** Home's "From the supervisor" card: the newest fresh lines of the
 * supervisor's newest block that are not settled, each with its tasks'
 * states, and how many others there are. A settled line (its review ask's
 * tasks have all ended) is neither shown nor counted in `more`, nor is a
 * line of an earlier turn (counted in `earlier`, objective 078). */
export function latestNotes(attention: Attention | null, now: number): NotesShown {
  const all = newestFirst<NoteLike>(attention?.supervisor?.for_owner ?? []);
  const notes = all.filter((note) => note.settled !== true);
  const current = notes.filter(isCurrent);
  const shown = current
    .filter((note) => note.at_ms !== null && now - note.at_ms < NOTE_FRESH_MS)
    .slice(0, NOTES_SHOWN)
    .map((note) => ({ text: note.text, at_ms: note.at_ms, taskStates: taskStates(note) }));
  return {
    shown,
    more: current.length - shown.length,
    earlier: notes.length - current.length,
    settled: all.length - notes.length,
  };
}

/** One line of the supervisor's full list. */
export interface NoteRow {
  text: string;
  at_ms: number | null;
  settled: boolean;
  /** What became of the tasks it names, "T2 accepted, T4 cancelled"; ""
   * when it names none. */
  tasks: string;
  /** Of the supervisor's newest block; false for an earlier turn's line
   * (objective 078). */
  current: boolean;
}

/** The supervisor's full list of lines for the owner, newest first: every
 * line, a settled one and an earlier turn's too, marked so, each with its
 * named tasks' states. */
export function allNotes(attention: Attention | null): NoteRow[] {
  return newestFirst<NoteLike>(attention?.supervisor?.for_owner ?? []).map((note) => ({
    text: note.text,
    at_ms: note.at_ms,
    settled: note.settled === true,
    tasks: taskStates(note),
    current: isCurrent(note),
  }));
}

// ---------------------------------------------------------------------------
// Focused Home models (Mission Completion, System Status)

export type MissionProgressStatus = "active" | "halted" | "paused" | "idle";

export interface MissionProgressRow {
  id: number | null;
  name: string;
  status: MissionProgressStatus;
  completedTasks: number;
  totalTasks: number;
  inFlightTasks: number;
  blockedTasks: number;
  /** Whole percentage `0..100`, or null when the mission has zero non-cancelled tasks. */
  completionPct: number | null;
  landedToday: number;
  inFlight: InFlight[];
  lastRejection: MissionRow["lastRejection"];
  haltedReason: string | null;
}

export interface MissionProgressSummary {
  rows: MissionProgressRow[];
  openMissions: number;
  closedMissions: number;
  totalTasks: number;
  completedTasks: number;
  inFlightTasks: number;
  blockedTasks: number;
  landedToday: number;
  overallPct: number | null;
}

function isTaskCompleted(task: MissionTask, mission: Mission): boolean {
  return task.state === "landed" || (!mission.gate && task.state === "accepted");
}

function isTaskBlocked(task: MissionTask): boolean {
  return task.state === "revise" || Boolean(task.parked) || task.held_by !== null;
}

const PROGRESS_STATUS_RANK: Record<MissionProgressStatus, number> = {
  halted: 0,
  active: 1,
  paused: 2,
  idle: 3,
};

/**
 * Summarize completion progress across all open missions and their non-cancelled tasks.
 */
export function missionProgressSummary(
  missions: Missions | null,
  now: number,
): MissionProgressSummary {
  const rows: Array<MissionProgressRow & { moved: number }> = [];
  let closedMissions = 0;
  let totalTasks = 0;
  let completedTasks = 0;
  let inFlightTasks = 0;
  let blockedTasks = 0;
  let landedToday = 0;
  const since = now - TODAY_MS;

  for (const mission of missions?.missions ?? []) {
    const kind = missionClass(mission);
    if (kind === "closed") {
      closedMissions += 1;
      continue;
    }

    const countable = mission.tasks.filter((task) => task.state !== "cancelled");
    const completed = countable.filter((task) => isTaskCompleted(task, mission)).length;
    const blocked = countable.filter(isTaskBlocked).length;
    const inFlight: InFlight[] = mission.tasks
      .filter((task) => isOpenTask(task, mission))
      .map((task) => {
        const conflicts = conflictCount(task);
        const earlierConflicts = earlierConflictCount(task, mission);
        return {
          task_id: task.id,
          title: task.task_title,
          state: taskStateLabel(task, mission),
          since_ms: latestRecord(task),
          conflicts,
          earlierConflicts,
          conflictText: conflictText(conflicts, earlierConflicts),
        };
      })
      .sort((left, right) => (left.task_id ?? 0) - (right.task_id ?? 0));

    let missionLandedToday = 0;
    let lastRejection: MissionRow["lastRejection"] = null;
    let moved = mission.updated_at_ms ?? 0;
    for (const task of mission.tasks) {
      const landed = landedAt(task, mission);
      if (landed !== null && landed >= since) missionLandedToday += 1;
      moved = Math.max(moved, latestRecord(task) ?? 0);
      for (const back of sendBacks(task)) {
        if (back.at_ms < since || (lastRejection && lastRejection.at_ms >= back.at_ms)) continue;
        const gate = task.last_gate;
        lastRejection = {
          task_id: task.id,
          verdict: back.verdict,
          reason: gate && gate.verdict === back.verdict ? gate.reason : null,
          at_ms: back.at_ms,
        };
      }
    }

    const status: MissionProgressStatus = mission.halted
      ? "halted"
      : mission.paused
        ? "paused"
        : inFlight.length > 0
          ? "active"
          : "idle";

    const missionTotal = countable.length;
    const completionPct = missionTotal > 0 ? Math.round((completed / missionTotal) * 100) : null;

    totalTasks += missionTotal;
    completedTasks += completed;
    inFlightTasks += inFlight.length;
    blockedTasks += blocked;
    landedToday += missionLandedToday;

    rows.push({
      id: mission.id,
      name: missionName(mission),
      status,
      completedTasks: completed,
      totalTasks: missionTotal,
      inFlightTasks: inFlight.length,
      blockedTasks: blocked,
      completionPct,
      landedToday: missionLandedToday,
      inFlight,
      lastRejection,
      haltedReason: mission.halted ?? null,
      moved,
    });
  }

  rows.sort((left, right) => {
    const byStatus = PROGRESS_STATUS_RANK[left.status] - PROGRESS_STATUS_RANK[right.status];
    if (byStatus !== 0) return byStatus;
    return right.moved - left.moved;
  });

  const overallPct = totalTasks > 0 ? Math.round((completedTasks / totalTasks) * 100) : null;

  return {
    rows: rows.map(({ moved: _moved, ...row }) => row),
    openMissions: rows.length,
    closedMissions,
    totalTasks,
    completedTasks,
    inFlightTasks,
    blockedTasks,
    landedToday,
    overallPct,
  };
}

export type SystemHealthTone = "healthy" | "attention" | "degraded";

export interface SystemLivenessInput {
  total: number;
  up: number;
}

export interface NodeStatusInput {
  state: string;
}

export interface SystemStatusInput {
  health: FleetHealth | null;
  liveness: SystemLivenessInput | null;
  agents: readonly FleetAgent[] | null;
  nodes: readonly NodeStatusInput[];
  missionProgress: MissionProgressSummary;
  actionCount: number;
  criticalOutageCount?: number;
  freshnessLevel: "fresh" | "aging" | "frozen";
}

export interface SystemStatusModel {
  tone: SystemHealthTone;
  nodesOnline: number;
  nodesTotal: number;
  alwaysOnUp: number;
  alwaysOnTotal: number;
  restarts24h: number;
  agentsLive: number;
  agentsTotal: number;
  workingCount: number;
  waitingCount: number;
  blockedCount: number;
  memoryUsedPct: number | null;
  memoryAvailBytes: number | null;
  /** Available memory under the host's warn line. */
  memoryLow: boolean;
  tightestDiskLabel: string | null;
  tightestDiskFreeBytes: number | null;
  diskLowCount: number;
  haltedMissions: number;
  actionCount: number;
}

/**
 * Aggregate live host/agent/mission health into a single Home hero model.
 */
export function buildSystemStatusModel(input: SystemStatusInput): SystemStatusModel {
  const {
    health,
    liveness,
    agents,
    nodes,
    missionProgress,
    actionCount,
    criticalOutageCount = 0,
    freshnessLevel,
  } = input;
  const nodesTotal = nodes.length;
  const nodesOnline = nodes.filter((node) => node.state === "live").length;
  const alwaysOnTotal = liveness?.total ?? 0;
  const alwaysOnUp = liveness?.up ?? 0;
  const restarts24h = health?.ladder_24h.liveness ?? 0;
  const agentsLive = health?.live ?? (agents?.filter((agent) => agent.live).length ?? 0);
  const agentsTotal = health?.agents_total ?? (agents?.length ?? 0);
  const workingCount =
    health?.by_state.WORKING ?? (agents?.filter((agent) => agent.live && agent.state === "WORKING").length ?? 0);
  const waitingCount =
    health?.by_state.WAITING ?? (agents?.filter((agent) => agent.live && agent.state === "WAITING").length ?? 0);
  const blockedCount =
    health?.by_state.BLOCKED ?? (agents?.filter((agent) => agent.live && agent.state === "BLOCKED").length ?? 0);

  let memoryUsedPct: number | null = null;
  const memoryAvailBytes = health?.memory?.available_bytes ?? null;
  const memoryTotalBytes = health?.memory?.total_bytes ?? null;
  if (
    memoryAvailBytes !== null &&
    memoryTotalBytes !== null &&
    memoryTotalBytes > 0
  ) {
    memoryUsedPct = Math.max(
      0,
      Math.min(100, Math.round(((memoryTotalBytes - memoryAvailBytes) / memoryTotalBytes) * 100)),
    );
  }
  const memoryLow =
    health?.memory !== null &&
    health?.memory !== undefined &&
    health.memory.available_bytes !== null &&
    health.memory.available_bytes < health.memory.warn_bytes;

  let tightestDiskLabel: string | null = null;
  let tightestDiskFreeBytes: number | null = null;
  let diskLowCount = 0;
  for (const place of health?.disk ?? []) {
    if (place.free_bytes === null) continue;
    if (place.free_bytes < place.warn_bytes) diskLowCount += 1;
    if (tightestDiskFreeBytes === null || place.free_bytes < tightestDiskFreeBytes) {
      tightestDiskFreeBytes = place.free_bytes;
      tightestDiskLabel = place.label;
    }
  }

  const haltedMissions = missionProgress.rows.filter((row) => row.status === "halted").length;
  const nodesLost = nodes.some((node) => node.state === "lost");
  const alwaysOnDown = alwaysOnTotal > 0 && alwaysOnUp < alwaysOnTotal;

  const tone: SystemHealthTone =
    freshnessLevel === "frozen" || haltedMissions > 0 || nodesLost || criticalOutageCount > 0
      ? "degraded"
      : freshnessLevel === "aging" ||
          alwaysOnDown ||
          blockedCount > 0 ||
          diskLowCount > 0 ||
          memoryLow ||
          actionCount > 0
        ? "attention"
        : "healthy";

  return {
    tone,
    nodesOnline,
    nodesTotal,
    alwaysOnUp,
    alwaysOnTotal,
    restarts24h,
    agentsLive,
    agentsTotal,
    workingCount,
    waitingCount,
    blockedCount,
    memoryUsedPct,
    memoryAvailBytes,
    memoryLow,
    tightestDiskLabel,
    tightestDiskFreeBytes,
    diskLowCount,
    haltedMissions,
    actionCount,
  };
}
